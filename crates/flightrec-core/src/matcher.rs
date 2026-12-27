//! Replay request matching for recorded cassette interactions.
//!
//! [`ReplayMatcher`] selects a recorded [`Interaction`] for an incoming HTTP
//! request using one of three modes:
//!
//! - [`MatchMode::Strict`] requires exact method, path, normalized query, and
//!   canonical JSON body equality.
//! - [`MatchMode::Fuzzy`] requires the same method and path, ignores volatile
//!   headers and noisy JSON fields, and scores remaining candidates with
//!   protocol-aware signals plus structural JSON similarity.
//! - [`MatchMode::Sequential`] returns the next unconsumed interaction in
//!   recording order.
//!
//! Matched interactions are consumed so repeated identical requests advance
//! through later recordings instead of replaying the first match forever.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cassette::{BodyPayload, Interaction, RecordedRequest};
use crate::error::{FlightrecError, Result};

/// Default minimum fuzzy score required to accept a candidate.
pub const DEFAULT_FUZZY_THRESHOLD: f64 = 0.5;

/// JSON object keys ignored during fuzzy comparison.
const NOISY_JSON_FIELDS: &[&str] = &[
    "temperature",
    "seed",
    "user",
    "metadata",
    "request_id",
    "request-id",
    "timestamp",
];

/// How [`ReplayMatcher`] selects a recorded interaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MatchMode {
    /// Exact method, path, normalized query, and canonical JSON body.
    Strict,
    /// Protocol-aware scoring that tolerates volatile fields.
    #[default]
    Fuzzy,
    /// Next unconsumed interaction in recording order.
    Sequential,
}

impl fmt::Display for MatchMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Strict => "strict",
            Self::Fuzzy => "fuzzy",
            Self::Sequential => "sequential",
        })
    }
}

impl FromStr for MatchMode {
    type Err = FlightrecError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "strict" => Ok(Self::Strict),
            "fuzzy" => Ok(Self::Fuzzy),
            "sequential" => Ok(Self::Sequential),
            other => Err(FlightrecError::invalid_config(format!(
                "unknown match mode '{other}'; expected strict, fuzzy, or sequential"
            ))),
        }
    }
}

/// Incoming HTTP request to match against a cassette.
#[derive(Debug, Clone, PartialEq)]
pub struct IncomingRequest {
    /// HTTP method, such as `POST`.
    pub method: String,
    /// Request path without a query string.
    pub path: String,
    /// Raw query string without a leading `?`, when present.
    pub query: Option<String>,
    /// Request headers. Names are compared case-insensitively.
    pub headers: BTreeMap<String, String>,
    /// Request body payload.
    pub body: BodyPayload,
}

impl IncomingRequest {
    /// Build an incoming request from its parts.
    pub fn new(
        method: impl Into<String>,
        path: impl Into<String>,
        query: Option<String>,
        headers: BTreeMap<String, String>,
        body: BodyPayload,
    ) -> Self {
        Self {
            method: method.into(),
            path: path.into(),
            query,
            headers,
            body,
        }
    }
}

/// Successful match of an incoming request to a recorded interaction.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchResult {
    /// Index of the matched interaction in the matcher's list.
    pub interaction_index: usize,
    /// Match confidence in `0.0..=1.0`. Strict and sequential matches use `1.0`.
    pub score: f64,
    /// Mode that produced this match.
    pub mode: MatchMode,
    /// Human-readable explanation of why the interaction was selected.
    pub reason: String,
}

/// Selects recorded interactions for live replay requests.
#[derive(Debug, Clone)]
pub struct ReplayMatcher {
    interactions: Vec<Interaction>,
    consumed: Vec<bool>,
    mode: MatchMode,
    fuzzy_threshold: f64,
    sequential_check_method: bool,
}

impl ReplayMatcher {
    /// Create a matcher over `interactions` using `mode`.
    ///
    /// Fuzzy matching uses [`DEFAULT_FUZZY_THRESHOLD`]. Sequential matching
    /// does not verify the HTTP method unless
    /// [`ReplayMatcher::with_sequential_method_check`] is enabled.
    pub fn new(interactions: Vec<Interaction>, mode: MatchMode) -> Self {
        let consumed = vec![false; interactions.len()];
        Self {
            interactions,
            consumed,
            mode,
            fuzzy_threshold: DEFAULT_FUZZY_THRESHOLD,
            sequential_check_method: false,
        }
    }

    /// Return a matcher that uses `threshold` for fuzzy candidate selection.
    pub fn with_fuzzy_threshold(mut self, threshold: f64) -> Self {
        self.set_fuzzy_threshold(threshold);
        self
    }

    /// Update the fuzzy score threshold used by [`MatchMode::Fuzzy`].
    pub fn set_fuzzy_threshold(&mut self, threshold: f64) {
        self.fuzzy_threshold = threshold.clamp(0.0, 1.0);
    }

    /// Current fuzzy score threshold.
    pub fn fuzzy_threshold(&self) -> f64 {
        self.fuzzy_threshold
    }

    /// Return a matcher that optionally verifies HTTP method in sequential mode.
    pub fn with_sequential_method_check(mut self, check: bool) -> Self {
        self.sequential_check_method = check;
        self
    }

    /// Enable or disable HTTP method verification in sequential mode.
    pub fn set_sequential_method_check(&mut self, check: bool) {
        self.sequential_check_method = check;
    }

    /// Matching mode used by this matcher.
    pub fn mode(&self) -> MatchMode {
        self.mode
    }

    /// Match `req` against an unconsumed recorded interaction.
    ///
    /// On success the selected interaction is marked consumed.
    pub fn match_request(&mut self, req: &IncomingRequest) -> Result<MatchResult> {
        if self.remaining() == 0 {
            return Err(FlightrecError::cassette_exhausted(
                self.interactions.len(),
                req.method.clone(),
                req.path.clone(),
            ));
        }

        match self.mode {
            MatchMode::Strict => self.match_strict(req),
            MatchMode::Fuzzy => self.match_fuzzy(req),
            MatchMode::Sequential => self.match_sequential(req),
        }
    }

    /// Return the interaction at `idx`, if it exists.
    pub fn interaction(&self, idx: usize) -> Option<&Interaction> {
        self.interactions.get(idx)
    }

    /// Number of interactions that have not yet been consumed.
    pub fn remaining(&self) -> usize {
        self.consumed.iter().filter(|consumed| !**consumed).count()
    }

    /// Mark every interaction as unconsumed.
    pub fn reset(&mut self) {
        self.consumed.fill(false);
    }

    fn match_strict(&mut self, req: &IncomingRequest) -> Result<MatchResult> {
        for (idx, interaction) in self.interactions.iter().enumerate() {
            if self.consumed[idx] {
                continue;
            }
            if strict_matches(req, &interaction.request) {
                self.consumed[idx] = true;
                return Ok(MatchResult {
                    interaction_index: idx,
                    score: 1.0,
                    mode: MatchMode::Strict,
                    reason: format!(
                        "strict match on {} {} with canonical body equality",
                        normalize_method(&req.method),
                        request_path(req)
                    ),
                });
            }
        }

        Err(self.mismatch_error(
            req,
            "no unconsumed interaction matched method, path, query, and canonical JSON body",
        ))
    }

    fn match_fuzzy(&mut self, req: &IncomingRequest) -> Result<MatchResult> {
        let mut best: Option<(usize, f64, String)> = None;

        for (idx, interaction) in self.interactions.iter().enumerate() {
            if self.consumed[idx] {
                continue;
            }
            if !method_and_path_match(req, &interaction.request) {
                continue;
            }

            let (score, reason) = fuzzy_score(req, interaction);
            if score + f64::EPSILON < self.fuzzy_threshold {
                continue;
            }

            let replace = match &best {
                Some((_, best_score, _)) => score > *best_score + f64::EPSILON,
                None => true,
            };
            if replace {
                best = Some((idx, score, reason));
            }
        }

        let Some((idx, score, reason)) = best else {
            return Err(self.mismatch_error(
                req,
                format!(
                    "no unconsumed interaction scored at or above fuzzy threshold {:.3}",
                    self.fuzzy_threshold
                ),
            ));
        };

        self.consumed[idx] = true;
        Ok(MatchResult {
            interaction_index: idx,
            score,
            mode: MatchMode::Fuzzy,
            reason,
        })
    }

    fn match_sequential(&mut self, req: &IncomingRequest) -> Result<MatchResult> {
        let Some(idx) = self.consumed.iter().position(|consumed| !*consumed) else {
            return Err(FlightrecError::cassette_exhausted(
                self.interactions.len(),
                req.method.clone(),
                req.path.clone(),
            ));
        };

        let recorded = &self.interactions[idx].request;
        if self.sequential_check_method
            && normalize_method(&req.method) != normalize_method(&recorded.method)
        {
            return Err(FlightrecError::replay_mismatch_with_hint(
                idx,
                req.method.clone(),
                req.path.clone(),
                request_summary(recorded),
                incoming_summary(req),
                "sequential replay expected the next recorded HTTP method",
            ));
        }

        self.consumed[idx] = true;
        Ok(MatchResult {
            interaction_index: idx,
            score: 1.0,
            mode: MatchMode::Sequential,
            reason: format!("sequential match of next unconsumed interaction {idx}"),
        })
    }

    fn mismatch_error(&self, req: &IncomingRequest, hint: impl Into<String>) -> FlightrecError {
        let step = self
            .consumed
            .iter()
            .position(|consumed| !*consumed)
            .unwrap_or(self.interactions.len());
        let expected = self
            .interactions
            .get(step)
            .map(|interaction| request_summary(&interaction.request))
            .unwrap_or_else(|| "no remaining recorded interaction".to_string());
        FlightrecError::replay_mismatch_with_hint(
            step,
            req.method.clone(),
            req.path.clone(),
            expected,
            incoming_summary(req),
            hint,
        )
    }
}

fn strict_matches(req: &IncomingRequest, recorded: &RecordedRequest) -> bool {
    method_and_path_match(req, recorded)
        && normalize_query(incoming_query(req).as_deref())
            == normalize_query(recorded_query(recorded).as_deref())
        && canonical_body(&req.body) == canonical_body(&recorded.body)
}

fn method_and_path_match(req: &IncomingRequest, recorded: &RecordedRequest) -> bool {
    normalize_method(&req.method) == normalize_method(&recorded.method)
        && request_path(req) == recorded_path(recorded)
}

fn normalize_method(method: &str) -> String {
    method.trim().to_ascii_uppercase()
}

fn request_path(req: &IncomingRequest) -> String {
    strip_query(req.path.trim()).to_string()
}

fn recorded_path(recorded: &RecordedRequest) -> String {
    let raw = if recorded.path.is_empty() {
        url_path(&recorded.url)
    } else {
        recorded.path.as_str()
    };
    strip_query(raw).to_string()
}

fn incoming_query(req: &IncomingRequest) -> Option<String> {
    req.query
        .as_deref()
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .map(|query| query.trim_start_matches('?').to_string())
        .or_else(|| query_from_path(&req.path))
}

fn recorded_query(recorded: &RecordedRequest) -> Option<String> {
    query_from_path(&recorded.path).or_else(|| query_from_url(&recorded.url))
}

fn query_from_path(path: &str) -> Option<String> {
    path.split_once('?')
        .map(|(_, query)| query.to_string())
        .filter(|query| !query.is_empty())
}

fn query_from_url(url: &str) -> Option<String> {
    let without_fragment = url.split('#').next().unwrap_or(url);
    without_fragment
        .split_once('?')
        .map(|(_, query)| query.to_string())
        .filter(|query| !query.is_empty())
}

fn url_path(url: &str) -> &str {
    let without_scheme = url.split("://").nth(1).unwrap_or(url);
    without_scheme
        .find('/')
        .map(|idx| &without_scheme[idx..])
        .unwrap_or("/")
}

fn strip_query(path: &str) -> &str {
    path.split('?').next().unwrap_or(path)
}

fn normalize_query(query: Option<&str>) -> String {
    let Some(query) = query.map(str::trim).filter(|query| !query.is_empty()) else {
        return String::new();
    };
    let query = query.trim_start_matches('?');
    let mut pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (key.to_string(), value.to_string()),
            None => (pair.to_string(), String::new()),
        })
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(key, value)| {
            if value.is_empty() {
                key
            } else {
                format!("{key}={value}")
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn canonical_body(body: &BodyPayload) -> BodyPayload {
    match body {
        BodyPayload::Empty => BodyPayload::Empty,
        BodyPayload::Json(value) => BodyPayload::Json(value.clone()),
        BodyPayload::Text(text) => match serde_json::from_str::<Value>(text) {
            Ok(value) => BodyPayload::Json(value),
            Err(_) => BodyPayload::Text(text.clone()),
        },
        BodyPayload::Base64(encoded) => BodyPayload::Base64(encoded.clone()),
    }
}

fn body_json(body: &BodyPayload) -> Option<Value> {
    match canonical_body(body) {
        BodyPayload::Json(value) => Some(value),
        BodyPayload::Empty | BodyPayload::Text(_) | BodyPayload::Base64(_) => None,
    }
}

fn fuzzy_score(req: &IncomingRequest, interaction: &Interaction) -> (f64, String) {
    let recorded = &interaction.request;
    let incoming_json = body_json(&req.body);
    let recorded_json = body_json(&recorded.body);

    match (incoming_json.as_ref(), recorded_json.as_ref()) {
        (None, None) => {
            let score = non_json_body_score(&req.body, &recorded.body);
            (
                score,
                format!(
                    "fuzzy match on {} {} with non-JSON body score {score:.3}",
                    normalize_method(&req.method),
                    request_path(req)
                ),
            )
        }
        (Some(incoming), Some(recorded_value)) => {
            let incoming_stripped = strip_noisy_fields(incoming);
            let recorded_stripped = strip_noisy_fields(recorded_value);
            let structural = json_similarity(&incoming_stripped, &recorded_stripped);
            let protocol = protocol_score(incoming, recorded_value, &req.path);
            let score = combine_scores(protocol, structural);
            (
                score,
                format!(
                    "fuzzy match on {} {} with protocol score {:.3} and structural score {:.3}",
                    normalize_method(&req.method),
                    request_path(req),
                    protocol.unwrap_or(structural),
                    structural
                ),
            )
        }
        _ => (
            0.15,
            "fuzzy candidate shared method and path but body kinds differed".to_string(),
        ),
    }
}

fn combine_scores(protocol: Option<f64>, structural: f64) -> f64 {
    match protocol {
        Some(protocol) => (0.6 * protocol + 0.4 * structural).clamp(0.0, 1.0),
        None => structural.clamp(0.0, 1.0),
    }
}

fn non_json_body_score(incoming: &BodyPayload, recorded: &BodyPayload) -> f64 {
    match (canonical_body(incoming), canonical_body(recorded)) {
        (BodyPayload::Empty, BodyPayload::Empty) => 1.0,
        (BodyPayload::Text(left), BodyPayload::Text(right)) => {
            string_similarity(&normalize_ws(&left), &normalize_ws(&right))
        }
        (BodyPayload::Base64(left), BodyPayload::Base64(right)) if left == right => 1.0,
        (left, right) if left == right => 1.0,
        _ => 0.2,
    }
}

fn protocol_score(incoming: &Value, recorded: &Value, path: &str) -> Option<f64> {
    if looks_like_mcp(incoming) || looks_like_mcp(recorded) {
        return Some(mcp_protocol_score(incoming, recorded));
    }
    if looks_like_llm(incoming, path) || looks_like_llm(recorded, path) {
        return Some(llm_protocol_score(incoming, recorded, path));
    }
    None
}

fn looks_like_mcp(body: &Value) -> bool {
    body.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && body.get("method").and_then(Value::as_str).is_some()
}

fn looks_like_llm(body: &Value, path: &str) -> bool {
    body.get("model").is_some()
        || body.get("messages").is_some()
        || body.get("contents").is_some()
        || body.get("input").is_some()
        || path.contains("/chat/completions")
        || path.contains("/messages")
        || path.contains("generateContent")
        || path.contains("/responses")
}

fn mcp_protocol_score(incoming: &Value, recorded: &Value) -> f64 {
    let method = optional_eq_score(
        incoming.get("method").and_then(Value::as_str),
        recorded.get("method").and_then(Value::as_str),
    );
    let tool = optional_eq_score(
        mcp_tool_name(incoming).as_deref(),
        mcp_tool_name(recorded).as_deref(),
    );
    match (mcp_tool_name(incoming), mcp_tool_name(recorded)) {
        (None, None) => method,
        _ => 0.55 * method + 0.45 * tool,
    }
}

fn mcp_tool_name(body: &Value) -> Option<String> {
    let method = body.get("method").and_then(Value::as_str)?;
    let params = body.get("params")?;
    match method {
        "tools/call" | "prompts/get" => params
            .get("name")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        "resources/read" => params
            .get("uri")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        _ => None,
    }
}

fn llm_protocol_score(incoming: &Value, recorded: &Value, path: &str) -> f64 {
    let model = optional_eq_score(
        extract_model(incoming, path).as_deref(),
        extract_model(recorded, path).as_deref(),
    );
    let system = optional_text_score(
        extract_system_prompt(incoming).as_deref(),
        extract_system_prompt(recorded).as_deref(),
    );
    let last_turn = optional_text_score(
        extract_last_user_or_tool(incoming).as_deref(),
        extract_last_user_or_tool(recorded).as_deref(),
    );
    0.4 * model + 0.25 * system + 0.35 * last_turn
}

fn extract_model(body: &Value, path: &str) -> Option<String> {
    body.get("model")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| model_from_path(path))
}

fn model_from_path(path: &str) -> Option<String> {
    let marker = "/models/";
    let start = path.find(marker)? + marker.len();
    let rest = &path[start..];
    let model = rest.split([':', '/', '?']).next().unwrap_or(rest);
    if model.is_empty() {
        None
    } else {
        Some(model.to_string())
    }
}

fn extract_system_prompt(body: &Value) -> Option<String> {
    if let Some(text) = text_from_value(body.get("system")) {
        return Some(text);
    }
    if let Some(text) = text_from_value(body.get("instructions")) {
        return Some(text);
    }
    if let Some(instruction) = body
        .get("systemInstruction")
        .or_else(|| body.get("system_instruction"))
    {
        if let Some(text) = gemini_parts_text(instruction) {
            return Some(text);
        }
        if let Some(text) = text_from_value(Some(instruction)) {
            return Some(text);
        }
    }
    first_system_message(body.get("messages").and_then(Value::as_array))
}

fn first_system_message(messages: Option<&Vec<Value>>) -> Option<String> {
    messages?.iter().find_map(|message| {
        let role = message.get("role").and_then(Value::as_str)?;
        if role == "system" || role == "developer" {
            message_text(message)
        } else {
            None
        }
    })
}

fn extract_last_user_or_tool(body: &Value) -> Option<String> {
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        if let Some(text) = last_user_or_tool_from_messages(messages) {
            return Some(text);
        }
    }
    if let Some(contents) = body.get("contents").and_then(Value::as_array) {
        if let Some(text) = last_user_or_tool_from_messages(contents) {
            return Some(text);
        }
    }
    match body.get("input") {
        Some(Value::Array(items)) => last_user_or_tool_from_messages(items)
            .or_else(|| items.iter().rev().find_map(message_text)),
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    }
}

fn last_user_or_tool_from_messages(messages: &[Value]) -> Option<String> {
    messages.iter().rev().find_map(|message| {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "user" || role == "tool" || role == "function" {
            return message_text(message);
        }
        if message.get("type").and_then(Value::as_str) == Some("function_call_output") {
            return text_from_value(message.get("output")).or_else(|| message_text(message));
        }
        if has_tool_result_block(message) {
            return message_text(message);
        }
        None
    })
}

fn has_tool_result_block(message: &Value) -> bool {
    message
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|parts| {
            parts.iter().any(|part| {
                matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("tool_result" | "function_response")
                ) || part.get("functionResponse").is_some()
                    || part.get("function_response").is_some()
            })
        })
}

fn message_text(message: &Value) -> Option<String> {
    if let Some(text) = text_from_value(message.get("content")) {
        return Some(text);
    }
    if let Some(text) = gemini_parts_text(message) {
        return Some(text);
    }
    text_from_value(message.get("output")).or_else(|| text_from_value(Some(message)))
}

fn gemini_parts_text(value: &Value) -> Option<String> {
    let parts = value.get("parts").and_then(Value::as_array)?;
    let mut out = String::new();
    for part in parts {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            out.push_str(text);
        } else if let Some(response) = part
            .get("functionResponse")
            .or_else(|| part.get("function_response"))
        {
            if let Some(text) = text_from_value(response.get("response")) {
                out.push_str(&text);
            } else if let Ok(encoded) = serde_json::to_string(response) {
                out.push_str(&encoded);
            }
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn text_from_value(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                if let Some(text) = part.as_str() {
                    out.push_str(text);
                    continue;
                }
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    out.push_str(text);
                    continue;
                }
                if let Some(text) = part.get("content").and_then(Value::as_str) {
                    out.push_str(text);
                    continue;
                }
                if matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("tool_result")
                ) {
                    if let Some(text) = text_from_value(part.get("content")) {
                        out.push_str(&text);
                    }
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(out)
            }
        }
        Value::Object(_) => value
            .and_then(|item| item.get("text"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        _ => None,
    }
}

fn optional_eq_score(left: Option<&str>, right: Option<&str>) -> f64 {
    match (left, right) {
        (Some(left), Some(right)) if left == right => 1.0,
        (Some(_), Some(_)) => 0.0,
        (None, None) => 1.0,
        _ => 0.5,
    }
}

fn optional_text_score(left: Option<&str>, right: Option<&str>) -> f64 {
    match (left, right) {
        (Some(left), Some(right)) => string_similarity(&normalize_ws(left), &normalize_ws(right)),
        (None, None) => 1.0,
        _ => 0.5,
    }
}

fn strip_noisy_fields(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let is_jsonrpc = map.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
                || map.contains_key("method") && map.contains_key("jsonrpc");
            let mut cleaned = serde_json::Map::new();
            for (key, child) in map {
                if is_noisy_key(key, is_jsonrpc) {
                    continue;
                }
                cleaned.insert(key.clone(), strip_noisy_fields(child));
            }
            Value::Object(cleaned)
        }
        Value::Array(items) => Value::Array(items.iter().map(strip_noisy_fields).collect()),
        other => other.clone(),
    }
}

fn is_noisy_key(key: &str, jsonrpc_object: bool) -> bool {
    let normalized = key.trim().to_ascii_lowercase();
    if jsonrpc_object && normalized == "id" {
        return true;
    }
    NOISY_JSON_FIELDS.iter().any(|field| {
        normalized == *field || normalized.replace('-', "_") == field.replace('-', "_")
    })
}

fn json_similarity(left: &Value, right: &Value) -> f64 {
    match (left, right) {
        (Value::Null, Value::Null) => 1.0,
        (Value::Bool(a), Value::Bool(b)) => f64::from(*a == *b),
        (Value::Number(a), Value::Number(b)) => f64::from(a == b),
        (Value::String(a), Value::String(b)) => {
            string_similarity(&normalize_ws(a), &normalize_ws(b))
        }
        (Value::Array(a), Value::Array(b)) => array_similarity(a, b),
        (Value::Object(a), Value::Object(b)) => object_similarity(a, b),
        _ if left == right => 1.0,
        _ => 0.0,
    }
}

fn array_similarity(left: &[Value], right: &[Value]) -> f64 {
    if left.is_empty() && right.is_empty() {
        return 1.0;
    }
    let max_len = left.len().max(right.len()) as f64;
    let shared = left.len().min(right.len());
    let mut total = 0.0;
    for idx in 0..shared {
        total += json_similarity(&left[idx], &right[idx]);
    }
    total / max_len
}

fn object_similarity(
    left: &serde_json::Map<String, Value>,
    right: &serde_json::Map<String, Value>,
) -> f64 {
    if left.is_empty() && right.is_empty() {
        return 1.0;
    }
    let mut keys = BTreeSet::new();
    keys.extend(left.keys().cloned());
    keys.extend(right.keys().cloned());
    if keys.is_empty() {
        return 1.0;
    }
    let mut total = 0.0;
    for key in &keys {
        total += match (left.get(key), right.get(key)) {
            (Some(a), Some(b)) => json_similarity(a, b),
            _ => 0.0,
        };
    }
    total / keys.len() as f64
}

fn string_similarity(left: &str, right: &str) -> f64 {
    if left == right {
        return 1.0;
    }
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    let left_tokens: BTreeSet<&str> = left.split_whitespace().collect();
    let right_tokens: BTreeSet<&str> = right.split_whitespace().collect();
    if left_tokens.is_empty() && right_tokens.is_empty() {
        return 1.0;
    }
    let intersection = left_tokens.intersection(&right_tokens).count() as f64;
    let union = left_tokens.union(&right_tokens).count() as f64;
    if union == 0.0 {
        0.0
    } else {
        intersection / union
    }
}

fn normalize_ws(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn incoming_summary(req: &IncomingRequest) -> String {
    format!(
        "{} {} query={} body={}",
        normalize_method(&req.method),
        request_path(req),
        incoming_query(req).unwrap_or_default(),
        body_kind(&req.body)
    )
}

fn request_summary(req: &RecordedRequest) -> String {
    format!(
        "{} {} query={} body={}",
        normalize_method(&req.method),
        recorded_path(req),
        recorded_query(req).unwrap_or_default(),
        body_kind(&req.body)
    )
}

fn body_kind(body: &BodyPayload) -> &'static str {
    match body {
        BodyPayload::Empty => "empty",
        BodyPayload::Json(_) => "json",
        BodyPayload::Text(_) => "text",
        BodyPayload::Base64(_) => "base64",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cassette::{Provider, RecordedResponse};
    use chrono::{TimeZone, Utc};
    use serde_json::json;

    fn recorded_request(
        method: &str,
        path: &str,
        url_query: Option<&str>,
        body: BodyPayload,
    ) -> RecordedRequest {
        let url = match url_query {
            Some(query) => format!("https://api.example.test{path}?{query}"),
            None => format!("https://api.example.test{path}"),
        };
        RecordedRequest {
            method: method.into(),
            url,
            path: path.into(),
            headers: BTreeMap::from([
                ("content-type".into(), "application/json".into()),
                ("x-request-id".into(), "recorded-id".into()),
            ]),
            body,
        }
    }

    fn interaction(index: usize, request: RecordedRequest) -> Interaction {
        Interaction {
            index,
            id: format!("interaction-{index}"),
            timestamp: Utc
                .with_ymd_and_hms(2026, 4, 1, 12, 0, 0)
                .single()
                .expect("valid timestamp"),
            offset_ms: index as u64 * 10,
            duration_ms: 12,
            provider: Provider::Unknown,
            request,
            response: RecordedResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: BodyPayload::Json(json!({"ok": true, "index": index})),
                sse_events: None,
            },
            semantic: None,
        }
    }

    fn incoming(
        method: &str,
        path: &str,
        query: Option<&str>,
        body: BodyPayload,
    ) -> IncomingRequest {
        IncomingRequest {
            method: method.into(),
            path: path.into(),
            query: query.map(ToOwned::to_owned),
            headers: BTreeMap::from([
                ("content-type".into(), "application/json".into()),
                ("x-request-id".into(), "live-id".into()),
            ]),
            body,
        }
    }

    fn chat_body(model: &str, user: &str, temperature: f64) -> BodyPayload {
        BodyPayload::Json(json!({
            "model": model,
            "temperature": temperature,
            "messages": [
                {"role": "system", "content": "You are a helpful assistant."},
                {"role": "user", "content": user}
            ]
        }))
    }

    #[test]
    fn match_mode_default_display_and_from_str() {
        assert_eq!(MatchMode::default(), MatchMode::Fuzzy);
        assert_eq!(MatchMode::Strict.to_string(), "strict");
        assert_eq!(MatchMode::Fuzzy.to_string(), "fuzzy");
        assert_eq!(MatchMode::Sequential.to_string(), "sequential");
        assert_eq!("STRICT".parse::<MatchMode>().unwrap(), MatchMode::Strict);
        assert_eq!(" fuzzy ".parse::<MatchMode>().unwrap(), MatchMode::Fuzzy);
        assert_eq!(
            "Sequential".parse::<MatchMode>().unwrap(),
            MatchMode::Sequential
        );
        let err = "random".parse::<MatchMode>().unwrap_err();
        assert!(err.to_string().contains("unknown match mode"));
    }

    #[test]
    fn match_mode_round_trips_through_json() {
        let encoded = serde_json::to_string(&MatchMode::Fuzzy).unwrap();
        assert_eq!(encoded, "\"fuzzy\"");
        let decoded: MatchMode = serde_json::from_str("\"strict\"").unwrap();
        assert_eq!(decoded, MatchMode::Strict);
    }

    #[test]
    fn strict_matches_canonical_json_and_normalized_query() {
        let recorded = interaction(
            0,
            recorded_request(
                "POST",
                "/v1/chat/completions",
                Some("b=2&a=1"),
                BodyPayload::Text(
                    r#"{ "model": "gpt-4o", "messages": [{"role":"user","content":"hi"}] }"#.into(),
                ),
            ),
        );
        let mut matcher = ReplayMatcher::new(vec![recorded], MatchMode::Strict);
        let req = incoming(
            "post",
            "/v1/chat/completions",
            Some("a=1&b=2"),
            BodyPayload::Json(json!({
                "messages": [{"content": "hi", "role": "user"}],
                "model": "gpt-4o"
            })),
        );

        let matched = matcher.match_request(&req).expect("strict match");
        assert_eq!(matched.interaction_index, 0);
        assert_eq!(matched.score, 1.0);
        assert_eq!(matched.mode, MatchMode::Strict);
        assert!(matched.reason.contains("strict match"));
        assert_eq!(matcher.remaining(), 0);
    }

    #[test]
    fn strict_rejects_method_path_query_and_body_mismatches() {
        let recorded = interaction(
            0,
            recorded_request(
                "POST",
                "/v1/chat/completions",
                Some("limit=1"),
                chat_body("gpt-4o", "hello", 0.2),
            ),
        );

        let cases = [
            incoming(
                "GET",
                "/v1/chat/completions",
                Some("limit=1"),
                chat_body("gpt-4o", "hello", 0.2),
            ),
            incoming(
                "POST",
                "/v1/embeddings",
                Some("limit=1"),
                chat_body("gpt-4o", "hello", 0.2),
            ),
            incoming(
                "POST",
                "/v1/chat/completions",
                Some("limit=2"),
                chat_body("gpt-4o", "hello", 0.2),
            ),
            incoming(
                "POST",
                "/v1/chat/completions",
                Some("limit=1"),
                chat_body("gpt-4o", "different", 0.2),
            ),
        ];

        for req in cases {
            let mut matcher = ReplayMatcher::new(vec![recorded.clone()], MatchMode::Strict);
            let err = matcher.match_request(&req).unwrap_err();
            match err {
                FlightrecError::ReplayMismatch { hint, .. } => {
                    assert!(hint
                        .unwrap_or_default()
                        .contains("no unconsumed interaction matched"));
                }
                other => panic!("expected ReplayMismatch, got {other:?}"),
            }
            assert_eq!(matcher.remaining(), 1);
        }
    }

    #[test]
    fn fuzzy_matches_changed_temperature_whitespace_and_request_ids() {
        let recorded = interaction(
            0,
            recorded_request(
                "POST",
                "/v1/chat/completions",
                None,
                BodyPayload::Json(json!({
                    "model": "gpt-4o",
                    "temperature": 0.2,
                    "seed": 7,
                    "user": "alice",
                    "metadata": {"trace": "abc"},
                    "request_id": "recorded-req",
                    "timestamp": "2026-04-01T12:00:00Z",
                    "messages": [
                        {"role": "system", "content": "You are a helpful assistant."},
                        {"role": "user", "content": "Say hello"}
                    ]
                })),
            ),
        );
        let mut matcher = ReplayMatcher::new(vec![recorded], MatchMode::Fuzzy);
        let req = IncomingRequest {
            method: "POST".into(),
            path: "/v1/chat/completions".into(),
            query: None,
            headers: BTreeMap::from([
                ("x-request-id".into(), "live-req".into()),
                ("user-agent".into(), "flightrec-test".into()),
            ]),
            body: BodyPayload::Text(
                r#"{
                    "model": "gpt-4o",
                    "temperature": 0.9,
                    "seed": 99,
                    "user": "bob",
                    "metadata": {"trace": "zzz"},
                    "request_id": "live-req",
                    "timestamp": "2026-04-01T13:00:00Z",
                    "messages": [
                        {"role": "system", "content": "You are a helpful assistant."},
                        {"role": "user", "content": "Say   hello"}
                    ]
                }"#
                .into(),
            ),
        };

        let matched = matcher.match_request(&req).expect("fuzzy match");
        assert_eq!(matched.interaction_index, 0);
        assert_eq!(matched.mode, MatchMode::Fuzzy);
        assert!(matched.score >= DEFAULT_FUZZY_THRESHOLD);
        assert!(matched.reason.contains("fuzzy match"));
    }

    #[test]
    fn fuzzy_matches_mcp_request_when_jsonrpc_id_changes() {
        let recorded = interaction(
            0,
            recorded_request(
                "POST",
                "/mcp",
                None,
                BodyPayload::Json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {"name": "lookup", "arguments": {"q": "paris"}}
                })),
            ),
        );
        let mut matcher = ReplayMatcher::new(vec![recorded], MatchMode::Fuzzy);
        let req = incoming(
            "POST",
            "/mcp",
            None,
            BodyPayload::Json(json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "tools/call",
                "params": {"name": "lookup", "arguments": {"q": "paris"}}
            })),
        );

        let matched = matcher.match_request(&req).expect("mcp fuzzy match");
        assert_eq!(matched.interaction_index, 0);
        assert!(matched.score >= DEFAULT_FUZZY_THRESHOLD);
    }

    #[test]
    fn fuzzy_selects_highest_scoring_unconsumed_candidate() {
        let first = interaction(
            0,
            recorded_request(
                "POST",
                "/v1/chat/completions",
                None,
                chat_body("gpt-4o", "weather in paris", 0.1),
            ),
        );
        let second = interaction(
            1,
            recorded_request(
                "POST",
                "/v1/chat/completions",
                None,
                chat_body("gpt-4o", "capital of france", 0.1),
            ),
        );
        let mut matcher = ReplayMatcher::new(vec![first, second], MatchMode::Fuzzy);
        let req = incoming(
            "POST",
            "/v1/chat/completions",
            None,
            chat_body("gpt-4o", "capital of france", 0.8),
        );

        let matched = matcher.match_request(&req).expect("best fuzzy candidate");
        assert_eq!(matched.interaction_index, 1);
        assert!(matched.score > 0.8);
    }

    #[test]
    fn fuzzy_respects_configurable_threshold() {
        let recorded = interaction(
            0,
            recorded_request(
                "POST",
                "/v1/chat/completions",
                None,
                chat_body("gpt-4o", "hello there", 0.2),
            ),
        );
        let req = incoming(
            "POST",
            "/v1/chat/completions",
            None,
            chat_body("gpt-4o-mini", "totally different prompt text", 0.2),
        );

        let mut strictish =
            ReplayMatcher::new(vec![recorded.clone()], MatchMode::Fuzzy).with_fuzzy_threshold(0.95);
        assert!(strictish.match_request(&req).is_err());

        let mut loose =
            ReplayMatcher::new(vec![recorded], MatchMode::Fuzzy).with_fuzzy_threshold(0.1);
        let matched = loose.match_request(&req).expect("loose threshold");
        assert_eq!(matched.interaction_index, 0);
        assert_eq!(loose.fuzzy_threshold(), 0.1);
    }

    #[test]
    fn sequential_returns_interactions_in_order_and_reports_exhaustion() {
        let interactions = vec![
            interaction(
                0,
                recorded_request("GET", "/v1/models", None, BodyPayload::Empty),
            ),
            interaction(
                1,
                recorded_request(
                    "POST",
                    "/v1/chat/completions",
                    None,
                    chat_body("gpt-4o", "hello", 0.2),
                ),
            ),
        ];
        let mut matcher = ReplayMatcher::new(interactions, MatchMode::Sequential);

        let first = matcher
            .match_request(&incoming("GET", "/unrelated", None, BodyPayload::Empty))
            .expect("first sequential");
        assert_eq!(first.interaction_index, 0);
        assert_eq!(first.mode, MatchMode::Sequential);

        let second = matcher
            .match_request(&incoming(
                "POST",
                "/v1/chat/completions",
                None,
                chat_body("gpt-4o", "hello", 0.2),
            ))
            .expect("second sequential");
        assert_eq!(second.interaction_index, 1);
        assert_eq!(matcher.remaining(), 0);

        let err = matcher
            .match_request(&incoming("GET", "/v1/models", None, BodyPayload::Empty))
            .unwrap_err();
        let message = err.to_string();
        match err {
            FlightrecError::CassetteExhausted { step, method, path } => {
                assert_eq!(step, 2);
                assert_eq!(method, "GET");
                assert_eq!(path, "/v1/models");
            }
            other => panic!("expected CassetteExhausted, got {other:?}"),
        }
        assert!(message.contains("cassette exhausted at step 2: received GET /v1/models"));
    }

    #[test]
    fn sequential_can_verify_http_method() {
        let recorded = interaction(
            0,
            recorded_request("POST", "/v1/chat/completions", None, BodyPayload::Empty),
        );
        let mut matcher = ReplayMatcher::new(vec![recorded], MatchMode::Sequential)
            .with_sequential_method_check(true);
        let err = matcher
            .match_request(&incoming(
                "GET",
                "/v1/chat/completions",
                None,
                BodyPayload::Empty,
            ))
            .unwrap_err();
        match err {
            FlightrecError::ReplayMismatch { hint, .. } => {
                assert!(hint
                    .unwrap_or_default()
                    .contains("sequential replay expected the next recorded HTTP method"));
            }
            other => panic!("expected ReplayMismatch, got {other:?}"),
        }
        assert_eq!(matcher.remaining(), 1);
    }

    #[test]
    fn repeated_identical_requests_advance_through_matching_interactions() {
        let body = chat_body("gpt-4o", "same prompt", 0.2);
        let interactions = vec![
            interaction(
                0,
                recorded_request("POST", "/v1/chat/completions", None, body.clone()),
            ),
            interaction(
                1,
                recorded_request("POST", "/v1/chat/completions", None, body.clone()),
            ),
        ];
        let req = incoming("POST", "/v1/chat/completions", None, body);

        for mode in [MatchMode::Strict, MatchMode::Fuzzy, MatchMode::Sequential] {
            let mut matcher = ReplayMatcher::new(interactions.clone(), mode);
            let first = matcher.match_request(&req).expect("first identical");
            let second = matcher.match_request(&req).expect("second identical");
            assert_eq!(first.interaction_index, 0, "{mode} first");
            assert_eq!(second.interaction_index, 1, "{mode} second");
            assert_eq!(matcher.remaining(), 0, "{mode} remaining");
            let err = matcher.match_request(&req).unwrap_err();
            assert!(
                matches!(err, FlightrecError::CassetteExhausted { .. }),
                "{mode} exhaustion, got {err:?}"
            );
        }
    }

    #[test]
    fn reset_restores_consumed_interactions() {
        let recorded = interaction(
            0,
            recorded_request("GET", "/health", None, BodyPayload::Empty),
        );
        let mut matcher = ReplayMatcher::new(vec![recorded], MatchMode::Strict);
        let req = incoming("GET", "/health", None, BodyPayload::Empty);
        matcher.match_request(&req).unwrap();
        assert_eq!(matcher.remaining(), 0);
        matcher.reset();
        assert_eq!(matcher.remaining(), 1);
        let matched = matcher.match_request(&req).unwrap();
        assert_eq!(matched.interaction_index, 0);
        assert_eq!(
            matcher.interaction(0).map(|item| item.id.as_str()),
            Some("interaction-0")
        );
        assert!(matcher.interaction(1).is_none());
    }

    #[test]
    fn exhausted_matcher_returns_cassette_exhausted_for_strict_and_fuzzy() {
        let recorded = interaction(
            0,
            recorded_request("GET", "/health", None, BodyPayload::Empty),
        );
        let req = incoming("GET", "/health", None, BodyPayload::Empty);
        for mode in [MatchMode::Strict, MatchMode::Fuzzy] {
            let mut matcher = ReplayMatcher::new(vec![recorded.clone()], mode);
            matcher.match_request(&req).unwrap();
            let err = matcher.match_request(&req).unwrap_err();
            assert!(matches!(
                err,
                FlightrecError::CassetteExhausted { step: 1, .. }
            ));
        }
    }
}
