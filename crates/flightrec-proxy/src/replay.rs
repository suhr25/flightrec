//! Offline HTTP replay server backed by a recorded cassette.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use flightrec_core::cassette::BodyPayload;
use flightrec_core::matcher::{IncomingRequest, MatchMode, ReplayMatcher};
use flightrec_core::{Cassette, FlightrecError, Interaction, RecordedResponse, Result};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::record::{header_map_to_btree, header_value, is_hop_by_hop, MAX_BODY_BYTES};
use crate::sse::{is_sse_content_type, sse_response_stream_with_status, ReplayTimingMode};

/// Diagnostic header set on every successfully replayed response.
pub const REPLAYED_HEADER: &str = "x-flightrec-replayed";
/// Diagnostic header carrying the matched cassette interaction index.
pub const STEP_INDEX_HEADER: &str = "x-flightrec-step-index";

/// Configuration for an offline replay proxy session.
#[derive(Debug, Clone)]
pub struct ReplayConfig {
    /// Address the proxy should bind. Use port `0` for an ephemeral port.
    pub bind_addr: SocketAddr,
    /// Cassette whose recorded interactions are served offline.
    pub cassette: Cassette,
    /// Matcher mode used to select a recorded interaction.
    pub match_mode: MatchMode,
    /// Timing policy applied when replaying recorded SSE chunks.
    pub timing: ReplayTimingMode,
    /// When true, unmatched requests return HTTP 418; otherwise HTTP 502.
    pub fail_on_unmatched: bool,
}

impl ReplayConfig {
    /// Build a config that binds `bind_addr` and replays `cassette`.
    pub fn new(bind_addr: SocketAddr, cassette: Cassette) -> Self {
        Self {
            bind_addr,
            cassette,
            match_mode: MatchMode::default(),
            timing: ReplayTimingMode::Instant,
            fail_on_unmatched: true,
        }
    }
}

/// One incoming request that did not match a recorded interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnmatchedReplayRequest {
    /// HTTP method of the unmatched request.
    pub method: String,
    /// Path of the unmatched request.
    pub path: String,
    /// Matcher diagnostic explaining the miss.
    pub message: String,
}

/// Summary returned when an offline replay proxy shuts down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayReport {
    /// Number of incoming requests that matched a recorded interaction.
    pub matched_count: usize,
    /// Number of incoming requests that did not match.
    pub unmatched_count: usize,
    /// Cassette indices replayed, in the order they were served.
    pub replayed_indices: Vec<usize>,
    /// Number of interactions present in the source cassette.
    pub total_recorded: usize,
    /// Details for each unmatched request.
    pub unmatched_requests: Vec<UnmatchedReplayRequest>,
}

/// Starts a [`ReplayProxy`] from a [`ReplayConfig`].
#[derive(Debug, Default, Clone, Copy)]
pub struct ReplayProxy;

impl ReplayProxy {
    /// Bind `config.bind_addr`, spawn the HTTP server, and return a handle.
    pub async fn start(config: ReplayConfig) -> Result<ReplayHandle> {
        let listener = TcpListener::bind(config.bind_addr)
            .await
            .map_err(FlightrecError::io)?;
        let local_addr = listener.local_addr().map_err(FlightrecError::io)?;
        let total_recorded = config.cassette.interactions.len();

        let state = Arc::new(ReplayState {
            matcher: Mutex::new(ReplayMatcher::new(
                config.cassette.interactions,
                config.match_mode,
            )),
            report: Mutex::new(ReplayReport {
                matched_count: 0,
                unmatched_count: 0,
                replayed_indices: Vec::new(),
                total_recorded,
                unmatched_requests: Vec::new(),
            }),
            timing: config.timing,
            fail_on_unmatched: config.fail_on_unmatched,
        });

        let app = Router::new()
            .fallback(replay_handler)
            .with_state(state.clone());
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
        });

        debug!(%local_addr, "replay proxy listening");

        Ok(ReplayHandle {
            local_addr,
            shutdown_tx: Some(shutdown_tx),
            server: Some(server),
            state,
        })
    }
}

/// Handle for a running offline replay proxy.
pub struct ReplayHandle {
    local_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server: Option<JoinHandle<std::io::Result<()>>>,
    state: Arc<ReplayState>,
}

impl ReplayHandle {
    /// Actual bound address, including an ephemeral port when `0` was requested.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Stop accepting requests and return the replay report.
    pub async fn shutdown(mut self) -> Result<ReplayReport> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(server) = self.server.take() {
            match server.await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => return Err(FlightrecError::io(err)),
                Err(err) => {
                    return Err(FlightrecError::invalid_config(format!(
                        "replay proxy task failed: {err}"
                    )));
                }
            }
        }

        Ok(self.state.report.lock().await.clone())
    }
}

impl Drop for ReplayHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

struct ReplayState {
    matcher: Mutex<ReplayMatcher>,
    report: Mutex<ReplayReport>,
    timing: ReplayTimingMode,
    fail_on_unmatched: bool,
}

async fn replay_handler(State(state): State<Arc<ReplayState>>, request: Request<Body>) -> Response {
    match replay_request(&state, request).await {
        Ok(response) => response,
        Err(err) => {
            warn!(error = %err, "replay proxy request failed");
            miss_response(
                miss_status(state.fail_on_unmatched),
                &err.to_string(),
                "",
                "",
            )
        }
    }
}

async fn replay_request(state: &ReplayState, request: Request<Body>) -> Result<Response> {
    let incoming = incoming_from_http(request).await?;
    let matched_incoming = rewrite_proxy_prefix(&incoming);
    match match_and_take(state, &matched_incoming).await {
        Ok((index, interaction)) => {
            record_match(state, index).await;
            recorded_replay_response(&interaction, state.timing, index)
        }
        Err(err) => {
            record_miss(state, &incoming, &err.to_string()).await;
            Ok(miss_response(
                miss_status(state.fail_on_unmatched),
                &err.to_string(),
                &incoming.method,
                &incoming.path,
            ))
        }
    }
}

/// Strip provider prefixes injected by the CLI so recorded forwarded paths match.
///
/// `flightrec record` stores the upstream path after removing `/openai`,
/// `/anthropic`, `/gemini`, or `/mcp`. Wrapped children send those prefixes
/// again through the injected SDK base URLs.
fn rewrite_proxy_prefix(incoming: &IncomingRequest) -> IncomingRequest {
    const PREFIXES: &[&str] = &["/openai", "/anthropic", "/gemini", "/mcp"];
    let mut rewritten = incoming.clone();
    for prefix in PREFIXES {
        if rewritten.path == *prefix {
            rewritten.path = "/".to_string();
            return rewritten;
        }
        let with_slash = format!("{prefix}/");
        if let Some(rest) = rewritten.path.strip_prefix(&with_slash) {
            rewritten.path = format!("/{rest}");
            return rewritten;
        }
    }
    rewritten
}

pub(crate) async fn incoming_from_http(request: Request<Body>) -> Result<IncomingRequest> {
    let method = request.method().to_string();
    let uri = request.uri().clone();
    let path = uri.path().to_string();
    let query = uri.query().map(ToOwned::to_owned);
    let headers = request.headers().clone();
    let request_bytes = axum::body::to_bytes(request.into_body(), MAX_BODY_BYTES)
        .await
        .map_err(|err| {
            FlightrecError::invalid_config(format!("failed to read request body: {err}"))
        })?;
    let content_type = header_value(&headers, "content-type");
    Ok(IncomingRequest::new(
        method,
        path,
        query,
        header_map_to_btree(&headers),
        BodyPayload::from_bytes(&request_bytes, content_type.as_deref()),
    ))
}

async fn match_and_take(
    state: &ReplayState,
    incoming: &IncomingRequest,
) -> Result<(usize, Interaction)> {
    let mut matcher = state.matcher.lock().await;
    let matched = matcher.match_request(incoming)?;
    let interaction = matcher
        .interaction(matched.interaction_index)
        .cloned()
        .ok_or_else(|| {
            FlightrecError::invalid_cassette(format!(
                "matched interaction {} is missing from the cassette",
                matched.interaction_index
            ))
        })?;
    Ok((matched.interaction_index, interaction))
}

async fn record_match(state: &ReplayState, index: usize) {
    let mut report = state.report.lock().await;
    report.matched_count += 1;
    report.replayed_indices.push(index);
}

async fn record_miss(state: &ReplayState, incoming: &IncomingRequest, message: &str) {
    let mut report = state.report.lock().await;
    report.unmatched_count += 1;
    report.unmatched_requests.push(UnmatchedReplayRequest {
        method: incoming.method.clone(),
        path: incoming.path.clone(),
        message: message.to_string(),
    });
}

pub(crate) fn recorded_replay_response(
    interaction: &Interaction,
    timing: ReplayTimingMode,
    index: usize,
) -> Result<Response> {
    let mut response = if response_has_sse(&interaction.response) {
        sse_replay_response(&interaction.response, timing)?
    } else {
        buffered_replay_response(&interaction.response)?
    };
    insert_replay_headers(response.headers_mut(), index);
    Ok(response)
}

fn response_has_sse(response: &RecordedResponse) -> bool {
    match response.sse_events.as_ref() {
        Some(events) if !events.is_empty() => true,
        Some(_) => response
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .is_some_and(|(_, value)| is_sse_content_type(value)),
        None => false,
    }
}

fn sse_replay_response(response: &RecordedResponse, timing: ReplayTimingMode) -> Result<Response> {
    let status = status_from_recorded(response.status)?;
    let headers = recorded_header_map(&response.headers);
    let chunks = response.sse_events.clone().unwrap_or_default();
    Ok(sse_response_stream_with_status(
        status, headers, chunks, timing,
    ))
}

fn buffered_replay_response(response: &RecordedResponse) -> Result<Response> {
    let status = status_from_recorded(response.status)?;
    let body = response.body.to_bytes()?;
    let mut builder = Response::builder().status(status);
    if let Some(header_map) = builder.headers_mut() {
        copy_recorded_headers(header_map, &response.headers);
    }
    builder.body(Body::from(body)).map_err(|err| {
        FlightrecError::invalid_config(format!("failed to build replay response: {err}"))
    })
}

fn recorded_header_map(headers: &BTreeMap<String, String>) -> HeaderMap {
    let mut map = HeaderMap::new();
    copy_recorded_headers(&mut map, headers);
    map
}

fn copy_recorded_headers(target: &mut HeaderMap, headers: &BTreeMap<String, String>) {
    for (name, value) in headers {
        if is_hop_by_hop(name) {
            continue;
        }
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            target.append(header_name, header_value);
        }
    }
}

fn insert_replay_headers(headers: &mut HeaderMap, index: usize) {
    headers.insert(REPLAYED_HEADER, HeaderValue::from_static("true"));
    if let Ok(value) = HeaderValue::from_str(&index.to_string()) {
        headers.insert(STEP_INDEX_HEADER, value);
    }
}

fn status_from_recorded(status: u16) -> Result<StatusCode> {
    StatusCode::from_u16(status).map_err(|err| {
        FlightrecError::invalid_cassette(format!("invalid recorded status {status}: {err}"))
    })
}

pub(crate) fn miss_status(fail_on_unmatched: bool) -> StatusCode {
    if fail_on_unmatched {
        StatusCode::IM_A_TEAPOT
    } else {
        StatusCode::BAD_GATEWAY
    }
}

pub(crate) fn miss_response(
    status: StatusCode,
    message: &str,
    method: &str,
    path: &str,
) -> Response {
    let body = serde_json::json!({
        "error": "flightrec_replay_miss",
        "message": message,
        "method": method,
        "path": path,
    })
    .to_string();
    (status, [("content-type", "application/json")], body).into_response()
}
