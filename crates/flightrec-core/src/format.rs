//! Terminal, Markdown, and JSON formatters for cassette inspection and trajectory diffs.
//!
//! [`format_cassette`] renders a recorded session as a human-readable timeline,
//! a Markdown report, or a pretty-printed inspection payload. [`format_step`]
//! renders one recorded interaction in detail. [`format_diff`] renders a
//! [`TrajectoryDiff`] for local review, GitHub pull request comments, or
//! machine consumption.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::cassette::{BodyPayload, Cassette, Interaction, SemanticStep};
use crate::diff::{RegressionSeverity, StepChangeKind, StepDiff, TrajectoryDiff};
use crate::error::{FlightrecError, Result};
use crate::pricing::{PricingCatalog, TokenUsage};

const DEFAULT_MAX_PREVIEW_CHARS: usize = 80;
const ANSI_RESET: &str = "\x1b[0m";
const ANSI_BOLD: &str = "1";
const ANSI_DIM: &str = "2";
const ANSI_RED: &str = "31";
const ANSI_GREEN: &str = "32";
const ANSI_YELLOW: &str = "33";
const ANSI_CYAN: &str = "36";

/// Output encoding used by cassette and diff formatters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    /// Aligned terminal text, optionally styled with ANSI colors.
    #[default]
    Terminal,
    /// GitHub-flavored Markdown suitable for pull request comments and docs.
    Markdown,
    /// Pretty-printed JSON.
    Json,
}

impl fmt::Display for OutputFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Terminal => "terminal",
            Self::Markdown => "markdown",
            Self::Json => "json",
        })
    }
}

impl FromStr for OutputFormat {
    type Err = FlightrecError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "terminal" | "term" | "text" => Ok(Self::Terminal),
            "markdown" | "md" => Ok(Self::Markdown),
            "json" => Ok(Self::Json),
            other => Err(FlightrecError::invalid_config(format!(
                "unknown output format '{other}'; expected terminal, markdown, or json"
            ))),
        }
    }
}

/// Rendering options shared by cassette and diff formatters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatOptions {
    /// Emit ANSI color codes in terminal output.
    pub color: bool,
    /// Include extra per-step details such as request paths and previews.
    pub verbose: bool,
    /// Maximum characters retained when truncating previews.
    pub max_preview_chars: usize,
    /// Include truncated request and response body previews.
    pub show_bodies: bool,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            color: false,
            verbose: false,
            max_preview_chars: DEFAULT_MAX_PREVIEW_CHARS,
            show_bodies: false,
        }
    }
}

/// Format `cassette` as terminal text, Markdown, or JSON.
pub fn format_cassette(
    cassette: &Cassette,
    format: OutputFormat,
    options: &FormatOptions,
) -> Result<String> {
    let inspection = CassetteInspection::from_cassette(cassette, options);
    match format {
        OutputFormat::Terminal => Ok(render_cassette_terminal(&inspection, options)),
        OutputFormat::Markdown => Ok(render_cassette_markdown(&inspection, options)),
        OutputFormat::Json => Ok(serde_json::to_string_pretty(&inspection)?),
    }
}

/// Format one cassette interaction in detail.
///
/// `index` is the zero-based position in [`Cassette::interactions`]. The
/// rendered view always includes request and response headers, truncated body
/// previews, the semantic step, and estimated cost.
pub fn format_step(
    cassette: &Cassette,
    index: usize,
    format: OutputFormat,
    options: &FormatOptions,
) -> Result<String> {
    let interaction = cassette.interactions.get(index).ok_or_else(|| {
        FlightrecError::invalid_config(format!(
            "step {index} is out of range; cassette '{}' has {} step(s)",
            cassette.metadata.name,
            cassette.interactions.len()
        ))
    })?;
    let detail = StepDetailInspection::from_interaction(cassette, interaction, options);
    match format {
        OutputFormat::Terminal => Ok(render_step_terminal(&detail, options)),
        OutputFormat::Markdown => Ok(render_step_markdown(&detail)),
        OutputFormat::Json => Ok(serde_json::to_string_pretty(&detail)?),
    }
}

/// Format `diff` as terminal text, Markdown, or JSON.
///
/// JSON output is the pretty-printed [`TrajectoryDiff`] itself so CI tooling
/// can deserialize the same structure produced by [`crate::diff::diff_cassettes`].
pub fn format_diff(
    diff: &TrajectoryDiff,
    format: OutputFormat,
    options: &FormatOptions,
) -> Result<String> {
    match format {
        OutputFormat::Terminal => Ok(render_diff_terminal(diff, options)),
        OutputFormat::Markdown => Ok(render_diff_markdown(diff, options)),
        OutputFormat::Json => Ok(serde_json::to_string_pretty(diff)?),
    }
}

#[derive(Debug, Clone, Serialize)]
struct CassetteInspection {
    name: String,
    schema_version: u32,
    id: String,
    total_steps: usize,
    llm_calls: usize,
    mcp_calls: usize,
    tool_calls: usize,
    total_tokens: u64,
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: u64,
    total_cost_usd: Option<f64>,
    total_duration_ms: u64,
    protocols: Vec<String>,
    models: Vec<String>,
    steps: Vec<CassetteStepInspection>,
}

#[derive(Debug, Clone, Serialize)]
struct CassetteStepInspection {
    index: usize,
    protocol: String,
    status: u16,
    latency_ms: u64,
    model_or_method: String,
    tools: Vec<String>,
    tokens: Option<u64>,
    cost_usd: Option<f64>,
    path: String,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finish_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_body_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_body_preview: Option<String>,
    error: bool,
}

impl CassetteInspection {
    fn from_cassette(cassette: &Cassette, options: &FormatOptions) -> Self {
        let pricing = PricingCatalog::new();
        let mut protocols = BTreeSet::new();
        let mut models = Vec::new();
        let mut seen_models = BTreeSet::new();
        let mut llm_calls = 0;
        let mut mcp_calls = 0;
        let mut tool_calls = 0;
        let mut usage = TokenUsage::default();
        let mut cost_sum = 0.0;
        let mut saw_cost = false;
        let mut duration_ms = 0_u64;
        let mut steps = Vec::with_capacity(cassette.interactions.len());

        for interaction in &cassette.interactions {
            protocols.insert(interaction.provider);
            duration_ms = duration_ms.saturating_add(interaction.duration_ms);
            let step = inspect_step(interaction, &pricing, options);
            if let Some(SemanticStep::LlmCall(llm)) = &interaction.semantic {
                llm_calls += 1;
                tool_calls += llm.tool_calls.len();
                if let Some(step_usage) = &llm.usage {
                    add_usage(&mut usage, step_usage);
                }
                if seen_models.insert(llm.model.clone()) {
                    models.push(llm.model.clone());
                }
            } else if matches!(interaction.semantic, Some(SemanticStep::McpCall(_))) {
                mcp_calls += 1;
                tool_calls += step.tools.len();
            }
            if let Some(cost) = step.cost_usd {
                cost_sum += cost;
                saw_cost = true;
            }
            steps.push(step);
        }

        if cassette.interactions.is_empty() {
            protocols.extend(cassette.metadata.summary.providers.iter().copied());
        }

        Self {
            name: cassette.metadata.name.clone(),
            schema_version: cassette.schema_version,
            id: cassette.metadata.id.clone(),
            total_steps: cassette.interactions.len(),
            llm_calls,
            mcp_calls,
            tool_calls,
            total_tokens: token_total(&usage),
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            total_cost_usd: saw_cost.then_some(cost_sum),
            total_duration_ms: duration_ms,
            protocols: protocols
                .into_iter()
                .map(|provider| provider.to_string())
                .collect(),
            models,
            steps,
        }
    }
}

fn inspect_step(
    interaction: &Interaction,
    pricing: &PricingCatalog,
    options: &FormatOptions,
) -> CassetteStepInspection {
    let mut tools = Vec::new();
    let mut tokens = None;
    let mut cost_usd = None;
    let mut preview = None;
    let mut finish_reason = None;
    let mut semantic_error = false;

    let model_or_method = match &interaction.semantic {
        Some(SemanticStep::LlmCall(step)) => {
            tools = step
                .tool_calls
                .iter()
                .map(|call| call.name.clone())
                .collect();
            tokens = step.usage.as_ref().map(token_total);
            cost_usd = step.cost_usd.or_else(|| {
                step.usage
                    .as_ref()
                    .and_then(|usage| pricing.estimate_cost_usd(&step.model, usage))
            });
            finish_reason = step.finish_reason.clone();
            preview = step
                .output_text
                .as_deref()
                .map(|text| truncate_preview(text, options.max_preview_chars));
            step.model.clone()
        }
        Some(SemanticStep::McpCall(step)) => {
            if let Some(name) = &step.tool_name {
                tools.push(name.clone());
            }
            semantic_error = step.is_error;
            preview = step
                .result_preview
                .as_deref()
                .map(|text| truncate_preview(text, options.max_preview_chars));
            match &step.tool_name {
                Some(name) => format!("{} {name}", step.method),
                None => step.method.clone(),
            }
        }
        Some(SemanticStep::HttpCall { description }) => {
            preview = Some(truncate_preview(description, options.max_preview_chars));
            format!(
                "{} {}",
                interaction.request.method, interaction.request.path
            )
        }
        None => format!(
            "{} {}",
            interaction.request.method, interaction.request.path
        ),
    };

    CassetteStepInspection {
        index: interaction.index,
        protocol: interaction.provider.to_string(),
        status: interaction.response.status,
        latency_ms: interaction.duration_ms,
        model_or_method,
        tools,
        tokens,
        cost_usd,
        path: interaction.request.path.clone(),
        method: interaction.request.method.clone(),
        preview: options.verbose.then_some(preview).flatten(),
        finish_reason: options.verbose.then_some(finish_reason).flatten(),
        request_body_preview: options
            .show_bodies
            .then(|| body_preview(&interaction.request.body, None, options.max_preview_chars)),
        response_body_preview: options.show_bodies.then(|| {
            body_preview(
                &interaction.response.body,
                interaction.response.sse_events.as_deref(),
                options.max_preview_chars,
            )
        }),
        error: semantic_error || interaction.response.status >= 400,
    }
}

#[derive(Debug, Clone, Serialize)]
struct StepDetailInspection {
    cassette: String,
    index: usize,
    id: String,
    protocol: String,
    method: String,
    url: String,
    path: String,
    status: u16,
    latency_ms: u64,
    offset_ms: u64,
    timestamp: String,
    request_headers: BTreeMap<String, String>,
    response_headers: BTreeMap<String, String>,
    request_body_preview: String,
    response_body_preview: String,
    semantic: Option<SemanticStep>,
    model_or_method: String,
    tokens: Option<u64>,
    cost_usd: Option<f64>,
    error: bool,
}

impl StepDetailInspection {
    fn from_interaction(
        cassette: &Cassette,
        interaction: &Interaction,
        options: &FormatOptions,
    ) -> Self {
        let pricing = PricingCatalog::new();
        let summary = inspect_step(interaction, &pricing, options);
        Self {
            cassette: cassette.metadata.name.clone(),
            index: interaction.index,
            id: interaction.id.clone(),
            protocol: interaction.provider.to_string(),
            method: interaction.request.method.clone(),
            url: interaction.request.url.clone(),
            path: interaction.request.path.clone(),
            status: interaction.response.status,
            latency_ms: interaction.duration_ms,
            offset_ms: interaction.offset_ms,
            timestamp: interaction.timestamp.to_rfc3339(),
            request_headers: interaction.request.headers.clone(),
            response_headers: interaction.response.headers.clone(),
            request_body_preview: body_preview(
                &interaction.request.body,
                None,
                options.max_preview_chars,
            ),
            response_body_preview: body_preview(
                &interaction.response.body,
                interaction.response.sse_events.as_deref(),
                options.max_preview_chars,
            ),
            semantic: interaction.semantic.clone(),
            model_or_method: summary.model_or_method,
            tokens: summary.tokens,
            cost_usd: summary.cost_usd,
            error: summary.error,
        }
    }
}

fn render_cassette_terminal(inspection: &CassetteInspection, options: &FormatOptions) -> String {
    let mut out = String::new();
    let title = paint(options.color, ANSI_BOLD, "Cassette");
    let _ = writeln!(out, "{title}  {}", inspection.name);
    let _ = writeln!(
        out,
        "{}",
        paint(
            options.color,
            ANSI_DIM,
            "------------------------------------------------------------"
        )
    );
    write_kv(
        &mut out,
        options,
        "Format version",
        &inspection.schema_version.to_string(),
    );
    write_kv(
        &mut out,
        options,
        "Total steps",
        &inspection.total_steps.to_string(),
    );
    write_kv(
        &mut out,
        options,
        "Total tokens",
        &inspection.total_tokens.to_string(),
    );
    write_kv(
        &mut out,
        options,
        "Total cost USD",
        &format_cost(inspection.total_cost_usd),
    );
    write_kv(
        &mut out,
        options,
        "Total duration",
        &format!("{} ms", inspection.total_duration_ms),
    );
    write_kv(
        &mut out,
        options,
        "Protocols",
        &join_or_none(&inspection.protocols),
    );
    write_kv(
        &mut out,
        options,
        "Models",
        &join_or_none(&inspection.models),
    );
    if options.verbose {
        write_kv(&mut out, options, "Cassette id", &inspection.id);
        write_kv(
            &mut out,
            options,
            "LLM / MCP calls",
            &format!("{} / {}", inspection.llm_calls, inspection.mcp_calls),
        );
        write_kv(
            &mut out,
            options,
            "Tool calls",
            &inspection.tool_calls.to_string(),
        );
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "{}", paint(options.color, ANSI_BOLD, "Steps"));
    if inspection.steps.is_empty() {
        let _ = writeln!(out, "  (no recorded steps)");
        return out;
    }

    let headers = [
        "#",
        "Protocol",
        "Status",
        "Latency",
        "Model/Method",
        "Tools",
        "Tokens",
        "Cost USD",
    ];
    let rows: Vec<Vec<String>> = inspection
        .steps
        .iter()
        .map(|step| {
            vec![
                step.index.to_string(),
                step.protocol.clone(),
                step.status.to_string(),
                format!("{} ms", step.latency_ms),
                step.model_or_method.clone(),
                join_or_dash(&step.tools),
                format_optional_u64(step.tokens),
                format_cost(step.cost_usd),
            ]
        })
        .collect();
    write_table(&mut out, &headers, &rows, options, Some(2));

    if options.verbose {
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", paint(options.color, ANSI_BOLD, "Details"));
        for step in &inspection.steps {
            let _ = writeln!(out, "  [{}] {} {}", step.index, step.method, step.path);
            if let Some(preview) = &step.preview {
                let _ = writeln!(out, "      preview: {preview}");
            }
            if let Some(reason) = &step.finish_reason {
                let _ = writeln!(out, "      finish: {reason}");
            }
        }
    }

    if options.show_bodies {
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", paint(options.color, ANSI_BOLD, "Bodies"));
        for step in &inspection.steps {
            let _ = writeln!(out, "  [{}] {} {}", step.index, step.method, step.path);
            if let Some(preview) = &step.request_body_preview {
                let _ = writeln!(out, "      request:  {preview}");
            }
            if let Some(preview) = &step.response_body_preview {
                let _ = writeln!(out, "      response: {preview}");
            }
        }
    }

    out
}

fn render_cassette_markdown(inspection: &CassetteInspection, options: &FormatOptions) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Cassette: {}", escape_md(&inspection.name));
    let _ = writeln!(out);
    let _ = writeln!(out, "| Field | Value |");
    let _ = writeln!(out, "| --- | --- |");
    let _ = writeln!(out, "| Format version | {} |", inspection.schema_version);
    let _ = writeln!(out, "| Total steps | {} |", inspection.total_steps);
    let _ = writeln!(out, "| Total tokens | {} |", inspection.total_tokens);
    let _ = writeln!(
        out,
        "| Total cost USD | {} |",
        format_cost(inspection.total_cost_usd)
    );
    let _ = writeln!(
        out,
        "| Total duration | {} ms |",
        inspection.total_duration_ms
    );
    let _ = writeln!(
        out,
        "| Protocols | {} |",
        escape_md(&join_or_none(&inspection.protocols))
    );
    let _ = writeln!(
        out,
        "| Models | {} |",
        escape_md(&join_or_none(&inspection.models))
    );
    if options.verbose {
        let _ = writeln!(out, "| Cassette id | `{}` |", escape_md(&inspection.id));
        let _ = writeln!(out, "| LLM calls | {} |", inspection.llm_calls);
        let _ = writeln!(out, "| MCP calls | {} |", inspection.mcp_calls);
        let _ = writeln!(out, "| Tool calls | {} |", inspection.tool_calls);
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "## Steps");
    let _ = writeln!(out);
    if inspection.steps.is_empty() {
        let _ = writeln!(out, "_No recorded steps._");
        return out;
    }

    let _ = writeln!(
        out,
        "| # | Protocol | Status | Latency | Model / method | Tools | Tokens | Cost USD |"
    );
    let _ = writeln!(out, "| --- | --- | --- | --- | --- | --- | --- | --- |");
    for step in &inspection.steps {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} ms | {} | {} | {} | {} |",
            step.index,
            escape_md(&step.protocol),
            step.status,
            step.latency_ms,
            escape_md(&step.model_or_method),
            escape_md(&join_or_dash(&step.tools)),
            format_optional_u64(step.tokens),
            format_cost(step.cost_usd)
        );
        if options.verbose {
            if let Some(preview) = &step.preview {
                let _ = writeln!(
                    out,
                    "|  |  |  |  | `{}` {} | {} |  |  |",
                    escape_md(&step.method),
                    escape_md(&step.path),
                    escape_md(preview)
                );
            }
        }
        if options.show_bodies {
            if let Some(preview) = &step.request_body_preview {
                let _ = writeln!(
                    out,
                    "|  |  |  |  | request body | {} |  |  |",
                    escape_md(preview)
                );
            }
            if let Some(preview) = &step.response_body_preview {
                let _ = writeln!(
                    out,
                    "|  |  |  |  | response body | {} |  |  |",
                    escape_md(preview)
                );
            }
        }
    }
    out
}

fn render_step_terminal(detail: &StepDetailInspection, options: &FormatOptions) -> String {
    let mut out = String::new();
    let title = paint(options.color, ANSI_BOLD, "Step");
    let _ = writeln!(
        out,
        "{title}  {}  [{}] {} {}",
        detail.cassette, detail.index, detail.method, detail.path
    );
    let _ = writeln!(
        out,
        "{}",
        paint(
            options.color,
            ANSI_DIM,
            "------------------------------------------------------------"
        )
    );
    write_kv(&mut out, options, "Protocol", &detail.protocol);
    write_kv(&mut out, options, "Status", &detail.status.to_string());
    write_kv(
        &mut out,
        options,
        "Latency",
        &format!("{} ms", detail.latency_ms),
    );
    write_kv(&mut out, options, "Model/Method", &detail.model_or_method);
    write_kv(
        &mut out,
        options,
        "Tokens",
        &format_optional_u64(detail.tokens),
    );
    write_kv(&mut out, options, "Cost USD", &format_cost(detail.cost_usd));
    write_kv(&mut out, options, "URL", &detail.url);
    write_kv(&mut out, options, "Timestamp", &detail.timestamp);

    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "{}",
        paint(options.color, ANSI_BOLD, "Request headers")
    );
    write_headers(&mut out, &detail.request_headers);
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", paint(options.color, ANSI_BOLD, "Request body"));
    let _ = writeln!(out, "  {}", detail.request_body_preview);

    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "{}",
        paint(options.color, ANSI_BOLD, "Response headers")
    );
    write_headers(&mut out, &detail.response_headers);
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", paint(options.color, ANSI_BOLD, "Response body"));
    let _ = writeln!(out, "  {}", detail.response_body_preview);

    let _ = writeln!(out);
    let _ = writeln!(out, "{}", paint(options.color, ANSI_BOLD, "Semantic step"));
    write_semantic_terminal(&mut out, detail.semantic.as_ref(), options);
    out
}

fn render_step_markdown(detail: &StepDetailInspection) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Step {}: {}",
        detail.index,
        escape_md(&detail.cassette)
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "| Field | Value |");
    let _ = writeln!(out, "| --- | --- |");
    let _ = writeln!(out, "| Protocol | {} |", escape_md(&detail.protocol));
    let _ = writeln!(
        out,
        "| Request | `{}` {} |",
        escape_md(&detail.method),
        escape_md(&detail.path)
    );
    let _ = writeln!(out, "| Status | {} |", detail.status);
    let _ = writeln!(out, "| Latency | {} ms |", detail.latency_ms);
    let _ = writeln!(
        out,
        "| Model / method | {} |",
        escape_md(&detail.model_or_method)
    );
    let _ = writeln!(out, "| Tokens | {} |", format_optional_u64(detail.tokens));
    let _ = writeln!(out, "| Cost USD | {} |", format_cost(detail.cost_usd));
    let _ = writeln!(out, "| URL | `{}` |", escape_md(&detail.url));

    let _ = writeln!(out);
    let _ = writeln!(out, "## Request headers");
    let _ = writeln!(out);
    write_headers_markdown(&mut out, &detail.request_headers);
    let _ = writeln!(out);
    let _ = writeln!(out, "## Request body");
    let _ = writeln!(out);
    let _ = writeln!(out, "```");
    let _ = writeln!(out, "{}", detail.request_body_preview);
    let _ = writeln!(out, "```");

    let _ = writeln!(out);
    let _ = writeln!(out, "## Response headers");
    let _ = writeln!(out);
    write_headers_markdown(&mut out, &detail.response_headers);
    let _ = writeln!(out);
    let _ = writeln!(out, "## Response body");
    let _ = writeln!(out);
    let _ = writeln!(out, "```");
    let _ = writeln!(out, "{}", detail.response_body_preview);
    let _ = writeln!(out, "```");

    let _ = writeln!(out);
    let _ = writeln!(out, "## Semantic step");
    let _ = writeln!(out);
    match &detail.semantic {
        Some(semantic) => {
            let rendered = serde_json::to_string_pretty(semantic).unwrap_or_else(|_| "{}".into());
            let _ = writeln!(out, "```json");
            let _ = writeln!(out, "{rendered}");
            let _ = writeln!(out, "```");
        }
        None => {
            let _ = writeln!(out, "_No semantic step._");
        }
    }
    out
}

fn write_headers(out: &mut String, headers: &BTreeMap<String, String>) {
    if headers.is_empty() {
        let _ = writeln!(out, "  (none)");
        return;
    }
    for (name, value) in headers {
        let _ = writeln!(out, "  {name}: {value}");
    }
}

fn write_headers_markdown(out: &mut String, headers: &BTreeMap<String, String>) {
    if headers.is_empty() {
        let _ = writeln!(out, "_None._");
        return;
    }
    let _ = writeln!(out, "| Header | Value |");
    let _ = writeln!(out, "| --- | --- |");
    for (name, value) in headers {
        let _ = writeln!(out, "| `{}` | {} |", escape_md(name), escape_md(value));
    }
}

fn write_semantic_terminal(
    out: &mut String,
    semantic: Option<&SemanticStep>,
    options: &FormatOptions,
) {
    match semantic {
        Some(SemanticStep::LlmCall(step)) => {
            let _ = writeln!(out, "  type: llm_call");
            let _ = writeln!(out, "  model: {}", step.model);
            let _ = writeln!(out, "  messages: {}", step.messages_count);
            if let Some(prompt) = &step.system_prompt {
                let _ = writeln!(
                    out,
                    "  system: {}",
                    truncate_preview(prompt, options.max_preview_chars)
                );
            }
            if !step.tool_calls.is_empty() {
                let names: Vec<String> = step
                    .tool_calls
                    .iter()
                    .map(|call| call.name.clone())
                    .collect();
                let _ = writeln!(out, "  tools: {}", names.join(", "));
            }
            if let Some(reason) = &step.finish_reason {
                let _ = writeln!(out, "  finish: {reason}");
            }
            if let Some(text) = &step.output_text {
                let _ = writeln!(
                    out,
                    "  output: {}",
                    truncate_preview(text, options.max_preview_chars)
                );
            }
            let _ = writeln!(out, "  streaming: {}", step.streaming);
        }
        Some(SemanticStep::McpCall(step)) => {
            let _ = writeln!(out, "  type: mcp_call");
            let _ = writeln!(out, "  method: {}", step.method);
            if let Some(name) = &step.tool_name {
                let _ = writeln!(out, "  tool: {name}");
            }
            let _ = writeln!(out, "  error: {}", step.is_error);
            if let Some(preview) = &step.result_preview {
                let _ = writeln!(
                    out,
                    "  result: {}",
                    truncate_preview(preview, options.max_preview_chars)
                );
            }
        }
        Some(SemanticStep::HttpCall { description }) => {
            let _ = writeln!(out, "  type: http_call");
            let _ = writeln!(
                out,
                "  description: {}",
                truncate_preview(description, options.max_preview_chars)
            );
        }
        None => {
            let _ = writeln!(out, "  (none)");
        }
    }
}

fn body_preview(
    body: &BodyPayload,
    sse_events: Option<&[crate::cassette::SseChunk]>,
    max_chars: usize,
) -> String {
    let text = match body {
        BodyPayload::Empty => sse_preview(sse_events).unwrap_or_else(|| "(empty)".into()),
        BodyPayload::Json(value) => {
            serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
        }
        BodyPayload::Text(text) => text.clone(),
        BodyPayload::Base64(encoded) => format!("base64:{encoded}"),
    };
    truncate_preview(&text, max_chars)
}

fn sse_preview(sse_events: Option<&[crate::cassette::SseChunk]>) -> Option<String> {
    let events = sse_events?;
    if events.is_empty() {
        return None;
    }
    Some(
        events
            .iter()
            .map(|event| event.data.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn render_diff_terminal(diff: &TrajectoryDiff, options: &FormatOptions) -> String {
    let mut out = String::new();
    let status = if diff.passed { "PASS" } else { "FAIL" };
    let banner = format!(" TRAJECTORY DIFF: {status} ");
    let rule = "=".repeat(banner.len().max(32));
    let color = if diff.passed { ANSI_GREEN } else { ANSI_RED };
    let _ = writeln!(out, "{}", paint(options.color, ANSI_BOLD, &rule));
    let _ = writeln!(
        out,
        "{}",
        paint(options.color, &format!("{ANSI_BOLD};{color}"), &banner)
    );
    let _ = writeln!(out, "{}", paint(options.color, ANSI_BOLD, &rule));
    let _ = writeln!(out, "{}  ->  {}", diff.baseline_name, diff.candidate_name);
    let _ = writeln!(out);

    let headers = ["Metric", "Baseline", "Candidate", "Delta"];
    let rows = diff_metric_rows(diff);
    write_table(&mut out, &headers, &rows, options, None);

    let _ = writeln!(out);
    let _ = writeln!(out, "{}", paint(options.color, ANSI_BOLD, "Steps"));
    if diff.step_diffs.is_empty() {
        let _ = writeln!(out, "  (no aligned steps)");
    } else {
        for (index, step) in diff.step_diffs.iter().enumerate() {
            let kind = step_kind_label(step.kind);
            let kind_colored = paint(options.color, step_kind_color(step.kind), kind);
            let _ = writeln!(out, "  {:>3}. [{kind_colored}] {}", index + 1, step.summary);
            if options.verbose {
                write_step_diff_details(&mut out, step);
            }
        }
    }

    if !diff.passed || !diff.regressions.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", paint(options.color, ANSI_BOLD, "Regressions"));
        if diff.regressions.is_empty() {
            let _ = writeln!(out, "  (none)");
        } else {
            for regression in &diff.regressions {
                let severity = match regression.severity {
                    RegressionSeverity::Error => paint(options.color, ANSI_RED, "error"),
                    RegressionSeverity::Warning => paint(options.color, ANSI_YELLOW, "warning"),
                };
                let _ = writeln!(
                    out,
                    "  - [{severity}] {}: {}",
                    regression.rule, regression.message
                );
            }
        }
    }

    out
}

fn render_diff_markdown(diff: &TrajectoryDiff, options: &FormatOptions) -> String {
    let mut out = String::new();
    let (badge, status) = if diff.passed {
        (
            "![PASS](https://img.shields.io/badge/trajectory-PASS-brightgreen)",
            "PASS",
        )
    } else {
        (
            "![FAIL](https://img.shields.io/badge/trajectory-FAIL-red)",
            "FAIL",
        )
    };
    let _ = writeln!(out, "# Trajectory diff: {status}");
    let _ = writeln!(out);
    let _ = writeln!(out, "{badge}");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "**{}** → **{}**",
        escape_md(&diff.baseline_name),
        escape_md(&diff.candidate_name)
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "| Metric | Baseline | Candidate | Delta |");
    let _ = writeln!(out, "| --- | --- | --- | --- |");
    for row in diff_metric_rows(diff) {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} |",
            escape_md(&row[0]),
            escape_md(&row[1]),
            escape_md(&row[2]),
            escape_md(&row[3])
        );
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "<details>");
    let _ = writeln!(
        out,
        "<summary>Step-by-step breakdown ({} aligned steps)</summary>",
        diff.step_diffs.len()
    );
    let _ = writeln!(out);
    if diff.step_diffs.is_empty() {
        let _ = writeln!(out, "_No aligned steps._");
    } else {
        let _ = writeln!(
            out,
            "| # | Kind | Baseline | Candidate | Summary | Tokens | Cost USD | Latency |"
        );
        let _ = writeln!(out, "| --- | --- | --- | --- | --- | --- | --- | --- |");
        for (index, step) in diff.step_diffs.iter().enumerate() {
            let _ = writeln!(
                out,
                "| {} | `{}` | {} | {} | {} | {} | {} | {} |",
                index + 1,
                step_kind_label(step.kind),
                format_optional_index(step.baseline_index),
                format_optional_index(step.candidate_index),
                escape_md(&step.summary),
                format_optional_i64(step.token_delta),
                format_optional_cost_delta(step.cost_delta_usd),
                format_optional_ms(step.latency_delta_ms)
            );
            if options.verbose {
                let _ = writeln!(
                    out,
                    "|  |  | {} | {} | tools: {} → {} |  |  |  |",
                    escape_md(&step.model_before.clone().unwrap_or_else(|| "-".into())),
                    escape_md(&step.model_after.clone().unwrap_or_else(|| "-".into())),
                    escape_md(&join_or_dash(&step.tool_names_before)),
                    escape_md(&join_or_dash(&step.tool_names_after))
                );
            }
        }
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "</details>");
    let _ = writeln!(out);
    let _ = writeln!(out, "## Regressions");
    let _ = writeln!(out);
    if diff.regressions.is_empty() {
        let _ = writeln!(out, "None.");
    } else {
        for regression in &diff.regressions {
            let severity = match regression.severity {
                RegressionSeverity::Error => "error",
                RegressionSeverity::Warning => "warning",
            };
            let _ = writeln!(
                out,
                "- **{severity}** `{}`: {}",
                escape_md(&regression.rule),
                escape_md(&regression.message)
            );
        }
    }
    out
}

fn diff_metric_rows(diff: &TrajectoryDiff) -> Vec<Vec<String>> {
    vec![
        vec![
            "Steps".into(),
            diff.baseline_steps.to_string(),
            diff.candidate_steps.to_string(),
            format_signed_i64(diff.step_delta),
        ],
        vec![
            "Tokens".into(),
            diff.baseline_tokens.to_string(),
            diff.candidate_tokens.to_string(),
            format_signed_i64(diff.token_delta),
        ],
        vec![
            "Cost USD".into(),
            format_cost(Some(diff.baseline_cost_usd)),
            format_cost(Some(diff.candidate_cost_usd)),
            format_cost_delta(diff.cost_delta_usd, diff.cost_delta_pct),
        ],
        vec![
            "Duration".into(),
            format!("{} ms", diff.baseline_duration_ms),
            format!("{} ms", diff.candidate_duration_ms),
            format!("{} ms", format_signed_i64(diff.duration_delta_ms)),
        ],
        vec![
            "Tool drift".into(),
            join_or_none(&diff.tool_sequence_baseline),
            join_or_none(&diff.tool_sequence_candidate),
            yes_no(diff.tool_drift),
        ],
        vec![
            "Model changes".into(),
            join_or_none(&diff.models_baseline),
            join_or_none(&diff.models_candidate),
            yes_no(diff.model_changed),
        ],
        vec![
            "Errors".into(),
            format!("resolved {}", diff.resolved_errors),
            format!("new {}", diff.new_errors),
            format!("new {}", diff.new_errors),
        ],
    ]
}

fn write_step_diff_details(out: &mut String, step: &StepDiff) {
    if step.model_before.is_some() || step.model_after.is_some() {
        let _ = writeln!(
            out,
            "       model: {} -> {}",
            step.model_before.as_deref().unwrap_or("-"),
            step.model_after.as_deref().unwrap_or("-")
        );
    }
    if !step.tool_names_before.is_empty() || !step.tool_names_after.is_empty() {
        let _ = writeln!(
            out,
            "       tools: {} -> {}",
            join_or_dash(&step.tool_names_before),
            join_or_dash(&step.tool_names_after)
        );
    }
    if let Some(delta) = step.token_delta {
        let _ = writeln!(out, "       tokens: {}", format_signed_i64(delta));
    }
    if let Some(delta) = step.cost_delta_usd {
        let _ = writeln!(out, "       cost: {}", format_signed_cost(delta));
    }
    if let Some(delta) = step.latency_delta_ms {
        let _ = writeln!(out, "       latency: {} ms", format_signed_i64(delta));
    }
}

fn write_kv(out: &mut String, options: &FormatOptions, key: &str, value: &str) {
    let label = format!("{key:<16}");
    let _ = writeln!(out, "{}  {value}", paint(options.color, ANSI_CYAN, &label));
}

fn write_table(
    out: &mut String,
    headers: &[&str],
    rows: &[Vec<String>],
    options: &FormatOptions,
    status_column: Option<usize>,
) {
    let mut widths: Vec<usize> = headers.iter().map(|header| header.len()).collect();
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            if let Some(width) = widths.get_mut(index) {
                *width = (*width).max(cell.len());
            }
        }
    }

    write_table_row(out, headers.iter().copied(), &widths, options, true, None);
    let separator: Vec<String> = widths.iter().map(|width| "-".repeat(*width)).collect();
    write_table_row(
        out,
        separator.iter().map(String::as_str),
        &widths,
        options,
        false,
        None,
    );
    for row in rows {
        write_table_row(
            out,
            row.iter().map(String::as_str),
            &widths,
            options,
            false,
            status_column,
        );
    }
}

fn write_table_row<'a, I>(
    out: &mut String,
    cells: I,
    widths: &[usize],
    options: &FormatOptions,
    header: bool,
    status_column: Option<usize>,
) where
    I: IntoIterator<Item = &'a str>,
{
    let mut line = String::from("  ");
    for (index, cell) in cells.into_iter().enumerate() {
        if index > 0 {
            line.push_str("  ");
        }
        let width = widths.get(index).copied().unwrap_or(cell.len());
        let padded = format!("{cell:<width$}");
        let rendered = if header {
            paint(options.color, ANSI_BOLD, &padded)
        } else if status_column == Some(index) {
            paint(options.color, status_color(cell), &padded)
        } else {
            padded
        };
        line.push_str(&rendered);
    }
    let _ = writeln!(out, "{line}");
}

fn paint(enabled: bool, code: &str, text: &str) -> String {
    if enabled {
        format!("\x1b[{code}m{text}{ANSI_RESET}")
    } else {
        text.to_string()
    }
}

fn status_color(status: &str) -> &'static str {
    match status.parse::<u16>() {
        Ok(code) if (200..400).contains(&code) => ANSI_GREEN,
        Ok(code) if code >= 400 => ANSI_RED,
        _ => ANSI_YELLOW,
    }
}

fn step_kind_label(kind: StepChangeKind) -> &'static str {
    match kind {
        StepChangeKind::Unchanged => "unchanged",
        StepChangeKind::Added => "added",
        StepChangeKind::Removed => "removed",
        StepChangeKind::Modified => "modified",
        StepChangeKind::ToolCallChanged => "tool_call_changed",
        StepChangeKind::ModelChanged => "model_changed",
        StepChangeKind::ErrorIntroduced => "error_introduced",
        StepChangeKind::ErrorResolved => "error_resolved",
    }
}

fn step_kind_color(kind: StepChangeKind) -> &'static str {
    match kind {
        StepChangeKind::Unchanged | StepChangeKind::ErrorResolved => ANSI_GREEN,
        StepChangeKind::Added => ANSI_CYAN,
        StepChangeKind::Removed | StepChangeKind::ErrorIntroduced => ANSI_RED,
        StepChangeKind::Modified
        | StepChangeKind::ToolCallChanged
        | StepChangeKind::ModelChanged => ANSI_YELLOW,
    }
}

fn format_cost(cost: Option<f64>) -> String {
    match cost {
        Some(value) => format!("{value:.6}"),
        None => "-".into(),
    }
}

fn format_signed_cost(value: f64) -> String {
    format!("{value:+.6}")
}

fn format_cost_delta(delta: f64, pct: Option<f64>) -> String {
    match pct {
        Some(pct) => format!("{} ({pct:+.2}%)", format_signed_cost(delta)),
        None => format_signed_cost(delta),
    }
}

fn format_optional_cost_delta(delta: Option<f64>) -> String {
    delta.map(format_signed_cost).unwrap_or_else(|| "-".into())
}

fn format_signed_i64(value: i64) -> String {
    format!("{value:+}")
}

fn format_optional_u64(value: Option<u64>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "-".into())
}

fn format_optional_i64(value: Option<i64>) -> String {
    value.map(format_signed_i64).unwrap_or_else(|| "-".into())
}

fn format_optional_ms(value: Option<i64>) -> String {
    match value {
        Some(delta) => format!("{} ms", format_signed_i64(delta)),
        None => "-".into(),
    }
}

fn format_optional_index(value: Option<usize>) -> String {
    value
        .map(|index| index.to_string())
        .unwrap_or_else(|| "-".into())
}

fn join_or_none(values: &[String]) -> String {
    if values.is_empty() {
        "none".into()
    } else {
        values.join(", ")
    }
}

fn join_or_dash(values: &[String]) -> String {
    if values.is_empty() {
        "-".into()
    } else {
        values.join(", ")
    }
}

fn yes_no(value: bool) -> String {
    if value {
        "yes".into()
    } else {
        "no".into()
    }
}

fn escape_md(value: &str) -> String {
    value.replace('|', "\\|").replace('\n', " ")
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut truncated: String = text.chars().take(keep).collect();
    truncated.push('…');
    truncated
}

fn token_total(usage: &TokenUsage) -> u64 {
    if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage.input_tokens.saturating_add(usage.output_tokens)
    }
}

fn add_usage(total: &mut TokenUsage, usage: &TokenUsage) {
    total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
    total.cached_input_tokens = total
        .cached_input_tokens
        .saturating_add(usage.cached_input_tokens);
    total.total_tokens = total.total_tokens.saturating_add(token_total(usage));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cassette::{
        BodyPayload, Cassette, Interaction, LlmStep, McpStep, Provider, RecordedRequest,
        RecordedResponse, SemanticStep, ToolCall,
    };
    use crate::diff::{diff_cassettes, DiffThresholds};
    use chrono::{TimeZone, Utc};
    use serde_json::{json, Value};
    use std::collections::BTreeMap;

    fn usage(input: u64, output: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: input,
            output_tokens: output,
            cached_input_tokens: 0,
            total_tokens: input + output,
        }
    }

    fn request(path: &str) -> RecordedRequest {
        RecordedRequest {
            method: "POST".into(),
            url: format!("https://api.example.test{path}"),
            path: path.into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Empty,
        }
    }

    fn response(status: u16) -> RecordedResponse {
        RecordedResponse {
            status,
            headers: BTreeMap::new(),
            body: BodyPayload::Empty,
            sse_events: None,
        }
    }

    fn llm_interaction(
        index: usize,
        model: &str,
        tools: &[&str],
        tokens: TokenUsage,
        cost_usd: f64,
        duration_ms: u64,
        status: u16,
    ) -> Interaction {
        Interaction {
            index,
            id: format!("llm-{index}"),
            timestamp: Utc.with_ymd_and_hms(2026, 4, 1, 12, 0, 0).unwrap(),
            offset_ms: index as u64 * 10,
            duration_ms,
            provider: Provider::OpenAi,
            request: request("/v1/chat/completions"),
            response: response(status),
            semantic: Some(SemanticStep::LlmCall(LlmStep {
                provider: Provider::OpenAi,
                model: model.into(),
                system_prompt: None,
                messages_count: 1,
                tool_definitions: tools.iter().map(|name| (*name).to_string()).collect(),
                tool_calls: tools
                    .iter()
                    .map(|name| ToolCall {
                        id: None,
                        name: (*name).into(),
                        arguments: json!({}),
                    })
                    .collect(),
                output_text: Some("lookup complete".into()),
                finish_reason: Some("stop".into()),
                usage: Some(tokens),
                cost_usd: Some(cost_usd),
                streaming: false,
            })),
        }
    }

    fn mcp_interaction(index: usize, tool_name: &str, duration_ms: u64) -> Interaction {
        Interaction {
            index,
            id: format!("mcp-{index}"),
            timestamp: Utc.with_ymd_and_hms(2026, 4, 1, 12, 0, 0).unwrap(),
            offset_ms: index as u64 * 10,
            duration_ms,
            provider: Provider::Mcp,
            request: request("/mcp"),
            response: response(200),
            semantic: Some(SemanticStep::McpCall(McpStep {
                method: "tools/call".into(),
                jsonrpc_id: Some(json!(1)),
                tool_name: Some(tool_name.into()),
                arguments: Some(json!({})),
                is_error: false,
                result_preview: Some("{\"ok\":true}".into()),
            })),
        }
    }

    fn sample_cassette() -> Cassette {
        let mut cassette = Cassette::new("demo-run", vec!["agent".into()]);
        cassette.metadata.id = "cassette-fixed-id".into();
        cassette.push_interaction(llm_interaction(
            0,
            "gpt-4o",
            &["lookup"],
            usage(12, 4),
            0.0012,
            42,
            200,
        ));
        cassette.push_interaction(mcp_interaction(1, "lookup", 8));
        cassette.recompute_summary(&PricingCatalog::new());
        cassette
    }

    fn cassette_from(name: &str, interactions: Vec<Interaction>) -> Cassette {
        let mut cassette = Cassette::new(name, vec!["agent".into()]);
        cassette.metadata.id = format!("{name}-id");
        for interaction in interactions {
            cassette.push_interaction(interaction);
        }
        cassette.recompute_summary(&PricingCatalog::new());
        cassette
    }

    fn passing_diff() -> TrajectoryDiff {
        let baseline = cassette_from(
            "baseline",
            vec![llm_interaction(
                0,
                "gpt-4o",
                &["lookup"],
                usage(10, 5),
                0.002,
                20,
                200,
            )],
        );
        let candidate = cassette_from(
            "candidate",
            vec![llm_interaction(
                0,
                "gpt-4o",
                &["lookup"],
                usage(10, 5),
                0.002,
                20,
                200,
            )],
        );
        diff_cassettes(&baseline, &candidate, &DiffThresholds::default())
    }

    fn failing_diff() -> TrajectoryDiff {
        let baseline = cassette_from(
            "baseline",
            vec![llm_interaction(
                0,
                "gpt-4o",
                &["lookup"],
                usage(10, 5),
                0.002,
                20,
                200,
            )],
        );
        let candidate = cassette_from(
            "candidate",
            vec![
                llm_interaction(0, "gpt-4o-mini", &["search"], usage(30, 20), 0.02, 80, 200),
                mcp_interaction(1, "search", 12),
            ],
        );
        let thresholds = DiffThresholds {
            max_cost_delta_usd: Some(0.001),
            fail_on_tool_drift: true,
            fail_on_model_change: true,
            fail_on_new_errors: true,
            ..DiffThresholds::default()
        };
        diff_cassettes(&baseline, &candidate, &thresholds)
    }

    fn plain_options() -> FormatOptions {
        FormatOptions {
            color: false,
            verbose: false,
            max_preview_chars: 80,
            show_bodies: false,
        }
    }

    fn color_options() -> FormatOptions {
        FormatOptions {
            color: true,
            verbose: false,
            max_preview_chars: 80,
            show_bodies: false,
        }
    }

    fn verbose_options() -> FormatOptions {
        FormatOptions {
            color: false,
            verbose: true,
            max_preview_chars: 12,
            show_bodies: false,
        }
    }

    fn bodies_options() -> FormatOptions {
        FormatOptions {
            color: false,
            verbose: false,
            max_preview_chars: 80,
            show_bodies: true,
        }
    }

    #[test]
    fn output_format_default_display_from_str_and_serde() {
        assert_eq!(OutputFormat::default(), OutputFormat::Terminal);
        assert_eq!(OutputFormat::Terminal.to_string(), "terminal");
        assert_eq!(OutputFormat::Markdown.to_string(), "markdown");
        assert_eq!(OutputFormat::Json.to_string(), "json");
        assert_eq!(
            "TERMINAL".parse::<OutputFormat>().unwrap(),
            OutputFormat::Terminal
        );
        assert_eq!(
            " md ".parse::<OutputFormat>().unwrap(),
            OutputFormat::Markdown
        );
        assert_eq!("json".parse::<OutputFormat>().unwrap(), OutputFormat::Json);
        let err = "yaml".parse::<OutputFormat>().unwrap_err();
        assert!(err.to_string().contains("unknown output format 'yaml'"));
        assert_eq!(
            serde_json::to_string(&OutputFormat::Markdown).unwrap(),
            "\"markdown\""
        );
        let decoded: OutputFormat = serde_json::from_str("\"json\"").unwrap();
        assert_eq!(decoded, OutputFormat::Json);
    }

    #[test]
    fn format_options_default_is_plain_and_bounded() {
        let options = FormatOptions::default();
        assert!(!options.color);
        assert!(!options.verbose);
        assert_eq!(options.max_preview_chars, 80);
        assert!(!options.show_bodies);
    }

    #[test]
    fn format_cassette_terminal_includes_summary_and_steps() {
        let rendered =
            format_cassette(&sample_cassette(), OutputFormat::Terminal, &plain_options()).unwrap();
        assert!(rendered.contains("Cassette  demo-run"));
        assert!(rendered.contains("Format version"));
        assert!(rendered.contains("Total steps"));
        assert!(rendered.contains("Total tokens"));
        assert!(rendered.contains("Total cost USD"));
        assert!(rendered.contains("Total duration"));
        assert!(rendered.contains("openai"));
        assert!(rendered.contains("gpt-4o"));
        assert!(rendered.contains("lookup"));
        assert!(rendered.contains("tools/call lookup"));
        assert!(!rendered.contains('\u{1b}'));
        assert!(rendered.contains("42 ms"));
        assert!(rendered.contains("0.001200"));
    }

    #[test]
    fn format_cassette_terminal_color_emits_ansi_codes() {
        let rendered =
            format_cassette(&sample_cassette(), OutputFormat::Terminal, &color_options()).unwrap();
        assert!(rendered.contains('\u{1b}'));
        assert!(rendered.contains("demo-run"));
        assert!(rendered.contains("gpt-4o"));
    }

    #[test]
    fn format_cassette_terminal_empty_cassette() {
        let cassette = Cassette::new("empty-run", vec!["agent".into()]);
        let rendered =
            format_cassette(&cassette, OutputFormat::Terminal, &plain_options()).unwrap();
        assert!(rendered.contains("Cassette  empty-run"));
        assert!(rendered.contains("Total steps"));
        assert!(rendered.contains("(no recorded steps)"));
        assert!(rendered.contains("none"));
    }

    #[test]
    fn format_cassette_markdown_contains_tables() {
        let rendered =
            format_cassette(&sample_cassette(), OutputFormat::Markdown, &plain_options()).unwrap();
        assert!(rendered.contains("# Cassette: demo-run"));
        assert!(rendered.contains("| Field | Value |"));
        assert!(rendered.contains("| Format version | 1 |"));
        assert!(rendered.contains("| Total steps | 2 |"));
        assert!(rendered.contains("## Steps"));
        assert!(rendered.contains(
            "| # | Protocol | Status | Latency | Model / method | Tools | Tokens | Cost USD |"
        ));
        assert!(rendered.contains("| 0 | openai | 200 | 42 ms | gpt-4o | lookup | 16 | 0.001200 |"));
        assert!(rendered.contains("tools/call lookup"));
        assert!(!rendered.contains('\u{1b}'));
    }

    #[test]
    fn format_cassette_markdown_empty_cassette() {
        let cassette = Cassette::new("empty-run", vec!["agent".into()]);
        let rendered =
            format_cassette(&cassette, OutputFormat::Markdown, &plain_options()).unwrap();
        assert!(rendered.contains("# Cassette: empty-run"));
        assert!(rendered.contains("| Total steps | 0 |"));
        assert!(rendered.contains("_No recorded steps._"));
    }

    #[test]
    fn format_cassette_json_parses_as_inspection_payload() {
        let rendered =
            format_cassette(&sample_cassette(), OutputFormat::Json, &plain_options()).unwrap();
        let value: Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(value["name"], "demo-run");
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["total_steps"], 2);
        assert_eq!(value["total_tokens"], 16);
        assert_eq!(value["models"][0], "gpt-4o");
        assert_eq!(value["steps"].as_array().unwrap().len(), 2);
        assert_eq!(value["steps"][0]["model_or_method"], "gpt-4o");
        assert_eq!(value["steps"][1]["protocol"], "mcp");
        assert!(rendered.contains('\n'));
    }

    #[test]
    fn format_cassette_json_empty_cassette_parses() {
        let cassette = Cassette::new("empty-run", vec!["agent".into()]);
        let rendered = format_cassette(&cassette, OutputFormat::Json, &plain_options()).unwrap();
        let value: Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(value["name"], "empty-run");
        assert_eq!(value["total_steps"], 0);
        assert_eq!(value["steps"].as_array().unwrap().len(), 0);
        assert!(value["total_cost_usd"].is_null());
    }

    #[test]
    fn format_cassette_verbose_includes_previews() {
        let rendered = format_cassette(
            &sample_cassette(),
            OutputFormat::Terminal,
            &verbose_options(),
        )
        .unwrap();
        assert!(rendered.contains("Cassette id"));
        assert!(rendered.contains("/v1/chat/completions"));
        assert!(rendered.contains("preview:"));
        assert!(rendered.contains("lookup comp…") || rendered.contains("lookup complete"));
    }

    #[test]
    fn format_cassette_show_bodies_includes_previews() {
        let mut cassette = sample_cassette();
        cassette.interactions[0].request.body =
            BodyPayload::Json(json!({"model": "gpt-4o", "messages": [{"role": "user"}]}));
        cassette.interactions[0].response.body = BodyPayload::Text("lookup complete".into());
        let rendered =
            format_cassette(&cassette, OutputFormat::Terminal, &bodies_options()).unwrap();
        assert!(rendered.contains("Bodies"));
        assert!(rendered.contains("request:"));
        assert!(rendered.contains("gpt-4o"));
        assert!(rendered.contains("response:"));
        assert!(rendered.contains("lookup complete"));

        let json = format_cassette(&cassette, OutputFormat::Json, &bodies_options()).unwrap();
        let value: Value = serde_json::from_str(&json).unwrap();
        assert!(value["steps"][0]["request_body_preview"]
            .as_str()
            .unwrap()
            .contains("gpt-4o"));
        assert_eq!(
            value["steps"][0]["response_body_preview"],
            "lookup complete"
        );
    }

    #[test]
    fn format_step_includes_headers_bodies_semantic_and_cost() {
        let mut cassette = sample_cassette();
        cassette.interactions[0].request.headers =
            BTreeMap::from([("content-type".into(), "application/json".into())]);
        cassette.interactions[0].request.body = BodyPayload::Json(json!({"model": "gpt-4o"}));
        cassette.interactions[0].response.body = BodyPayload::Json(json!({"ok": true}));

        let terminal = format_step(&cassette, 0, OutputFormat::Terminal, &plain_options()).unwrap();
        assert!(terminal.contains("Step"));
        assert!(terminal.contains("Request headers"));
        assert!(terminal.contains("content-type: application/json"));
        assert!(terminal.contains("Request body"));
        assert!(terminal.contains("gpt-4o"));
        assert!(terminal.contains("Response headers"));
        assert!(terminal.contains("Semantic step"));
        assert!(terminal.contains("llm_call"));
        assert!(terminal.contains("Cost USD"));
        assert!(terminal.contains("0.001200"));

        let markdown = format_step(&cassette, 0, OutputFormat::Markdown, &plain_options()).unwrap();
        assert!(markdown.contains("# Step 0: demo-run"));
        assert!(markdown.contains("## Request headers"));
        assert!(markdown.contains("## Semantic step"));
        assert!(markdown.contains("0.001200"));

        let json = format_step(&cassette, 0, OutputFormat::Json, &plain_options()).unwrap();
        let value: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["index"], 0);
        assert_eq!(value["request_headers"]["content-type"], "application/json");
        assert!(value["request_body_preview"]
            .as_str()
            .unwrap()
            .contains("gpt-4o"));
        assert_eq!(value["semantic"]["type"], "llm_call");
        assert_eq!(value["cost_usd"], 0.0012);
    }

    #[test]
    fn format_step_out_of_range_is_an_error() {
        let err = format_step(
            &sample_cassette(),
            99,
            OutputFormat::Terminal,
            &plain_options(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("step 99 is out of range"));
        assert!(err.to_string().contains("2 step(s)"));
    }

    #[test]
    fn format_diff_terminal_pass_banner_and_metrics() {
        let diff = passing_diff();
        assert!(diff.passed);
        let rendered = format_diff(&diff, OutputFormat::Terminal, &plain_options()).unwrap();
        assert!(rendered.contains("TRAJECTORY DIFF: PASS"));
        assert!(rendered.contains("baseline  ->  candidate"));
        assert!(rendered.contains("Steps"));
        assert!(rendered.contains("Tokens"));
        assert!(rendered.contains("Cost USD"));
        assert!(rendered.contains("Duration"));
        assert!(rendered.contains("Tool drift"));
        assert!(rendered.contains("Model changes"));
        assert!(rendered.contains("Errors"));
        assert!(!rendered.contains("TRAJECTORY DIFF: FAIL"));
        assert!(!rendered.contains('\u{1b}'));
    }

    #[test]
    fn format_diff_terminal_fail_includes_regressions() {
        let diff = failing_diff();
        assert!(!diff.passed);
        let rendered = format_diff(&diff, OutputFormat::Terminal, &plain_options()).unwrap();
        assert!(rendered.contains("TRAJECTORY DIFF: FAIL"));
        assert!(rendered.contains("Regressions"));
        assert!(rendered.contains("max_cost_delta_usd") || rendered.contains("fail_on_tool_drift"));
        assert!(rendered.contains("gpt-4o-mini") || rendered.contains("model"));
        assert!(
            rendered.contains("added")
                || rendered.contains("model_changed")
                || rendered.contains("tool_call_changed")
        );
    }

    #[test]
    fn format_diff_terminal_color_styles_banner() {
        let pass = format_diff(&passing_diff(), OutputFormat::Terminal, &color_options()).unwrap();
        let fail = format_diff(&failing_diff(), OutputFormat::Terminal, &color_options()).unwrap();
        assert!(pass.contains('\u{1b}'));
        assert!(fail.contains('\u{1b}'));
        assert!(pass.contains("PASS"));
        assert!(fail.contains("FAIL"));
    }

    #[test]
    fn format_diff_markdown_pass_is_pr_ready() {
        let rendered =
            format_diff(&passing_diff(), OutputFormat::Markdown, &plain_options()).unwrap();
        assert!(rendered.contains("# Trajectory diff: PASS"));
        assert!(rendered.contains("trajectory-PASS-brightgreen"));
        assert!(rendered.contains("| Metric | Baseline | Candidate | Delta |"));
        assert!(rendered.contains("<details>"));
        assert!(rendered.contains("Step-by-step breakdown"));
        assert!(rendered.contains("</details>"));
        assert!(rendered.contains("## Regressions"));
        assert!(rendered.contains("None."));
        assert!(!rendered.contains('\u{1b}'));
    }

    #[test]
    fn format_diff_markdown_fail_lists_regressions() {
        let rendered =
            format_diff(&failing_diff(), OutputFormat::Markdown, &plain_options()).unwrap();
        assert!(rendered.contains("# Trajectory diff: FAIL"));
        assert!(rendered.contains("trajectory-FAIL-red"));
        assert!(rendered.contains("<details>"));
        assert!(rendered.contains("## Regressions"));
        assert!(!rendered.contains("\nNone.\n"));
        assert!(rendered.contains("**error**") || rendered.contains("`max_cost_delta_usd`"));
    }

    #[test]
    fn format_diff_json_round_trips_trajectory_diff() {
        for diff in [passing_diff(), failing_diff()] {
            let rendered = format_diff(&diff, OutputFormat::Json, &plain_options()).unwrap();
            let parsed: TrajectoryDiff = serde_json::from_str(&rendered).unwrap();
            assert_eq!(parsed, diff);
            let value: Value = serde_json::from_str(&rendered).unwrap();
            assert_eq!(value["passed"], diff.passed);
            assert!(rendered.contains('\n'));
        }
    }

    #[test]
    fn format_diff_empty_cassettes_pass() {
        let baseline = Cassette::new("empty-base", vec!["agent".into()]);
        let candidate = Cassette::new("empty-cand", vec!["agent".into()]);
        let diff = diff_cassettes(&baseline, &candidate, &DiffThresholds::default());
        assert!(diff.passed);

        let terminal = format_diff(&diff, OutputFormat::Terminal, &plain_options()).unwrap();
        assert!(terminal.contains("TRAJECTORY DIFF: PASS"));
        assert!(terminal.contains("(no aligned steps)"));

        let markdown = format_diff(&diff, OutputFormat::Markdown, &plain_options()).unwrap();
        assert!(markdown.contains("_No aligned steps._"));

        let json = format_diff(&diff, OutputFormat::Json, &plain_options()).unwrap();
        let parsed: TrajectoryDiff = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.step_diffs.len(), 0);
        assert!(parsed.passed);
    }

    #[test]
    fn format_diff_verbose_includes_step_details() {
        let rendered =
            format_diff(&failing_diff(), OutputFormat::Terminal, &verbose_options()).unwrap();
        assert!(rendered.contains("model:"));
        assert!(rendered.contains("tools:"));
    }
}
