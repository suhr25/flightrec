//! Hybrid step-N fork proxy: replay a cassette prefix, then record live traffic.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::State;
use axum::http::Request;
use axum::response::{IntoResponse, Response};
use axum::Router;
use chrono::{DateTime, Utc};
use flightrec_core::cassette::BodyPayload;
use flightrec_core::matcher::{IncomingRequest, MatchMode, ReplayMatcher};
use flightrec_core::pricing::PricingCatalog;
use flightrec_core::redact::Redactor;
use flightrec_core::{
    Cassette, FlightrecError, Interaction, ParserRegistry, RecordedRequest, RecordedResponse,
    Result,
};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::record::{
    build_client_response, estimate_semantic_cost, filter_request_headers, header_map_to_btree,
    header_value, is_hop_by_hop, redact_request, redact_response, redact_semantic, MAX_BODY_BYTES,
};
use crate::replay::{incoming_from_http, miss_response, miss_status, recorded_replay_response};
use crate::router::{UpstreamRouter, UPSTREAM_OVERRIDE_HEADER};
use crate::sse::{passthrough_sse_response, reqwest_headers_indicate_sse, ReplayTimingMode};

/// Configuration for a hybrid step-N fork session.
#[derive(Debug, Clone)]
pub struct ForkConfig {
    /// Address the proxy should bind. Use port `0` for an ephemeral port.
    pub bind_addr: SocketAddr,
    /// Cassette that supplies the deterministic prefix.
    pub source_cassette: Cassette,
    /// Number of leading incoming requests replayed from `source_cassette`.
    pub fork_at_step: usize,
    /// Matcher mode used while replaying the prefix.
    pub match_mode: MatchMode,
    /// Timing policy applied when replaying recorded SSE chunks.
    pub timing: ReplayTimingMode,
    /// Router used after the fork point to reach live upstreams.
    pub router: UpstreamRouter,
    /// Redactor applied to newly recorded live interactions.
    pub redactor: Redactor,
    /// Cassette name stored in metadata.
    pub cassette_name: String,
    /// Optional path written on shutdown.
    pub output_path: Option<PathBuf>,
}

impl ForkConfig {
    /// Build a config that forks `source_cassette` at `fork_at_step`.
    pub fn new(
        bind_addr: SocketAddr,
        source_cassette: Cassette,
        fork_at_step: usize,
        cassette_name: impl Into<String>,
    ) -> Self {
        Self {
            bind_addr,
            source_cassette,
            fork_at_step,
            match_mode: MatchMode::default(),
            timing: ReplayTimingMode::Instant,
            router: UpstreamRouter::with_defaults(),
            redactor: Redactor::default(),
            cassette_name: cassette_name.into(),
            output_path: None,
        }
    }
}

/// Result of shutting down a hybrid fork proxy.
#[derive(Debug, Clone)]
pub struct ForkResult {
    /// Finalized cassette containing replayed prefix steps and live steps.
    pub cassette: Cassette,
    /// Number of prefix requests served from the source cassette.
    pub replayed_steps: usize,
    /// Number of requests forwarded to a live upstream.
    pub live_steps: usize,
}

/// Starts a [`ForkProxy`] from a [`ForkConfig`].
#[derive(Debug, Default, Clone, Copy)]
pub struct ForkProxy;

impl ForkProxy {
    /// Bind `config.bind_addr`, spawn the HTTP server, and return a handle.
    pub async fn start(config: ForkConfig) -> Result<ForkHandle> {
        if config.cassette_name.trim().is_empty() {
            return Err(FlightrecError::invalid_config(
                "cassette name must not be empty",
            ));
        }

        let listener = TcpListener::bind(config.bind_addr)
            .await
            .map_err(FlightrecError::io)?;
        let local_addr = listener.local_addr().map_err(FlightrecError::io)?;

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| {
                FlightrecError::invalid_config(format!("failed to build HTTP client: {err}"))
            })?;

        let prefix_len = config
            .fork_at_step
            .min(config.source_cassette.interactions.len());
        let prefix = config.source_cassette.interactions[..prefix_len].to_vec();

        let mut cassette = Cassette::new(
            config.cassette_name.clone(),
            vec!["flightrec".into(), "fork".into()],
        );
        let forked_from = if config.source_cassette.metadata.name.trim().is_empty() {
            config.source_cassette.metadata.id.clone()
        } else {
            config.source_cassette.metadata.name.clone()
        };
        cassette
            .metadata
            .tags
            .insert("forked_from".into(), forked_from);
        cassette
            .metadata
            .tags
            .insert("fork_step".into(), config.fork_at_step.to_string());

        let state = Arc::new(ForkState {
            matcher: Mutex::new(ReplayMatcher::new(prefix, config.match_mode)),
            cassette: Mutex::new(cassette),
            request_index: AtomicUsize::new(0),
            replayed_steps: AtomicUsize::new(0),
            live_steps: AtomicUsize::new(0),
            fork_at_step: config.fork_at_step,
            timing: config.timing,
            router: config.router,
            redactor: config.redactor,
            client,
            parsers: ParserRegistry::with_defaults(),
            pricing: PricingCatalog::new(),
            started_at: Instant::now(),
        });

        let app = Router::new()
            .fallback(fork_handler)
            .with_state(state.clone());
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
        });

        debug!(%local_addr, fork_at_step = config.fork_at_step, "fork proxy listening");

        Ok(ForkHandle {
            local_addr,
            shutdown_tx: Some(shutdown_tx),
            server: Some(server),
            state,
            output_path: config.output_path,
        })
    }
}

/// Handle for a running hybrid fork proxy.
pub struct ForkHandle {
    local_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server: Option<JoinHandle<std::io::Result<()>>>,
    state: Arc<ForkState>,
    output_path: Option<PathBuf>,
}

impl ForkHandle {
    /// Actual bound address, including an ephemeral port when `0` was requested.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Stop accepting requests, finalize the forked cassette, and write it when configured.
    pub async fn shutdown(mut self) -> Result<ForkResult> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(server) = self.server.take() {
            match server.await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => return Err(FlightrecError::io(err)),
                Err(err) => {
                    return Err(FlightrecError::invalid_config(format!(
                        "fork proxy task failed: {err}"
                    )));
                }
            }
        }

        let mut cassette = self.state.cassette.lock().await.clone();
        cassette.recompute_summary(&self.state.pricing);
        if let Some(path) = &self.output_path {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .map_err(|source| FlightrecError::io_at(parent, source))?;
                }
            }
            cassette.save_to_path(path)?;
        }

        Ok(ForkResult {
            cassette,
            replayed_steps: self.state.replayed_steps.load(Ordering::SeqCst),
            live_steps: self.state.live_steps.load(Ordering::SeqCst),
        })
    }
}

impl Drop for ForkHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

struct ForkState {
    matcher: Mutex<ReplayMatcher>,
    cassette: Mutex<Cassette>,
    request_index: AtomicUsize,
    replayed_steps: AtomicUsize,
    live_steps: AtomicUsize,
    fork_at_step: usize,
    timing: ReplayTimingMode,
    router: UpstreamRouter,
    redactor: Redactor,
    client: reqwest::Client,
    parsers: ParserRegistry,
    pricing: PricingCatalog,
    started_at: Instant,
}

async fn fork_handler(State(state): State<Arc<ForkState>>, request: Request<Body>) -> Response {
    let step = state.request_index.fetch_add(1, Ordering::SeqCst);
    if step < state.fork_at_step {
        match replay_prefix_step(state, request).await {
            Ok(response) => response,
            Err(err) => {
                warn!(error = %err, "fork proxy replay failed");
                miss_response(miss_status(true), &err.to_string(), "", "")
            }
        }
    } else {
        match forward_and_record(state, request).await {
            Ok(response) => response,
            Err(err) => {
                warn!(error = %err, "fork proxy live request failed");
                live_error_response(&err.to_string())
            }
        }
    }
}

async fn replay_prefix_step(state: Arc<ForkState>, request: Request<Body>) -> Result<Response> {
    let started = Instant::now();
    let timestamp = Utc::now();
    let incoming = incoming_for_match(&state, request).await?;
    let matched = {
        let mut matcher = state.matcher.lock().await;
        match matcher.match_request(&incoming) {
            Ok(result) => {
                let interaction = matcher
                    .interaction(result.interaction_index)
                    .cloned()
                    .ok_or_else(|| {
                        FlightrecError::invalid_cassette(format!(
                            "matched interaction {} is missing from the source cassette",
                            result.interaction_index
                        ))
                    })?;
                Ok((result.interaction_index, interaction))
            }
            Err(err) => Err(err),
        }
    };

    match matched {
        Ok((index, interaction)) => {
            let response = recorded_replay_response(&interaction, state.timing, index)?;
            record_replayed_interaction(&state, timestamp, started, interaction).await;
            state.replayed_steps.fetch_add(1, Ordering::SeqCst);
            Ok(response)
        }
        Err(err) => Ok(miss_response(
            miss_status(true),
            &err.to_string(),
            &incoming.method,
            &incoming.path,
        )),
    }
}

async fn incoming_for_match(state: &ForkState, request: Request<Body>) -> Result<IncomingRequest> {
    let mut incoming = incoming_from_http(request).await?;
    let override_upstream = incoming
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(UPSTREAM_OVERRIDE_HEADER))
        .map(|(_, value)| value.clone());
    if let Ok(resolved) = state.router.resolve(
        &incoming.path,
        incoming.query.as_deref(),
        override_upstream.as_deref(),
    ) {
        incoming.path = resolved.forwarded_path;
        incoming.query = resolved.query;
    }
    Ok(incoming)
}

async fn record_replayed_interaction(
    state: &ForkState,
    timestamp: DateTime<Utc>,
    started: Instant,
    mut interaction: Interaction,
) {
    let duration_ms = started.elapsed().as_millis() as u64;
    let offset_ms = state.started_at.elapsed().as_millis() as u64;
    let mut cassette = state.cassette.lock().await;
    interaction.index = cassette.interactions.len();
    interaction.timestamp = timestamp;
    interaction.offset_ms = offset_ms;
    interaction.duration_ms = duration_ms;
    cassette.push_interaction(interaction);
}

async fn forward_and_record(state: Arc<ForkState>, request: Request<Body>) -> Result<Response> {
    let started = Instant::now();
    let timestamp = Utc::now();
    let method = request.method().clone();
    let uri = request.uri().clone();
    let path = uri.path().to_string();
    let query = uri.query().map(ToOwned::to_owned);
    let incoming_headers = request.headers().clone();

    let override_upstream = header_value(&incoming_headers, UPSTREAM_OVERRIDE_HEADER);
    let resolved = match state
        .router
        .resolve(&path, query.as_deref(), override_upstream.as_deref())
    {
        Ok(resolved) => resolved,
        Err(err) => {
            return Ok(live_error_response(&err.to_string()));
        }
    };

    let request_bytes = axum::body::to_bytes(request.into_body(), MAX_BODY_BYTES)
        .await
        .map_err(|err| {
            FlightrecError::invalid_config(format!("failed to read request body: {err}"))
        })?;

    let forwarded_headers = filter_request_headers(&incoming_headers);
    let mut builder = state
        .client
        .request(method.clone(), &resolved.url)
        .headers(forwarded_headers);
    if !request_bytes.is_empty() {
        builder = builder.body(request_bytes.clone());
    }

    let upstream = builder.send().await.map_err(|err| {
        FlightrecError::invalid_config(format!(
            "upstream request to {} failed: {err}",
            resolved.url
        ))
    })?;

    let status = upstream.status();
    let response_headers = upstream.headers().clone();

    if reqwest_headers_indicate_sse(&response_headers) {
        let recorded_request = RecordedRequest {
            method: method.to_string(),
            url: resolved.url.clone(),
            path: resolved.forwarded_path.clone(),
            headers: header_map_to_btree(&incoming_headers),
            body: BodyPayload::from_bytes(
                &request_bytes,
                header_value(&incoming_headers, "content-type").as_deref(),
            ),
        };
        let recorded_headers = header_map_to_btree(&response_headers);
        let state_for_record = state.clone();
        let response = passthrough_sse_response(
            status.as_u16(),
            &response_headers,
            upstream,
            started,
            is_hop_by_hop,
            move |captured| async move {
                record_sse_interaction(
                    state_for_record,
                    timestamp,
                    started,
                    recorded_request,
                    status.as_u16(),
                    recorded_headers,
                    captured,
                )
                .await;
            },
        );
        state.live_steps.fetch_add(1, Ordering::SeqCst);
        return Ok(response);
    }

    let response_bytes = upstream.bytes().await.map_err(|err| {
        FlightrecError::invalid_config(format!("failed to read upstream response: {err}"))
    })?;

    let duration_ms = started.elapsed().as_millis() as u64;
    let offset_ms = state.started_at.elapsed().as_millis() as u64;

    let request_content_type = header_value(&incoming_headers, "content-type");
    let response_content_type = header_value(&response_headers, "content-type");
    let request_body = BodyPayload::from_bytes(&request_bytes, request_content_type.as_deref());
    let mut response_body =
        BodyPayload::from_bytes(&response_bytes, response_content_type.as_deref());

    if matches!(response_body, BodyPayload::Empty) && !response_bytes.is_empty() {
        response_body = BodyPayload::from_bytes(&response_bytes, None);
    }

    let recorded_request = RecordedRequest {
        method: method.to_string(),
        url: resolved.url.clone(),
        path: resolved.forwarded_path.clone(),
        headers: header_map_to_btree(&incoming_headers),
        body: request_body,
    };
    let recorded_response = RecordedResponse {
        status: status.as_u16(),
        headers: header_map_to_btree(&response_headers),
        body: response_body,
        sse_events: None,
    };

    record_interaction(
        &state,
        timestamp,
        offset_ms,
        duration_ms,
        recorded_request,
        recorded_response,
    )
    .await;
    state.live_steps.fetch_add(1, Ordering::SeqCst);

    Ok(build_client_response(
        status,
        &response_headers,
        response_bytes,
    ))
}

async fn record_sse_interaction(
    state: Arc<ForkState>,
    timestamp: DateTime<Utc>,
    started: Instant,
    recorded_request: RecordedRequest,
    status: u16,
    headers: std::collections::BTreeMap<String, String>,
    captured: crate::sse::CapturedSse,
) {
    let duration_ms = started.elapsed().as_millis() as u64;
    let offset_ms = state.started_at.elapsed().as_millis() as u64;
    let response_content_type = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.as_str());
    let mut response_body = BodyPayload::from_bytes(&captured.raw, response_content_type);
    if matches!(response_body, BodyPayload::Empty) && !captured.raw.is_empty() {
        response_body = BodyPayload::from_bytes(&captured.raw, None);
    }

    let recorded_response = RecordedResponse {
        status,
        headers,
        body: response_body,
        sse_events: Some(captured.chunks),
    };

    record_interaction(
        &state,
        timestamp,
        offset_ms,
        duration_ms,
        recorded_request,
        recorded_response,
    )
    .await;
}

fn live_error_response(message: &str) -> Response {
    let body = serde_json::json!({ "error": message }).to_string();
    (
        axum::http::StatusCode::BAD_GATEWAY,
        [("content-type", "application/json")],
        body,
    )
        .into_response()
}

async fn record_interaction(
    state: &ForkState,
    timestamp: DateTime<Utc>,
    offset_ms: u64,
    duration_ms: u64,
    recorded_request: RecordedRequest,
    recorded_response: RecordedResponse,
) {
    let (provider, mut semantic) = state.parsers.parse(&recorded_request, &recorded_response);
    estimate_semantic_cost(&state.pricing, &mut semantic);

    let stored_request = redact_request(&state.redactor, recorded_request);
    let stored_response = redact_response(&state.redactor, recorded_response);
    let stored_semantic = semantic.map(|step| redact_semantic(&state.redactor, step));

    let mut cassette = state.cassette.lock().await;
    let index = cassette.interactions.len();
    cassette.push_interaction(Interaction {
        index,
        id: Uuid::new_v4().to_string(),
        timestamp,
        offset_ms,
        duration_ms,
        provider,
        request: stored_request,
        response: stored_response,
        semantic: stored_semantic,
    });
}
