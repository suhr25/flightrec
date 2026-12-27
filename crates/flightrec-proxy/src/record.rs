//! Async HTTP recording proxy that writes redacted interactions to a cassette.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use flightrec_core::cassette::BodyPayload;
use flightrec_core::pricing::PricingCatalog;
use flightrec_core::redact::Redactor;
use flightrec_core::{
    Cassette, FlightrecError, Interaction, ParserRegistry, RecordedRequest, RecordedResponse,
    Result, SemanticStep,
};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::router::{UpstreamRouter, UPSTREAM_OVERRIDE_HEADER};
use crate::sse::{passthrough_sse_response, reqwest_headers_indicate_sse, CapturedSse};

pub(crate) const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
    "host",
    "content-length",
];

/// Configuration for a recording proxy session.
#[derive(Debug, Clone)]
pub struct RecordConfig {
    /// Address the proxy should bind. Use port `0` for an ephemeral port.
    pub bind_addr: SocketAddr,
    /// Router that maps incoming paths to upstream origins.
    pub router: UpstreamRouter,
    /// Redactor applied to recorded headers, URLs, and bodies.
    pub redactor: Redactor,
    /// Cassette name stored in metadata.
    pub cassette_name: String,
    /// Optional path written on shutdown.
    pub output_path: Option<PathBuf>,
    /// Extra metadata copied into cassette tags.
    pub extra_metadata: BTreeMap<String, String>,
}

impl RecordConfig {
    /// Build a config with default routing, redaction, and an empty metadata map.
    pub fn new(bind_addr: SocketAddr, cassette_name: impl Into<String>) -> Self {
        Self {
            bind_addr,
            router: UpstreamRouter::with_defaults(),
            redactor: Redactor::default(),
            cassette_name: cassette_name.into(),
            output_path: None,
            extra_metadata: BTreeMap::new(),
        }
    }
}

/// Starts a [`RecordProxy`] from a [`RecordConfig`].
#[derive(Debug, Default, Clone, Copy)]
pub struct RecordProxy;

impl RecordProxy {
    /// Bind `config.bind_addr`, spawn the HTTP server, and return a handle.
    pub async fn start(config: RecordConfig) -> Result<ProxyHandle> {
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

        let mut cassette = Cassette::new(
            config.cassette_name.clone(),
            vec!["flightrec".into(), "record".into()],
        );
        cassette.metadata.tags = config.extra_metadata.clone();

        let state = Arc::new(ProxyState {
            router: config.router,
            redactor: config.redactor,
            client,
            cassette: Mutex::new(cassette),
            parsers: ParserRegistry::with_defaults(),
            pricing: PricingCatalog::new(),
            started_at: Instant::now(),
        });

        let app = Router::new()
            .fallback(proxy_handler)
            .with_state(state.clone());
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
        });

        debug!(%local_addr, "record proxy listening");

        Ok(ProxyHandle {
            local_addr,
            shutdown_tx: Some(shutdown_tx),
            server: Some(server),
            state,
            output_path: config.output_path,
        })
    }
}

/// Handle for a running recording proxy.
pub struct ProxyHandle {
    local_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server: Option<JoinHandle<std::io::Result<()>>>,
    state: Arc<ProxyState>,
    output_path: Option<PathBuf>,
}

impl ProxyHandle {
    /// Actual bound address, including an ephemeral port when `0` was requested.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Stop accepting requests, finalize the cassette, and write it when configured.
    pub async fn shutdown(mut self) -> Result<Cassette> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(server) = self.server.take() {
            match server.await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => return Err(FlightrecError::io(err)),
                Err(err) => {
                    return Err(FlightrecError::invalid_config(format!(
                        "record proxy task failed: {err}"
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
        Ok(cassette)
    }
}

impl Drop for ProxyHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

struct ProxyState {
    router: UpstreamRouter,
    redactor: Redactor,
    client: reqwest::Client,
    cassette: Mutex<Cassette>,
    parsers: ParserRegistry,
    pricing: PricingCatalog,
    started_at: Instant,
}

async fn proxy_handler(State(state): State<Arc<ProxyState>>, request: Request<Body>) -> Response {
    match forward_and_record(state, request).await {
        Ok(response) => response,
        Err(err) => {
            warn!(error = %err, "record proxy request failed");
            error_response(StatusCode::BAD_GATEWAY, &err.to_string())
        }
    }
}

async fn forward_and_record(state: Arc<ProxyState>, request: Request<Body>) -> Result<Response> {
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
            return Ok(error_response(StatusCode::BAD_GATEWAY, &err.to_string()));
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

    Ok(build_client_response(
        status,
        &response_headers,
        response_bytes,
    ))
}

async fn record_sse_interaction(
    state: Arc<ProxyState>,
    timestamp: DateTime<Utc>,
    started: Instant,
    recorded_request: RecordedRequest,
    status: u16,
    headers: BTreeMap<String, String>,
    captured: CapturedSse,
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

async fn record_interaction(
    state: &ProxyState,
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

pub(crate) fn estimate_semantic_cost(
    pricing: &PricingCatalog,
    semantic: &mut Option<SemanticStep>,
) {
    let Some(SemanticStep::LlmCall(step)) = semantic else {
        return;
    };
    if step.cost_usd.is_some() {
        return;
    }
    if let Some(usage) = &step.usage {
        step.cost_usd = pricing.estimate_cost_usd(&step.model, usage);
    }
}

pub(crate) fn redact_request(redactor: &Redactor, mut request: RecordedRequest) -> RecordedRequest {
    request.url = redactor.redact_url(&request.url);
    request.headers = redact_header_map(redactor, request.headers);
    request.body = redact_body(redactor, request.body);
    request
}

pub(crate) fn redact_response(
    redactor: &Redactor,
    mut response: RecordedResponse,
) -> RecordedResponse {
    response.headers = redact_header_map(redactor, response.headers);
    response.body = redact_body(redactor, response.body);
    if let Some(events) = response.sse_events.as_mut() {
        for event in events {
            event.data = redactor.redact_str(&event.data);
            if let Some(name) = event.event.as_mut() {
                *name = redactor.redact_str(name);
            }
            if let Some(id) = event.id.as_mut() {
                *id = redactor.redact_str(id);
            }
        }
    }
    response
}

fn redact_header_map(
    redactor: &Redactor,
    headers: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut hashmap: HashMap<String, String> = headers.into_iter().collect();
    redactor.redact_headers(&mut hashmap);
    hashmap.into_iter().collect()
}

pub(crate) fn redact_semantic(redactor: &Redactor, semantic: SemanticStep) -> SemanticStep {
    let Ok(mut value) = serde_json::to_value(&semantic) else {
        return semantic;
    };
    redactor.redact_json(&mut value);
    serde_json::from_value(value).unwrap_or(semantic)
}

fn redact_body(redactor: &Redactor, body: BodyPayload) -> BodyPayload {
    match body {
        BodyPayload::Empty => BodyPayload::Empty,
        BodyPayload::Json(mut value) => {
            redactor.redact_json(&mut value);
            BodyPayload::Json(value)
        }
        BodyPayload::Text(text) => BodyPayload::Text(redactor.redact_str(&text)),
        BodyPayload::Base64(encoded) => BodyPayload::Base64(encoded),
    }
}

pub(crate) fn filter_request_headers(headers: &HeaderMap) -> reqwest::header::HeaderMap {
    let mut forwarded = reqwest::header::HeaderMap::new();
    for (name, value) in headers {
        let key = name.as_str();
        if is_hop_by_hop(key) || key.eq_ignore_ascii_case(UPSTREAM_OVERRIDE_HEADER) {
            continue;
        }
        if let (Ok(reqwest_name), Ok(reqwest_value)) = (
            reqwest::header::HeaderName::from_bytes(name.as_str().as_bytes()),
            reqwest::header::HeaderValue::from_bytes(value.as_bytes()),
        ) {
            forwarded.append(reqwest_name, reqwest_value);
        }
    }
    forwarded
}

pub(crate) fn build_client_response(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    body: Bytes,
) -> Response {
    let mut builder = Response::builder().status(status.as_u16());
    if let Some(header_map) = builder.headers_mut() {
        for (name, value) in headers {
            if is_hop_by_hop(name.as_str()) {
                continue;
            }
            if let (Ok(header_name), Ok(header_value)) = (
                HeaderName::from_bytes(name.as_str().as_bytes()),
                HeaderValue::from_bytes(value.as_bytes()),
            ) {
                header_map.append(header_name, header_value);
            }
        }
    }
    builder
        .body(Body::from(body))
        .unwrap_or_else(|_| error_response(StatusCode::BAD_GATEWAY, "failed to build response"))
}

fn error_response(status: StatusCode, message: &str) -> Response {
    let body = serde_json::json!({ "error": message }).to_string();
    (status, [("content-type", "application/json")], body).into_response()
}

pub(crate) fn header_map_to_btree(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for (name, value) in headers {
        let Ok(value) = value.to_str() else {
            continue;
        };
        map.entry(name.as_str().to_string())
            .and_modify(|existing: &mut String| {
                existing.push_str(", ");
                existing.push_str(value);
            })
            .or_insert_with(|| value.to_string());
    }
    map
}

pub(crate) fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.as_str().eq_ignore_ascii_case(name))
        .and_then(|(_, value)| value.to_str().ok())
        .map(ToOwned::to_owned)
}

pub(crate) fn is_hop_by_hop(name: &str) -> bool {
    HOP_BY_HOP_HEADERS
        .iter()
        .any(|header| name.eq_ignore_ascii_case(header))
}
