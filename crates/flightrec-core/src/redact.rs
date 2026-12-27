//! Automatic redaction of secrets in headers, URLs, payloads, and JSON values.

use std::collections::{HashMap, HashSet};

use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Placeholder used when a secret is redacted without a label.
pub const REDACTED: &str = "[REDACTED]";

const DEFAULT_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "x-goog-api-key",
    "api-key",
    "cookie",
    "set-cookie",
    "x-auth-token",
];

const DEFAULT_QUERY_PARAMS: &[&str] = &[
    "key",
    "api_key",
    "api-key",
    "apikey",
    "token",
    "access_token",
    "access-token",
    "auth",
    "secret",
    "password",
    "client_secret",
];

const DEFAULT_JSON_KEYS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "proxy_authorization",
    "x-api-key",
    "x_api_key",
    "x-goog-api-key",
    "x_goog_api_key",
    "api-key",
    "api_key",
    "apikey",
    "cookie",
    "set-cookie",
    "set_cookie",
    "x-auth-token",
    "x_auth_token",
    "token",
    "access_token",
    "refresh_token",
    "auth_token",
    "secret",
    "client_secret",
    "password",
];

/// An explicit secret value that should be replaced wherever it appears.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretValue {
    /// Raw secret text.
    pub value: String,
    /// Optional label included in the replacement as `[REDACTED:<label>]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl SecretValue {
    /// Create an unlabeled secret.
    pub fn new(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: None,
        }
    }

    /// Create a labeled secret.
    pub fn labeled(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: Some(label.into()),
        }
    }
}

/// Configurable redaction rules for headers, query parameters, patterns, and explicit secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionConfig {
    /// Extra header names to treat as sensitive, in addition to the defaults.
    #[serde(default)]
    pub extra_headers: Vec<String>,
    /// Query parameter names whose values should be redacted.
    #[serde(default = "default_query_params")]
    pub query_params: Vec<String>,
    /// JSON object keys whose values should be replaced entirely.
    #[serde(default = "default_json_keys")]
    pub json_keys: Vec<String>,
    /// Explicit secret values replaced in strings, URLs, headers, and JSON.
    #[serde(default)]
    pub secrets: Vec<SecretValue>,
    /// When true, apply built-in API key and token patterns.
    #[serde(default = "default_true")]
    pub enable_patterns: bool,
}

impl Default for RedactionConfig {
    fn default() -> Self {
        Self {
            extra_headers: Vec::new(),
            query_params: default_query_params(),
            json_keys: default_json_keys(),
            secrets: Vec::new(),
            enable_patterns: true,
        }
    }
}

impl RedactionConfig {
    /// Add a custom sensitive header name.
    pub fn add_header(&mut self, name: impl Into<String>) {
        self.extra_headers.push(name.into());
    }

    /// Add a query parameter name whose value should be redacted.
    pub fn add_query_param(&mut self, name: impl Into<String>) {
        self.query_params.push(name.into());
    }

    /// Add an unlabeled secret value.
    pub fn add_secret(&mut self, value: impl Into<String>) {
        self.secrets.push(SecretValue::new(value));
    }

    /// Add a labeled secret value.
    pub fn add_labeled_secret(&mut self, value: impl Into<String>, label: impl Into<String>) {
        self.secrets.push(SecretValue::labeled(value, label));
    }

    /// Load secret values from environment variables.
    ///
    /// Each item is `(variable_name, optional_label)`. Missing or empty variables are skipped.
    pub fn add_secrets_from_env<I, N>(&mut self, vars: I)
    where
        I: IntoIterator<Item = (N, Option<String>)>,
        N: AsRef<str>,
    {
        for (name, label) in vars {
            if let Ok(value) = std::env::var(name.as_ref()) {
                if !value.is_empty() {
                    self.secrets.push(SecretValue { value, label });
                }
            }
        }
    }
}

/// Compiled redactor built from a [`RedactionConfig`].
#[derive(Debug, Clone)]
pub struct Redactor {
    sensitive_headers: HashSet<String>,
    query_params: HashSet<String>,
    json_keys: HashSet<String>,
    secrets: Vec<(String, String)>,
    patterns: Vec<Regex>,
    bearer_pattern: Option<Regex>,
    query_pattern: Option<Regex>,
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new(RedactionConfig::default())
    }
}

impl Redactor {
    /// Build a redactor that leaves headers, URLs, and bodies unchanged.
    pub fn disabled() -> Self {
        Self {
            sensitive_headers: HashSet::new(),
            query_params: HashSet::new(),
            json_keys: HashSet::new(),
            secrets: Vec::new(),
            patterns: Vec::new(),
            bearer_pattern: None,
            query_pattern: None,
        }
    }

    /// Build a redactor from the given configuration.
    pub fn new(config: RedactionConfig) -> Self {
        let mut sensitive_headers = DEFAULT_HEADERS
            .iter()
            .map(|name| normalize_name(name))
            .collect::<HashSet<_>>();
        for name in &config.extra_headers {
            sensitive_headers.insert(normalize_name(name));
        }

        let query_params = config
            .query_params
            .iter()
            .map(|name| normalize_name(name))
            .collect::<HashSet<_>>();

        let mut json_keys = config
            .json_keys
            .iter()
            .map(|name| normalize_name(name))
            .collect::<HashSet<_>>();
        json_keys.extend(sensitive_headers.iter().cloned());

        let mut secrets = config
            .secrets
            .into_iter()
            .filter(|secret| !secret.value.is_empty())
            .map(|secret| {
                let replacement = replacement_for(secret.label.as_deref());
                (secret.value, replacement)
            })
            .collect::<Vec<_>>();
        secrets.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));

        let (patterns, bearer_pattern) = if config.enable_patterns {
            (compile_secret_patterns(), Some(compile_bearer_pattern()))
        } else {
            (Vec::new(), None)
        };

        let query_pattern = compile_query_pattern(&query_params);

        Self {
            sensitive_headers,
            query_params,
            json_keys,
            secrets,
            patterns,
            bearer_pattern,
            query_pattern,
        }
    }

    /// Return true when `name` is a sensitive header.
    pub fn is_sensitive_header(&self, name: &str) -> bool {
        self.sensitive_headers.contains(&normalize_name(name))
    }

    /// Redact secrets in a free-form string.
    pub fn redact_str(&self, input: &str) -> String {
        let mut output = input.to_string();

        for (secret, replacement) in &self.secrets {
            if output.contains(secret) {
                output = output.replace(secret, replacement);
            }
        }

        if let Some(bearer) = &self.bearer_pattern {
            output = bearer
                .replace_all(&output, |caps: &Captures| format!("{}{REDACTED}", &caps[1]))
                .into_owned();
        }

        for pattern in &self.patterns {
            output = pattern.replace_all(&output, REDACTED).into_owned();
        }

        if let Some(query) = &self.query_pattern {
            output = query
                .replace_all(&output, |caps: &Captures| {
                    format!("{}{}={}", &caps[1], &caps[2], REDACTED)
                })
                .into_owned();
        }

        output
    }

    /// Redact sensitive header values in place. Header names are matched case-insensitively.
    pub fn redact_headers(&self, headers: &mut HashMap<String, String>) {
        for (name, value) in headers.iter_mut() {
            if self.is_sensitive_header(name) {
                *value = REDACTED.to_string();
            } else {
                *value = self.redact_str(value);
            }
        }
    }

    /// Redact secrets in a URL, including query parameter values.
    pub fn redact_url(&self, url: &str) -> String {
        let (without_fragment, fragment) = match url.split_once('#') {
            Some((base, fragment)) => (base, Some(fragment)),
            None => (url, None),
        };

        let redacted = match without_fragment.split_once('?') {
            Some((base, query)) => {
                format!(
                    "{}?{}",
                    self.redact_str(base),
                    self.redact_query_string(query)
                )
            }
            None => self.redact_str(without_fragment),
        };

        match fragment {
            Some(fragment) => format!("{redacted}#{fragment}"),
            None => redacted,
        }
    }

    /// Recursively redact secrets in a JSON value.
    pub fn redact_json(&self, value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, child) in map.iter_mut() {
                    if self.is_sensitive_json_key(key) {
                        *child = Value::String(REDACTED.to_string());
                    } else {
                        self.redact_json(child);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.redact_json(item);
                }
            }
            Value::String(text) => {
                *text = self.redact_str(text);
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    fn is_sensitive_json_key(&self, name: &str) -> bool {
        self.json_keys.contains(&normalize_name(name))
    }

    fn is_sensitive_query_param(&self, name: &str) -> bool {
        self.query_params.contains(&normalize_name(name))
    }

    fn redact_query_string(&self, query: &str) -> String {
        query
            .split('&')
            .map(|pair| {
                if pair.is_empty() {
                    return String::new();
                }
                match pair.split_once('=') {
                    Some((name, value)) => {
                        if self.is_sensitive_query_param(name) {
                            format!("{name}={REDACTED}")
                        } else {
                            format!("{name}={}", self.redact_str(value))
                        }
                    }
                    None => self.redact_str(pair),
                }
            })
            .collect::<Vec<_>>()
            .join("&")
    }
}

fn default_true() -> bool {
    true
}

fn default_query_params() -> Vec<String> {
    DEFAULT_QUERY_PARAMS
        .iter()
        .map(|name| (*name).to_string())
        .collect()
}

fn default_json_keys() -> Vec<String> {
    DEFAULT_JSON_KEYS
        .iter()
        .map(|name| (*name).to_string())
        .collect()
}

fn replacement_for(label: Option<&str>) -> String {
    match label {
        Some(label) if !label.is_empty() => format!("[REDACTED:{label}]"),
        _ => REDACTED.to_string(),
    }
}

fn normalize_name(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace('-', "_")
}

fn compile_secret_patterns() -> Vec<Regex> {
    [
        r"sk-ant-[A-Za-z0-9_\-]{8,}",
        r"sk-proj-[A-Za-z0-9_\-]{8,}",
        r"sk-[A-Za-z0-9_\-]{20,}",
        r"AIza[0-9A-Za-z\-_]{20,}",
        r"ghp_[A-Za-z0-9]{20,}",
        r"gho_[A-Za-z0-9]{20,}",
        r"xoxb-[A-Za-z0-9\-]{10,}",
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).expect("built-in secret pattern must compile"))
    .collect()
}

fn compile_bearer_pattern() -> Regex {
    // Require a reasonably long token so ordinary phrases such as "Bearer scheme"
    // are left untouched.
    Regex::new(r"(?i)(Bearer\s+)[A-Za-z0-9\-._~+/]{16,}=*")
        .expect("built-in bearer pattern must compile")
}

fn compile_query_pattern(query_params: &HashSet<String>) -> Option<Regex> {
    if query_params.is_empty() {
        return None;
    }

    let mut names = query_params.iter().cloned().collect::<Vec<_>>();
    names.sort();
    let alternation = names
        .iter()
        .map(|name| query_name_pattern(name))
        .collect::<Vec<_>>()
        .join("|");

    let pattern = format!(r"(?i)(^|[?&])({alternation})=([^&]*)");
    Some(Regex::new(&pattern).expect("query parameter pattern must compile"))
}

fn query_name_pattern(normalized: &str) -> String {
    normalized
        .split('_')
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join("[_-]")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn redactor() -> Redactor {
        Redactor::default()
    }

    fn fixture(prefix: &str, body: &str) -> String {
        format!("{prefix}{body}")
    }

    #[test]
    fn header_redaction_is_case_insensitive() {
        let redactor = redactor();
        let mut headers = HashMap::from([
            (
                "Authorization".to_string(),
                "Bearer super-secret-token".to_string(),
            ),
            ("X-API-KEY".to_string(), "abc123".to_string()),
            ("x-goog-api-key".to_string(), "gemini-secret".to_string()),
            ("Cookie".to_string(), "session=xyz".to_string()),
            (
                "Set-Cookie".to_string(),
                "session=xyz; HttpOnly".to_string(),
            ),
            ("X-Auth-Token".to_string(), "tok_live".to_string()),
            (
                "Proxy-Authorization".to_string(),
                "Basic abcdef".to_string(),
            ),
            ("api-key".to_string(), "plain-api-key".to_string()),
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Accept".to_string(), "application/json".to_string()),
        ]);

        redactor.redact_headers(&mut headers);

        for name in [
            "Authorization",
            "X-API-KEY",
            "x-goog-api-key",
            "Cookie",
            "Set-Cookie",
            "X-Auth-Token",
            "Proxy-Authorization",
            "api-key",
        ] {
            assert_eq!(
                headers.get(name).map(String::as_str),
                Some(REDACTED),
                "{name}"
            );
        }
        assert_eq!(
            headers.get("Content-Type").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            headers.get("Accept").map(String::as_str),
            Some("application/json")
        );
    }

    #[test]
    fn custom_header_names_are_redacted() {
        let mut config = RedactionConfig::default();
        config.add_header("X-Custom-Secret");
        let redactor = Redactor::new(config);

        let mut headers = HashMap::from([
            ("x-custom-secret".to_string(), "hidden".to_string()),
            ("X-Request-Id".to_string(), "req-1".to_string()),
        ]);
        redactor.redact_headers(&mut headers);

        assert_eq!(
            headers.get("x-custom-secret").map(String::as_str),
            Some(REDACTED)
        );
        assert_eq!(
            headers.get("X-Request-Id").map(String::as_str),
            Some("req-1")
        );
    }

    #[test]
    fn query_string_values_are_redacted() {
        let redactor = redactor();
        let url = "https://api.example.com/v1/models?key=abc123&api_key=def456&token=ghi789&model=gpt-4o&alt=json";
        let redacted = redactor.redact_url(url);

        assert_eq!(
            redacted,
            "https://api.example.com/v1/models?key=[REDACTED]&api_key=[REDACTED]&token=[REDACTED]&model=gpt-4o&alt=json"
        );
        assert!(redacted.contains("model=gpt-4o"));
        assert!(!redacted.contains("abc123"));
        assert!(!redacted.contains("def456"));
        assert!(!redacted.contains("ghi789"));
    }

    #[test]
    fn query_param_names_are_matched_case_insensitively() {
        let redactor = redactor();
        let redacted =
            redactor.redact_url("https://example.test/search?API_KEY=secret-value&q=rust");
        assert_eq!(
            redacted,
            "https://example.test/search?API_KEY=[REDACTED]&q=rust"
        );
    }

    #[test]
    fn form_encoded_payload_query_params_are_redacted() {
        let redactor = redactor();
        let body = "api_key=live-secret&token=another-secret&prompt=hello";
        assert_eq!(
            redactor.redact_str(body),
            "api_key=[REDACTED]&token=[REDACTED]&prompt=hello"
        );
    }

    #[test]
    fn openai_anthropic_and_gemini_key_patterns_are_redacted() {
        let redactor = redactor();
        let openai_proj = fixture("sk-proj-", "abcdefghijklmnopqrstuvwxyz123456");
        let openai_legacy = fixture("sk-", "abcdefghijklmnopqrstuvwxyz1234567890ABCD");
        let anthropic = fixture("sk-ant-", "api03-abcdefghijklmnopqrstuvwxyz");
        let gemini = fixture("AIza", "SyA-abcdefghijklmnopqrstuvwxyz123456");

        let input = format!(
            "openai={openai_proj} legacy={openai_legacy} anthropic={anthropic} gemini={gemini}"
        );
        let redacted = redactor.redact_str(&input);

        assert!(!redacted.contains(&openai_proj));
        assert!(!redacted.contains(&openai_legacy));
        assert!(!redacted.contains(&anthropic));
        assert!(!redacted.contains(&gemini));
        assert_eq!(
            redacted,
            "openai=[REDACTED] legacy=[REDACTED] anthropic=[REDACTED] gemini=[REDACTED]"
        );
    }

    #[test]
    fn github_slack_and_bearer_tokens_are_redacted() {
        let redactor = redactor();
        let github_pat = fixture("ghp_", "abcdefghijklmnopqrstuvwxyz1234");
        let github_oauth = fixture("gho_", "abcdefghijklmnopqrstuvwxyz1234");
        let slack = fixture("xoxb-", "1234567890-abcdefghijklmnop");
        let input = format!(
            "Authorization: Bearer abc.def.ghi.jklmnop {github_pat} {github_oauth} {slack}"
        );
        let redacted = redactor.redact_str(&input);

        assert!(redacted.contains("Bearer [REDACTED]"));
        assert!(!redacted.contains("abc.def.ghi.jklmnop"));
        assert!(!redacted.contains(&github_pat));
        assert!(!redacted.contains(&github_oauth));
        assert!(!redacted.contains(&slack));
    }

    #[test]
    fn nested_json_values_are_redacted() {
        let redactor = redactor();
        let embedded_key = fixture("sk-proj-", "abcdefghijklmnopqrstuvwxyz123456");
        let mut value = json!({
            "model": "gpt-4o",
            "api_key": "should-not-remain",
            "headers": {
                "Authorization": "Bearer nested-secret",
                "X-Request-Id": "req-42"
            },
            "messages": [
                {
                    "role": "user",
                    "content": "Please keep this prompt intact."
                },
                {
                    "role": "assistant",
                    "content": format!("Using {embedded_key} now.")
                }
            ],
            "tools": [
                {
                    "auth": {
                        "token": "nested-token-value",
                        "note": "safe"
                    }
                }
            ]
        });

        redactor.redact_json(&mut value);

        assert_eq!(value["model"], "gpt-4o");
        assert_eq!(value["api_key"], REDACTED);
        assert_eq!(value["headers"]["Authorization"], REDACTED);
        assert_eq!(value["headers"]["X-Request-Id"], "req-42");
        assert_eq!(
            value["messages"][0]["content"],
            "Please keep this prompt intact."
        );
        assert_eq!(value["messages"][1]["content"], "Using [REDACTED] now.");
        assert_eq!(value["tools"][0]["auth"]["token"], REDACTED);
        assert_eq!(value["tools"][0]["auth"]["note"], "safe");
    }

    #[test]
    fn custom_secret_values_are_replaced_with_optional_labels() {
        let mut config = RedactionConfig::default();
        config.add_secret("plain-secret-value");
        config.add_labeled_secret("labeled-secret-value", "OPENAI_API_KEY");
        let redactor = Redactor::new(config);

        let redacted =
            redactor.redact_str("before plain-secret-value middle labeled-secret-value after");
        assert_eq!(
            redacted,
            "before [REDACTED] middle [REDACTED:OPENAI_API_KEY] after"
        );

        let mut json = json!({
            "note": "contains labeled-secret-value and plain-secret-value"
        });
        redactor.redact_json(&mut json);
        assert_eq!(
            json["note"],
            "contains [REDACTED:OPENAI_API_KEY] and [REDACTED]"
        );
    }

    #[test]
    fn secrets_can_be_loaded_from_environment_variables() {
        let var = "FLIGHTREC_TEST_REDACT_SECRET_VALUE";
        std::env::set_var(var, "env-loaded-secret");

        let mut config = RedactionConfig::default();
        config.add_secrets_from_env([(var, Some("TEST_ENV".to_string()))]);
        let redactor = Redactor::new(config);

        assert_eq!(
            redactor.redact_str("token from env-loaded-secret"),
            "token from [REDACTED:TEST_ENV]"
        );

        std::env::remove_var(var);
    }

    #[test]
    fn normal_prompt_text_is_left_untouched() {
        let redactor = redactor();
        let prompt = "Explain how API keys, tokens, and authorization headers work. \
                      Compare sk-learn with other libraries and describe the Bearer scheme.";
        assert_eq!(redactor.redact_str(prompt), prompt);

        let mut json = json!({
            "messages": [
                {
                    "role": "system",
                    "content": "You are a helpful assistant."
                },
                {
                    "role": "user",
                    "content": prompt
                }
            ],
            "temperature": 0.2,
            "stream": false
        });
        let original = json.clone();
        redactor.redact_json(&mut json);
        assert_eq!(json, original);
    }

    #[test]
    fn non_sensitive_headers_still_redact_embedded_secrets() {
        let redactor = redactor();
        let mut headers = HashMap::from([(
            "X-Debug".to_string(),
            format!(
                "upstream {}",
                fixture("sk-ant-", "api03-abcdefghijklmnopqrstuvwxyz")
            ),
        )]);
        redactor.redact_headers(&mut headers);
        assert_eq!(
            headers.get("X-Debug").map(String::as_str),
            Some("upstream [REDACTED]")
        );
    }

    #[test]
    fn empty_secrets_are_ignored() {
        let mut config = RedactionConfig::default();
        config.add_secret("");
        config.add_labeled_secret("", "EMPTY");
        let redactor = Redactor::new(config);
        assert_eq!(redactor.redact_str("keep this text"), "keep this text");
    }

    #[test]
    fn disabled_redactor_leaves_secrets_unchanged() {
        let redactor = Redactor::disabled();
        let secret = fixture("sk-", "abcdefghijklmnopqrstuvwxyz1234");
        let mut headers =
            HashMap::from([("Authorization".to_string(), format!("Bearer {secret}"))]);
        redactor.redact_headers(&mut headers);
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some(format!("Bearer {secret}").as_str())
        );
        assert_eq!(redactor.redact_str(&secret), secret);
        assert!(!redactor.is_sensitive_header("authorization"));
    }
}
