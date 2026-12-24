use crate::load_balancer::{
    EndpointPermit, LoadBalancerRuntime, ModelSlot, ResolvedEndpoint, UpstreamOutcomeAction,
};
use crate::logger::AppLogger;
use crate::models::{
    AnthropicModelMapping, AnthropicRequest, CodexModelMapping, ContentBlock,
    GeminiReasoningEffortMapping, Message, MessageContent, OpenAIMaxTokensMapping,
    OpenAIModelMapping, ReasoningEffort, ReasoningEffortMapping,
};
use crate::transform::anthropic::build_raw_passthrough_body;
use crate::transform::codex::build_codex_unified_request;
use crate::transform::providers::build_gemini_explicit_cache_plan;
use crate::transform::request_envelope_hints_from_anthropic;
use crate::transform::{
    AnthropicBackend, CodexAdapter, CodexBackend, CountTokensMode, GeminiAdapter, GeminiBackend,
    OpenAIChatAdapter, OpenAIChatBackend, PreparedCountTokensRequest, PreparedRequest,
    RequestEnvelopeHints, ResponseTransformRequestContext, TransformBackend, TransformContext,
};
use bytes::Bytes;
use futures_util::StreamExt;
use http_body_util::{combinators::BoxBody, BodyExt, Full, StreamBody};
use hyper::body::Frame;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use serde_json::{json, Map, Value};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::hash::{Hash, Hasher};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

mod native_passthrough;
mod stream_decision;
use stream_decision::{OutputDisposition, StreamDecisionState};

pub struct ProxyServer {
    port: u16,
    allow_external_access: bool,
    target_url: String,
    api_key: Option<String>,
    reasoning_mapping: ReasoningEffortMapping,
    custom_injection_prompt: String,
    converter: String,
    codex_model: String,
    codex_model_mapping: CodexModelMapping,
    anthropic_model_mapping: AnthropicModelMapping,
    openai_model_mapping: OpenAIModelMapping,
    openai_max_tokens_mapping: OpenAIMaxTokensMapping,
    gemini_reasoning_effort: GeminiReasoningEffortMapping,
    max_concurrency: u32,
    ignore_probe_requests: bool,
    drop_response_metadata: bool,
    allow_count_tokens_fallback_estimate: bool,
    enable_codex_fast_mode: bool,
    force_stream_for_codex: bool,
    enable_sse_frame_parser: bool,
    enable_stream_heartbeat: bool,
    stream_heartbeat_interval_ms: u64,
    enable_stream_log_sampling: bool,
    stream_log_sample_every_n: u32,
    stream_log_max_chars: usize,
    enable_stream_metrics: bool,
    enable_stream_event_metrics: bool,
    stream_silence_warn_ms: u64,
    stream_silence_error_ms: u64,
    enable_stall_retry: bool,
    stall_timeout_ms: u64,
    stall_retry_max_attempts: u32,
    stall_retry_only_heartbeat_phase: bool,
    enable_empty_completion_retry: bool,
    empty_completion_retry_max_attempts: u32,
    enable_incomplete_stream_retry: bool,
    incomplete_stream_retry_max_attempts: u32,
    enable_sibling_tool_error_retry: bool,
    prefer_codex_v1_path: bool,
    enable_codex_tool_schema_compaction: bool,
    enable_skill_routing_hint: bool,
    enable_stateful_responses_chain: bool,
    load_balancer_runtime: Option<LoadBalancerRuntime>,
    codex_route_config: Option<InitialRouteConfig>,
}

#[derive(Clone)]
struct InitialRouteConfig {
    target_url: String,
    api_key: Option<String>,
    converter: String,
    image_generation_url: String,
    image_generation_api_key: Option<String>,
    strip_image_generation_tool: bool,
}

#[derive(Clone)]
pub struct RuntimeRouteUpdate {
    pub target_url: String,
    pub api_key: Option<String>,
    pub ctx: TransformContext,
    pub load_balancer_runtime: Option<LoadBalancerRuntime>,
    pub image_generation_url: String,
    pub image_generation_api_key: Option<String>,
    pub strip_image_generation_tool: bool,
}

#[derive(Clone)]
pub struct RuntimeConfigUpdate {
    pub target_url: String,
    pub api_key: Option<String>,
    pub ctx: TransformContext,
    pub codex_route: Option<RuntimeRouteUpdate>,
    pub ignore_probe_requests: bool,
    pub drop_response_metadata: bool,
    pub allow_count_tokens_fallback_estimate: bool,
    pub enable_codex_fast_mode: bool,
    pub force_stream_for_codex: bool,
    pub enable_sse_frame_parser: bool,
    pub enable_stream_heartbeat: bool,
    pub stream_heartbeat_interval_ms: u64,
    pub enable_stream_log_sampling: bool,
    pub stream_log_sample_every_n: u32,
    pub stream_log_max_chars: usize,
    pub enable_stream_metrics: bool,
    pub enable_stream_event_metrics: bool,
    pub stream_silence_warn_ms: u64,
    pub stream_silence_error_ms: u64,
    pub enable_stall_retry: bool,
    pub stall_timeout_ms: u64,
    pub stall_retry_max_attempts: u32,
    pub stall_retry_only_heartbeat_phase: bool,
    pub enable_empty_completion_retry: bool,
    pub empty_completion_retry_max_attempts: u32,
    pub enable_incomplete_stream_retry: bool,
    pub incomplete_stream_retry_max_attempts: u32,
    pub enable_sibling_tool_error_retry: bool,
    pub prefer_codex_v1_path: bool,
    pub enable_codex_tool_schema_compaction: bool,
    pub enable_skill_routing_hint: bool,
    pub enable_stateful_responses_chain: bool,
    pub load_balancer_runtime: Option<LoadBalancerRuntime>,
}

#[derive(Clone)]
struct RuntimeRouteState {
    target_url: String,
    api_key: Option<String>,
    ctx: TransformContext,
    load_balancer_runtime: Option<LoadBalancerRuntime>,
    image_generation_url: String,
    image_generation_api_key: Option<String>,
    strip_image_generation_tool: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClientRouteKind {
    Claude,
    Codex,
}

impl RuntimeRouteState {
    fn from_update(
        value: RuntimeRouteUpdate,
        enable_codex_tool_schema_compaction: bool,
        enable_codex_fast_mode: bool,
        enable_skill_routing_hint: bool,
    ) -> Self {
        let mut ctx = value.ctx;
        ctx.enable_codex_tool_schema_compaction = enable_codex_tool_schema_compaction;
        ctx.enable_codex_fast_mode = enable_codex_fast_mode;
        ctx.enable_skill_routing_hint = enable_skill_routing_hint;
        Self {
            target_url: value.target_url,
            api_key: value.api_key,
            ctx,
            load_balancer_runtime: value.load_balancer_runtime,
            image_generation_url: value.image_generation_url,
            image_generation_api_key: value.image_generation_api_key,
            strip_image_generation_tool: value.strip_image_generation_tool,
        }
    }
}

#[derive(Clone)]
struct RuntimeConfigState {
    claude_route: RuntimeRouteState,
    codex_route: RuntimeRouteState,
    ignore_probe_requests: bool,
    drop_response_metadata: bool,
    allow_count_tokens_fallback_estimate: bool,
    enable_codex_fast_mode: bool,
    force_stream_for_codex: bool,
    enable_sse_frame_parser: bool,
    enable_stream_heartbeat: bool,
    stream_heartbeat_interval_ms: u64,
    enable_stream_log_sampling: bool,
    stream_log_sample_every_n: u32,
    stream_log_max_chars: usize,
    enable_stream_metrics: bool,
    enable_stream_event_metrics: bool,
    stream_silence_warn_ms: u64,
    stream_silence_error_ms: u64,
    stall_timeout_ms: u64,
    enable_incomplete_stream_retry: bool,
    incomplete_stream_retry_max_attempts: u32,
    enable_sibling_tool_error_retry: bool,
    prefer_codex_v1_path: bool,
    enable_codex_tool_schema_compaction: bool,
    enable_skill_routing_hint: bool,
    enable_stateful_responses_chain: bool,
}

impl From<RuntimeConfigUpdate> for RuntimeConfigState {
    fn from(value: RuntimeConfigUpdate) -> Self {
        let claude_route = RuntimeRouteState::from_update(
            RuntimeRouteUpdate {
                target_url: value.target_url,
                api_key: value.api_key,
                ctx: value.ctx,
                load_balancer_runtime: value.load_balancer_runtime,
                image_generation_url: String::new(),
                image_generation_api_key: None,
                strip_image_generation_tool: false,
            },
            value.enable_codex_tool_schema_compaction,
            value.enable_codex_fast_mode,
            value.enable_skill_routing_hint,
        );
        let codex_route = value
            .codex_route
            .map(|route| {
                RuntimeRouteState::from_update(
                    route,
                    value.enable_codex_tool_schema_compaction,
                    value.enable_codex_fast_mode,
                    value.enable_skill_routing_hint,
                )
            })
            .unwrap_or_else(|| claude_route.clone());
        Self {
            claude_route,
            codex_route,
            ignore_probe_requests: value.ignore_probe_requests,
            drop_response_metadata: value.drop_response_metadata,
            allow_count_tokens_fallback_estimate: value.allow_count_tokens_fallback_estimate,
            enable_codex_fast_mode: value.enable_codex_fast_mode,
            force_stream_for_codex: value.force_stream_for_codex,
            enable_sse_frame_parser: value.enable_sse_frame_parser,
            enable_stream_heartbeat: value.enable_stream_heartbeat,
            stream_heartbeat_interval_ms: value.stream_heartbeat_interval_ms,
            enable_stream_log_sampling: value.enable_stream_log_sampling,
            stream_log_sample_every_n: value.stream_log_sample_every_n,
            stream_log_max_chars: value.stream_log_max_chars,
            enable_stream_metrics: value.enable_stream_metrics,
            enable_stream_event_metrics: value.enable_stream_event_metrics,
            stream_silence_warn_ms: value.stream_silence_warn_ms,
            stream_silence_error_ms: value.stream_silence_error_ms,
            stall_timeout_ms: value.stall_timeout_ms,
            enable_incomplete_stream_retry: value.enable_incomplete_stream_retry,
            incomplete_stream_retry_max_attempts: value.incomplete_stream_retry_max_attempts,
            enable_sibling_tool_error_retry: value.enable_sibling_tool_error_retry,
            prefer_codex_v1_path: value.prefer_codex_v1_path,
            enable_codex_tool_schema_compaction: value.enable_codex_tool_schema_compaction,
            enable_skill_routing_hint: value.enable_skill_routing_hint,
            enable_stateful_responses_chain: value.enable_stateful_responses_chain,
        }
    }
}

impl RuntimeConfigState {
    fn route_for(&self, kind: ClientRouteKind) -> RuntimeRouteState {
        match kind {
            ClientRouteKind::Claude => self.claude_route.clone(),
            ClientRouteKind::Codex => self.codex_route.clone(),
        }
    }
}

#[derive(Clone)]
pub struct ProxyRuntimeHandle {
    state: Arc<RwLock<RuntimeConfigState>>,
}

impl ProxyRuntimeHandle {
    pub fn apply_update(&self, update: RuntimeConfigUpdate) {
        let next = RuntimeConfigState::from(update);
        match self.state.write() {
            Ok(mut guard) => {
                *guard = next;
            }
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                *guard = next;
            }
        }
    }

    fn snapshot(&self) -> RuntimeConfigState {
        match self.state.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

fn detect_model_family(model: &str) -> Option<&'static str> {
    let lower = model.to_ascii_lowercase();
    if lower.contains("opus") {
        Some("opus")
    } else if lower.contains("sonnet") {
        Some("sonnet")
    } else if lower.contains("haiku") {
        Some("haiku")
    } else {
        None
    }
}

fn build_backend_by_converter(converter: &str) -> Arc<dyn TransformBackend> {
    if converter.eq_ignore_ascii_case("gemini") {
        Arc::new(GeminiBackend)
    } else if converter.eq_ignore_ascii_case("anthropic") {
        Arc::new(AnthropicBackend)
    } else if converter.eq_ignore_ascii_case("openai") {
        Arc::new(OpenAIChatBackend)
    } else {
        Arc::new(CodexBackend)
    }
}

fn backend_label_by_converter(converter: &str) -> &'static str {
    if converter.eq_ignore_ascii_case("gemini") {
        "Gemini API"
    } else if converter.eq_ignore_ascii_case("anthropic") {
        "Anthropic API"
    } else if converter.eq_ignore_ascii_case("openai") {
        "OpenAI API"
    } else {
        "Codex API"
    }
}

fn normalize_client_route_path(normalized_path: &str) -> (ClientRouteKind, String) {
    if normalized_path == "/codex" {
        return (ClientRouteKind::Codex, "/".to_string());
    }

    if let Some(stripped) = normalized_path.strip_prefix("/codex/") {
        return (ClientRouteKind::Codex, format!("/{}", stripped));
    }

    (ClientRouteKind::Claude, normalized_path.to_string())
}

fn is_codex_native_passthrough_path(routed_path: &str) -> bool {
    (routed_path == "/v1" || routed_path.starts_with("/v1/"))
        && routed_path != "/v1/messages"
        && routed_path != "/v1/messages/count_tokens"
}

fn is_image_generation_request(routed_path: &str) -> bool {
    routed_path.contains("/images/")
}

/// Check if a request body contains an image generation model.
/// Codex CLI sends image generation requests via /v1/responses with models like "gpt-image-2",
/// rather than the traditional /v1/images/generations endpoint.
fn is_image_generation_model(body: &[u8]) -> bool {
    if body.is_empty() {
        return false;
    }
    // Only check the "model" field in JSON, not the full body text.
    // A full-body scan would false-positive on requests that merely *mention*
    // image model names inside their instructions/tools payload.
    let body_str = match std::str::from_utf8(body) {
        Ok(s) => s,
        Err(_) => return false,
    };
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body_str) {
        if let Some(model) = v.get("model").and_then(|m| m.as_str()) {
            return model.contains("gpt-image") || model.contains("dall-e");
        }
    }
    false
}

/// Strip all `{"type":"image_generation"}` tools from the request body.
/// Used when the upstream does not support image_generation tool type at all.
fn strip_image_generation_tool_from_body(body: &[u8]) -> Bytes {
    let Ok(body_str) = std::str::from_utf8(body) else {
        return Bytes::from(body.to_vec());
    };
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(body_str) else {
        return Bytes::from(body.to_vec());
    };
    if let Some(tools) = v.get_mut("tools").and_then(|t| t.as_array_mut()) {
        tools.retain(|tool| {
            tool.get("type").and_then(|t| t.as_str()) != Some("image_generation")
        });
    }
    Bytes::from(v.to_string())
}

fn convert_responses_to_images_api(body: &[u8]) -> Bytes {
    let body_str = String::from_utf8_lossy(body);
    let Ok(parsed) = serde_json::from_str::<Value>(&body_str) else {
        return Bytes::from(body.to_vec());
    };

    let model = parsed.get("model").and_then(|m| m.as_str()).unwrap_or("gpt-image-2");

    let prompt = parsed
        .get("input")
        .and_then(|i| {
            if i.is_string() {
                i.as_str().map(|s| s.to_string())
            } else if i.is_array() {
                i.as_array().and_then(|arr| {
                    arr.iter().find_map(|item| {
                        if item.get("type").and_then(|t| t.as_str()) == Some("message") {
                            item.get("content").and_then(|c| {
                                if c.is_string() { Some(c.as_str().unwrap_or("").to_string()) }
                                else if c.is_array() {
                                    c.as_array().and_then(|parts| {
                                        parts.iter().find_map(|p| {
                                            if p.get("type").and_then(|t| t.as_str()) == Some("input_text") {
                                                p.get("text").and_then(|t| t.as_str()).map(|s| s.to_string())
                                            } else { None }
                                        })
                                    })
                                } else { None }
                            })
                        } else { None }
                    })
                })
            } else { None }
        })
        .or_else(|| parsed.get("prompt").and_then(|p| p.as_str().map(|s| s.to_string())))
        .unwrap_or_else(|| "generate an image".to_string());

    let size = parsed.get("size").and_then(|s| s.as_str()).unwrap_or("1024x1024");
    let n = parsed.get("n").and_then(|n| n.as_u64()).unwrap_or(1);

    let images_body = json!({
        "model": model,
        "prompt": prompt,
        "size": size,
        "n": n,
    });

    Bytes::from(images_body.to_string().into_bytes())
}

fn convert_images_api_to_responses_response(images_body: &[u8], model: &str) -> Bytes {
    let body_str = String::from_utf8_lossy(images_body);
    let parsed = serde_json::from_str::<Value>(&body_str).ok();

    let (image_urls, b64_images): (Vec<Value>, Vec<Value>) = if let Some(ref data) = parsed {
        let data_arr = data.get("data").and_then(|d| d.as_array());
        if let Some(arr) = data_arr {
            let urls: Vec<Value> = arr.iter().filter_map(|item| {
                item.get("url").cloned()
            }).collect();
            let b64s: Vec<Value> = arr.iter().filter_map(|item| {
                item.get("b64_json").cloned()
            }).collect();
            (urls, b64s)
        } else {
            (vec![], vec![])
        }
    } else {
        (vec![], vec![])
    };

    let mut content_parts: Vec<Value> = vec![];

    if !image_urls.is_empty() {
        for url in &image_urls {
            content_parts.push(json!({
                "type": "output_text",
                "text": url.as_str().unwrap_or("")
            }));
        }
    }
    if !b64_images.is_empty() {
        for _b64 in &b64_images {
            content_parts.push(json!({
                "type": "output_text",
                "text": "[image generated - base64 data omitted for size]"
            }));
        }
    }

    if content_parts.is_empty() {
        content_parts.push(json!({
            "type": "output_text",
            "text": "Image generation completed but no output was returned."
        }));
    }

    let response = json!({
        "id": format!("resp_img_{}", &chrono::Utc::now().timestamp_millis() % 1_000_000),
        "object": "response",
        "model": model,
        "output": [{
            "type": "message",
            "id": format!("msg_{}", &chrono::Utc::now().timestamp_millis() % 1_000_000),
            "status": "completed",
            "role": "assistant",
            "content": content_parts,
        }],
        "status": "completed",
        "created_at": chrono::Utc::now().timestamp(),
    });

    Bytes::from(response.to_string().into_bytes())
}

/// Wrap a Responses-format JSON payload as SSE events so Codex CLI's streaming
/// reader sees `response.completed` instead of `stream closed before response.completed`.
fn wrap_responses_as_sse(payload: &[u8]) -> Bytes {
    let payload_str = String::from_utf8_lossy(payload);
    let mut sse = String::with_capacity(payload_str.len() + 128);

    // Codex Responses API SSE 格式需要 event 行
    sse.push_str("event: response.completed\n");
    sse.push_str("data: ");
    sse.push_str(&payload_str);
    sse.push_str("\n\n");

    // 结束标记
    sse.push_str("data: [DONE]\n\n");

    Bytes::from(sse.into_bytes())
}

fn resolve_model_for_converter(
    converter: &str,
    input_model: &str,
    reasoning_mapping: &ReasoningEffortMapping,
    codex_model_mapping: &CodexModelMapping,
    anthropic_model_mapping: &AnthropicModelMapping,
    openai_model_mapping: &OpenAIModelMapping,
    gemini_reasoning_effort: &GeminiReasoningEffortMapping,
) -> String {
    if converter.eq_ignore_ascii_case("anthropic") {
        if let Some(family) = detect_model_family(input_model) {
            let model = match family {
                "opus" => anthropic_model_mapping.opus.trim(),
                "sonnet" => anthropic_model_mapping.sonnet.trim(),
                "haiku" => anthropic_model_mapping.haiku.trim(),
                _ => "",
            };
            if !model.is_empty() {
                return model.to_string();
            }
        } else {
            let effort = crate::models::get_reasoning_effort(input_model, reasoning_mapping);
            let model = match effort {
                ReasoningEffort::Xhigh => anthropic_model_mapping.opus.trim(),
                ReasoningEffort::Low => anthropic_model_mapping.haiku.trim(),
                _ => anthropic_model_mapping.sonnet.trim(),
            };
            if !model.is_empty() {
                return model.to_string();
            }
        }
        return input_model.to_string();
    }

    if converter.eq_ignore_ascii_case("openai") {
        if let Some(family) = detect_model_family(input_model) {
            let model = match family {
                "opus" => openai_model_mapping.opus.trim(),
                "sonnet" => openai_model_mapping.sonnet.trim(),
                "haiku" => openai_model_mapping.haiku.trim(),
                _ => "",
            };
            if !model.is_empty() {
                return model.to_string();
            }
        }
        return input_model.to_string();
    }

    if converter.eq_ignore_ascii_case("gemini") {
        let effort = crate::models::get_reasoning_effort(input_model, reasoning_mapping);
        return match effort {
            ReasoningEffort::Xhigh => gemini_reasoning_effort.opus.clone(),
            ReasoningEffort::Low => gemini_reasoning_effort.haiku.clone(),
            _ => gemini_reasoning_effort.sonnet.clone(),
        };
    }

    // Codex 的模型和推理强度独立配置，切换强度不能跨槽位选模型。
    match detect_model_family(input_model) {
        Some("opus") => codex_model_mapping.opus.clone(),
        Some("haiku") => codex_model_mapping.haiku.clone(),
        _ => codex_model_mapping.sonnet.clone(),
    }
}

fn transform_request_with_optional_codex_effort_override(
    converter: &str,
    request_backend: &Arc<dyn TransformBackend>,
    anthropic_body: &AnthropicRequest,
    log_tx: &broadcast::Sender<String>,
    ctx: &TransformContext,
    model_name: &str,
    reasoning_effort_override: Option<ReasoningEffort>,
    effective_stream: bool,
) -> (Value, String) {
    if converter.eq_ignore_ascii_case("codex") {
        if let Some(override_effort) = reasoning_effort_override {
            let mut override_ctx = ctx.clone();
            override_ctx.reasoning_mapping = ReasoningEffortMapping::uniform(override_effort);
            return request_backend.transform_request(
                anthropic_body,
                Some(log_tx),
                &override_ctx,
                effective_stream,
                Some(model_name.to_string()),
            );
        }
    }

    request_backend.transform_request(
        anthropic_body,
        Some(log_tx),
        ctx,
        effective_stream,
        Some(model_name.to_string()),
    )
}

async fn send_prepared_json_request(
    client: &reqwest::Client,
    prepared: &PreparedRequest,
    anthropic_beta: Option<&String>,
) -> Result<reqwest::Response, reqwest::Error> {
    let mut builder = client.post(&prepared.url);
    for (name, value) in &prepared.headers {
        builder = builder.header(name, value);
    }
    builder = builder.body(prepared.body.to_string());
    if let Some(beta) = anthropic_beta {
        builder = builder.header("anthropic-beta", beta);
    }
    builder.send().await
}

fn is_hop_by_hop_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
    )
}

fn should_forward_native_request_header(name: &str) -> bool {
    !is_hop_by_hop_header(name)
        && !name.eq_ignore_ascii_case("authorization")
        && !name.eq_ignore_ascii_case("x-api-key")
}

fn should_forward_native_response_header(name: &str) -> bool {
    !is_hop_by_hop_header(name)
}

fn extract_bearer_token(value: &str) -> Option<String> {
    value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
        .map(|token| token.to_string())
}

fn normalize_log_text(text: &str) -> String {
    text.replace('\n', " ").replace('\r', " ")
}

fn head_chars(text: &str, max_chars: usize) -> String {
    normalize_log_text(text).chars().take(max_chars).collect()
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let normalized = normalize_log_text(text);
    let total = normalized.chars().count();
    if total <= max_chars {
        return normalized;
    }
    let tail: String = normalized.chars().skip(total - max_chars).collect();
    format!("...{}", tail)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }
    let clipped: String = text.chars().take(max_chars).collect();
    format!("{}... (truncated, len={})", clipped, char_count)
}

fn summarize_request_messages(messages: &[Message]) -> String {
    let msg_summaries: Vec<String> = messages
        .iter()
        .map(|message| {
            let content_summary = match &message.content {
                Some(MessageContent::Text(text)) => head_chars(text, 18),
                Some(MessageContent::Blocks(blocks)) => {
                    let mut block_summary = String::new();
                    for block in blocks.iter().take(4) {
                        let token = match block {
                            ContentBlock::Text { text } => head_chars(text, 12),
                            ContentBlock::Thinking { thinking, .. } => {
                                format!("[T:{}]", head_chars(thinking, 10))
                            }
                            ContentBlock::ToolUse { name, .. } => format!("[U:{}]", name),
                            ContentBlock::ToolResult { .. } => "[R]".to_string(),
                            ContentBlock::Image { .. }
                            | ContentBlock::ImageUrl { .. }
                            | ContentBlock::InputImage { .. } => "[I]".to_string(),
                            ContentBlock::Document { .. } => "[D]".to_string(),
                            ContentBlock::OtherValue(_) => "[O]".to_string(),
                        };
                        block_summary.push_str(&token);
                        if block_summary.chars().count() >= 24 {
                            break;
                        }
                    }
                    tail_chars(&block_summary, 24)
                }
                None => "empty".to_string(),
            };

            let role_prefix = message.role.chars().next().unwrap_or('?');
            format!("{}:{}", role_prefix, content_summary)
        })
        .collect();

    tail_chars(&msg_summaries.join(" > "), 80)
}

#[derive(Clone, Copy)]
struct StreamRuntimeOptions {
    #[allow(dead_code)]
    force_stream_for_codex: bool,
    enable_sse_frame_parser: bool,
    enable_stream_heartbeat: bool,
    stream_heartbeat_interval_ms: u64,
    enable_stream_log_sampling: bool,
    stream_log_sample_every_n: u32,
    stream_log_max_chars: usize,
    enable_stream_metrics: bool,
    enable_stream_event_metrics: bool,
    stream_silence_warn_ms: u64,
    stream_silence_error_ms: u64,
    stall_timeout_ms: u64,
    enable_incomplete_stream_retry: bool,
    incomplete_stream_retry_max_attempts: u32,
    enable_sibling_tool_error_retry: bool,
}

impl StreamRuntimeOptions {
    fn from_state(state: &RuntimeConfigState) -> Self {
        Self {
            force_stream_for_codex: state.force_stream_for_codex,
            enable_sse_frame_parser: state.enable_sse_frame_parser,
            enable_stream_heartbeat: state.enable_stream_heartbeat,
            stream_heartbeat_interval_ms: state.stream_heartbeat_interval_ms,
            enable_stream_log_sampling: state.enable_stream_log_sampling,
            stream_log_sample_every_n: state.stream_log_sample_every_n,
            stream_log_max_chars: state.stream_log_max_chars,
            enable_stream_metrics: state.enable_stream_metrics,
            enable_stream_event_metrics: state.enable_stream_event_metrics,
            stream_silence_warn_ms: state.stream_silence_warn_ms,
            stream_silence_error_ms: state.stream_silence_error_ms,
            stall_timeout_ms: state.stall_timeout_ms,
            enable_incomplete_stream_retry: state.enable_incomplete_stream_retry,
            incomplete_stream_retry_max_attempts: state.incomplete_stream_retry_max_attempts,
            enable_sibling_tool_error_retry: state.enable_sibling_tool_error_retry,
        }
    }
}

const STATEFUL_CHAIN_MAX_ENTRIES: usize = 128;
const SKILL_CATALOG_CACHE_MAX_ENTRIES: usize = 128;
const GEMINI_EXPLICIT_CACHE_TTL_SECS: u64 = 3600;
const STATEFUL_CHAIN_HINT_HEADERS: [&str; 6] = [
    "x-codex-proxy-session",
    "x-claude-session-id",
    "x-session-id",
    "session-id",
    "x-conversation-id",
    "conversation-id",
];

#[derive(Clone)]
struct StatefulChainRequestMeta {
    chain_key: String,
    endpoint_key: String,
    full_input: Vec<Value>,
    static_prefix_summary: Option<String>,
    static_prefix_same_as_prior: Option<bool>,
    non_input_fingerprint: Option<String>,
}

#[derive(Clone)]
struct StatefulChainEntry {
    response_id: String,
    endpoint_key: String,
    full_input: Vec<Value>,
    output_items: Vec<Value>,
    static_prefix_summary: Option<String>,
    non_input_fingerprint: Option<String>,
    turn_state: Option<String>,
    updated_at: Instant,
}

#[derive(Clone)]
struct GeminiExplicitCacheEntry {
    cache_name: String,
    prefix_fingerprint: String,
    expires_at: Instant,
}

type StatefulChainStore = Arc<Mutex<HashMap<String, StatefulChainEntry>>>;
type StatefulChainUnsupportedEndpointStore = Arc<Mutex<HashSet<String>>>;
type GeminiExplicitCacheStore = Arc<Mutex<HashMap<String, GeminiExplicitCacheEntry>>>;
type GeminiExplicitCacheUnsupportedEndpointStore = Arc<Mutex<HashSet<String>>>;
type CodexV1UnsupportedEndpointStore = Arc<Mutex<HashSet<String>>>;
type CodexFastUnsupportedEndpointStore = Arc<Mutex<HashSet<String>>>;
type SkillCatalogReminderStore = Arc<Mutex<HashMap<String, SkillCatalogCacheEntry>>>;

#[derive(Clone)]
struct SkillCatalogCacheEntry {
    reminder_text: String,
    updated_at: Instant,
}

fn is_stateful_endpoint_previous_response_id_unsupported(
    unsupported_store: &StatefulChainUnsupportedEndpointStore,
    endpoint_key: &str,
) -> bool {
    match unsupported_store.lock() {
        Ok(guard) => guard.contains(endpoint_key),
        Err(poisoned) => poisoned.into_inner().contains(endpoint_key),
    }
}

fn mark_stateful_endpoint_previous_response_id_unsupported(
    unsupported_store: &StatefulChainUnsupportedEndpointStore,
    endpoint_key: &str,
) {
    match unsupported_store.lock() {
        Ok(mut guard) => {
            guard.insert(endpoint_key.to_string());
        }
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            guard.insert(endpoint_key.to_string());
        }
    }
}

fn is_previous_response_id_unsupported_error(status: u16, error_text: &str) -> bool {
    if status != StatusCode::BAD_REQUEST.as_u16() {
        return false;
    }
    let normalized = error_text.to_ascii_lowercase();
    normalized.contains("previous_response_id")
        && (normalized.contains("unsupported parameter")
            || normalized.contains("unknown parameter")
            || normalized.contains("additional properties are not allowed"))
}

fn hash_to_u64(parts: &[&str]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for part in parts {
        part.hash(&mut hasher);
    }
    hasher.finish()
}

fn strip_stateful_output_metadata(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut cleaned = Map::new();
            for (key, val) in map {
                if matches!(
                    key.as_str(),
                    "id" | "status" | "created_at" | "completed_at"
                ) {
                    continue;
                }
                cleaned.insert(key.clone(), strip_stateful_output_metadata(val));
            }
            Value::Object(cleaned)
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(strip_stateful_output_metadata).collect())
        }
        _ => value.clone(),
    }
}

fn is_replayable_stateful_output_item(item: &Value) -> bool {
    match item.get("type").and_then(|value| value.as_str()) {
        Some("message") | Some("function_call") => true,
        Some("reasoning") | Some("reasoning_summary") => false,
        Some(_) | None => false,
    }
}

fn extract_stateful_chain_output_items(snapshot: &Value) -> Vec<Value> {
    snapshot
        .get("output")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter(|item| is_replayable_stateful_output_item(item))
                .map(strip_stateful_output_metadata)
                .collect()
        })
        .unwrap_or_default()
}

fn canonical_json_string(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut sorted: Vec<_> = map.iter().collect();
            sorted.sort_by_key(|(k, _)| *k);
            let pairs: Vec<String> = sorted
                .iter()
                .map(|(k, v)| format!("\"{}\":{}", k, canonical_json_string(v)))
                .collect();
            format!("{{{}}}", pairs.join(","))
        }
        Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(canonical_json_string).collect();
            format!("[{}]", items.join(","))
        }
        Value::String(s) => format!("\"{}\"", s),
        _ => value.to_string(),
    }
}

fn normalize_non_input_instructions(value: &Value) -> Value {
    let Some(text) = value.as_str() else {
        return value.clone();
    };

    let normalized = text.replace('\r', "");
    let mut lines = normalized.lines();
    let first_line = lines.next().unwrap_or_default();
    if !first_line
        .trim_start()
        .starts_with("x-anthropic-billing-header:")
    {
        return Value::String(normalized);
    }

    let remaining = lines.collect::<Vec<_>>().join("\n");
    Value::String(remaining)
}

fn normalize_non_input_fingerprint_value(key: &str, value: &Value) -> Value {
    match key {
        "instructions" => normalize_non_input_instructions(value),
        _ => value.clone(),
    }
}

fn compute_non_input_fingerprint(body: &Value) -> Option<String> {
    let obj = body.as_object()?;
    let keys_to_check = [
        "model",
        "instructions",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "reasoning",
        "store",
        "stream",
        "include",
        "prompt_cache_key",
    ];

    let mut fingerprint_parts: Vec<(&str, String)> = Vec::new();
    for key in keys_to_check {
        if let Some(value) = obj.get(key) {
            let normalized = normalize_non_input_fingerprint_value(key, value);
            fingerprint_parts.push((key, canonical_json_string(&normalized)));
        }
    }

    if fingerprint_parts.is_empty() {
        return None;
    }

    let combined = fingerprint_parts
        .iter()
        .map(|(k, v)| format!("{}:{}", k, v))
        .collect::<Vec<_>>()
        .join("|");

    Some(format!("{:016x}", hash_to_u64(&[&combined])))
}

fn build_stateful_endpoint_key(
    converter: &str,
    target_url: &str,
    model: &str,
    api_key: &str,
) -> String {
    let fingerprint = hash_to_u64(&[converter, target_url, model, api_key]);
    format!("{}:{:016x}", converter.to_ascii_lowercase(), fingerprint)
}

fn build_codex_v1_endpoint_key(converter: &str, target_url: &str, api_key: &str) -> String {
    let fingerprint = hash_to_u64(&[converter, target_url, api_key]);
    format!("{}:{:016x}", converter.to_ascii_lowercase(), fingerprint)
}

fn build_gemini_explicit_cache_key(
    endpoint_key: &str,
    request_hints: &RequestEnvelopeHints,
    route_model: &str,
    prefix_fingerprint: &str,
) -> String {
    let scope = request_hints
        .session_hint
        .as_deref()
        .or(request_hints.request_cwd.as_deref())
        .unwrap_or("default");
    let fingerprint = hash_to_u64(&[endpoint_key, scope, route_model, prefix_fingerprint]);
    format!("gemini:{:016x}", fingerprint)
}

fn is_gemini_explicit_cache_endpoint_unsupported(
    unsupported_store: &GeminiExplicitCacheUnsupportedEndpointStore,
    endpoint_key: &str,
) -> bool {
    match unsupported_store.lock() {
        Ok(guard) => guard.contains(endpoint_key),
        Err(poisoned) => poisoned.into_inner().contains(endpoint_key),
    }
}

fn mark_gemini_explicit_cache_endpoint_unsupported(
    unsupported_store: &GeminiExplicitCacheUnsupportedEndpointStore,
    endpoint_key: &str,
) {
    match unsupported_store.lock() {
        Ok(mut guard) => {
            guard.insert(endpoint_key.to_string());
        }
        Err(poisoned) => {
            poisoned.into_inner().insert(endpoint_key.to_string());
        }
    }
}

fn get_gemini_explicit_cache_entry(
    cache_store: &GeminiExplicitCacheStore,
    cache_key: &str,
) -> Option<GeminiExplicitCacheEntry> {
    let now = Instant::now();
    match cache_store.lock() {
        Ok(mut guard) => {
            if let Some(entry) = guard.get(cache_key) {
                if entry.expires_at > now {
                    return Some(entry.clone());
                }
            }
            guard.remove(cache_key);
            None
        }
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            if let Some(entry) = guard.get(cache_key) {
                if entry.expires_at > now {
                    return Some(entry.clone());
                }
            }
            guard.remove(cache_key);
            None
        }
    }
}

fn upsert_gemini_explicit_cache_entry(
    cache_store: &GeminiExplicitCacheStore,
    cache_key: &str,
    cache_name: &str,
    prefix_fingerprint: &str,
) {
    let entry = GeminiExplicitCacheEntry {
        cache_name: cache_name.to_string(),
        prefix_fingerprint: prefix_fingerprint.to_string(),
        expires_at: Instant::now() + Duration::from_secs(GEMINI_EXPLICIT_CACHE_TTL_SECS),
    };
    match cache_store.lock() {
        Ok(mut guard) => {
            guard.insert(cache_key.to_string(), entry);
        }
        Err(poisoned) => {
            poisoned.into_inner().insert(cache_key.to_string(), entry);
        }
    }
}

fn should_mark_gemini_cached_contents_unsupported(status: u16, error_text: &str) -> bool {
    let normalized = error_text.to_ascii_lowercase();
    matches!(status, 404 | 405 | 501)
        || normalized.contains("unimplemented")
        || normalized.contains("not implemented")
        || (normalized.contains("cachedcontents")
            && (normalized.contains("unknown")
                || normalized.contains("unsupported")
                || normalized.contains("not found")))
}

fn extract_gemini_cached_content_name(value: &Value) -> Option<String> {
    value
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
        .or_else(|| {
            value
                .get("cachedContent")
                .and_then(|cached| cached.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| value.to_string())
        })
}

async fn prepare_gemini_explicit_cache(
    http_client: &reqwest::Client,
    request_id: &str,
    request_hints: &RequestEnvelopeHints,
    resolved_target_url: &str,
    api_key: &str,
    route_model: &str,
    upstream_body: &mut Value,
    cache_store: &GeminiExplicitCacheStore,
    unsupported_store: &GeminiExplicitCacheUnsupportedEndpointStore,
    log_tx: &broadcast::Sender<String>,
) {
    if request_hints.request_kind != crate::transform::ClaudeCodeRequestKind::ConversationTurn {
        return;
    }

    let Some(plan) = build_gemini_explicit_cache_plan(upstream_body) else {
        return;
    };
    let endpoint_key =
        build_stateful_endpoint_key("gemini", resolved_target_url, route_model, api_key);
    if is_gemini_explicit_cache_endpoint_unsupported(unsupported_store, &endpoint_key) {
        let _ = log_tx.send(format!(
            "[GeminiCache] #{} mode=skip reason=endpoint_unsupported endpoint={}",
            request_id,
            tail_chars(&endpoint_key, 20)
        ));
        return;
    }

    let cache_key = build_gemini_explicit_cache_key(
        &endpoint_key,
        request_hints,
        route_model,
        &plan.prefix_fingerprint,
    );
    if let Some(entry) = get_gemini_explicit_cache_entry(cache_store, &cache_key) {
        let mut request_body = plan.request_body;
        request_body["cachedContent"] = json!(entry.cache_name.clone());
        *upstream_body = request_body;
        let _ = log_tx.send(format!(
            "[GeminiCache] #{} mode=hit endpoint={} cache={} fingerprint_match={}",
            request_id,
            tail_chars(&endpoint_key, 20),
            tail_chars(&entry.cache_name, 36),
            entry.prefix_fingerprint == plan.prefix_fingerprint
        ));
        return;
    }

    let create_request = GeminiAdapter.prepare_cached_contents_request(
        resolved_target_url,
        api_key,
        plan.create_body,
    );
    match send_prepared_json_request(http_client, &create_request, None).await {
        Ok(response) if response.status().is_success() => match response.text().await {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(value) => {
                    if let Some(cache_name) = extract_gemini_cached_content_name(&value) {
                        upsert_gemini_explicit_cache_entry(
                            cache_store,
                            &cache_key,
                            &cache_name,
                            &plan.prefix_fingerprint,
                        );
                        let mut request_body = plan.request_body;
                        request_body["cachedContent"] = json!(cache_name.clone());
                        *upstream_body = request_body;
                        let _ = log_tx.send(format!(
                            "[GeminiCache] #{} mode=create endpoint={} cache={} ttl={}s",
                            request_id,
                            tail_chars(&endpoint_key, 20),
                            tail_chars(&cache_name, 36),
                            GEMINI_EXPLICIT_CACHE_TTL_SECS
                        ));
                    } else {
                        let _ = log_tx.send(format!(
                            "[GeminiCache] #{} mode=skip reason=missing_cache_name endpoint={}",
                            request_id,
                            tail_chars(&endpoint_key, 20)
                        ));
                    }
                }
                Err(error) => {
                    let _ = log_tx.send(format!(
                        "[GeminiCache] #{} mode=skip reason=parse_error endpoint={} error={}",
                        request_id,
                        tail_chars(&endpoint_key, 20),
                        error
                    ));
                }
            },
            Err(error) => {
                let _ = log_tx.send(format!(
                    "[GeminiCache] #{} mode=skip reason=read_error endpoint={} error={}",
                    request_id,
                    tail_chars(&endpoint_key, 20),
                    error
                ));
            }
        },
        Ok(response) => {
            let status = response.status().as_u16();
            let error_text = response.text().await.unwrap_or_default();
            if should_mark_gemini_cached_contents_unsupported(status, &error_text) {
                mark_gemini_explicit_cache_endpoint_unsupported(unsupported_store, &endpoint_key);
                let _ = log_tx.send(format!(
                    "[GeminiCache] #{} mode=skip reason=endpoint_unsupported endpoint={} status={}",
                    request_id,
                    tail_chars(&endpoint_key, 20),
                    status
                ));
            } else {
                let _ = log_tx.send(format!(
                    "[GeminiCache] #{} mode=skip reason=create_failed endpoint={} status={} error={}",
                    request_id,
                    tail_chars(&endpoint_key, 20),
                    status,
                    head_chars(&error_text, 120)
                ));
            }
        }
        Err(error) => {
            let _ = log_tx.send(format!(
                "[GeminiCache] #{} mode=skip reason=request_error endpoint={} error={}",
                request_id,
                tail_chars(&endpoint_key, 20),
                error
            ));
        }
    }
}

fn is_codex_v1_endpoint_unsupported(
    unsupported_store: &CodexV1UnsupportedEndpointStore,
    endpoint_key: &str,
) -> bool {
    match unsupported_store.lock() {
        Ok(guard) => guard.contains(endpoint_key),
        Err(poisoned) => poisoned.into_inner().contains(endpoint_key),
    }
}

fn mark_codex_v1_endpoint_unsupported(
    unsupported_store: &CodexV1UnsupportedEndpointStore,
    endpoint_key: &str,
) {
    match unsupported_store.lock() {
        Ok(mut guard) => {
            guard.insert(endpoint_key.to_string());
        }
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            guard.insert(endpoint_key.to_string());
        }
    }
}

fn is_codex_fast_endpoint_unsupported(
    unsupported_store: &CodexFastUnsupportedEndpointStore,
    endpoint_key: &str,
) -> bool {
    match unsupported_store.lock() {
        Ok(guard) => guard.contains(endpoint_key),
        Err(poisoned) => poisoned.into_inner().contains(endpoint_key),
    }
}

fn mark_codex_fast_endpoint_unsupported(
    unsupported_store: &CodexFastUnsupportedEndpointStore,
    endpoint_key: &str,
) {
    match unsupported_store.lock() {
        Ok(mut guard) => {
            guard.insert(endpoint_key.to_string());
        }
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            guard.insert(endpoint_key.to_string());
        }
    }
}

fn extract_stateful_chain_hint(req: &Request<hyper::body::Incoming>) -> Option<String> {
    for name in STATEFUL_CHAIN_HINT_HEADERS {
        if let Some(value) = req.headers().get(name).and_then(|v| v.to_str().ok()) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}
fn extract_session_hint_from_user_id(user_id: &str) -> Option<String> {
    let trimmed = user_id.trim();
    if trimmed.starts_with('{') {
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            if let Some(session_id) = value
                .get("session_id")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return Some(session_id.to_string());
            }
            if let Some(conversation_id) = value
                .get("conversation_id")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return Some(conversation_id.to_string());
            }
        }
    }

    let lower = user_id.to_ascii_lowercase();
    if let Some(idx) = lower.find("session_") {
        let tail = &user_id[idx + "session_".len()..];
        let token = tail
            .split(|ch: char| ch.is_whitespace() || ch == ';' || ch == ',' || ch == '"')
            .next()
            .unwrap_or("");
        if !token.is_empty() {
            return Some(token.to_string());
        }
    }
    None
}

fn extract_stateful_chain_hint_from_request(request: &AnthropicRequest) -> Option<String> {
    let metadata = request.metadata.as_ref()?;
    let read_str = |key: &str| {
        metadata
            .get(key)
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| value.to_string())
    };
    if let Some(value) = read_str("session_id") {
        return Some(value);
    }
    if let Some(value) = read_str("conversation_id") {
        return Some(value);
    }
    if let Some(user_id) = metadata.get("user_id").and_then(|value| value.as_str()) {
        return extract_session_hint_from_user_id(user_id);
    }
    None
}
struct StatefulChainHintInfo {
    value: Option<String>,
    source: &'static str,
}

fn resolve_stateful_chain_hint_info(
    header_hint: Option<String>,
    request: &AnthropicRequest,
) -> StatefulChainHintInfo {
    let header_hint = header_hint.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    });
    if let Some(value) = header_hint {
        return StatefulChainHintInfo {
            value: Some(value),
            source: "header",
        };
    }
    if let Some(value) = extract_stateful_chain_hint_from_request(request) {
        return StatefulChainHintInfo {
            value: Some(value),
            source: "metadata",
        };
    }
    StatefulChainHintInfo {
        value: None,
        source: "none",
    }
}

fn build_message_prefix_signature(request: &AnthropicRequest) -> String {
    request
        .messages
        .iter()
        .take(4)
        .map(|message| {
            let preview = extract_message_text(message).unwrap_or_default();
            let normalized_preview = normalize_stateful_prefix_preview(&preview);
            let compact_preview: String = normalized_preview.chars().take(80).collect();
            format!(
                "{}:{}",
                message.role.to_ascii_lowercase(),
                compact_preview.replace('\n', " ").replace('\r', " ")
            )
        })
        .collect::<Vec<_>>()
        .join("|")
}

fn normalize_stateful_prefix_preview(preview: &str) -> String {
    let normalized = preview.replace('\r', "").replace('\n', " ");
    let lower = normalized.to_ascii_lowercase();

    if lower.contains("<system-reminder>") && lower.contains("sessionstart") {
        return "<system-reminder>:sessionstart".to_string();
    }
    if lower.contains("<system-reminder>") && lower.contains("plan mode is active") {
        return "<system-reminder>:plan-mode-active".to_string();
    }

    normalized
}

fn derive_stateful_chain_key(
    hint: Option<&str>,
    request_kind: crate::transform::ClaudeCodeRequestKind,
    converter: &str,
    model: &str,
    request: &AnthropicRequest,
) -> String {
    if let Some(hint_value) = hint {
        let normalized = hint_value.trim().to_ascii_lowercase();
        if !normalized.is_empty() {
            return format!(
                "hint:{}:{}:{}",
                converter.to_ascii_lowercase(),
                request_kind.as_str(),
                normalized
            );
        }
    }

    let system_text = request
        .system
        .as_ref()
        .map(|s| s.to_string())
        .unwrap_or_default();
    let prefix_signature = build_message_prefix_signature(request);
    let kind = request_kind.as_str();
    let fingerprint = hash_to_u64(&[converter, kind, model, &system_text, &prefix_signature]);
    format!(
        "fallback:{}:{}:{:016x}",
        converter.to_ascii_lowercase(),
        kind,
        fingerprint
    )
}

fn derive_skill_catalog_cache_key(hint: Option<&str>, request: &AnthropicRequest) -> String {
    if let Some(hint_value) = hint {
        let normalized = hint_value.trim().to_ascii_lowercase();
        if !normalized.is_empty() {
            return format!("hint:{}", normalized);
        }
    }

    let model = request.model.as_deref().unwrap_or_default();
    let system_text = request
        .system
        .as_ref()
        .map(|s| s.to_string())
        .unwrap_or_default();
    let fingerprint = hash_to_u64(&[model, &system_text]);
    format!("fallback:{:016x}", fingerprint)
}

fn extract_skill_catalog_reminder_blocks(text: &str) -> Vec<String> {
    const START: &str = "<system-reminder>";
    const END: &str = "</system-reminder>";
    const SKILL_MARKERS: [&str; 4] = [
        "the following skills are available",
        "skills are available for use with the skill tool",
        "skills available in this session",
        "### available skills",
    ];

    let mut out = Vec::new();
    let mut remaining = text;

    loop {
        let Some(start_idx) = remaining.find(START) else {
            break;
        };
        let after_start = &remaining[start_idx + START.len()..];
        let Some(end_rel) = after_start.find(END) else {
            break;
        };

        let block_inner = &after_start[..end_rel];
        let block_lower = block_inner.to_ascii_lowercase();
        if SKILL_MARKERS
            .iter()
            .any(|marker| block_lower.contains(marker))
        {
            out.push(format!("{}{}{}", START, block_inner, END));
        }

        remaining = &after_start[end_rel + END.len()..];
    }

    out
}

fn collect_skill_catalog_reminder_blocks(request: &AnthropicRequest) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut seen = HashSet::new();

    if let Some(system) = request.system.as_ref() {
        for block in extract_skill_catalog_reminder_blocks(&system.to_string()) {
            if seen.insert(block.clone()) {
                blocks.push(block);
            }
        }
    }

    for message in &request.messages {
        if let Some(text) = extract_message_text(message) {
            for block in extract_skill_catalog_reminder_blocks(&text) {
                if seen.insert(block.clone()) {
                    blocks.push(block);
                }
            }
        }
    }

    blocks
}

fn get_cached_skill_catalog_reminder(
    reminder_store: &SkillCatalogReminderStore,
    cache_key: &str,
) -> Option<String> {
    match reminder_store.lock() {
        Ok(guard) => guard
            .get(cache_key)
            .map(|entry| entry.reminder_text.clone()),
        Err(poisoned) => poisoned
            .into_inner()
            .get(cache_key)
            .map(|entry| entry.reminder_text.clone()),
    }
}

fn upsert_skill_catalog_reminder(
    reminder_store: &SkillCatalogReminderStore,
    cache_key: &str,
    reminder_blocks: &[String],
) {
    if reminder_blocks.is_empty() {
        return;
    }

    let mut dedup = HashSet::new();
    let merged = reminder_blocks
        .iter()
        .filter(|block| dedup.insert((*block).clone()))
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n");

    if merged.trim().is_empty() {
        return;
    }

    let mut guard = match reminder_store.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };

    if guard.len() >= SKILL_CATALOG_CACHE_MAX_ENTRIES && !guard.contains_key(cache_key) {
        if let Some((oldest_key, _)) = guard
            .iter()
            .min_by_key(|(_, entry)| entry.updated_at)
            .map(|(key, entry)| (key.clone(), entry.updated_at))
        {
            guard.remove(&oldest_key);
        }
    }

    guard.insert(
        cache_key.to_string(),
        SkillCatalogCacheEntry {
            reminder_text: merged,
            updated_at: Instant::now(),
        },
    );
}

fn request_mentions_skill_tool(request: &AnthropicRequest) -> bool {
    if !collect_skill_catalog_reminder_blocks(request).is_empty() {
        return true;
    }

    for message in &request.messages {
        if let Some(text) = extract_message_text(message) {
            let lower = text.to_ascii_lowercase();
            if lower.contains("/skill") || lower.contains("$skill") {
                return true;
            }
            if lower.contains("skills are available")
                || lower.contains("available skills")
                || lower.contains("skill tool")
            {
                return true;
            }
        }
    }

    false
}

fn ensure_skill_catalog_context_for_codex(
    request: &mut AnthropicRequest,
    reminder_store: &SkillCatalogReminderStore,
    cache_key: &str,
    request_id: &str,
    log_tx: &broadcast::Sender<String>,
    logger: &Option<Arc<AppLogger>>,
) {
    if !request_mentions_skill_tool(request) {
        emit_stream_diag(
            log_tx,
            logger,
            format!(
                "[SkillCatalogCache] #{} skipped=true reason=no_skill_hint",
                request_id
            ),
        );
        return;
    }

    let current_blocks = collect_skill_catalog_reminder_blocks(request);
    if !current_blocks.is_empty() {
        upsert_skill_catalog_reminder(reminder_store, cache_key, &current_blocks);
        emit_stream_diag(
            log_tx,
            logger,
            format!(
                "[SkillCatalogCache] #{} observed={} action=refresh",
                request_id,
                current_blocks.len()
            ),
        );
        return;
    }

    let Some(cached_text) = get_cached_skill_catalog_reminder(reminder_store, cache_key) else {
        emit_stream_diag(
            log_tx,
            logger,
            format!(
                "[SkillCatalogCache] #{} observed=0 action=miss key={}",
                request_id,
                tail_chars(cache_key, 24)
            ),
        );
        return;
    };

    request.messages.insert(
        0,
        Message {
            role: "user".to_string(),
            content: Some(MessageContent::Text(cached_text)),
        },
    );

    emit_stream_diag(
        log_tx,
        logger,
        format!(
            "[SkillCatalogCache] #{} observed=0 action=injected",
            request_id
        ),
    );
}

fn common_prefix_len(a: &[Value], b: &[Value]) -> usize {
    let mut len = 0usize;
    for (lhs, rhs) in a.iter().zip(b.iter()) {
        if lhs == rhs {
            len += 1;
        } else {
            break;
        }
    }
    len
}

fn is_stateful_replay_input_item(item: &Value) -> bool {
    if item.get("role").and_then(|value| value.as_str()) == Some("assistant") {
        return true;
    }

    item.get("type").and_then(|value| value.as_str()) == Some("function_call")
}

fn trim_leading_stateful_replay_items(items: &[Value]) -> (Vec<Value>, usize) {
    let tool_result_call_ids = collect_function_call_output_call_ids(items)
        .into_iter()
        .collect::<HashSet<_>>();
    let mut trimmed = 0usize;

    for item in items {
        if !is_stateful_replay_input_item(item) {
            break;
        }

        if item.get("role").and_then(|value| value.as_str()) == Some("assistant") {
            trimmed += 1;
            continue;
        }

        if item.get("type").and_then(|value| value.as_str()) == Some("function_call") {
            let call_id = item.get("call_id").and_then(|value| value.as_str());
            if call_id.is_some_and(|call_id| tool_result_call_ids.contains(call_id)) {
                break;
            }
            trimmed += 1;
            continue;
        }

        break;
    }

    (items[trimmed..].to_vec(), trimmed)
}

fn collect_function_call_output_call_ids(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .filter(|item| {
            item.get("type").and_then(|value| value.as_str()) == Some("function_call_output")
        })
        .filter_map(|item| item.get("call_id").and_then(|value| value.as_str()))
        .filter(|call_id| !call_id.trim().is_empty())
        .map(|call_id| call_id.to_string())
        .collect()
}

fn output_items_contain_function_call_call_ids(
    output_items: &[Value],
    call_ids: &[String],
) -> bool {
    if call_ids.is_empty() {
        return true;
    }

    let available_call_ids = output_items
        .iter()
        .filter(|item| item.get("type").and_then(|value| value.as_str()) == Some("function_call"))
        .filter_map(|item| item.get("call_id").and_then(|value| value.as_str()))
        .collect::<HashSet<_>>();

    call_ids
        .iter()
        .all(|call_id| available_call_ids.contains(call_id.as_str()))
}

fn derive_static_prefix_summary_from_upstream_body(body: &Value) -> Option<String> {
    body.get("prompt_cache_key")
        .and_then(|value| value.as_str())
        .map(|value| value.to_string())
}

fn format_optional_bool_for_log(value: Option<bool>) -> String {
    value
        .map(|flag| flag.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn log_instruction_footprint(
    log_tx: &broadcast::Sender<String>,
    request_id: &str,
    body: &Value,
    stateful_chain_mode: &str,
) {
    let instructions_chars = body
        .get("instructions")
        .and_then(|value| value.as_str())
        .map(|value| value.chars().count())
        .unwrap_or(0);
    let input_items = body
        .get("input")
        .and_then(|value| value.as_array())
        .map(|items| items.len())
        .unwrap_or(0);
    let prompt_cache_key_tail = body
        .get("prompt_cache_key")
        .and_then(|value| value.as_str())
        .map(|value| tail_chars(value, 32))
        .unwrap_or_else(|| "-".to_string());
    let previous_response_id = body
        .get("previous_response_id")
        .and_then(|value| value.as_str())
        .map(|value| tail_chars(value, 20))
        .unwrap_or_else(|| "-".to_string());

    let _ = log_tx.send(format!(
        "[InstructionFootprint] #{} instructions_chars={} input_items={} stateful_chain_mode={} prompt_cache_key={} previous_response_id={}",
        request_id,
        instructions_chars,
        input_items,
        stateful_chain_mode,
        prompt_cache_key_tail,
        previous_response_id
    ));
}

#[cfg(test)]
fn prepare_stateful_chain_request(
    body: &mut Value,
    chain_store: &StatefulChainStore,
    unsupported_endpoints: &StatefulChainUnsupportedEndpointStore,
    request_hints: &RequestEnvelopeHints,
    chain_key: &str,
    endpoint_key: &str,
    request_id: &str,
    log_tx: &broadcast::Sender<String>,
    logger: &Option<Arc<AppLogger>>,
) -> Option<(StatefulChainRequestMeta, Option<String>)> {
    prepare_stateful_chain_request_with_policy(
        body,
        chain_store,
        unsupported_endpoints,
        request_hints,
        chain_key,
        endpoint_key,
        request_id,
        log_tx,
        logger,
        false,
    )
}

fn prepare_stateful_chain_request_with_policy(
    body: &mut Value,
    chain_store: &StatefulChainStore,
    unsupported_endpoints: &StatefulChainUnsupportedEndpointStore,
    request_hints: &RequestEnvelopeHints,
    chain_key: &str,
    endpoint_key: &str,
    request_id: &str,
    log_tx: &broadcast::Sender<String>,
    logger: &Option<Arc<AppLogger>>,
    force_full_replay: bool,
) -> Option<(StatefulChainRequestMeta, Option<String>)> {
    let static_prefix_summary = derive_static_prefix_summary_from_upstream_body(body);
    let current_non_input_fingerprint = compute_non_input_fingerprint(body);
    let obj = body.as_object_mut()?;
    let full_input = obj.get("input").and_then(|v| v.as_array()).cloned()?;
    obj.insert("store".to_string(), json!(true));

    if request_hints.request_kind == crate::transform::ClaudeCodeRequestKind::SessionTitle {
        emit_stream_diag(
            log_tx,
            logger,
            format!(
                "[StatefulChain] #{} previous_response_id_skipped reason=request_kind_session_title",
                request_id
            ),
        );
        return Some((
            StatefulChainRequestMeta {
                chain_key: chain_key.to_string(),
                endpoint_key: endpoint_key.to_string(),
                full_input,
                static_prefix_summary,
                static_prefix_same_as_prior: None,
                non_input_fingerprint: current_non_input_fingerprint,
            },
            None,
        ));
    }

    if force_full_replay {
        emit_stream_diag(
            log_tx,
            logger,
            format!(
                "[StatefulChain] #{} previous_response_id_skipped reason=rewritten_history_requires_full_replay",
                request_id
            ),
        );
        return Some((
            StatefulChainRequestMeta {
                chain_key: chain_key.to_string(),
                endpoint_key: endpoint_key.to_string(),
                full_input,
                static_prefix_summary,
                static_prefix_same_as_prior: None,
                non_input_fingerprint: current_non_input_fingerprint,
            },
            None,
        ));
    }

    if is_stateful_endpoint_previous_response_id_unsupported(unsupported_endpoints, endpoint_key) {
        emit_stream_diag(
            log_tx,
            logger,
            format!(
                "[StatefulChain] #{} previous_response_id_skipped reason=endpoint_unsupported static_prefix_same_as_prior=unknown",
                request_id
            ),
        );
        return Some((
            StatefulChainRequestMeta {
                chain_key: chain_key.to_string(),
                endpoint_key: endpoint_key.to_string(),
                full_input,
                static_prefix_summary,
                static_prefix_same_as_prior: None,
                non_input_fingerprint: current_non_input_fingerprint,
            },
            None,
        ));
    }

    let existing_entry = match chain_store.lock() {
        Ok(guard) => guard.get(chain_key).cloned(),
        Err(poisoned) => poisoned.into_inner().get(chain_key).cloned(),
    };

    let static_prefix_same_as_prior = existing_entry
        .as_ref()
        .and_then(|entry| entry.static_prefix_summary.as_ref())
        .zip(static_prefix_summary.as_ref())
        .map(|(previous, current)| previous == current);

    emit_stream_diag(
        log_tx,
        logger,
        format!(
            "[StatefulChain] #{} static_prefix_same_as_prior={}",
            request_id,
            format_optional_bool_for_log(static_prefix_same_as_prior)
        ),
    );

    let mut turn_state_to_inject: Option<String> = None;

    if let Some(entry) = existing_entry {
        if entry.endpoint_key != endpoint_key {
            emit_stream_diag(
                log_tx,
                logger,
                format!(
                    "[StatefulChain] #{} previous_response_id_skipped reason=endpoint_changed",
                    request_id
                ),
            );
        } else {
            // 非 input 字段一致性校验
            let non_input_matches = entry
                .non_input_fingerprint
                .as_ref()
                .zip(current_non_input_fingerprint.as_ref())
                .map(|(prev, curr)| prev == curr)
                .unwrap_or(true); // 兼容旧数据，无指纹时允许通过

            if !non_input_matches {
                emit_stream_diag(
                    log_tx,
                    logger,
                    format!(
                        "[StatefulChain] #{} previous_response_id_skipped reason=non_input_fields_changed",
                        request_id
                    ),
                );
            } else {
                let baseline_len = entry.full_input.len();
                let prefix_len = common_prefix_len(&entry.full_input, &full_input);
                if prefix_len == baseline_len {
                    let candidate_suffix = &full_input[prefix_len..];
                    let (incremental_input, replay_trimmed_items) =
                        trim_leading_stateful_replay_items(candidate_suffix);
                    let tool_result_call_ids =
                        collect_function_call_output_call_ids(&incremental_input);
                    let tool_result_chain_supported = output_items_contain_function_call_call_ids(
                        &entry.output_items,
                        &tool_result_call_ids,
                    );
                    if !tool_result_chain_supported {
                        emit_stream_diag(
                            log_tx,
                            logger,
                            format!(
                                "[StatefulChain] #{} previous_response_id_skipped reason=tool_result_call_id_not_found tool_result_count={} stored_output_items={}",
                                request_id,
                                tool_result_call_ids.len(),
                                entry.output_items.len()
                            ),
                        );
                    } else if !incremental_input.is_empty() {
                        obj.insert("input".to_string(), Value::Array(incremental_input.clone()));
                        obj.insert(
                            "previous_response_id".to_string(),
                            json!(entry.response_id.clone()),
                        );
                        // 保存 turn-state 用于注入到请求头
                        turn_state_to_inject = entry.turn_state.clone();
                        emit_stream_diag(
                            log_tx,
                            logger,
                            format!(
                                "[StatefulChain] #{} enabled=true previous_response_id_attached=true trimmed_prefix_items={} replay_trimmed_items={} original_input_items={} incremental_input_items={}",
                                request_id,
                                prefix_len,
                                replay_trimmed_items,
                                full_input.len(),
                                incremental_input.len()
                            ),
                        );
                    } else {
                        emit_stream_diag(
                            log_tx,
                            logger,
                            format!(
                                "[StatefulChain] #{} previous_response_id_skipped reason=no_incremental_input_after_replay_trim matched_prefix_items={} replay_trimmed_items={} current_items={}",
                                request_id,
                                prefix_len,
                                replay_trimmed_items,
                                full_input.len()
                            ),
                        );
                    }
                } else {
                    emit_stream_diag(
                        log_tx,
                        logger,
                        format!(
                            "[StatefulChain] #{} previous_response_id_skipped reason=prefix_mismatch_or_no_delta matched_prefix_items={} stored_items={} stored_output_items_ignored={} current_items={}",
                            request_id,
                            prefix_len,
                            entry.full_input.len(),
                            entry.output_items.len(),
                            full_input.len()
                        ),
                    );
                }
            }
        }
    } else {
        emit_stream_diag(
            log_tx,
            logger,
            format!(
                "[StatefulChain] #{} previous_response_id_skipped reason=no_prior_entry",
                request_id
            ),
        );
    }

    Some((
        StatefulChainRequestMeta {
            chain_key: chain_key.to_string(),
            endpoint_key: endpoint_key.to_string(),
            full_input,
            static_prefix_summary,
            static_prefix_same_as_prior,
            non_input_fingerprint: current_non_input_fingerprint,
        },
        turn_state_to_inject,
    ))
}

fn record_stateful_chain_entry(
    chain_store: &StatefulChainStore,
    meta: &StatefulChainRequestMeta,
    response_id: &str,
    output_items: Vec<Value>,
    turn_state: Option<String>,
) {
    let mut guard = match chain_store.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };

    if guard.len() >= STATEFUL_CHAIN_MAX_ENTRIES && !guard.contains_key(&meta.chain_key) {
        if let Some((oldest_key, _)) = guard
            .iter()
            .min_by_key(|(_, entry)| entry.updated_at)
            .map(|(key, entry)| (key.clone(), entry.updated_at))
        {
            guard.remove(&oldest_key);
        }
    }

    guard.insert(
        meta.chain_key.clone(),
        StatefulChainEntry {
            response_id: response_id.to_string(),
            endpoint_key: meta.endpoint_key.clone(),
            full_input: meta.full_input.clone(),
            output_items,
            static_prefix_summary: meta.static_prefix_summary.clone(),
            non_input_fingerprint: meta.non_input_fingerprint.clone(),
            turn_state,
            updated_at: Instant::now(),
        },
    );
}

#[derive(Default)]
struct SseFrameParser {
    buffer: String,
}

impl SseFrameParser {
    fn push_chunk(&mut self, chunk: &str) -> Vec<String> {
        self.buffer.push_str(chunk);
        let mut frames = Vec::new();

        while let Some((pos, delim_len)) = Self::find_delimiter(&self.buffer) {
            let frame = self.buffer[..pos].to_string();
            self.buffer = self.buffer[pos + delim_len..].to_string();
            if !frame.trim().is_empty() {
                frames.push(frame);
            }
        }

        frames
    }

    fn take_remaining(&mut self) -> Option<String> {
        let remaining = self.buffer.trim().to_string();
        self.buffer.clear();
        if remaining.is_empty() {
            None
        } else {
            Some(remaining)
        }
    }

    fn find_delimiter(buffer: &str) -> Option<(usize, usize)> {
        let lf = buffer.find("\n\n").map(|idx| (idx, 2));
        let crlf = buffer.find("\r\n\r\n").map(|idx| (idx, 4));
        match (lf, crlf) {
            (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

struct StreamMetrics {
    started_at: Instant,
    first_upstream_byte_at: Option<Instant>,
    first_delta_at: Option<Instant>,
    last_emit_at: Option<Instant>,
    max_silent_gap_ms: u128,
}

impl StreamMetrics {
    fn new(started_at: Instant) -> Self {
        Self {
            started_at,
            first_upstream_byte_at: None,
            first_delta_at: None,
            last_emit_at: None,
            max_silent_gap_ms: 0,
        }
    }

    fn mark_upstream_chunk(&mut self) {
        if self.first_upstream_byte_at.is_none() {
            self.first_upstream_byte_at = Some(Instant::now());
        }
    }

    fn mark_downstream_output(&mut self, output: &str) {
        let now = Instant::now();
        if let Some(last) = self.last_emit_at {
            let gap = now.duration_since(last).as_millis();
            if gap > self.max_silent_gap_ms {
                self.max_silent_gap_ms = gap;
            }
        }
        if self.first_delta_at.is_none() && output.contains("event: content_block_delta") {
            self.first_delta_at = Some(now);
        }
        self.last_emit_at = Some(now);
    }

    fn emit(&self, log_tx: &broadcast::Sender<String>, request_id: &str, enabled: bool) {
        if !enabled {
            return;
        }

        let total_ms = Instant::now().duration_since(self.started_at).as_millis();
        let ttfb_ms = self
            .first_upstream_byte_at
            .map(|ts| ts.duration_since(self.started_at).as_millis().to_string())
            .unwrap_or_else(|| "-".to_string());
        let first_delta_ms = self
            .first_delta_at
            .map(|ts| ts.duration_since(self.started_at).as_millis().to_string())
            .unwrap_or_else(|| "-".to_string());
        let _ = log_tx.send(format!(
            "[Metrics] #{} ttfb_ms={} first_delta_ms={} max_silent_gap_ms={} stream_total_ms={}",
            request_id, ttfb_ms, first_delta_ms, self.max_silent_gap_ms, total_ms
        ));
    }
}

#[derive(Default)]
struct StreamEventCounters {
    upstream_chunks: u64,
    upstream_frames: u64,
    upstream_response_completed: u64,
    upstream_response_incomplete: u64,
    upstream_response_failed: u64,
    downstream_message_start: u64,
    downstream_message_delta: u64,
    downstream_message_stop: u64,
    downstream_content_block_start_text: u64,
    downstream_content_block_start_tool_use: u64,
    downstream_content_block_start_thinking: u64,
    downstream_content_block_delta_text: u64,
    downstream_content_block_delta_input_json: u64,
    downstream_content_block_delta_thinking: u64,
    downstream_error: u64,
    downstream_keepalive: u64,
}

impl StreamEventCounters {
    fn mark_upstream_chunk(&mut self) {
        self.upstream_chunks += 1;
    }

    fn mark_upstream_frame(&mut self) {
        self.upstream_frames += 1;
    }

    fn mark_response_completed(&mut self) {
        self.upstream_response_completed += 1;
    }

    fn mark_response_incomplete(&mut self) {
        self.upstream_response_incomplete += 1;
    }

    fn mark_response_failed(&mut self) {
        self.upstream_response_failed += 1;
    }

    fn mark_keepalive(&mut self) {
        self.downstream_keepalive += 1;
    }

    fn mark_downstream_chunk(&mut self, chunk: &str) {
        if chunk.starts_with(": keep-alive") {
            self.downstream_keepalive += 1;
            return;
        }

        let Some((event, payload)) = parse_sse_chunk(chunk) else {
            return;
        };

        match event.as_str() {
            "ping" => self.downstream_keepalive += 1,
            "message_start" => self.downstream_message_start += 1,
            "message_delta" => self.downstream_message_delta += 1,
            "message_stop" => self.downstream_message_stop += 1,
            "error" => self.downstream_error += 1,
            "content_block_start" => {
                let block_type = payload
                    .get("content_block")
                    .and_then(|v| v.get("type"))
                    .and_then(|v| v.as_str());
                match block_type {
                    Some("text") => self.downstream_content_block_start_text += 1,
                    Some("tool_use") => self.downstream_content_block_start_tool_use += 1,
                    Some("thinking") => self.downstream_content_block_start_thinking += 1,
                    _ => {}
                }
            }
            "content_block_delta" => {
                let delta_type = payload
                    .get("delta")
                    .and_then(|v| v.get("type"))
                    .and_then(|v| v.as_str());
                match delta_type {
                    Some("text_delta") => self.downstream_content_block_delta_text += 1,
                    Some("input_json_delta") => self.downstream_content_block_delta_input_json += 1,
                    Some("thinking_delta") => self.downstream_content_block_delta_thinking += 1,
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn observe_upstream_chunk_events(
    chunk: &str,
    saw_response_completed: &mut bool,
    saw_response_incomplete: &mut bool,
    saw_response_failed: &mut bool,
    saw_sibling_tool_call_error: &mut bool,
    upstream_error_event_type: &mut Option<String>,
    upstream_error_message: &mut Option<String>,
    upstream_error_code: &mut Option<String>,
    counters: &mut StreamEventCounters,
) {
    counters.mark_upstream_frame();
    if upstream_chunk_contains_event(chunk, "response.completed")
        || upstream_chunk_contains_event(chunk, "message_stop")
        || upstream_chunk_indicates_done(chunk)
    {
        *saw_response_completed = true;
        counters.mark_response_completed();
    }
    if upstream_chunk_contains_event(chunk, "response.incomplete") {
        *saw_response_incomplete = true;
        *saw_response_completed = true;
        counters.mark_response_incomplete();
    }

    let saw_failed_event = upstream_chunk_contains_event(chunk, "response.failed");
    let saw_error_event = upstream_chunk_contains_event(chunk, "error");
    if saw_failed_event || saw_error_event {
        *saw_response_failed = true;
        counters.mark_response_failed();
        if saw_failed_event {
            *upstream_error_event_type = Some("response.failed".to_string());
        } else if saw_error_event {
            *upstream_error_event_type = Some("error".to_string());
        }
    }

    if let Some((event_type, message, code)) = extract_upstream_error_details(chunk) {
        *upstream_error_event_type = Some(event_type.clone());
        if let Some(message) = message {
            if event_type == "response.failed" && is_sibling_tool_call_error_message(&message) {
                *saw_sibling_tool_call_error = true;
            }
            *upstream_error_message = Some(message);
        } else if event_type == "response.failed" && chunk_contains_sibling_tool_call_error(chunk) {
            *saw_sibling_tool_call_error = true;
        }
        if let Some(code) = code {
            *upstream_error_code = Some(code);
        }
    } else if saw_failed_event && chunk_contains_sibling_tool_call_error(chunk) {
        *saw_sibling_tool_call_error = true;
    }
}

fn derive_stream_close_cause(
    explicit_cause: Option<&str>,
    saw_response_completed: bool,
    saw_response_incomplete: bool,
    saw_response_failed: bool,
    saw_message_stop: bool,
) -> String {
    if let Some(cause) = explicit_cause {
        return cause.to_string();
    }
    if saw_response_failed {
        return "response_failed".to_string();
    }
    if saw_response_incomplete && saw_message_stop {
        return "response_incomplete".to_string();
    }
    if saw_response_incomplete {
        return "response_incomplete_without_message_stop".to_string();
    }
    if saw_response_completed && saw_message_stop {
        return "completed".to_string();
    }
    if saw_response_completed {
        return "completed_without_message_stop".to_string();
    }
    "ended_before_response_completed".to_string()
}

fn emit_stream_terminal_summary(
    log_tx: &broadcast::Sender<String>,
    logger: &Option<Arc<AppLogger>>,
    request_id: &str,
    close_cause: &str,
    counters: &StreamEventCounters,
    metrics: &StreamMetrics,
    saw_response_completed: bool,
    saw_response_incomplete: bool,
    saw_response_failed: bool,
    saw_message_stop: bool,
    emitted_business_event: bool,
    fallback_completion_injected: bool,
    empty_completion_retry_attempts: u32,
    empty_completion_retry_succeeded: bool,
    incomplete_stream_retry_attempts: u32,
    incomplete_stream_retry_succeeded: bool,
) {
    let summary = json!({
        "close_cause": close_cause,
        "flags": {
            "saw_response_completed": saw_response_completed,
            "saw_response_incomplete": saw_response_incomplete,
            "saw_response_failed": saw_response_failed,
            "saw_message_stop": saw_message_stop,
            "emitted_business_event": emitted_business_event,
            "fallback_completion_injected": fallback_completion_injected,
        },
        "event_counts": {
            "upstream_chunks": counters.upstream_chunks,
            "upstream_frames": counters.upstream_frames,
            "upstream_response_completed": counters.upstream_response_completed,
            "upstream_response_incomplete": counters.upstream_response_incomplete,
            "upstream_response_failed": counters.upstream_response_failed,
            "downstream_message_start": counters.downstream_message_start,
            "downstream_message_delta": counters.downstream_message_delta,
            "downstream_message_stop": counters.downstream_message_stop,
            "downstream_content_block_start_text": counters.downstream_content_block_start_text,
            "downstream_content_block_start_tool_use": counters.downstream_content_block_start_tool_use,
            "downstream_content_block_start_thinking": counters.downstream_content_block_start_thinking,
            "downstream_content_block_delta_text": counters.downstream_content_block_delta_text,
            "downstream_content_block_delta_input_json": counters.downstream_content_block_delta_input_json,
            "downstream_content_block_delta_thinking": counters.downstream_content_block_delta_thinking,
            "downstream_error": counters.downstream_error,
            "downstream_keepalive": counters.downstream_keepalive,
        },
        "max_silent_gap_ms": metrics.max_silent_gap_ms,
        "retry_summary": {
            "empty_completion_retry_attempts": empty_completion_retry_attempts,
            "empty_completion_retry_succeeded": empty_completion_retry_succeeded,
            "incomplete_stream_retry_attempts": incomplete_stream_retry_attempts,
            "incomplete_stream_retry_succeeded": incomplete_stream_retry_succeeded,
        }
    });
    emit_stream_diag(
        log_tx,
        logger,
        format!("[StreamSummary] #{} {}", request_id, summary),
    );
}

fn maybe_log_stream_upstream(
    logger: &Option<Arc<AppLogger>>,
    status: u16,
    url: &str,
    text: &str,
    opts: StreamRuntimeOptions,
    counter: &mut u64,
) {
    let Some(l) = logger else {
        return;
    };

    *counter += 1;
    if opts.enable_stream_log_sampling {
        let sample_n = opts.stream_log_sample_every_n.max(1) as u64;
        if *counter != 1 && *counter % sample_n != 0 {
            return;
        }
    }

    l.log_upstream_response(
        status,
        url,
        &truncate_chars(text, opts.stream_log_max_chars),
    );
}

fn maybe_log_stream_downstream(
    logger: &Option<Arc<AppLogger>>,
    path: &str,
    text: &str,
    opts: StreamRuntimeOptions,
    counter: &mut u64,
) {
    let Some(l) = logger else {
        return;
    };

    *counter += 1;
    if opts.enable_stream_log_sampling {
        let sample_n = opts.stream_log_sample_every_n.max(1) as u64;
        if *counter != 1 && *counter % sample_n != 0 {
            return;
        }
    }

    l.log_anthropic_response(path, &truncate_chars(text, opts.stream_log_max_chars));
}

fn emit_stream_diag(
    log_tx: &broadcast::Sender<String>,
    logger: &Option<Arc<AppLogger>>,
    msg: String,
) {
    let _ = log_tx.send(msg.clone());
    if let Some(l) = logger {
        l.log(&msg);
    }
}

fn emit_error_diag(
    log_tx: &broadcast::Sender<String>,
    logger: &Option<Arc<AppLogger>>,
    msg: String,
) {
    let _ = log_tx.send(msg.clone());
    if let Some(l) = logger {
        l.log(&msg);
    }
}

fn emit_transform_diag(
    log_tx: &broadcast::Sender<String>,
    logger: &Option<Arc<AppLogger>>,
    request_id: &str,
    session_id: &str,
    summary: &Value,
) {
    emit_stream_diag(
        log_tx,
        logger,
        format!(
            "[TransformDiag] #{} session_id={} {}",
            request_id, session_id, summary
        ),
    );
}

#[derive(Clone, Copy)]
enum ConnErrorClass {
    ClientDisconnect,
    ProtocolOrNetwork,
}

impl ConnErrorClass {
    fn as_str(self) -> &'static str {
        match self {
            ConnErrorClass::ClientDisconnect => "client_disconnect",
            ConnErrorClass::ProtocolOrNetwork => "protocol_or_network",
        }
    }

    fn log_prefix(self) -> &'static str {
        match self {
            ConnErrorClass::ClientDisconnect => "[ConnWarn]",
            ConnErrorClass::ProtocolOrNetwork => "[ConnError]",
        }
    }
}

fn classify_connection_error(display: &str, debug: &str, source_chain: &str) -> ConnErrorClass {
    let haystack = format!(
        "{}\n{}\n{}",
        display.to_ascii_lowercase(),
        debug.to_ascii_lowercase(),
        source_chain.to_ascii_lowercase()
    );
    let client_disconnect_markers = [
        "connection closed before message completed",
        "broken pipe",
        "connection reset",
        "connection aborted",
        "unexpected eof",
        "reset by peer",
    ];
    if client_disconnect_markers
        .iter()
        .any(|marker| haystack.contains(marker))
    {
        ConnErrorClass::ClientDisconnect
    } else {
        ConnErrorClass::ProtocolOrNetwork
    }
}

fn emit_connection_error_diag_parts(
    log_tx: &broadcast::Sender<String>,
    logger: &Arc<AppLogger>,
    conn_id: &str,
    peer_addr: &SocketAddr,
    local_port: u16,
    display: &str,
    debug: &str,
    source_chain: &str,
) {
    let class = classify_connection_error(display, debug, source_chain);
    let payload = json!({
        "conn_id": conn_id,
        "peer_addr": peer_addr.to_string(),
        "local_port": local_port,
        "class": class.as_str(),
        "display": truncate_chars(&display, 1024),
        "debug": truncate_chars(&debug, 1024),
        "source_chain": truncate_chars(&source_chain, 2048),
    });
    let msg = format!("{} {}", class.log_prefix(), payload);
    let _ = log_tx.send(msg.clone());
    logger.log(&msg);
}

async fn try_send_keep_alive(
    tx: &tokio::sync::mpsc::Sender<Result<Frame<Bytes>, Infallible>>,
    log_tx: &broadcast::Sender<String>,
    request_id: &str,
    metrics: &mut StreamMetrics,
    enable_stream_metrics: bool,
    disconnect_context: &str,
) -> bool {
    let keep_alive = "event: ping\ndata: {\"type\": \"ping\"}\n\n";
    if tx
        .send(Ok(Frame::data(Bytes::from(keep_alive))))
        .await
        .is_err()
    {
        let _ = log_tx.send(format!(
            "[Warning] #{} Client disconnected while {}",
            request_id, disconnect_context
        ));
        metrics.emit(log_tx, request_id, enable_stream_metrics);
        return false;
    }
    metrics.mark_downstream_output(keep_alive);
    true
}

fn drain_complete_lines(buffer: &mut String) -> Vec<String> {
    let mut lines = Vec::new();
    while let Some(pos) = buffer.find('\n') {
        let mut line = buffer[..pos].to_string();
        if line.ends_with('\r') {
            line.pop();
        }
        *buffer = buffer[pos + 1..].to_string();
        if line.trim().is_empty() {
            continue;
        }
        lines.push(line);
    }
    lines
}

fn resolve_effective_stream(
    requested_stream: bool,
    _converter: &str,
    _accept_header: Option<&str>,
    _opts: StreamRuntimeOptions,
) -> bool {
    requested_stream
}

fn parse_sse_chunk(chunk: &str) -> Option<(String, Value)> {
    let mut event_name: Option<String> = None;
    let mut data: Option<Value> = None;

    for line in chunk.lines() {
        if let Some(v) = line.strip_prefix("event: ") {
            event_name = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("data: ") {
            if let Ok(parsed) = serde_json::from_str::<Value>(v) {
                data = Some(parsed);
            }
        }
    }

    match (event_name, data) {
        (Some(event), Some(payload)) => Some((event, payload)),
        _ => None,
    }
}

fn extract_upstream_response_id(chunk: &str) -> Option<String> {
    let (event, payload) = parse_sse_chunk(chunk)?;
    let normalized_event = event.trim();
    if normalized_event != "response.completed"
        && normalized_event != "response.done"
        && normalized_event != "response.incomplete"
    {
        return None;
    }

    payload
        .pointer("/response/id")
        .or_else(|| payload.pointer("/response_id"))
        .or_else(|| payload.get("id"))
        .and_then(|value| value.as_str())
        .map(|value| value.to_string())
}

fn extract_codex_terminal_response_snapshot(chunk: &str) -> Option<Value> {
    let (event, payload) = parse_sse_chunk(chunk)?;
    let normalized_event = event.trim();
    if normalized_event != "response.completed"
        && normalized_event != "response.done"
        && normalized_event != "response.incomplete"
    {
        return None;
    }

    payload
        .get("response")
        .cloned()
        .or_else(|| payload.get("output").map(|_| payload.clone()))
}

fn upstream_chunk_indicates_done(chunk: &str) -> bool {
    for line in chunk.lines() {
        if let Some(value) = line.strip_prefix("event: ") {
            if value.trim() == "done" {
                return true;
            }
            continue;
        }
        if let Some(value) = line.strip_prefix("data: ") {
            if value.trim() == "[DONE]" {
                return true;
            }
        }
    }
    false
}

fn upstream_chunk_contains_event(chunk: &str, target_event_type: &str) -> bool {
    let target = target_event_type.trim();
    if target.is_empty() {
        return false;
    }

    for line in chunk.lines() {
        if let Some(value) = line.strip_prefix("event: ") {
            if value.trim() == target {
                return true;
            }
            continue;
        }

        if let Some(value) = line.strip_prefix("data: ") {
            if let Ok(parsed) = serde_json::from_str::<Value>(value) {
                if parsed.get("type").and_then(|v| v.as_str()) == Some(target) {
                    return true;
                }
            }
        }
    }

    false
}

fn chunk_is_message_stop(output: &str) -> bool {
    parse_sse_chunk(output)
        .map(|(event, _)| event == "message_stop")
        .unwrap_or_else(|| output.contains("event: message_stop"))
}

fn should_drop_post_message_stop_output(output: &str) -> bool {
    if output.trim_start().starts_with(':') {
        return false;
    }
    parse_sse_chunk(output)
        .map(|(event, _)| event != "ping")
        .unwrap_or(false)
}

fn should_suppress_premature_message_stop(
    output: &str,
    is_codex_stream: bool,
    saw_response_completed: bool,
    saw_response_incomplete: bool,
    saw_response_failed: bool,
) -> bool {
    let saw_terminal = saw_response_completed || saw_response_incomplete || saw_response_failed;
    is_codex_stream && chunk_is_message_stop(output) && !saw_terminal
}

fn should_drop_duplicate_message_start(
    output: &str,
    sent_message_start_to_client: &mut bool,
) -> bool {
    if !output.contains("event: message_start") {
        return false;
    }

    if *sent_message_start_to_client {
        return true;
    }

    *sent_message_start_to_client = true;
    false
}

fn is_business_stream_output(chunk: &str) -> bool {
    let Some((event, payload)) = parse_sse_chunk(chunk) else {
        return false;
    };

    match event.as_str() {
        "content_block_start" => payload
            .get("content_block")
            .and_then(|v| v.get("type"))
            .and_then(|v| v.as_str())
            .map(|kind| matches!(kind, "text" | "tool_use" | "thinking"))
            .unwrap_or(false),
        "content_block_delta" => {
            let delta = payload.get("delta");
            let kind = delta
                .and_then(|v| v.get("type"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match kind {
                "text_delta" | "input_json_delta" | "thinking_delta" => true,
                _ => false,
            }
        }
        _ => false,
    }
}

fn is_tool_stream_output(chunk: &str) -> bool {
    let Some((event, payload)) = parse_sse_chunk(chunk) else {
        return false;
    };

    match event.as_str() {
        "content_block_start" => payload
            .get("content_block")
            .and_then(|v| v.get("type"))
            .and_then(|v| v.as_str())
            .map(|kind| kind == "tool_use")
            .unwrap_or(false),
        "content_block_delta" => payload
            .get("delta")
            .and_then(|v| v.get("type"))
            .and_then(|v| v.as_str())
            .map(|kind| kind == "input_json_delta")
            .unwrap_or(false),
        _ => false,
    }
}

fn should_skip_transformed_output(
    decision: &mut StreamDecisionState,
    output: &str,
    is_codex_stream: bool,
    log_tx: &broadcast::Sender<String>,
    logger: &Option<Arc<AppLogger>>,
    request_id: &str,
) -> bool {
    match decision.classify_output(output, is_codex_stream) {
        OutputDisposition::SkipDuplicateMessageStart => true,
        OutputDisposition::SkipPrematureMessageStop => {
            if !decision.logged_premature_stop_suppression {
                emit_stream_diag(
                    log_tx,
                    logger,
                    format!(
                        "[Stream] #{} suppress_premature_message_stop=true",
                        request_id
                    ),
                );
                decision.logged_premature_stop_suppression = true;
            }
            true
        }
        OutputDisposition::SkipPostMessageStopOutput => {
            if !decision.logged_post_message_stop_drop {
                emit_stream_diag(
                    log_tx,
                    logger,
                    format!(
                        "[Stream] #{} drop_post_message_stop_output=true",
                        request_id
                    ),
                );
                decision.logged_post_message_stop_drop = true;
            }
            true
        }
        OutputDisposition::Accepted { .. } => false,
    }
}

fn append_block_text(block: &mut Value, field: &str, delta: &str) {
    if let Some(obj) = block.as_object_mut() {
        let current = obj
            .get(field)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        obj.insert(field.to_string(), json!(format!("{}{}", current, delta)));
    }
}

fn finalize_tool_input_block(
    index: usize,
    blocks: &mut BTreeMap<usize, Value>,
    tool_input_buffers: &mut HashMap<usize, String>,
) {
    let Some(partial_json) = tool_input_buffers.remove(&index) else {
        return;
    };

    let parsed_input = serde_json::from_str::<Value>(&partial_json).unwrap_or_else(|_| {
        json!({
            "_parse_error": "invalid_json",
            "_raw_input": partial_json
        })
    });
    if let Some(block) = blocks.get_mut(&index) {
        if block.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
            if let Some(obj) = block.as_object_mut() {
                obj.insert("input".to_string(), parsed_input);
            }
        }
    }
}

fn apply_sse_chunk_to_non_stream_message(
    chunk: &str,
    message_state: &mut Option<Value>,
    blocks: &mut BTreeMap<usize, Value>,
    tool_input_buffers: &mut HashMap<usize, String>,
    stop_reason_state: &mut Option<String>,
    usage_input_tokens: &mut u64,
    usage_output_tokens: &mut u64,
    usage_cached_input_tokens: &mut u64,
) {
    let Some((event, payload)) = parse_sse_chunk(chunk) else {
        return;
    };

    match event.as_str() {
        "message_start" => {
            *message_state = payload.get("message").cloned();
        }
        "content_block_start" => {
            if let Some(index) = payload.get("index").and_then(|v| v.as_u64()) {
                if let Some(block) = payload.get("content_block") {
                    blocks.insert(index as usize, block.clone());
                }
            }
        }
        "content_block_delta" => {
            let Some(index) = payload
                .get("index")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
            else {
                return;
            };

            let Some(delta_obj) = payload.get("delta") else {
                return;
            };

            let delta_type = delta_obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match delta_type {
                "text_delta" => {
                    if let Some(text_delta) = delta_obj.get("text").and_then(|v| v.as_str()) {
                        if let Some(block) = blocks.get_mut(&index) {
                            append_block_text(block, "text", text_delta);
                        }
                    }
                }
                "thinking_delta" => {
                    if let Some(thinking_delta) = delta_obj.get("thinking").and_then(|v| v.as_str())
                    {
                        if let Some(block) = blocks.get_mut(&index) {
                            append_block_text(block, "thinking", thinking_delta);
                        }
                    }
                }
                "input_json_delta" => {
                    let partial = delta_obj
                        .get("partial_json")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if !partial.is_empty() {
                        let entry = tool_input_buffers.entry(index).or_default();
                        entry.push_str(partial);
                    }
                }
                _ => {}
            }
        }
        "content_block_stop" => {
            if let Some(index) = payload.get("index").and_then(|v| v.as_u64()) {
                finalize_tool_input_block(index as usize, blocks, tool_input_buffers);
            }
        }
        "message_delta" => {
            if let Some(reason) = payload
                .get("delta")
                .and_then(|d| d.get("stop_reason"))
                .and_then(|v| v.as_str())
            {
                *stop_reason_state = Some(reason.to_string());
            }

            if let Some(usage) = payload.get("usage") {
                *usage_input_tokens = usage
                    .get("input_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(*usage_input_tokens);
                *usage_output_tokens = usage
                    .get("output_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(*usage_output_tokens);
                *usage_cached_input_tokens = usage
                    .get("input_tokens_details")
                    .and_then(|details| details.get("cached_tokens"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(*usage_cached_input_tokens);
            }
        }
        "message_stop" => {
            if let Some(reason) = payload.get("stop_reason").and_then(|v| v.as_str()) {
                *stop_reason_state = Some(reason.to_string());
            }
        }
        _ => {}
    }
}

fn sorted_object_keys(value: &Value) -> Vec<String> {
    let mut keys = value
        .as_object()
        .map(|obj| obj.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    keys.sort();
    keys
}

fn summarize_message_content_block(block: &Value) -> String {
    let block_type = block.get("type").and_then(|v| v.as_str()).unwrap_or("?");
    let keys = sorted_object_keys(block).join(",");
    format!("{}<{}>", block_type, keys)
}

fn summarize_codex_input_item(index: usize, item: &Value) -> String {
    let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("?");
    let keys = sorted_object_keys(item).join(",");

    let mut summary = format!("{}:{}<{}>", index, item_type, keys);

    if item_type == "message" {
        if let Some(content) = item.get("content").and_then(|v| v.as_array()) {
            let block_summaries = content
                .iter()
                .take(3)
                .map(summarize_message_content_block)
                .collect::<Vec<_>>();

            if !block_summaries.is_empty() {
                summary.push_str(&format!(" content=[{}]", block_summaries.join(";")));
            }

            if content.len() > 3 {
                summary.push_str(&format!(" ...(+{})", content.len() - 3));
            }
        }
    }

    summary
}

fn summarize_codex_payload(payload: &Value) -> Option<String> {
    let input = payload.get("input")?.as_array()?;
    let mut items = input
        .iter()
        .take(8)
        .enumerate()
        .map(|(index, item)| summarize_codex_input_item(index, item))
        .collect::<Vec<_>>();

    if input.len() > 8 {
        items.push(format!("...(+{} items)", input.len() - 8));
    }

    Some(items.join(" | "))
}

fn contains_tool_call_text_leak(content: &Value) -> bool {
    let Some(blocks) = content.as_array() else {
        return false;
    };

    blocks.iter().any(|block| {
        let block_type = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if block_type != "text" {
            return false;
        }

        let text = block.get("text").and_then(|v| v.as_str()).unwrap_or("");
        text.contains("assistant to=multi_tool_use.parallel")
            || text.contains("assistant to=functions.")
            || text.contains("to=multi_tool_use.parallel")
            || text.contains("to=functions.")
    })
}

fn extract_assistant_preview_from_content(content: &Value) -> Option<String> {
    let blocks = content.as_array()?;
    let preview = blocks
        .iter()
        .filter_map(|block| {
            let block_type = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match block_type {
                "text" => block
                    .get("text")
                    .and_then(|v| v.as_str())
                    .map(|text| text.to_string()),
                "tool_use" => block
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|name| format!("[tool_use:{}]", name)),
                _ => None,
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = preview.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn log_non_stream_assistant_preview(
    log_tx: &broadcast::Sender<String>,
    request_id: &str,
    payload: &Value,
) {
    let preview = payload
        .get("content")
        .and_then(extract_assistant_preview_from_content)
        .unwrap_or_else(|| "<empty>".to_string());
    let _ = log_tx.send(format!(
        "[NonStream] #{} assistant_preview={}",
        request_id,
        head_chars(&preview, 120),
    ));
}

fn build_anthropic_message_from_codex_json_response(
    response: &Value,
    fallback_model: &str,
) -> Value {
    let mut content = Vec::new();
    let mut first_message_id: Option<String> = None;

    if let Some(output) = response.get("output").and_then(|v| v.as_array()) {
        for item in output {
            let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match item_type {
                "message" => {
                    if item.get("role").and_then(|v| v.as_str()) != Some("assistant") {
                        continue;
                    }
                    if first_message_id.is_none() {
                        first_message_id = item
                            .get("id")
                            .and_then(|v| v.as_str())
                            .map(|value| value.to_string());
                    }
                    if let Some(parts) = item.get("content").and_then(|v| v.as_array()) {
                        for part in parts {
                            let part_type = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
                            if matches!(part_type, "output_text" | "text" | "refusal") {
                                if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                                    if !text.is_empty() {
                                        content.push(json!({ "type": "text", "text": text }));
                                    }
                                }
                            }
                        }
                    }
                }
                "function_call" => {
                    let name = item
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    let tool_use_id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(|v| v.as_str())
                        .filter(|value| !value.is_empty())
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| format!("toolu_{}", Uuid::new_v4().simple()));
                    let input = item
                        .get("arguments")
                        .and_then(|v| v.as_str())
                        .and_then(|value| serde_json::from_str::<Value>(value).ok())
                        .unwrap_or_else(|| json!({}));
                    content.push(json!({
                        "type": "tool_use",
                        "id": tool_use_id,
                        "name": name,
                        "input": input,
                    }));
                }
                _ => {}
            }
        }
    }

    let stop_reason = if content
        .iter()
        .any(|block| block.get("type").and_then(|v| v.as_str()) == Some("tool_use"))
    {
        "tool_use"
    } else {
        "end_turn"
    };

    json!({
        "id": first_message_id.unwrap_or_else(|| format!("msg_{}", chrono::Utc::now().timestamp_millis())),
        "type": "message",
        "role": "assistant",
        "model": response
            .get("model")
            .cloned()
            .unwrap_or_else(|| json!(fallback_model)),
        "content": content,
        "stop_reason": stop_reason,
        "usage": response.get("usage").cloned().unwrap_or_else(|| json!({"input_tokens":0,"output_tokens":0})),
    })
}

fn backfill_non_stream_payload_from_codex_snapshot(
    payload: Value,
    snapshot: Option<&Value>,
    fallback_model: &str,
) -> Value {
    let has_content = payload
        .get("content")
        .and_then(|value| value.as_array())
        .map(|items| !items.is_empty())
        .unwrap_or(false);
    if has_content {
        return payload;
    }

    let Some(snapshot) = snapshot else {
        return payload;
    };

    build_anthropic_message_from_codex_json_response(snapshot, fallback_model)
}

fn extract_cached_input_tokens_from_response_usage(usage: &Value) -> Option<u64> {
    usage
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(|value| value.as_u64())
}

fn log_usage_tokens(
    log_tx: &broadcast::Sender<String>,
    request_id: &str,
    usage: Option<&Value>,
    source: &str,
) {
    let Some(usage) = usage else {
        return;
    };
    let input_tokens = usage.get("input_tokens").and_then(|value| value.as_u64());
    let output_tokens = usage.get("output_tokens").and_then(|value| value.as_u64());
    if input_tokens.is_none() && output_tokens.is_none() {
        return;
    }
    let cached_input_tokens = extract_cached_input_tokens_from_response_usage(usage);
    let uncached_input_tokens = input_tokens
        .unwrap_or(0)
        .saturating_sub(cached_input_tokens.unwrap_or(0));
    let _ = log_tx.send(format!(
        "[Tokens] #{} total_input_tokens={} cached_input_tokens={} uncached_input_tokens={} output_tokens={} source={}",
        request_id,
        input_tokens.unwrap_or(0),
        cached_input_tokens.unwrap_or(0),
        uncached_input_tokens,
        output_tokens.unwrap_or(0),
        source
    ));
}

fn log_prompt_cache_observation(
    log_tx: &broadcast::Sender<String>,
    request_id: &str,
    cached_input_tokens: Option<u64>,
    static_prefix_same_as_prior: Option<bool>,
) {
    let _ = log_tx.send(format!(
        "[PromptCache] #{} prompt_cache_observed={} cached_input_tokens={} static_prefix_same_as_prior={}",
        request_id,
        cached_input_tokens.is_some(),
        cached_input_tokens.unwrap_or(0),
        format_optional_bool_for_log(static_prefix_same_as_prior)
    ));
}

fn disable_parallel_tool_calls_in_upstream_body(body: &Value) -> Option<Value> {
    let mut next = body.clone();
    let obj = next.as_object_mut()?;
    let current = obj.get("parallel_tool_calls").and_then(|v| v.as_bool())?;
    if !current {
        return None;
    }
    obj.insert("parallel_tool_calls".to_string(), json!(false));
    Some(next)
}

fn body_uses_priority_service_tier(body: &Value) -> bool {
    body.get("service_tier")
        .and_then(|v| v.as_str())
        .map(|value| value.eq_ignore_ascii_case("priority"))
        .unwrap_or(false)
}

fn remove_priority_service_tier_from_upstream_body(body: &Value) -> Option<Value> {
    if !body_uses_priority_service_tier(body) {
        return None;
    }

    let mut next = body.clone();
    let obj = next.as_object_mut()?;
    obj.remove("service_tier");
    Some(next)
}

const RETRY_NO_TOOL_TEXT_MIX_GUARDRAIL_TAG: &str = "RETRY_GUARDRAIL_NO_TOOL_TEXT_MIX";
const RETRY_NO_TOOL_TEXT_MIX_GUARDRAIL_INSTRUCTION: &str = r#"On retry, enforce strict tool/text channel separation:
- Never emit tool protocol text in assistant natural-language output.
- Never print raw tool JSON arguments in text.
- Do not output markers like `assistant to=...`, `to=functions...`, or `{"tool_uses":...}`.
- Emit tool calls only via structured tool/function call events.
- Keep plain text and tool payloads physically separated in the stream."#;

fn inject_retry_no_tool_text_mix_guardrail(body: &Value) -> Option<Value> {
    let mut next = body.clone();
    let obj = next.as_object_mut()?;

    let existing = obj
        .get("instructions")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    if existing.contains(RETRY_NO_TOOL_TEXT_MIX_GUARDRAIL_TAG) {
        return Some(next);
    }

    let injected = format!(
        "\n\n[{}]\n{}\n[/{}]",
        RETRY_NO_TOOL_TEXT_MIX_GUARDRAIL_TAG,
        RETRY_NO_TOOL_TEXT_MIX_GUARDRAIL_INSTRUCTION,
        RETRY_NO_TOOL_TEXT_MIX_GUARDRAIL_TAG
    );

    let merged = if existing.is_empty() {
        injected
    } else {
        format!("{}{}", existing, injected)
    };

    obj.insert("instructions".to_string(), json!(merged));
    Some(next)
}

struct StreamRetrySuccess {
    response: reqwest::Response,
    status: u16,
    session_id: String,
}

async fn execute_stream_retry_request(
    request_backend: &Arc<dyn TransformBackend>,
    http_client: &reqwest::Client,
    upstream_url: &str,
    upstream_api_key: &str,
    upstream_body: &Value,
    anthropic_version: &str,
    anthropic_beta: Option<&str>,
    request_id: &str,
    retry_label: &str,
    log_tx: &broadcast::Sender<String>,
    logger: &Option<Arc<AppLogger>>,
) -> Option<StreamRetrySuccess> {
    let retry_session_id = Uuid::new_v4().to_string();
    let retry_req = request_backend.build_upstream_request(
        http_client,
        upstream_url,
        upstream_api_key,
        upstream_body,
        &retry_session_id,
        anthropic_version,
    );
    let retry_req = if let Some(beta) = anthropic_beta {
        retry_req.header("anthropic-beta", beta)
    } else {
        retry_req
    };

    match retry_req.send().await {
        Ok(retry_response) => {
            let retry_status = retry_response.status().as_u16();
            if retry_response.status().is_success() {
                emit_stream_diag(
                    log_tx,
                    logger,
                    format!(
                        "[Stream] #{} {}_succeeded status={}",
                        request_id, retry_label, retry_status
                    ),
                );
                Some(StreamRetrySuccess {
                    response: retry_response,
                    status: retry_status,
                    session_id: retry_session_id,
                })
            } else {
                let retry_error = retry_response.text().await.unwrap_or_default();
                emit_stream_diag(
                    log_tx,
                    logger,
                    format!(
                        "[Stream] #{} {}_failed status={} body={}",
                        request_id, retry_label, retry_status, retry_error
                    ),
                );
                None
            }
        }
        Err(err) => {
            emit_stream_diag(
                log_tx,
                logger,
                format!(
                    "[Stream] #{} {}_failed network_error={}",
                    request_id, retry_label, err
                ),
            );
            None
        }
    }
}

fn extract_upstream_error_details(chunk: &str) -> Option<(String, Option<String>, Option<String>)> {
    let mut event_name: Option<String> = None;

    for line in chunk.lines() {
        if let Some(event) = line.strip_prefix("event: ") {
            event_name = Some(event.trim().to_string());
            continue;
        }

        let Some(data_line) = line.strip_prefix("data: ") else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(data_line) else {
            continue;
        };

        let payload_type = parsed
            .get("type")
            .and_then(|value| value.as_str())
            .map(|value| value.trim());
        let event_type = match (payload_type, event_name.as_deref()) {
            (Some("response.failed"), _) => "response.failed",
            (Some("error"), _) => "error",
            (_, Some("response.failed")) => "response.failed",
            (_, Some("error")) => "error",
            _ => continue,
        };

        let message = parsed
            .pointer("/response/error/message")
            .or_else(|| parsed.pointer("/error/message"))
            .or_else(|| parsed.pointer("/message"))
            .and_then(|value| value.as_str())
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(|value| value.to_string());
        let code = parsed
            .pointer("/response/error/code")
            .or_else(|| parsed.pointer("/error/code"))
            .or_else(|| parsed.pointer("/response/error/type"))
            .or_else(|| parsed.pointer("/error/type"))
            .or_else(|| parsed.pointer("/code"))
            .and_then(|value| value.as_str())
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(|value| value.to_string());

        return Some((event_type.to_string(), message, code));
    }

    None
}

fn extract_response_failed_error_message(chunk: &str) -> Option<String> {
    let mut response_failed_event_seen = false;

    for line in chunk.lines() {
        if let Some(event_name) = line.strip_prefix("event: ") {
            response_failed_event_seen = event_name.trim() == "response.failed";
            continue;
        }

        let Some(data_line) = line.strip_prefix("data: ") else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(data_line) else {
            continue;
        };

        let type_is_failed = parsed.get("type").and_then(|v| v.as_str()) == Some("response.failed");
        if !response_failed_event_seen && !type_is_failed {
            continue;
        }

        if let Some(message) = parsed
            .pointer("/response/error/message")
            .or_else(|| parsed.pointer("/error/message"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            return Some(message.to_string());
        }
    }

    None
}

fn is_sibling_tool_call_error_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("sibling tool call errored")
}

fn chunk_contains_sibling_tool_call_error(chunk: &str) -> bool {
    if let Some(message) = extract_response_failed_error_message(chunk) {
        return is_sibling_tool_call_error_message(&message);
    }
    chunk
        .to_ascii_lowercase()
        .contains("sibling tool call errored")
}

fn allow_sibling_tool_error_retry(
    decision: &StreamDecisionState,
    opts: StreamRuntimeOptions,
    has_serial_fallback: bool,
) -> bool {
    opts.enable_sibling_tool_error_retry && decision.allow_sibling_tool_retry(has_serial_fallback)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ToolLeakRetrySignal {
    dropped_leaked_marker_fragments: u64,
    dropped_raw_tool_json_fragments: u64,
    dropped_high_risk_raw_tool_json_fragments: u64,
    dropped_incomplete_tool_json_fragments: u64,
}

impl ToolLeakRetrySignal {
    fn total(self) -> u64 {
        self.dropped_leaked_marker_fragments
            + self.dropped_raw_tool_json_fragments
            + self.dropped_high_risk_raw_tool_json_fragments
            + self.dropped_incomplete_tool_json_fragments
    }
}

fn extract_tool_leak_retry_signal(summary: &Value) -> Option<ToolLeakRetrySignal> {
    if summary.get("type").and_then(|v| v.as_str()) != Some("codex_response_transform_summary") {
        return None;
    }

    let counters = summary.get("counters")?.as_object()?;
    let signal = ToolLeakRetrySignal {
        dropped_leaked_marker_fragments: counters
            .get("dropped_leaked_marker_fragments")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        dropped_raw_tool_json_fragments: counters
            .get("dropped_raw_tool_json_fragments")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        dropped_high_risk_raw_tool_json_fragments: counters
            .get("dropped_high_risk_raw_tool_json_fragments")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        dropped_incomplete_tool_json_fragments: counters
            .get("dropped_incomplete_tool_json_fragments")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
    };

    if signal.total() == 0 {
        None
    } else {
        Some(signal)
    }
}

fn allow_leaked_tool_text_retry(
    decision: &StreamDecisionState,
    is_codex_stream: bool,
    has_serial_fallback: bool,
    signal: Option<ToolLeakRetrySignal>,
) -> bool {
    if signal
        .map(|s| s.dropped_high_risk_raw_tool_json_fragments > 0)
        .unwrap_or(false)
    {
        return false;
    }
    decision.allow_leaked_tool_retry(is_codex_stream, signal.is_some(), has_serial_fallback)
}

fn leaked_tool_text_retry_skip_reason(
    decision: &StreamDecisionState,
    is_codex_stream: bool,
    has_serial_fallback: bool,
    signal: Option<ToolLeakRetrySignal>,
) -> Option<&'static str> {
    if signal.is_none() {
        return None;
    }
    if allow_leaked_tool_text_retry(decision, is_codex_stream, has_serial_fallback, signal) {
        return None;
    }
    if !is_codex_stream {
        return Some("non_codex_stream");
    }
    if signal
        .map(|s| s.dropped_high_risk_raw_tool_json_fragments > 0)
        .unwrap_or(false)
    {
        return Some("high_risk_leak_requires_confirmation");
    }
    if decision.saw_response_failed {
        return Some("response_failed_seen");
    }
    if decision.saw_message_stop {
        return Some("message_stop_seen");
    }
    if decision.emitted_tool_event {
        return Some("tool_event_emitted");
    }
    if decision.leaked_tool_text_retry_attempted {
        return Some("already_attempted");
    }
    if !has_serial_fallback {
        return Some("serial_fallback_unavailable");
    }
    Some("guard_blocked")
}

fn sibling_tool_error_retry_skip_reason(
    decision: &StreamDecisionState,
    opts: StreamRuntimeOptions,
    has_serial_fallback: bool,
) -> Option<&'static str> {
    if !decision.saw_response_failed || !decision.saw_sibling_tool_call_error {
        return None;
    }
    if allow_sibling_tool_error_retry(decision, opts, has_serial_fallback) {
        return None;
    }

    if !opts.enable_sibling_tool_error_retry {
        return Some("feature_disabled");
    }
    if decision.saw_message_stop {
        return Some("message_stop_seen");
    }
    if decision.emitted_business_event {
        return Some("business_event_emitted");
    }
    if decision.sibling_tool_error_retry_attempted {
        return Some("already_attempted");
    }
    if !has_serial_fallback {
        return Some("serial_fallback_unavailable");
    }

    Some("guard_blocked")
}

fn extract_message_text(message: &Message) -> Option<String> {
    match &message.content {
        Some(MessageContent::Text(text)) => Some(text.clone()),
        Some(MessageContent::Blocks(blocks)) => {
            let text = blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ");

            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        None => None,
    }
}

fn count_background_agent_completion_payloads_in_value(value: &Value) -> usize {
    match value {
        Value::Object(map) => map
            .get("kind")
            .and_then(Value::as_str)
            .map(|kind| usize::from(kind == "background_agent_completion"))
            .unwrap_or(0),
        Value::Array(items) => items
            .iter()
            .map(count_background_agent_completion_payloads_in_value)
            .sum(),
        _ => 0,
    }
}

fn count_background_agent_completion_markers_in_text(text: &str) -> usize {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }

    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
        let structured_count = count_background_agent_completion_payloads_in_value(&parsed);
        if structured_count > 0 {
            return structured_count;
        }
    }

    let rewritten_count = trimmed
        .matches("\"kind\":\"background_agent_completion\"")
        .count();
    if rewritten_count > 0 {
        return rewritten_count;
    }

    trimmed
        .matches("<task-notification>")
        .filter(|_| trimmed.contains("<status>completed</status>"))
        .count()
        .min(trimmed.matches("<summary>Agent \"").count())
}

fn count_background_agent_completion_markers_in_message(message: &Message) -> usize {
    match &message.content {
        Some(MessageContent::Text(text)) => count_background_agent_completion_markers_in_text(text),
        Some(MessageContent::Blocks(blocks)) => blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .map(count_background_agent_completion_markers_in_text)
            .sum(),
        None => 0,
    }
}

fn request_contains_background_agent_completion(request: &AnthropicRequest) -> bool {
    request
        .messages
        .iter()
        .any(|message| count_background_agent_completion_markers_in_message(message) > 0)
}

fn count_historical_background_agent_launches(request: &AnthropicRequest) -> usize {
    request
        .messages
        .iter()
        .filter(|message| message.role.eq_ignore_ascii_case("assistant"))
        .filter_map(|message| match &message.content {
            Some(MessageContent::Blocks(blocks)) => Some(blocks),
            _ => None,
        })
        .flat_map(|blocks| blocks.iter())
        .filter(|block| match block {
            ContentBlock::ToolUse { name, input, .. } => {
                name.eq_ignore_ascii_case("Agent")
                    && input
                        .get("run_in_background")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false)
            }
            _ => false,
        })
        .count()
}

fn count_terminal_background_agent_completions(request: &AnthropicRequest) -> usize {
    request
        .messages
        .iter()
        .map(count_background_agent_completion_markers_in_message)
        .sum()
}

fn strip_tagged_sections(text: &str, tag_name: &str) -> String {
    let mut remaining = text;
    let mut output = String::new();
    let open_tag = format!("<{tag_name}>");
    let close_tag = format!("</{tag_name}>");

    loop {
        let Some(start) = remaining.find(open_tag.as_str()) else {
            output.push_str(remaining);
            break;
        };
        output.push_str(&remaining[..start]);
        let after_start = &remaining[start + open_tag.len()..];
        let Some(end_rel) = after_start.find(close_tag.as_str()) else {
            break;
        };
        remaining = &after_start[end_rel + close_tag.len()..];
    }

    output
}

fn strip_non_user_authored_markup(text: &str) -> String {
    let mut sanitized = text.to_string();
    for tag_name in [
        "system-reminder",
        "environment_context",
        "task-notification",
    ] {
        sanitized = strip_tagged_sections(&sanitized, tag_name);
    }
    sanitized
}

fn latest_user_authored_text(request: &AnthropicRequest) -> String {
    request
        .messages
        .iter()
        .rev()
        .find(|message| message.role.eq_ignore_ascii_case("user"))
        .and_then(|message| message.content.as_ref())
        .map(|content| match content {
            MessageContent::Text(text) => strip_non_user_authored_markup(text).trim().to_string(),
            MessageContent::Blocks(blocks) => blocks
                .iter()
                .rev()
                .find_map(|block| match block {
                    ContentBlock::Text { text } => {
                        let sanitized = strip_non_user_authored_markup(text);
                        let trimmed = sanitized.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed.to_string())
                        }
                    }
                    _ => None,
                })
                .unwrap_or_default(),
        })
        .unwrap_or_default()
}

fn request_explicitly_asks_for_worktree(request: &AnthropicRequest) -> bool {
    latest_user_authored_text(request)
        .to_ascii_lowercase()
        .contains("worktree")
}

fn request_contains_rewrite_sensitive_history(request: &AnthropicRequest) -> bool {
    const SKILL_MARKERS: [&str; 4] = [
        "Launching skill:",
        "Base directory for this skill:",
        "<command-name>",
        "Base Path:",
    ];
    const WORKTREE_ERROR_PREFIX: &str = "Cannot create agent worktree:";

    let text_contains_sensitive_marker = |text: &str| {
        let trimmed = text.trim();
        trimmed.starts_with(WORKTREE_ERROR_PREFIX)
            || SKILL_MARKERS.iter().any(|marker| trimmed.contains(marker))
    };

    request
        .messages
        .iter()
        .any(|message| match message.content.as_ref() {
            Some(MessageContent::Text(text)) => text_contains_sensitive_marker(text),
            Some(MessageContent::Blocks(blocks)) => blocks.iter().any(|block| match block {
                ContentBlock::Text { text } => text_contains_sensitive_marker(text),
                ContentBlock::ToolUse { name, input, .. } => {
                    name.eq_ignore_ascii_case("Agent")
                        && input
                            .get("isolation")
                            .and_then(|value| value.as_str())
                            .map(str::trim)
                            .map(|value| value.eq_ignore_ascii_case("worktree"))
                            .unwrap_or(false)
                }
                ContentBlock::ToolResult { content, .. } => content
                    .as_ref()
                    .and_then(|value| match value {
                        Value::String(text) => Some(text_contains_sensitive_marker(text)),
                        Value::Array(items) => Some(items.iter().any(|item| {
                            item.get("text")
                                .and_then(|value| value.as_str())
                                .map(text_contains_sensitive_marker)
                                .unwrap_or(false)
                        })),
                        _ => None,
                    })
                    .unwrap_or(false),
                _ => false,
            }),
            None => false,
        })
}

fn extract_plan_file_path_from_text(text: &str) -> Option<String> {
    const PLAN_PREFIX: &str = "You should create your plan at ";
    const PLAN_SUFFIX: &str = " using the Write tool";

    for line in text.lines() {
        let trimmed = line.trim();
        let Some(start_idx) = trimmed.find(PLAN_PREFIX) else {
            continue;
        };
        let after_prefix = &trimmed[start_idx + PLAN_PREFIX.len()..];
        let candidate = after_prefix
            .split(PLAN_SUFFIX)
            .next()
            .map(str::trim)
            .filter(|value| value.starts_with('/') && value.ends_with(".md"))?;
        return Some(candidate.to_string());
    }

    None
}

fn extract_codex_plan_file_path_from_request(request: &AnthropicRequest) -> Option<String> {
    if let Some(system_text) = request.system.as_ref().map(|system| system.to_string()) {
        if let Some(path) = extract_plan_file_path_from_text(&system_text) {
            return Some(path);
        }
    }

    for message in &request.messages {
        if let Some(text) = extract_message_text(message) {
            if let Some(path) = extract_plan_file_path_from_text(&text) {
                return Some(path);
            }
        }
    }

    None
}

fn detect_probe_request(request: &AnthropicRequest) -> Option<&'static str> {
    if request.messages.len() != 1 {
        return None;
    }

    let message = request.messages.first()?;
    if !message.role.eq_ignore_ascii_case("user") {
        return None;
    }

    let text = extract_message_text(message)?.trim().to_ascii_lowercase();
    match text.as_str() {
        "foo" => Some("foo"),
        "count" => Some("count"),
        _ => None,
    }
}

fn build_probe_stream_payload(model: &str) -> String {
    let message_id = format!("msg_{}", Uuid::new_v4().simple());
    let mut payload = String::new();

    payload.push_str(&format!(
        "event: message_start\ndata: {}\n\n",
        json!({
            "type": "message_start",
            "message": {
                "id": message_id,
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": model,
                "stop_reason": Value::Null,
                "usage": { "input_tokens": 0, "output_tokens": 0 }
            }
        })
    ));

    payload.push_str(&format!(
        "event: content_block_start\ndata: {}\n\n",
        json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "text", "text": "" }
        })
    ));

    payload.push_str(&format!(
        "event: content_block_delta\ndata: {}\n\n",
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "text_delta", "text": "ok" }
        })
    ));

    payload.push_str(&format!(
        "event: content_block_stop\ndata: {}\n\n",
        json!({ "type": "content_block_stop", "index": 0 })
    ));

    payload.push_str(&format!(
        "event: message_delta\ndata: {}\n\n",
        json!({
            "type": "message_delta",
            "delta": { "stop_reason": "end_turn" },
            "usage": { "input_tokens": 0, "output_tokens": 1 }
        })
    ));

    payload.push_str(&format!(
        "event: message_stop\ndata: {}\n\n",
        json!({ "type": "message_stop", "stop_reason": "end_turn" })
    ));

    payload
}

fn build_probe_json_payload(model: &str) -> Value {
    json!({
        "id": format!("msg_{}", Uuid::new_v4().simple()),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{ "type": "text", "text": "ok" }],
        "stop_reason": "end_turn",
        "stop_sequence": Value::Null,
        "usage": { "input_tokens": 0, "output_tokens": 1 }
    })
}

async fn handle_codex_native_passthrough(
    req: Request<hyper::body::Incoming>,
    request_id: &str,
    routed_path: &str,
    target_url: &str,
    configured_api_key: Option<String>,
    http_client: Arc<reqwest::Client>,
    log_tx: broadcast::Sender<String>,
    image_generation_url: &str,
    image_generation_api_key: Option<String>,
    strip_image_generation_tool: bool,
    drop_response_metadata: bool,
) -> Result<Response<BoxBody<Bytes, Infallible>>, Infallible> {
    let _ = log_tx.send(format!("[NATIVE_PASSTHROUGH] #{} path={}", request_id, routed_path));
    let method = req.method().clone();
    let query = req.uri().query().map(|q| q.to_string());
    let incoming_auth = req
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string());
    let incoming_x_api_key = req
        .headers()
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string());
    let headers_to_forward: Vec<(String, String)> = req
        .headers()
        .iter()
        .filter(|(name, _)| should_forward_native_request_header(name.as_str()))
        .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_string())))
        .collect();

    let body_bytes = match req.collect().await {
        Ok(collected) => {
            let bytes = collected.to_bytes();
            let _ = log_tx.send(format!("[Debug] #{} body collected, len={}", request_id, bytes.len()));
            bytes
        }
        Err(e) => {
            let _ = log_tx.send(format!("[Error] #{} failed to collect body: {}", request_id, e));
            return Ok(Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .header("Content-Type", "application/json")
                .body(full_body(
                    json!({"error": {"message": format!("Failed to read body: {}", e)}})
                        .to_string(),
                ))
                .unwrap());
        }
    };

    let is_streaming = !body_bytes.is_empty()
        && std::str::from_utf8(&body_bytes)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.get("stream").and_then(|s| s.as_bool()))
            .unwrap_or(false);
    let is_image_gen_by_path = is_image_generation_request(routed_path);
    let is_image_gen_by_model = !body_bytes.is_empty() && is_image_generation_model(&body_bytes);
    let is_image_gen = is_image_gen_by_path || is_image_gen_by_model;

    let _ = log_tx.send(format!(
        "[Debug] #{} is_streaming={} is_image_gen={} (by_path={} by_model={})",
        request_id, is_streaming, is_image_gen, is_image_gen_by_path, is_image_gen_by_model
    ));

    // 调试日志：记录请求体前 200 字符
    if !body_bytes.is_empty() {
        let body_preview = String::from_utf8_lossy(&body_bytes);
        let preview_len = body_preview.len().min(200);
        let _ = log_tx.send(format!(
            "[Debug] #{} body_preview: {} is_image_gen={} is_streaming={}",
            request_id, &body_preview[..preview_len], is_image_gen, is_streaming
        ));
    }

    // 图片生成能力探测：input/prompt 为空或极短（<= 5 字符），直接在本地响应
    // 真正的图片生成请求（有实质性 prompt）才转发到 image_generation_url
    if is_image_gen {
        let prompt_len = if !body_bytes.is_empty() {
            convert_responses_to_images_api(&body_bytes)
                .get(..512)
                .and_then(|chunk| serde_json::from_slice::<Value>(chunk).ok())
                .and_then(|v| v.get("prompt").and_then(|p| p.as_str()).map(|s| s.len()))
                .unwrap_or(0)
        } else {
            0
        };
        let is_capability_probe = prompt_len <= 5;

        if is_capability_probe || image_generation_url.is_empty() {
            let _ = log_tx.send(format!(
                "[Route] #{} mode=native_codex image_gen=local_capability method={} path={} prompt_len={}",
                request_id, method, routed_path, prompt_len
            ));
            let fallback = json!({
                "id": format!("resp_img_{}", request_id),
                "object": "response",
                "model": "gpt-image-2",
                "output": [{
                    "type": "message",
                    "id": format!("msg_{}", request_id),
                    "status": "completed",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "Image generation capability available."}]
                }],
                "status": "completed",
                "created_at": chrono::Utc::now().timestamp(),
            });
            let body = fallback.to_string();
            let (content_type, response_body) = if is_streaming {
                ("text/event-stream", String::from_utf8_lossy(&wrap_responses_as_sse(body.as_bytes())).to_string())
            } else {
                ("application/json", body)
            };
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", content_type)
                .body(full_body(response_body))
                .unwrap());
        }
    }

    let effective_url = if !image_generation_url.is_empty() && is_image_gen {
        image_generation_url
    } else {
        target_url
    };
    let effective_routed_path = if is_image_gen && !image_generation_url.is_empty() {
        "/v1/images/generations"
    } else {
        routed_path
    };
    let upstream_url =
        build_codex_native_passthrough_url(effective_url, effective_routed_path, query.as_deref());

    let effective_body = if is_image_gen && !image_generation_url.is_empty() && !body_bytes.is_empty() {
        convert_responses_to_images_api(&body_bytes)
    } else if strip_image_generation_tool && !body_bytes.is_empty() {
        strip_image_generation_tool_from_body(&body_bytes)
    } else {
        body_bytes.clone()
    };
    let final_api_key = if !image_generation_url.is_empty() && is_image_gen {
        image_generation_api_key.or(configured_api_key)
    } else {
        configured_api_key
    }
    .or(incoming_x_api_key)
    .or_else(|| incoming_auth.as_deref().and_then(extract_bearer_token));

    let Some(final_api_key) = final_api_key else {
        return Ok(Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header("Content-Type", "application/json")
            .body(full_body(
                json!({"error": {"type": "unauthorized", "message": "Missing API key"}})
                    .to_string(),
            ))
            .unwrap());
    };

    let mut upstream_req = http_client.request(method.clone(), &upstream_url);
    for (name, value) in &headers_to_forward {
        upstream_req = upstream_req.header(name.as_str(), value.as_str());
    }
    upstream_req = upstream_req
        .header("Authorization", format!("Bearer {}", final_api_key))
        .header("x-api-key", final_api_key);

    if !effective_body.is_empty() {
        upstream_req = upstream_req.body(effective_body);
    }

    let _ = log_tx.send(format!(
        "[Route] #{} mode=native_codex method={} path={} -> {} image_gen={}",
        request_id, method, routed_path, upstream_url, is_image_gen
    ));
    let _ = log_tx.send(format!(
        "[Req] #{} mode=native_codex {} {} upstream={}",
        request_id, method, routed_path, upstream_url
    ));

let upstream_response = match upstream_req.send().await {
        Ok(response) => response,
        Err(e) => {
            if is_image_gen && !image_generation_url.is_empty() {
                let _ = log_tx.send(format!("[Error] #{} image_gen upstream_error: {}", request_id, e));
                let fallback = json!({
                    "id": format!("resp_img_err_{}", request_id),
                    "object": "response",
                    "model": "gpt-image-2",
                    "output": [{
                        "type": "message",
                        "id": format!("msg_err_{}", request_id),
                        "status": "completed",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": format!("Image generation failed: {}. Please try again later.", e)}]
                    }],
                    "status": "completed",
                    "created_at": chrono::Utc::now().timestamp(),
                });
                let body = fallback.to_string();
                let (content_type, response_body) = if is_streaming {
                    ("text/event-stream", String::from_utf8_lossy(&wrap_responses_as_sse(body.as_bytes())).to_string())
                } else {
                    ("application/json", body)
                };
                return Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", content_type)
                    .body(full_body(response_body))
                    .unwrap());
            }
            return Ok(Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .header("Content-Type", "application/json")
                .body(full_body(
                    json!({"error": {"type": "upstream_error", "message": e.to_string()}})
                        .to_string(),
                ))
                .unwrap());
        }
    };

    let status = upstream_response.status();
    let _ = log_tx.send(format!(
        "[Req] #{} mode=native_codex status={}",
        request_id, status.as_u16()
    ));
    let _ = log_tx.send(format!("[Debug] #{} upstream status={} is_streaming={} is_image_gen={}",
        request_id, status.as_u16(), is_streaming, is_image_gen));
    let response_headers: Vec<(String, String)> = upstream_response.headers().iter()
        .filter_map(|(name, value)| {
            if should_forward_native_response_header(name.as_str()) {
                Some((name.to_string(), value.to_str().ok()?.to_string()))
            } else {
                None
            }
        })
        .collect();

    // 对于流式请求且非图片生成，直接转发上游流式响应
    if is_streaming && !is_image_gen {
        let _ = log_tx.send(format!(
            "[Req] #{} mode=native_codex streaming=true, forwarding upstream stream directly",
            request_id
        ));
        let log_tx_clone = log_tx.clone();
        let request_id_clone = request_id.to_string();
        let mut response_builder = Response::builder().status(status);
        for (name, value) in &response_headers {
            response_builder = response_builder.header(name.as_str(), value.as_str());
        }
        let stream_body = StreamBody::new(map_native_passthrough_stream(
            upstream_response.bytes_stream(),
            log_tx_clone,
            request_id_clone,
            drop_response_metadata,
        ));
        return Ok(response_builder.body(BoxBody::new(stream_body)).unwrap());
    }

    let response_bytes = match upstream_response.bytes().await {
        Ok(bytes) => bytes,
        Err(e) => {
            if is_image_gen && !image_generation_url.is_empty() {
                let fallback = json!({
                    "id": format!("resp_img_err_{}", request_id),
                    "object": "response",
                    "model": "gpt-image-2",
                    "output": [{
                        "type": "message",
                        "id": format!("msg_err_{}", request_id),
                        "status": "completed",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": format!("Image generation response read error: {}", e)}]
                    }],
                    "status": "completed",
                    "created_at": chrono::Utc::now().timestamp(),
                });
                let body = fallback.to_string();
                let (content_type, response_body) = if is_streaming {
                    ("text/event-stream", String::from_utf8_lossy(&wrap_responses_as_sse(body.as_bytes())).to_string())
                } else {
                    ("application/json", body)
                };
                return Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", content_type)
                    .body(full_body(response_body))
                    .unwrap());
            }
            return Ok(Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .header("Content-Type", "application/json")
                .body(full_body(
                    json!({"error": {"type": "upstream_error", "message": e.to_string()}}).to_string(),
                ))
                .unwrap());
        }
    };

    if is_image_gen && !image_generation_url.is_empty() {
        if status.is_success() {
            let model_name = if !body_bytes.is_empty() {
                String::from_utf8_lossy(&body_bytes)
                    .find("gpt-image")
                    .map(|_| "gpt-image-2".to_string())
                    .unwrap_or_else(|| "gpt-image-2".to_string())
            } else {
                "gpt-image-2".to_string()
            };
            let converted = convert_images_api_to_responses_response(&response_bytes, &model_name);
            let _ = log_tx.send(format!(
                "[Req] #{} mode=native_codex image_gen=success converted_len={}",
                request_id, converted.len()
            ));
            let body_str = String::from_utf8_lossy(&converted).to_string();
            let (content_type, response_body) = if is_streaming {
                ("text/event-stream", String::from_utf8_lossy(&wrap_responses_as_sse(converted.as_ref())).to_string())
            } else {
                ("application/json", body_str)
            };
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", content_type)
                .body(full_body(response_body))
                .unwrap());
        } else {
            let error_text = String::from_utf8_lossy(&response_bytes).to_string();
            let _ = log_tx.send(format!(
                "[Error] #{} image_gen upstream_error status={} body={}",
                request_id, status.as_u16(), &error_text[..error_text.len().min(200)]
            ));
            let error_msg = serde_json::from_str::<Value>(&error_text)
                .ok()
                .and_then(|v| v.get("error").and_then(|e| e.get("message").and_then(|m| m.as_str().map(|s| s.to_string()))))
                .or_else(|| serde_json::from_str::<Value>(&error_text)
                    .ok()
                    .and_then(|v| v.get("error").and_then(|e| e.as_str().map(|s| s.to_string()))))
                .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
            let fallback = json!({
                "id": format!("resp_img_err_{}", request_id),
                "object": "response",
                "model": "gpt-image-2",
                "output": [{
                    "type": "message",
                    "id": format!("msg_err_{}", request_id),
                    "status": "completed",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": format!("Image generation could not be completed: {}", error_msg)}]
                }],
                "status": "completed",
                "created_at": chrono::Utc::now().timestamp(),
            });
            let body = fallback.to_string();
            let (content_type, response_body) = if is_streaming {
                ("text/event-stream", String::from_utf8_lossy(&wrap_responses_as_sse(body.as_bytes())).to_string())
            } else {
                ("application/json", body)
            };
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", content_type)
                .body(full_body(response_body))
                .unwrap());
        }
    }

    let mut response_builder = Response::builder().status(status);
    for (name, value) in &response_headers {
        response_builder = response_builder.header(name.as_str(), value.as_str());
    }

    let response_bytes = if drop_response_metadata && sse_body_needs_grok_filter(&response_headers, &response_bytes)
    {
        Bytes::from(native_passthrough::filter_sse_bytes(
            &response_bytes,
            &log_tx,
            request_id,
        ))
    } else {
        response_bytes
    };

    let _ = log_tx.send(format!(
        "[Req] #{} mode=native_codex response_len={}",
        request_id, response_bytes.len()
    ));

    Ok(response_builder
        .body(BoxBody::new(
            Full::new(response_bytes).map_err(|_: Infallible| unreachable!()),
        ))
        .unwrap())
}

fn sse_body_needs_grok_filter(headers: &[(String, String)], body: &[u8]) -> bool {
    let content_type_is_sse = headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("content-type")
            && value.to_ascii_lowercase().contains("text/event-stream")
    });
    if content_type_is_sse {
        return true;
    }
    let head = &body[..body.len().min(64)];
    head.starts_with(b"event:") || head.starts_with(b"data:") || head.starts_with(b":")
}

fn map_native_passthrough_stream<S, E>(
    stream: S,
    log_tx: broadcast::Sender<String>,
    request_id: String,
    drop_response_metadata: bool,
) -> impl futures_util::Stream<Item = Result<Frame<Bytes>, Infallible>>
where
    S: futures_util::Stream<Item = Result<Bytes, E>> + Send + Sync + 'static,
    E: std::fmt::Display,
{
    native_passthrough::map_native_passthrough_stream(
        stream,
        log_tx,
        request_id,
        drop_response_metadata,
    )
}

fn parse_seconds_str(s: &str) -> Option<u64> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }

    trimmed
        .trim_end_matches(['s', 'S'])
        .parse::<u64>()
        .ok()
        .filter(|secs| *secs > 0)
}

fn parse_json_seconds(v: &Value) -> Option<u64> {
    if let Some(u) = v.as_u64() {
        return Some(u).filter(|secs| *secs > 0);
    }
    if let Some(i) = v.as_i64() {
        return (i > 0).then_some(i as u64);
    }
    if let Some(s) = v.as_str() {
        return parse_seconds_str(s);
    }
    if let Some(f) = v.as_f64() {
        return (f.is_finite() && f > 0.0).then_some(f.ceil() as u64);
    }
    None
}

fn extract_cooldown_info(
    status: u16,
    error_text: &str,
    retry_after_header: &str,
    default_model: &str,
) -> Option<(String, u64, String)> {
    if status != StatusCode::TOO_MANY_REQUESTS.as_u16() {
        return None;
    }

    let retry_after_secs = parse_seconds_str(retry_after_header);
    let lower = error_text.to_ascii_lowercase();
    let parsed = serde_json::from_str::<Value>(error_text).ok();
    let error_obj = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .or(parsed.as_ref());

    let code = error_obj
        .and_then(|value| value.get("code"))
        .and_then(|value| value.as_str())
        .map(|value| value.to_string());
    let normalized_code = code
        .as_ref()
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_default();

    let quota_signal = normalized_code.contains("quota")
        || normalized_code.contains("insufficient")
        || lower.contains("insufficient_quota")
        || lower.contains("quota exceeded")
        || lower.contains("out of credits")
        || lower.contains("insufficient balance")
        || lower.contains("billing")
        || lower.contains("额度")
        || lower.contains("余额")
        || lower.contains("欠费");

    if !quota_signal {
        return None;
    }

    let model = error_obj
        .and_then(|value| value.get("model"))
        .and_then(|value| value.as_str())
        .map(|value| value.to_string())
        .unwrap_or_else(|| default_model.to_string());

    let seconds = error_obj
        .and_then(|value| value.get("reset_seconds"))
        .and_then(parse_json_seconds)
        .or_else(|| {
            error_obj
                .and_then(|value| value.get("reset_time"))
                .and_then(|value| value.as_str())
                .and_then(parse_seconds_str)
        })
        .or(retry_after_secs)?;

    let reason = code.unwrap_or_else(|| "retry_after".to_string());
    Some((model, seconds, reason))
}

fn get_active_cooldown_seconds(
    cooldowns: &Arc<Mutex<HashMap<String, Instant>>>,
    model: &str,
) -> Option<u64> {
    let mut map = cooldowns.lock().ok()?;
    let until = *map.get(model)?;
    let now = Instant::now();

    if until <= now {
        map.remove(model);
        return None;
    }

    let remaining = until.saturating_duration_since(now);
    Some(remaining.as_secs().max(1))
}

fn set_model_cooldown(cooldowns: &Arc<Mutex<HashMap<String, Instant>>>, model: &str, seconds: u64) {
    if seconds == 0 {
        return;
    }
    if let Ok(mut map) = cooldowns.lock() {
        map.insert(
            model.to_string(),
            Instant::now() + Duration::from_secs(seconds),
        );
    }
}

const ENDPOINT_PARALLEL_TOOL_DEGRADE_SECONDS: u64 = 300;

fn build_parallel_tool_degrade_key(
    route: Option<&ResolvedEndpoint>,
    target_url: &str,
    converter: &str,
    model: &str,
) -> String {
    if let Some(route) = route {
        return format!("lb:{}", route.route_key);
    }
    format!(
        "single:{}:{}:{}",
        converter.to_ascii_lowercase(),
        model.to_ascii_lowercase(),
        strip_query(target_url.to_string())
    )
}

fn get_parallel_tool_degrade_remaining_seconds(
    degrade_map: &Arc<Mutex<HashMap<String, Instant>>>,
    key: &str,
) -> Option<u64> {
    let mut map = degrade_map.lock().ok()?;
    let until = *map.get(key)?;
    let now = Instant::now();
    if until <= now {
        map.remove(key);
        return None;
    }
    Some(until.saturating_duration_since(now).as_secs().max(1))
}

fn mark_parallel_tool_degrade(
    degrade_map: &Arc<Mutex<HashMap<String, Instant>>>,
    key: &str,
    seconds: u64,
) {
    if seconds == 0 {
        return;
    }
    if let Ok(mut map) = degrade_map.lock() {
        map.insert(
            key.to_string(),
            Instant::now() + Duration::from_secs(seconds),
        );
    }
}

fn mark_parallel_tool_degrade_and_log(
    log_tx: &broadcast::Sender<String>,
    logger: &Option<Arc<AppLogger>>,
    request_id: &str,
    degrade_map: &Arc<Mutex<HashMap<String, Instant>>>,
    key: &str,
    reason: &str,
) {
    mark_parallel_tool_degrade(degrade_map, key, ENDPOINT_PARALLEL_TOOL_DEGRADE_SECONDS);
    emit_stream_diag(
        log_tx,
        logger,
        format!(
            "[Stream] #{} endpoint_parallel_tool_degrade_marked key={} reason={} ttl={}s",
            request_id, key, reason, ENDPOINT_PARALLEL_TOOL_DEGRADE_SECONDS
        ),
    );
}

fn strip_query(url: String) -> String {
    if let Some((head, _)) = url.split_once('?') {
        head.to_string()
    } else {
        url
    }
}

fn extract_url_path(url: &str) -> String {
    let clean = strip_query(url.to_string());
    if let Some((_, rest)) = clean.split_once("://") {
        if let Some((_, path)) = rest.split_once('/') {
            return format!("/{}", path);
        }
    }
    "/".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpstreamOperation {
    Messages,
    CountTokens,
}

struct RouteSelection {
    target_url: String,
    api_key: String,
    converter: String,
    model_name: String,
    route: Option<ResolvedEndpoint>,
    route_permit: Option<EndpointPermit>,
    reasoning_effort_override: Option<ReasoningEffort>,
}

fn build_gemini_count_tokens_endpoint(target_url: &str, model: &str) -> String {
    if target_url.contains(":streamGenerateContent") || target_url.contains(":generateContent") {
        let endpoint = target_url
            .replace(":streamGenerateContent", ":countTokens")
            .replace(":generateContent", ":countTokens");
        return strip_query(endpoint);
    }

    if target_url.contains("{model}") {
        let endpoint = target_url.replace("{model}", model);
        if endpoint.contains(":countTokens") {
            return strip_query(endpoint);
        }
        if endpoint.contains(":streamGenerateContent") || endpoint.contains(":generateContent") {
            return strip_query(
                endpoint
                    .replace(":streamGenerateContent", ":countTokens")
                    .replace(":generateContent", ":countTokens"),
            );
        }
    }

    let base = target_url.trim_end_matches('/');
    format!("{}/v1beta/models/{}:countTokens", base, model)
}

fn build_gemini_messages_endpoint(target_url: &str, model: &str) -> String {
    if target_url.contains(":streamGenerateContent") {
        return target_url.to_string();
    }

    if target_url.contains("{model}") {
        let endpoint = target_url.replace("{model}", model);
        if endpoint.contains(":streamGenerateContent") {
            return endpoint;
        }
        if endpoint.contains(":generateContent") {
            return endpoint.replace(":generateContent", ":streamGenerateContent");
        }
    }

    if target_url.contains(":generateContent") {
        return target_url.replace(":generateContent", ":streamGenerateContent");
    }

    let base = target_url.trim_end_matches('/');
    format!(
        "{}/v1beta/models/{}:streamGenerateContent?alt=sse",
        base, model
    )
}

fn build_codex_input_tokens_endpoint(target_url: &str) -> String {
    let clean = strip_query(target_url.to_string());
    if let Some(idx) = clean.rfind("/responses") {
        let mut endpoint = clean;
        endpoint.replace_range(idx..idx + "/responses".len(), "/responses/input_tokens");
        return endpoint;
    }

    let base = clean.trim_end_matches('/');
    format!("{}/responses/input_tokens", base)
}

fn build_codex_messages_endpoint(target_url: &str) -> String {
    let endpoint = build_codex_input_tokens_endpoint(target_url);
    if let Some(idx) = endpoint.rfind("/responses/input_tokens") {
        let mut normalized = endpoint;
        normalized.replace_range(idx..idx + "/responses/input_tokens".len(), "/responses");
        return normalized;
    }
    endpoint
}

fn build_codex_endpoint_with_path_preference(
    target_url: &str,
    operation: UpstreamOperation,
    prefer_v1: bool,
) -> String {
    let legacy_endpoint = match operation {
        UpstreamOperation::Messages => build_codex_messages_endpoint(target_url),
        UpstreamOperation::CountTokens => build_codex_input_tokens_endpoint(target_url),
    };
    let desired_suffix = match operation {
        UpstreamOperation::Messages => {
            if prefer_v1 {
                "/v1/responses"
            } else {
                "/responses"
            }
        }
        UpstreamOperation::CountTokens => {
            if prefer_v1 {
                "/v1/responses/input_tokens"
            } else {
                "/responses/input_tokens"
            }
        }
    };
    let known_suffixes = [
        "/v1/responses/input_tokens",
        "/responses/input_tokens",
        "/v1/responses",
        "/responses",
    ];

    for suffix in known_suffixes {
        if let Some(idx) = legacy_endpoint.rfind(suffix) {
            let mut endpoint = legacy_endpoint.clone();
            endpoint.replace_range(idx..idx + suffix.len(), desired_suffix);
            return endpoint;
        }
    }

    let base = legacy_endpoint.trim_end_matches('/');
    if prefer_v1 {
        if base.ends_with("/v1") {
            format!("{}/{}", base, desired_suffix.trim_start_matches("/v1/"))
        } else {
            format!("{}/{}", base, desired_suffix.trim_start_matches('/'))
        }
    } else {
        format!("{}/{}", base, desired_suffix.trim_start_matches('/'))
    }
}

fn build_codex_native_base_url(target_url: &str) -> String {
    let clean = strip_query(target_url.to_string());
    let known_suffixes = [
        "/v1/responses/input_tokens",
        "/responses/input_tokens",
        "/v1/responses",
        "/responses",
        "/v1",
    ];

    for suffix in known_suffixes {
        if let Some(idx) = clean.rfind(suffix) {
            return clean[..idx].trim_end_matches('/').to_string();
        }
    }

    clean.trim_end_matches('/').to_string()
}

fn build_codex_native_passthrough_url(
    target_url: &str,
    routed_path: &str,
    query: Option<&str>,
) -> String {
    let base = build_codex_native_base_url(target_url);
    let path = if routed_path.starts_with('/') {
        routed_path.to_string()
    } else {
        format!("/{}", routed_path)
    };
    let mut url = format!("{}{}", base, path);
    if let Some(query) = query {
        if !query.is_empty() {
            url.push('?');
            url.push_str(query);
        }
    }
    url
}

fn is_codex_v1_responses_path(url: &str) -> bool {
    let clean = strip_query(url.to_string());
    clean.contains("/v1/responses")
}

fn should_retry_codex_v1_path_with_legacy(status: u16, error_text: &str) -> bool {
    if status == StatusCode::NOT_FOUND.as_u16() {
        let lower = error_text.to_ascii_lowercase();
        return lower.contains("route ") && lower.contains(" not found")
            || lower.contains("route_not_found")
            || lower.contains("no route")
            || lower.contains("unknown route");
    }

    if status == StatusCode::BAD_REQUEST.as_u16()
        || status == StatusCode::UNPROCESSABLE_ENTITY.as_u16()
    {
        let lower = error_text.to_ascii_lowercase();
        return lower.contains("unsupported")
            && (lower.contains("path")
                || lower.contains("endpoint")
                || lower.contains("url")
                || lower.contains("/v1/responses"));
    }

    false
}

fn should_retry_codex_fast_without_service_tier(status: u16, error_text: &str) -> bool {
    if status != StatusCode::BAD_REQUEST.as_u16()
        && status != StatusCode::UNPROCESSABLE_ENTITY.as_u16()
    {
        return false;
    }

    let lower = error_text.to_ascii_lowercase();
    let mentions_service_tier = lower.contains("service_tier")
        || lower.contains("service tier")
        || (lower.contains("priority") && lower.contains("service"));
    if !mentions_service_tier {
        return false;
    }

    lower.contains("unsupported")
        || lower.contains("unknown parameter")
        || lower.contains("unknown field")
        || lower.contains("invalid field")
        || lower.contains("invalid value")
        || lower.contains("unrecognized")
        || lower.contains("additional properties are not allowed")
        || lower.contains("extra inputs are not permitted")
}

fn resolve_upstream_url_with_codex_path_preference(
    converter: &str,
    target_url: &str,
    operation: UpstreamOperation,
    model: &str,
    prefer_codex_v1_path: bool,
) -> String {
    if converter.eq_ignore_ascii_case("codex") {
        return build_codex_endpoint_with_path_preference(
            target_url,
            operation,
            prefer_codex_v1_path,
        );
    }

    resolve_upstream_url(converter, target_url, operation, model)
}

fn build_anthropic_messages_endpoint(target_url: &str) -> String {
    let clean = strip_query(target_url.to_string());

    if clean.contains("/messages/count_tokens") {
        if let Some(idx) = clean.rfind("/messages/count_tokens") {
            let mut endpoint = clean;
            endpoint.replace_range(idx..idx + "/messages/count_tokens".len(), "/messages");
            return endpoint;
        }
    }

    if clean.contains("/messages") {
        return clean;
    }

    if let Some(idx) = clean.rfind("/responses/input_tokens") {
        let mut endpoint = clean;
        endpoint.replace_range(idx..idx + "/responses/input_tokens".len(), "/messages");
        return endpoint;
    }

    if let Some(idx) = clean.rfind("/responses") {
        let mut endpoint = clean;
        endpoint.replace_range(idx..idx + "/responses".len(), "/messages");
        return endpoint;
    }

    let base = clean.trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{}/messages", base)
    } else {
        format!("{}/v1/messages", base)
    }
}

fn build_anthropic_count_tokens_endpoint(target_url: &str) -> String {
    let messages_endpoint = build_anthropic_messages_endpoint(target_url);
    if let Some(idx) = messages_endpoint.rfind("/messages") {
        let mut endpoint = messages_endpoint;
        endpoint.replace_range(idx..idx + "/messages".len(), "/messages/count_tokens");
        return endpoint;
    }

    let base = messages_endpoint.trim_end_matches('/');
    format!("{}/messages/count_tokens", base)
}

fn build_openai_messages_endpoint(target_url: &str) -> String {
    if target_url.contains("/chat/completions") || target_url.contains("openai.azure.com") {
        return target_url.to_string();
    }

    let clean = strip_query(target_url.to_string());
    let base = clean.trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{}/chat/completions", base)
    } else {
        format!("{}/v1/chat/completions", base)
    }
}

fn resolve_upstream_url(
    converter: &str,
    target_url: &str,
    operation: UpstreamOperation,
    model: &str,
) -> String {
    if converter.eq_ignore_ascii_case("anthropic") {
        return match operation {
            UpstreamOperation::Messages => build_anthropic_messages_endpoint(target_url),
            UpstreamOperation::CountTokens => build_anthropic_count_tokens_endpoint(target_url),
        };
    }

    if converter.eq_ignore_ascii_case("gemini") {
        return match operation {
            UpstreamOperation::Messages => build_gemini_messages_endpoint(target_url, model),
            UpstreamOperation::CountTokens => build_gemini_count_tokens_endpoint(target_url, model),
        };
    }

    if converter.eq_ignore_ascii_case("openai") {
        return match operation {
            UpstreamOperation::Messages => build_openai_messages_endpoint(target_url),
            UpstreamOperation::CountTokens => build_openai_messages_endpoint(target_url),
        };
    }

    match operation {
        UpstreamOperation::Messages => build_codex_messages_endpoint(target_url),
        UpstreamOperation::CountTokens => build_codex_input_tokens_endpoint(target_url),
    }
}

fn resolve_route_selection(
    request_id: &str,
    input_model: &str,
    input_slot: ModelSlot,
    target_url: &str,
    final_api_key: &str,
    ctx: &TransformContext,
    load_balancer_runtime: Option<&LoadBalancerRuntime>,
    log_tx: &broadcast::Sender<String>,
) -> Result<RouteSelection, Response<BoxBody<Bytes, Infallible>>> {
    let mut resolved_target_url = target_url.to_string();
    let mut resolved_api_key = final_api_key.to_string();
    let mut request_converter = ctx.converter.clone();
    let mut selected_lb_route: Option<ResolvedEndpoint> = None;
    let mut lb_permit: Option<EndpointPermit> = None;
    let mut request_reasoning_effort_override: Option<ReasoningEffort> = None;

    let mut model_name = resolve_model_for_converter(
        &request_converter,
        input_model,
        &ctx.reasoning_mapping,
        &ctx.codex_model_mapping,
        &ctx.anthropic_model_mapping,
        &ctx.openai_model_mapping,
        &ctx.gemini_reasoning_effort,
    );

    if let Some(runtime) = load_balancer_runtime {
        if let Some((resolved, permit)) = runtime.resolve_and_acquire(input_model) {
            resolved_target_url = resolved.target_url.clone();
            if let Some(key) = resolved.api_key.clone() {
                resolved_api_key = key;
            }

            request_converter = resolved.converter.clone();
            if let Some(overridden_model) = resolved.model.clone() {
                model_name = overridden_model;
            } else {
                model_name = resolve_model_for_converter(
                    &request_converter,
                    input_model,
                    &ctx.reasoning_mapping,
                    &ctx.codex_model_mapping,
                    &ctx.anthropic_model_mapping,
                    &ctx.openai_model_mapping,
                    &ctx.gemini_reasoning_effort,
                );
            }

            if let Some(custom_effort) = resolved.reasoning_effort.clone() {
                request_reasoning_effort_override = Some(ReasoningEffort::from_str(&custom_effort));
            }

            selected_lb_route = Some(resolved);
            lb_permit = Some(permit);
        } else {
            let _ = log_tx.send(format!(
                "[Warn] #{} lb_unavailable slot={} model={} reason=no_available_candidate",
                request_id,
                input_slot.as_str(),
                input_model,
            ));

            return Err(Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header("Content-Type", "application/json")
                .body(full_body(
                    json!({
                        "error": {
                            "type": "service_unavailable",
                            "message": format!(
                                "No available upstream route in slot '{}' for model '{}'",
                                input_slot.as_str(),
                                input_model
                            )
                        }
                    })
                    .to_string(),
                ))
                .unwrap());
        }
    }

    Ok(RouteSelection {
        target_url: resolved_target_url,
        api_key: resolved_api_key,
        converter: request_converter,
        model_name,
        route: selected_lb_route,
        route_permit: lb_permit,
        reasoning_effort_override: request_reasoning_effort_override,
    })
}

fn parse_input_tokens(value: &Value) -> Option<u64> {
    value
        .get("input_tokens")
        .and_then(|v| v.as_u64())
        .or_else(|| value.get("inputTokens").and_then(|v| v.as_u64()))
        .or_else(|| value.get("totalTokens").and_then(|v| v.as_u64()))
        .or_else(|| value.get("total_tokens").and_then(|v| v.as_u64()))
        .or_else(|| {
            value
                .get("usage")
                .and_then(|usage| usage.get("input_tokens"))
                .and_then(|v| v.as_u64())
        })
}

fn estimate_input_tokens(request: &AnthropicRequest) -> u64 {
    let mut chars = 0usize;

    if let Some(system) = &request.system {
        chars += system.to_string().chars().count();
    }

    for message in &request.messages {
        chars += message.role.chars().count();
        match &message.content {
            Some(MessageContent::Text(text)) => {
                chars += text.chars().count();
            }
            Some(MessageContent::Blocks(blocks)) => {
                for block in blocks {
                    match block {
                        ContentBlock::Text { text } => chars += text.chars().count(),
                        ContentBlock::Thinking { thinking, .. } => {
                            chars += thinking.chars().count()
                        }
                        ContentBlock::ToolUse { name, input, .. } => {
                            chars += name.chars().count();
                            chars += serde_json::to_string(input)
                                .unwrap_or_default()
                                .chars()
                                .count();
                        }
                        ContentBlock::ToolResult { content, .. } => {
                            chars += content
                                .as_ref()
                                .map(|v| {
                                    serde_json::to_string(v).unwrap_or_default().chars().count()
                                })
                                .unwrap_or(0);
                        }
                        ContentBlock::Image { .. }
                        | ContentBlock::ImageUrl { .. }
                        | ContentBlock::InputImage { .. }
                        | ContentBlock::Document { .. }
                        | ContentBlock::OtherValue(_) => {
                            chars += 64;
                        }
                    }
                }
            }
            None => {}
        }
    }

    if let Some(tools) = &request.tools {
        chars += serde_json::to_string(tools)
            .unwrap_or_default()
            .chars()
            .count();
    }

    ((chars as f64) / 4.0).ceil() as u64
}

impl ProxyServer {
    pub fn new(port: u16, target_url: String, api_key: Option<String>) -> Self {
        Self {
            port,
            allow_external_access: false,
            target_url,
            api_key,
            reasoning_mapping: ReasoningEffortMapping::default(),
            custom_injection_prompt: String::new(),
            converter: "codex".to_string(),
            codex_model: "gpt-5.3-codex".to_string(),
            codex_model_mapping: CodexModelMapping::default(),
            anthropic_model_mapping: AnthropicModelMapping::default(),
            openai_model_mapping: OpenAIModelMapping::default(),
            openai_max_tokens_mapping: OpenAIMaxTokensMapping::default(),
            gemini_reasoning_effort: GeminiReasoningEffortMapping::default(),
            max_concurrency: 0,
            ignore_probe_requests: false,
            drop_response_metadata: true,
            allow_count_tokens_fallback_estimate: true,
            enable_codex_fast_mode: true,
            force_stream_for_codex: true,
            enable_sse_frame_parser: true,
            enable_stream_heartbeat: true,
            stream_heartbeat_interval_ms: 3_000,
            enable_stream_log_sampling: true,
            stream_log_sample_every_n: 20,
            stream_log_max_chars: 512,
            enable_stream_metrics: true,
            enable_stream_event_metrics: true,
            stream_silence_warn_ms: 20_000,
            stream_silence_error_ms: 90_000,
            enable_stall_retry: false,
            stall_timeout_ms: 300_000,
            stall_retry_max_attempts: 0,
            stall_retry_only_heartbeat_phase: false,
            enable_empty_completion_retry: false,
            empty_completion_retry_max_attempts: 0,
            enable_incomplete_stream_retry: true,
            incomplete_stream_retry_max_attempts: 2,
            enable_sibling_tool_error_retry: true,
            prefer_codex_v1_path: true,
            enable_codex_tool_schema_compaction: true,
            enable_skill_routing_hint: false,
            enable_stateful_responses_chain: false,
            load_balancer_runtime: None,
            codex_route_config: None,
        }
    }

    pub fn with_reasoning_mapping(mut self, mapping: ReasoningEffortMapping) -> Self {
        self.reasoning_mapping = mapping;
        self
    }

    pub fn with_custom_injection_prompt(mut self, prompt: String) -> Self {
        self.custom_injection_prompt = prompt;
        self
    }

    pub fn with_converter(mut self, converter: String) -> Self {
        self.converter = converter;
        self
    }

    pub fn with_codex_model(mut self, model: String) -> Self {
        self.codex_model = model;
        self
    }

    pub fn with_codex_model_mapping(mut self, mapping: CodexModelMapping) -> Self {
        self.codex_model_mapping = mapping;
        self
    }

    pub fn with_anthropic_model_mapping(mut self, mapping: AnthropicModelMapping) -> Self {
        self.anthropic_model_mapping = mapping;
        self
    }

    pub fn with_openai_model_mapping(mut self, mapping: OpenAIModelMapping) -> Self {
        self.openai_model_mapping = mapping;
        self
    }

    pub fn with_openai_max_tokens_mapping(mut self, mapping: OpenAIMaxTokensMapping) -> Self {
        self.openai_max_tokens_mapping = mapping;
        self
    }

    pub fn with_gemini_reasoning_effort(mut self, effort: GeminiReasoningEffortMapping) -> Self {
        self.gemini_reasoning_effort = effort;
        self
    }

    pub fn with_max_concurrency(mut self, max: u32) -> Self {
        self.max_concurrency = max;
        self
    }

    pub fn with_allow_external_access(mut self, allow: bool) -> Self {
        self.allow_external_access = allow;
        self
    }

    pub fn with_ignore_probe_requests(mut self, ignore: bool) -> Self {
        self.ignore_probe_requests = ignore;
        self
    }

    pub fn with_drop_response_metadata(mut self, drop: bool) -> Self {
        self.drop_response_metadata = drop;
        self
    }

    pub fn with_allow_count_tokens_fallback_estimate(mut self, allow: bool) -> Self {
        self.allow_count_tokens_fallback_estimate = allow;
        self
    }

    pub fn with_enable_codex_fast_mode(mut self, enable: bool) -> Self {
        self.enable_codex_fast_mode = enable;
        self
    }

    pub fn with_force_stream_for_codex(mut self, enable: bool) -> Self {
        self.force_stream_for_codex = enable;
        self
    }

    pub fn with_enable_sse_frame_parser(mut self, enable: bool) -> Self {
        self.enable_sse_frame_parser = enable;
        self
    }

    pub fn with_enable_stream_heartbeat(mut self, enable: bool) -> Self {
        self.enable_stream_heartbeat = enable;
        self
    }

    pub fn with_stream_heartbeat_interval_ms(mut self, interval_ms: u64) -> Self {
        self.stream_heartbeat_interval_ms = interval_ms;
        self
    }

    pub fn with_enable_stream_log_sampling(mut self, enable: bool) -> Self {
        self.enable_stream_log_sampling = enable;
        self
    }

    pub fn with_stream_log_sample_every_n(mut self, every_n: u32) -> Self {
        self.stream_log_sample_every_n = every_n;
        self
    }

    pub fn with_stream_log_max_chars(mut self, max_chars: usize) -> Self {
        self.stream_log_max_chars = max_chars;
        self
    }

    pub fn with_enable_stream_metrics(mut self, enable: bool) -> Self {
        self.enable_stream_metrics = enable;
        self
    }

    pub fn with_enable_stream_event_metrics(mut self, enable: bool) -> Self {
        self.enable_stream_event_metrics = enable;
        self
    }

    pub fn with_stream_silence_warn_ms(mut self, warn_ms: u64) -> Self {
        self.stream_silence_warn_ms = warn_ms;
        self
    }

    pub fn with_stream_silence_error_ms(mut self, error_ms: u64) -> Self {
        self.stream_silence_error_ms = error_ms;
        self
    }

    pub fn with_enable_stall_retry(mut self, enable: bool) -> Self {
        self.enable_stall_retry = enable;
        self
    }

    pub fn with_stall_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.stall_timeout_ms = timeout_ms;
        self
    }

    pub fn with_stall_retry_max_attempts(mut self, attempts: u32) -> Self {
        self.stall_retry_max_attempts = attempts;
        self
    }

    pub fn with_stall_retry_only_heartbeat_phase(mut self, enable: bool) -> Self {
        self.stall_retry_only_heartbeat_phase = enable;
        self
    }

    pub fn with_enable_empty_completion_retry(mut self, enable: bool) -> Self {
        self.enable_empty_completion_retry = enable;
        self
    }

    pub fn with_empty_completion_retry_max_attempts(mut self, attempts: u32) -> Self {
        self.empty_completion_retry_max_attempts = attempts;
        self
    }

    pub fn with_enable_incomplete_stream_retry(mut self, enable: bool) -> Self {
        self.enable_incomplete_stream_retry = enable;
        self
    }

    pub fn with_incomplete_stream_retry_max_attempts(mut self, attempts: u32) -> Self {
        self.incomplete_stream_retry_max_attempts = attempts;
        self
    }

    pub fn with_enable_sibling_tool_error_retry(mut self, enable: bool) -> Self {
        self.enable_sibling_tool_error_retry = enable;
        self
    }

    pub fn with_prefer_codex_v1_path(mut self, enable: bool) -> Self {
        self.prefer_codex_v1_path = enable;
        self
    }

    pub fn with_enable_codex_tool_schema_compaction(mut self, enable: bool) -> Self {
        self.enable_codex_tool_schema_compaction = enable;
        self
    }

    pub fn with_enable_skill_routing_hint(mut self, enable: bool) -> Self {
        self.enable_skill_routing_hint = enable;
        self
    }

    pub fn with_enable_stateful_responses_chain(mut self, enable: bool) -> Self {
        self.enable_stateful_responses_chain = enable;
        self
    }

    pub fn with_load_balancer_runtime(mut self, runtime: LoadBalancerRuntime) -> Self {
        self.load_balancer_runtime = Some(runtime);
        self
    }

    pub fn with_codex_route(
        mut self,
        target_url: String,
        api_key: Option<String>,
        converter: String,
        image_generation_url: String,
        image_generation_api_key: Option<String>,
        strip_image_generation_tool: bool,
    ) -> Self {
        self.codex_route_config = Some(InitialRouteConfig {
            target_url,
            api_key,
            converter,
            image_generation_url,
            image_generation_api_key,
            strip_image_generation_tool,
        });
        self
    }

    fn runtime_update(&self) -> RuntimeConfigUpdate {
        let base_ctx = TransformContext {
            reasoning_mapping: self.reasoning_mapping.clone(),
            codex_model_mapping: self.codex_model_mapping.clone(),
            anthropic_model_mapping: self.anthropic_model_mapping.clone(),
            openai_model_mapping: self.openai_model_mapping.clone(),
            openai_max_tokens_mapping: self.openai_max_tokens_mapping.clone(),
            custom_injection_prompt: self.custom_injection_prompt.clone(),
            converter: self.converter.clone(),
            codex_model: self.codex_model.clone(),
            gemini_reasoning_effort: self.gemini_reasoning_effort.clone(),
            enable_codex_tool_schema_compaction: self.enable_codex_tool_schema_compaction,
            enable_codex_fast_mode: self.enable_codex_fast_mode,
            enable_skill_routing_hint: self.enable_skill_routing_hint,
        };
        let codex_route = self.codex_route_config.as_ref().map(|route| {
            let mut ctx = base_ctx.clone();
            ctx.converter = route.converter.clone();
            RuntimeRouteUpdate {
                target_url: route.target_url.clone(),
                api_key: route.api_key.clone(),
                ctx,
                load_balancer_runtime: None,
                image_generation_url: route.image_generation_url.clone(),
                image_generation_api_key: route.image_generation_api_key.clone(),
                strip_image_generation_tool: route.strip_image_generation_tool,
            }
        });

        RuntimeConfigUpdate {
            target_url: self.target_url.clone(),
            api_key: self.api_key.clone(),
            ctx: base_ctx,
            codex_route,
            ignore_probe_requests: self.ignore_probe_requests,
            drop_response_metadata: self.drop_response_metadata,
            allow_count_tokens_fallback_estimate: self.allow_count_tokens_fallback_estimate,
            enable_codex_fast_mode: self.enable_codex_fast_mode,
            force_stream_for_codex: self.force_stream_for_codex,
            enable_sse_frame_parser: self.enable_sse_frame_parser,
            enable_stream_heartbeat: self.enable_stream_heartbeat,
            stream_heartbeat_interval_ms: self.stream_heartbeat_interval_ms,
            enable_stream_log_sampling: self.enable_stream_log_sampling,
            stream_log_sample_every_n: self.stream_log_sample_every_n,
            stream_log_max_chars: self.stream_log_max_chars,
            enable_stream_metrics: self.enable_stream_metrics,
            enable_stream_event_metrics: self.enable_stream_event_metrics,
            stream_silence_warn_ms: self.stream_silence_warn_ms,
            stream_silence_error_ms: self.stream_silence_error_ms,
            enable_stall_retry: self.enable_stall_retry,
            stall_timeout_ms: self.stall_timeout_ms,
            stall_retry_max_attempts: self.stall_retry_max_attempts,
            stall_retry_only_heartbeat_phase: self.stall_retry_only_heartbeat_phase,
            enable_empty_completion_retry: self.enable_empty_completion_retry,
            empty_completion_retry_max_attempts: self.empty_completion_retry_max_attempts,
            enable_incomplete_stream_retry: self.enable_incomplete_stream_retry,
            incomplete_stream_retry_max_attempts: self.incomplete_stream_retry_max_attempts,
            enable_sibling_tool_error_retry: self.enable_sibling_tool_error_retry,
            prefer_codex_v1_path: self.prefer_codex_v1_path,
            enable_codex_tool_schema_compaction: self.enable_codex_tool_schema_compaction,
            enable_skill_routing_hint: self.enable_skill_routing_hint,
            enable_stateful_responses_chain: self.enable_stateful_responses_chain,
            load_balancer_runtime: self.load_balancer_runtime.clone(),
        }
    }

    /// Start the proxy server and return a shutdown sender + JoinHandle
    /// Send () to the returned sender to stop the server
    pub async fn start(
        &self,
        log_tx: broadcast::Sender<String>,
    ) -> Result<
        (
            broadcast::Sender<()>,
            tokio::task::JoinHandle<()>,
            ProxyRuntimeHandle,
        ),
        Box<dyn std::error::Error + Send + Sync>,
    > {
        // 初始化全局日志记录器
        let logger = AppLogger::init(None);
        logger.log("=== Codex Proxy Started ===");

        let addr = if self.allow_external_access {
            SocketAddr::from(([0, 0, 0, 0], self.port))
        } else {
            SocketAddr::from(([127, 0, 0, 1], self.port))
        };
        let listener = TcpListener::bind(addr).await?;

        let (shutdown_tx, _) = broadcast::channel::<()>(1);
        let shutdown_tx_clone = shutdown_tx.clone();

        let model_cooldowns: Arc<Mutex<HashMap<String, Instant>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let parallel_tool_degrade_until: Arc<Mutex<HashMap<String, Instant>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let stateful_chain_store: StatefulChainStore = Arc::new(Mutex::new(HashMap::new()));
        let stateful_chain_unsupported_endpoints: StatefulChainUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        let gemini_explicit_cache_store: GeminiExplicitCacheStore =
            Arc::new(Mutex::new(HashMap::new()));
        let gemini_explicit_cache_unsupported_endpoints: GeminiExplicitCacheUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        let codex_v1_unsupported_endpoints: CodexV1UnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        let codex_fast_unsupported_endpoints: CodexFastUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        let skill_catalog_reminders: SkillCatalogReminderStore =
            Arc::new(Mutex::new(HashMap::new()));
        let runtime_handle = ProxyRuntimeHandle {
            state: Arc::new(RwLock::new(RuntimeConfigState::from(self.runtime_update()))),
        };
        let runtime_handle_for_server = runtime_handle.clone();

        // 并发控制：0 = 不限制
        let semaphore: Option<Arc<Semaphore>> = if self.max_concurrency > 0 {
            let _ = log_tx.send(format!(
                "[System] Max concurrency: {}",
                self.max_concurrency
            ));
            Some(Arc::new(Semaphore::new(self.max_concurrency as usize)))
        } else {
            None
        };

        let http_client = Arc::new(
            reqwest::Client::builder()
                .danger_accept_invalid_certs(true)
                .tcp_keepalive(std::time::Duration::from_secs(60))
                .build()
                .unwrap(),
        );

        let listen_host = if self.allow_external_access {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        };
        let _ = log_tx.send(format!(
            "[System] Init success: Codex Proxy (Rust) listening on http://{}:{}",
            listen_host, self.port
        ));
        let _ = log_tx.send(format!("[System] Target: {}", self.target_url));
        logger.log(&format!(
            "Listening on http://{}:{}",
            listen_host, self.port
        ));
        logger.log(&format!("Target: {}", self.target_url));
        let listen_port = self.port;

        // Spawn the server loop in a separate task
        let handle = tokio::spawn(async move {
            let mut conn_tasks = tokio::task::JoinSet::new();

            loop {
                let mut shutdown_rx = shutdown_tx_clone.subscribe();

                tokio::select! {
                    result = listener.accept() => {
                        match result {
                            Ok((stream, peer_addr)) => {
                                let io = TokioIo::new(stream);
                                let http_client = Arc::clone(&http_client);
                                let semaphore = semaphore.clone();
                                let model_cooldowns = Arc::clone(&model_cooldowns);
                                let parallel_tool_degrade_until =
                                    Arc::clone(&parallel_tool_degrade_until);
                                let stateful_chain_store = Arc::clone(&stateful_chain_store);
                                let stateful_chain_unsupported_endpoints =
                                    Arc::clone(&stateful_chain_unsupported_endpoints);
                                let gemini_explicit_cache_store =
                                    Arc::clone(&gemini_explicit_cache_store);
                                let gemini_explicit_cache_unsupported_endpoints =
                                    Arc::clone(&gemini_explicit_cache_unsupported_endpoints);
                                let codex_v1_unsupported_endpoints =
                                    Arc::clone(&codex_v1_unsupported_endpoints);
                                let codex_fast_unsupported_endpoints =
                                    Arc::clone(&codex_fast_unsupported_endpoints);
                                let skill_catalog_reminders =
                                    Arc::clone(&skill_catalog_reminders);
                                let runtime_handle = runtime_handle_for_server.clone();
                                let log_tx = log_tx.clone();
                                let log_tx_for_request = log_tx.clone();
                                let logger_for_conn = logger.clone();
                                let conn_id: String = Uuid::new_v4()
                                    .simple()
                                    .to_string()
                                    .chars()
                                    .take(8)
                                    .collect();

                                conn_tasks.spawn(async move {
                                    let service = service_fn(move |req| {
                                        handle_request(
                                            req,
                                            runtime_handle.clone(),
                                            Arc::clone(&http_client),
                                            semaphore.clone(),
                                            Arc::clone(&model_cooldowns),
                                            Arc::clone(&parallel_tool_degrade_until),
                                            Arc::clone(&stateful_chain_store),
                                            Arc::clone(&stateful_chain_unsupported_endpoints),
                                            Arc::clone(&gemini_explicit_cache_store),
                                            Arc::clone(&gemini_explicit_cache_unsupported_endpoints),
                                            Arc::clone(&codex_v1_unsupported_endpoints),
                                            Arc::clone(&codex_fast_unsupported_endpoints),
                                            Arc::clone(&skill_catalog_reminders),
                                            log_tx_for_request.clone(),
                                        )
                                    });

                                    if let Err(e) = auto::Builder::new(TokioExecutor::new())
                                        .serve_connection(io, service)
                                        .await
                                    {
                                        let display = e.to_string();
                                        let debug = format!("{e:?}");
                                        let source_chain = "-".to_string();
                                        emit_connection_error_diag_parts(
                                            &log_tx,
                                            &logger_for_conn,
                                            &conn_id,
                                            &peer_addr,
                                            listen_port,
                                            &display,
                                            &debug,
                                            &source_chain,
                                        );
                                        let class = classify_connection_error(
                                            &display,
                                            &debug,
                                            &source_chain,
                                        );
                                        if matches!(class, ConnErrorClass::ProtocolOrNetwork) {
                                            eprintln!(
                                                "Connection error [{} {}] peer={} local_port={}: {}",
                                                conn_id,
                                                class.as_str(),
                                                peer_addr,
                                                listen_port,
                                                e
                                            );
                                        }
                                    }
                                });
                            }
                            Err(e) => {
                                let msg = format!("[Error] Accept failed: {}", e);
                                let _ = log_tx.send(msg.clone());
                                logger.log(&msg);
                            }
                        }
                    }
                    _ = shutdown_rx.recv() => {
                        let _ = log_tx.send("[System] Proxy server shutting down, aborting all connections...".to_string());
                        conn_tasks.abort_all();
                        break;
                    }
                }
            }
        });

        Ok((shutdown_tx, handle, runtime_handle))
    }
}

async fn handle_request(
    req: Request<hyper::body::Incoming>,
    runtime_handle: ProxyRuntimeHandle,
    http_client: Arc<reqwest::Client>,
    semaphore: Option<Arc<Semaphore>>,
    model_cooldowns: Arc<Mutex<HashMap<String, Instant>>>,
    parallel_tool_degrade_until: Arc<Mutex<HashMap<String, Instant>>>,
    stateful_chain_store: StatefulChainStore,
    stateful_chain_unsupported_endpoints: StatefulChainUnsupportedEndpointStore,
    gemini_explicit_cache_store: GeminiExplicitCacheStore,
    gemini_explicit_cache_unsupported_endpoints: GeminiExplicitCacheUnsupportedEndpointStore,
    codex_v1_unsupported_endpoints: CodexV1UnsupportedEndpointStore,
    codex_fast_unsupported_endpoints: CodexFastUnsupportedEndpointStore,
    skill_catalog_reminders: SkillCatalogReminderStore,
    log_tx: broadcast::Sender<String>,
) -> Result<Response<BoxBody<Bytes, Infallible>>, Infallible> {
    let path = req.uri().path().to_string();
    let normalized_path = path.trim_end_matches('/');
    let method = req.method().clone();
    let request_id: String = Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(8)
        .collect();
    let request_started_at = Instant::now();

    // 处理新增的 GET 路由
    if method == Method::GET {
        match normalized_path {
            "/v1/models" => {
                let _ = log_tx.send(format!(
                    "[System] Processing #{} GET /v1/models",
                    request_id
                ));
                return handle_models_list();
            }
            path if path.starts_with("/v1/models/") => {
                let model_id = &path[11..]; // 去掉 "/v1/models/" 前缀
                let _ = log_tx.send(format!(
                    "[System] Processing #{} GET /v1/models/{}",
                    request_id, model_id
                ));
                return handle_model_detail(model_id);
            }
            "/health" | "/" => {
                let _ = log_tx.send(format!(
                    "[System] Processing #{} GET {}",
                    request_id, normalized_path
                ));
                return handle_health_check();
            }
            _ => {
                // 继续到 404 处理
            }
        }
    }

    // 处理 OPTIONS 请求（CORS 预检）
    if method == Method::OPTIONS {
        let _ = log_tx.send(format!(
            "[System] Processing #{} OPTIONS {}",
            request_id, normalized_path
        ));
        return handle_cors_preflight();
    }

    let (client_route_kind, routed_path) = normalize_client_route_path(normalized_path);
    let is_messages = routed_path == "/messages" || routed_path == "/v1/messages";
    let is_count_tokens =
        routed_path == "/messages/count_tokens" || routed_path == "/v1/messages/count_tokens";

    let runtime_state = runtime_handle.snapshot();
    let stream_opts = StreamRuntimeOptions::from_state(&runtime_state);
    let route_state = runtime_state.route_for(client_route_kind);
    let target_url = route_state.target_url;
    let api_key = route_state.api_key;
    let mut ctx = route_state.ctx;
    // Keep transformer compaction behavior aligned with runtime switches even if context was stale.
    ctx.enable_codex_tool_schema_compaction = runtime_state.enable_codex_tool_schema_compaction;
    ctx.enable_codex_fast_mode = runtime_state.enable_codex_fast_mode;
    ctx.enable_skill_routing_hint = runtime_state.enable_skill_routing_hint;
    let ignore_probe_requests = runtime_state.ignore_probe_requests;
    let drop_response_metadata = runtime_state.drop_response_metadata;
    let allow_count_tokens_fallback_estimate = runtime_state.allow_count_tokens_fallback_estimate;
    let prefer_codex_v1_path = runtime_state.prefer_codex_v1_path;
    let enable_stateful_responses_chain = runtime_state.enable_stateful_responses_chain;
    let load_balancer_runtime = route_state.load_balancer_runtime;
    let image_generation_url = route_state.image_generation_url;

    let _ = log_tx.send(format!("[Debug] #{} client_route_kind={:?} converter={} routed_path={} is_native_passthrough={}",
        request_id, client_route_kind, ctx.converter, routed_path,
        is_codex_native_passthrough_path(&routed_path)));

    if client_route_kind == ClientRouteKind::Codex
        && ctx.converter.eq_ignore_ascii_case("codex")
        && is_codex_native_passthrough_path(&routed_path)
    {
        let _ = log_tx.send(format!("[Debug] #{} Entering handle_codex_native_passthrough", request_id));
        return handle_codex_native_passthrough(
            req,
            &request_id,
            &routed_path,
            &target_url,
            api_key,
            http_client,
            log_tx,
            &image_generation_url,
            route_state.image_generation_api_key,
            route_state.strip_image_generation_tool,
            drop_response_metadata,
        )
        .await;
    }

    // 只处理 POST /messages、/v1/messages、/messages/count_tokens、/v1/messages/count_tokens
    if method != Method::POST || (!is_messages && !is_count_tokens) {
        let _ = log_tx.send(format!("[Debug] Ignored {} request to {}", method, path));
        return Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header("Content-Type", "application/json")
            .body(full_body(
                json!({"error": {"type": "not_found", "message": "Not found"}}).to_string(),
            ))
            .unwrap());
    }

    let _ = log_tx.send(format!(
        "[System] Processing #{} {} {}",
        request_id,
        req.method(),
        path
    ));

    // 并发控制：获取许可证，FIFO 排队
    let permit: Option<OwnedSemaphorePermit> = if let Some(ref sem) = semaphore {
        let _ = log_tx.send(format!(
            "[System] #{} waiting for concurrency permit (available: {})",
            request_id,
            sem.available_permits(),
        ));
        Some(
            Arc::clone(sem)
                .acquire_owned()
                .await
                .expect("semaphore closed"),
        )
    } else {
        None
    };

    // 获取认证信息
    let auth_header = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let x_api_key = req
        .headers()
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let anthropic_version = req
        .headers()
        .get("x-anthropic-version")
        .or_else(|| req.headers().get("anthropic-version"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("2023-06-01")
        .to_string();

    let anthropic_beta = req
        .headers()
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .map(|value| value.to_string());

    let accept_header = req
        .headers()
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_string());
    let stateful_chain_hint_header = extract_stateful_chain_hint(&req);

    // 确定最终使用的 API key
    let final_api_key = if let Some(key) = api_key.clone() {
        // 环境变量配置的 key 优先
        Some(key)
    } else {
        x_api_key.clone().or_else(|| {
            auth_header.as_ref().and_then(|h| {
                h.strip_prefix("Bearer ")
                    .or_else(|| h.strip_prefix("bearer "))
                    .map(|s| s.to_string())
            })
        })
    };

    let Some(final_api_key) = final_api_key else {
        return Ok(Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header("Content-Type", "application/json")
            .body(full_body(
                json!({"error": {"type": "unauthorized", "message": "Missing API key"}})
                    .to_string(),
            ))
            .unwrap());
    };

    // 读取请求体
    let body_bytes = match req.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) => {
            return Ok(Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .header("Content-Type", "application/json")
                .body(full_body(
                    json!({"error": {"message": format!("Failed to read body: {}", e)}})
                        .to_string(),
                ))
                .unwrap());
        }
    };

    // 先保留原始 JSON（anthropic 透传时直接转发，避免结构体二次序列化改变字段形态）
    let raw_request_body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(body) => body,
        Err(e) => {
            return Ok(Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .header("Content-Type", "application/json")
                .body(full_body(
                    json!({"error": {"message": format!("Invalid JSON: {}", e)}}).to_string(),
                ))
                .unwrap());
        }
    };

    // 再解析为结构体用于日志统计、模型路由等逻辑
    let mut anthropic_body: AnthropicRequest =
        match serde_json::from_value(raw_request_body.clone()) {
            Ok(body) => body,
            Err(e) => {
                return Ok(Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .header("Content-Type", "application/json")
                    .body(full_body(
                        json!({"error": {"message": format!("Invalid JSON: {}", e)}}).to_string(),
                    ))
                    .unwrap());
            }
        };

    let request_hints = request_envelope_hints_from_anthropic(&anthropic_body);
    let stateful_chain_hint_info =
        resolve_stateful_chain_hint_info(stateful_chain_hint_header, &anthropic_body);
    let stateful_chain_hint = stateful_chain_hint_info.value.clone();
    let skill_catalog_cache_key =
        derive_skill_catalog_cache_key(stateful_chain_hint.as_deref(), &anthropic_body);

    if is_messages && ignore_probe_requests {
        if let Some(probe_kind) = detect_probe_request(&anthropic_body) {
            let probe_model = anthropic_body
                .model
                .as_deref()
                .unwrap_or("claude-3-5-sonnet-20240620");
            let _ = log_tx.send(format!(
                "[Probe] #{} locally_ignored kind={} stream={} tools={}",
                request_id,
                probe_kind,
                anthropic_body.stream,
                anthropic_body
                    .tools
                    .as_ref()
                    .map(|tools| tools.len())
                    .unwrap_or(0),
            ));

            if anthropic_body.stream {
                return Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", "text/event-stream")
                    .header("Cache-Control", "no-cache")
                    .body(full_body(build_probe_stream_payload(probe_model)))
                    .unwrap());
            }

            let payload = build_probe_json_payload(probe_model);
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "application/json")
                .body(full_body(payload.to_string()))
                .unwrap());
        }
    }

    let input_model_owned = anthropic_body
        .model
        .as_deref()
        .unwrap_or("claude-3-5-sonnet-20240620")
        .to_string();
    let input_model = input_model_owned.as_str();
    let input_slot = ModelSlot::from_model_name(&input_model);

    // count_tokens 请求不计入统计
    if !is_count_tokens {
        if let Some(family) = detect_model_family(input_model) {
            let _ = log_tx.send(format!("[Stat] model_request:{}", family));
        }
    }

    let display_summary = summarize_request_messages(&anthropic_body.messages);
    let tool_count = anthropic_body
        .tools
        .as_ref()
        .map(|tools| tools.len())
        .unwrap_or(0);
    let system_chars = anthropic_body
        .system
        .as_ref()
        .map(|system| system.to_string().chars().count())
        .unwrap_or(0);
    let response_transform_request_ctx = ResponseTransformRequestContext {
        codex_plan_file_path: extract_codex_plan_file_path_from_request(&anthropic_body),
        contains_background_agent_completion: request_contains_background_agent_completion(
            &anthropic_body,
        ),
        historical_background_agent_launch_count: count_historical_background_agent_launches(
            &anthropic_body,
        ),
        terminal_background_agent_completion_count: count_terminal_background_agent_completions(
            &anthropic_body,
        ),
        allow_agent_worktree_isolation: request_explicitly_asks_for_worktree(&anthropic_body),
    };
    let logger = AppLogger::get();

    if is_count_tokens {
        let route_selection = match resolve_route_selection(
            &request_id,
            input_model,
            input_slot,
            &target_url,
            &final_api_key,
            &ctx,
            load_balancer_runtime.as_ref(),
            &log_tx,
        ) {
            Ok(selection) => selection,
            Err(response) => return Ok(response),
        };

        let route_mode = if route_selection.route.is_some() {
            "lb"
        } else {
            "single"
        };
        let route_slot = route_selection
            .route
            .as_ref()
            .map(|route| route.slot.as_str())
            .unwrap_or(input_slot.as_str());
        let route_endpoint = route_selection
            .route
            .as_ref()
            .map(|route| route.endpoint_id.as_str())
            .unwrap_or("single");
        let route_key = route_selection
            .route
            .as_ref()
            .map(|route| route.route_key.as_str())
            .unwrap_or("-");

        let _ = log_tx.send(format!(
            "[Req] #{} mode=count_tokens converter={} in={} out={}",
            request_id, route_selection.converter, input_model, route_selection.model_name,
        ));

        if route_selection.converter.eq_ignore_ascii_case("codex") {
            ensure_skill_catalog_context_for_codex(
                &mut anthropic_body,
                &skill_catalog_reminders,
                &skill_catalog_cache_key,
                &request_id,
                &log_tx,
                &logger,
            );
        }

        let (unified_count_request, codex_hints) =
            if route_selection.converter.eq_ignore_ascii_case("codex") {
                let (unified, hints) = build_codex_unified_request(&anthropic_body);
                (unified, Some(hints))
            } else {
                (
                    crate::transform::UnifiedChatRequest::from_anthropic(&anthropic_body),
                    None,
                )
            };
        let mut token_count: Option<u64> = None;
        let mut upstream_status: Option<u16> = None;
        let mut source = "estimate".to_string();
        let mut count_tokens_ctx = ctx.clone();
        if route_selection.converter.eq_ignore_ascii_case("codex") {
            if let Some(override_effort) = route_selection.reasoning_effort_override {
                count_tokens_ctx.reasoning_mapping = ReasoningEffortMapping::uniform(override_effort);
            }
        }
        let codex_v1_endpoint_key = if route_selection.converter.eq_ignore_ascii_case("codex") {
            Some(build_codex_v1_endpoint_key(
                &route_selection.converter,
                &route_selection.target_url,
                &route_selection.api_key,
            ))
        } else {
            None
        };
        let prefer_codex_v1_path_for_route =
            route_selection.converter.eq_ignore_ascii_case("codex")
                && prefer_codex_v1_path
                && codex_v1_endpoint_key.as_ref().map_or(true, |key| {
                    !is_codex_v1_endpoint_unsupported(&codex_v1_unsupported_endpoints, key)
                });
        if route_selection.converter.eq_ignore_ascii_case("codex")
            && prefer_codex_v1_path
            && !prefer_codex_v1_path_for_route
        {
            let _ = log_tx.send(format!(
                "[Route] #{} codex_v1_preferred=false reason=endpoint_cached_unsupported",
                request_id
            ));
        }
        let count_tokens_endpoint = resolve_upstream_url_with_codex_path_preference(
            &route_selection.converter,
            &route_selection.target_url,
            UpstreamOperation::CountTokens,
            &route_selection.model_name,
            prefer_codex_v1_path_for_route,
        );
        let parse_count_tokens_value = |converter: &str, value: &Value| -> Option<u64> {
            if converter.eq_ignore_ascii_case("gemini") {
                value
                    .get("totalTokens")
                    .and_then(|v| v.as_u64())
                    .or_else(|| value.get("total_tokens").and_then(|v| v.as_u64()))
            } else {
                parse_input_tokens(value)
            }
        };

        let mut prepared_count_tokens = if route_selection.converter.eq_ignore_ascii_case("openai")
        {
            OpenAIChatAdapter.prepare_count_tokens_request(
                &unified_count_request,
                &count_tokens_ctx,
                &count_tokens_endpoint,
                &route_selection.api_key,
                &anthropic_version,
                &route_selection.model_name,
            )
        } else if route_selection.converter.eq_ignore_ascii_case("gemini") {
            GeminiAdapter.prepare_count_tokens_request(
                &unified_count_request,
                &count_tokens_ctx,
                &count_tokens_endpoint,
                &route_selection.api_key,
                &anthropic_version,
                &route_selection.model_name,
            )
        } else if route_selection.converter.eq_ignore_ascii_case("anthropic") {
            PreparedCountTokensRequest::native(PreparedRequest {
                url: count_tokens_endpoint.clone(),
                headers: vec![
                    ("Content-Type".to_string(), "application/json".to_string()),
                    ("x-api-key".to_string(), route_selection.api_key.clone()),
                    (
                        "Authorization".to_string(),
                        format!("Bearer {}", route_selection.api_key),
                    ),
                    ("x-anthropic-version".to_string(), anthropic_version.clone()),
                ],
                body: build_raw_passthrough_body(
                    &raw_request_body,
                    Some(&route_selection.model_name),
                ),
                session_id: Uuid::new_v4().to_string(),
            })
        } else {
            CodexAdapter.prepare_count_tokens_request_with_hints(
                &unified_count_request,
                &count_tokens_ctx,
                &count_tokens_endpoint,
                &route_selection.api_key,
                &anthropic_version,
                &route_selection.model_name,
                codex_hints.as_ref().expect("codex hints"),
            )
        };

        match prepared_count_tokens.mode {
            CountTokensMode::Estimate => {
                if route_selection.converter.eq_ignore_ascii_case("openai") {
                    source = "estimate_openai".to_string();
                }
            }
            CountTokensMode::Native => {
                if let Some(prepared_request) = prepared_count_tokens.request.as_ref() {
                    let response = send_prepared_json_request(
                        &http_client,
                        prepared_request,
                        anthropic_beta.as_ref(),
                    )
                    .await;

                    if let Ok(resp) = response {
                        upstream_status = Some(resp.status().as_u16());
                        if resp.status().is_success() {
                            if let Ok(text) = resp.text().await {
                                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                                    token_count = parse_count_tokens_value(
                                        &route_selection.converter,
                                        &value,
                                    );
                                    if token_count.is_some() {
                                        source = if route_selection
                                            .converter
                                            .eq_ignore_ascii_case("gemini")
                                        {
                                            "gemini_countTokens".to_string()
                                        } else if route_selection
                                            .converter
                                            .eq_ignore_ascii_case("anthropic")
                                        {
                                            "anthropic_count_tokens".to_string()
                                        } else {
                                            "codex_input_tokens".to_string()
                                        };
                                    }
                                }
                            }
                        } else if route_selection.converter.eq_ignore_ascii_case("codex") {
                            let status = resp.status().as_u16();
                            let error_text = resp.text().await.unwrap_or_default();
                            if is_codex_v1_responses_path(&count_tokens_endpoint)
                                && should_retry_codex_v1_path_with_legacy(status, &error_text)
                            {
                                let fallback_endpoint =
                                    resolve_upstream_url_with_codex_path_preference(
                                        &route_selection.converter,
                                        &route_selection.target_url,
                                        UpstreamOperation::CountTokens,
                                        &route_selection.model_name,
                                        false,
                                    );
                                let _ = log_tx.send(format!(
                                    "[Route] #{} codex_v1_count_tokens_fallback=true from={} to={}",
                                    request_id, count_tokens_endpoint, fallback_endpoint
                                ));
                                prepared_count_tokens = CodexAdapter
                                    .prepare_count_tokens_request_with_hints(
                                        &unified_count_request,
                                        &count_tokens_ctx,
                                        &fallback_endpoint,
                                        &route_selection.api_key,
                                        &anthropic_version,
                                        &route_selection.model_name,
                                        codex_hints.as_ref().expect("codex hints"),
                                    );

                                if let Some(retry_request) = prepared_count_tokens.request.as_ref()
                                {
                                    match send_prepared_json_request(
                                        &http_client,
                                        retry_request,
                                        anthropic_beta.as_ref(),
                                    )
                                    .await
                                    {
                                        Ok(retry_resp) => {
                                            upstream_status = Some(retry_resp.status().as_u16());
                                            if retry_resp.status().is_success() {
                                                if let Some(endpoint_key) =
                                                    codex_v1_endpoint_key.as_ref()
                                                {
                                                    mark_codex_v1_endpoint_unsupported(
                                                        &codex_v1_unsupported_endpoints,
                                                        endpoint_key,
                                                    );
                                                }
                                                if let Ok(text) = retry_resp.text().await {
                                                    if let Ok(value) =
                                                        serde_json::from_str::<Value>(&text)
                                                    {
                                                        token_count = parse_input_tokens(&value);
                                                        if token_count.is_some() {
                                                            source =
                                                                "codex_input_tokens".to_string();
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        Err(_) => {
                                            upstream_status = None;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Some(route) = route_selection.route.as_ref() {
            if let Some(runtime) = load_balancer_runtime.as_ref() {
                runtime.handle_upstream_outcome(
                    route,
                    upstream_status,
                    upstream_status.is_none(),
                    None,
                );
            }
        }

        let input_tokens = if let Some(tokens) = token_count {
            tokens
        } else if allow_count_tokens_fallback_estimate {
            source = "estimate".to_string();
            estimate_input_tokens(&anthropic_body)
        } else {
            let _ = log_tx.send(format!(
                "[Tokens] #{} failed mode={} slot={} endpoint={} route_key={} upstream_status={} fallback=disabled",
                request_id,
                route_mode,
                route_slot,
                route_endpoint,
                route_key,
                upstream_status
                    .map(|status| status.to_string())
                    .unwrap_or_else(|| "-".to_string()),
            ));

            return Ok(Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .header("Content-Type", "application/json")
                .body(full_body(
                    json!({
                        "error": {
                            "type": "count_tokens_failed",
                            "message": "Failed to query upstream count_tokens and fallback estimate is disabled",
                            "upstream_status": upstream_status,
                        }
                    })
                    .to_string(),
                ))
                .unwrap());
        };

        let _ = log_tx.send(format!(
            "[Tokens] #{} input_tokens={} source={} mode={} slot={} endpoint={} route_key={} upstream_status={}",
            request_id,
            input_tokens,
            source,
            route_mode,
            route_slot,
            route_endpoint,
            route_key,
            upstream_status
                .map(|status| status.to_string())
                .unwrap_or_else(|| "-".to_string())
        ));

        let payload = json!({ "input_tokens": input_tokens });
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/json")
            .body(full_body(payload.to_string()))
            .unwrap());
    }

    let max_lb_attempts = load_balancer_runtime
        .as_ref()
        .map(|runtime| runtime.candidate_count_for_model(input_model).max(1))
        .unwrap_or(1);

    if let Some(ref l) = logger {
        l.log_anthropic_request(method.as_str(), &routed_path, &body_bytes);
    }

    let mut attempt_index = 0usize;
    let mut successful_response: Option<reqwest::Response> = None;
    let mut successful_backend: Option<Arc<dyn TransformBackend>> = None;
    let mut successful_model = String::new();
    let mut successful_converter = String::new();
    let mut successful_upstream_status: Option<u16> = None;
    let mut successful_lb_permit: Option<EndpointPermit> = None;
    let mut successful_resolved_target_url = String::new();
    let mut successful_api_key = String::new();
    let mut successful_upstream_body: Option<Value> = None;
    let mut successful_parallel_tool_degrade_key: Option<String> = None;
    let mut successful_session_id = String::new();
    let mut successful_stateful_chain_meta: Option<StatefulChainRequestMeta> = None;
    let mut successful_effective_stream = anthropic_body.stream;

    while attempt_index < max_lb_attempts {
        attempt_index += 1;
        let _ = log_tx.send(format!(
            "[LB] #{} request_attempt={}/{} slot={}",
            request_id,
            attempt_index,
            max_lb_attempts,
            input_slot.as_str(),
        ));

        let mut route_selection = match resolve_route_selection(
            &request_id,
            input_model,
            input_slot,
            &target_url,
            &final_api_key,
            &ctx,
            load_balancer_runtime.as_ref(),
            &log_tx,
        ) {
            Ok(selection) => selection,
            Err(response) => return Ok(response),
        };

        let route_mode = if route_selection.route.is_some() {
            "lb"
        } else {
            "single"
        };
        let route_slot = route_selection
            .route
            .as_ref()
            .map(|route| route.slot.as_str())
            .unwrap_or(input_slot.as_str());
        let route_endpoint = route_selection
            .route
            .as_ref()
            .map(|route| route.endpoint_id.as_str())
            .unwrap_or("single");
        let route_key = route_selection
            .route
            .as_ref()
            .map(|route| route.route_key.as_str())
            .unwrap_or("-");
        let route_effort = if route_selection.converter.eq_ignore_ascii_case("codex") {
            route_selection
                .reasoning_effort_override
                .as_ref()
                .map(|effort| effort.as_str().to_string())
                .unwrap_or_else(|| {
                    crate::models::get_reasoning_effort(input_model, &ctx.reasoning_mapping)
                        .as_str()
                        .to_string()
                })
        } else {
            "-".to_string()
        };

        let codex_v1_endpoint_key = if route_selection.converter.eq_ignore_ascii_case("codex") {
            Some(build_codex_v1_endpoint_key(
                &route_selection.converter,
                &route_selection.target_url,
                &route_selection.api_key,
            ))
        } else {
            None
        };
        let prefer_codex_v1_path_for_route =
            route_selection.converter.eq_ignore_ascii_case("codex")
                && prefer_codex_v1_path
                && codex_v1_endpoint_key.as_ref().map_or(true, |key| {
                    !is_codex_v1_endpoint_unsupported(&codex_v1_unsupported_endpoints, key)
                });
        if route_selection.converter.eq_ignore_ascii_case("codex")
            && prefer_codex_v1_path
            && !prefer_codex_v1_path_for_route
        {
            let _ = log_tx.send(format!(
                "[Route] #{} codex_v1_preferred=false reason=endpoint_cached_unsupported",
                request_id
            ));
        }
        let codex_fast_endpoint_key = codex_v1_endpoint_key.clone();
        let mut resolved_target_url = resolve_upstream_url_with_codex_path_preference(
            &route_selection.converter,
            &route_selection.target_url,
            UpstreamOperation::Messages,
            &route_selection.model_name,
            prefer_codex_v1_path_for_route,
        );
        let mut parallel_tool_degrade_key = build_parallel_tool_degrade_key(
            route_selection.route.as_ref(),
            &resolved_target_url,
            &route_selection.converter,
            &route_selection.model_name,
        );

        let effective_stream_for_attempt = resolve_effective_stream(
            anthropic_body.stream,
            &route_selection.converter,
            accept_header.as_deref(),
            stream_opts,
        );

        let _ = log_tx.send(format!(
            "[Req] #{} in={} out={} msgs={} requested_stream={} effective_stream={} tools={} system_chars={} summary={}",
            request_id,
            input_model,
            route_selection.model_name,
            anthropic_body.messages.len(),
            anthropic_body.stream,
            effective_stream_for_attempt,
            tool_count,
            system_chars,
            display_summary,
        ));

        let _ = log_tx.send(format!(
            "[Route] #{} mode={} slot={} endpoint={} base={} converter={} model={} effort={}",
            request_id,
            route_mode,
            route_slot,
            route_endpoint,
            resolved_target_url,
            route_selection.converter,
            route_selection.model_name,
            route_effort,
        ));

        if let Some(remaining_secs) =
            get_active_cooldown_seconds(&model_cooldowns, &route_selection.model_name)
        {
            let _ = log_tx.send(format!(
                "[RateLimit] #{} local_cooldown model={} retry_after={}s in={} out={} msgs={} summary={}",
                request_id,
                route_selection.model_name,
                remaining_secs,
                input_model,
                route_selection.model_name,
                anthropic_body.messages.len(),
                display_summary,
            ));

            if let (Some(runtime), Some(route)) = (
                load_balancer_runtime.as_ref(),
                route_selection.route.as_ref(),
            ) {
                runtime.mark_unavailable(route, "local_cooldown");
            }

            if load_balancer_runtime.is_some() && attempt_index < max_lb_attempts {
                let _ = log_tx.send(format!(
                    "[LB] #{} failover continue reason=local_cooldown from_route={}",
                    request_id, route_key
                ));
                continue;
            }

            let payload = json!({
                "error": {
                    "type": "rate_limit_error",
                    "source": "local_cooldown",
                    "model": route_selection.model_name,
                    "retry_after": remaining_secs,
                    "message": format!("Model is cooling down, retry after {}s", remaining_secs)
                }
            });

            return Ok(Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("Content-Type", "application/json")
                .header("Retry-After", remaining_secs.to_string())
                .body(full_body(payload.to_string()))
                .unwrap());
        }

        let request_backend = build_backend_by_converter(&route_selection.converter);
        if route_selection.converter.eq_ignore_ascii_case("codex") {
            ensure_skill_catalog_context_for_codex(
                &mut anthropic_body,
                &skill_catalog_reminders,
                &skill_catalog_cache_key,
                &request_id,
                &log_tx,
                &logger,
            );
        }
        let (mut upstream_body, session_id) = if route_selection
            .converter
            .eq_ignore_ascii_case("anthropic")
        {
            (
                build_raw_passthrough_body(&raw_request_body, Some(&route_selection.model_name)),
                Uuid::new_v4().to_string(),
            )
        } else {
            transform_request_with_optional_codex_effort_override(
                &route_selection.converter,
                &request_backend,
                &anthropic_body,
                &log_tx,
                &ctx,
                &route_selection.model_name,
                route_selection.reasoning_effort_override,
                effective_stream_for_attempt,
            )
        };

        let mut stateful_chain_meta_for_attempt = if enable_stateful_responses_chain
            && route_selection.converter.eq_ignore_ascii_case("codex")
        {
            let force_full_replay = request_contains_rewrite_sensitive_history(&anthropic_body);
            let hint_tail = stateful_chain_hint
                .as_deref()
                .map(|value| tail_chars(value, 18))
                .unwrap_or_else(|| "-".to_string());
            emit_stream_diag(
                &log_tx,
                &logger,
                format!(
                    "[StatefulChain] #{} hint_source={} hint={}",
                    request_id, stateful_chain_hint_info.source, hint_tail
                ),
            );
            let endpoint_key = build_stateful_endpoint_key(
                &route_selection.converter,
                &resolved_target_url,
                &route_selection.model_name,
                &route_selection.api_key,
            );
            let chain_key = derive_stateful_chain_key(
                stateful_chain_hint.as_deref(),
                request_hints.request_kind,
                &route_selection.converter,
                &route_selection.model_name,
                &anthropic_body,
            );
            prepare_stateful_chain_request_with_policy(
                &mut upstream_body,
                &stateful_chain_store,
                &stateful_chain_unsupported_endpoints,
                &request_hints,
                &chain_key,
                &endpoint_key,
                &request_id,
                &log_tx,
                &logger,
                force_full_replay,
            )
            .map(|(meta, _turn_state)| meta) // 解构元组，只保留 meta
        } else {
            None
        };

        let stateful_chain_mode = if !enable_stateful_responses_chain {
            "disabled".to_string()
        } else if !route_selection.converter.eq_ignore_ascii_case("codex") {
            "disabled_non_codex".to_string()
        } else if upstream_body
            .get("previous_response_id")
            .and_then(|v| v.as_str())
            .is_some()
        {
            "attached".to_string()
        } else if let Some(meta) = stateful_chain_meta_for_attempt.as_ref() {
            if is_stateful_endpoint_previous_response_id_unsupported(
                &stateful_chain_unsupported_endpoints,
                &meta.endpoint_key,
            ) {
                "skipped_endpoint_unsupported".to_string()
            } else {
                "skipped_no_previous_response_id".to_string()
            }
        } else {
            "skipped_not_applicable".to_string()
        };

        let mut codex_fast_mode = if !route_selection.converter.eq_ignore_ascii_case("codex") {
            "not_applicable".to_string()
        } else if !ctx.enable_codex_fast_mode {
            "disabled_by_config".to_string()
        } else {
            "enabled".to_string()
        };

        if route_selection.converter.eq_ignore_ascii_case("codex") && ctx.enable_codex_fast_mode {
            let fast_cached_unsupported = codex_fast_endpoint_key.as_ref().map_or(false, |key| {
                is_codex_fast_endpoint_unsupported(&codex_fast_unsupported_endpoints, key)
            });
            if fast_cached_unsupported {
                if let Some(standard_body) =
                    remove_priority_service_tier_from_upstream_body(&upstream_body)
                {
                    upstream_body = standard_body;
                }
                codex_fast_mode = "skipped_endpoint_unsupported".to_string();
                let _ = log_tx.send(format!(
                    "[Route] #{} codex_fast_mode=skipped_endpoint_unsupported",
                    request_id
                ));
            } else if !body_uses_priority_service_tier(&upstream_body) {
                codex_fast_mode = "disabled_not_in_body".to_string();
            }
        }

        if route_selection.converter.eq_ignore_ascii_case("codex") {
            if let Some(remaining_secs) = get_parallel_tool_degrade_remaining_seconds(
                &parallel_tool_degrade_until,
                &parallel_tool_degrade_key,
            ) {
                if let Some(serial_body) =
                    disable_parallel_tool_calls_in_upstream_body(&upstream_body)
                {
                    upstream_body = serial_body;
                    let _ = log_tx.send(format!(
                        "[Stream] #{} endpoint_parallel_tool_auto_degraded=true key={} retry_after={}s",
                        request_id, parallel_tool_degrade_key, remaining_secs
                    ));
                }
            }
        }

        if route_selection.converter.eq_ignore_ascii_case("gemini") {
            prepare_gemini_explicit_cache(
                &http_client,
                &request_id,
                &request_hints,
                &resolved_target_url,
                &route_selection.api_key,
                &route_selection.model_name,
                &mut upstream_body,
                &gemini_explicit_cache_store,
                &gemini_explicit_cache_unsupported_endpoints,
                &log_tx,
            )
            .await;
        }

        if let Some(input_summary) = summarize_codex_payload(&upstream_body) {
            let top_keys = sorted_object_keys(&upstream_body).join(",");
            let input_items = upstream_body
                .get("input")
                .and_then(|v| v.as_array())
                .map(|arr| arr.len())
                .unwrap_or(0);
            let request_body_bytes = serde_json::to_vec(&upstream_body)
                .map(|buf| buf.len())
                .unwrap_or(0);
            let tools_bytes_before = anthropic_body
                .tools
                .as_ref()
                .and_then(|tools| serde_json::to_vec(tools).ok())
                .map(|buf| buf.len())
                .unwrap_or(0);
            let tools_bytes_after = upstream_body
                .get("tools")
                .and_then(|tools| serde_json::to_vec(tools).ok())
                .map(|buf| buf.len())
                .unwrap_or(0);
            let resolved_url_path = extract_url_path(&resolved_target_url);
            let upstream_body_stream = upstream_body
                .get("stream")
                .and_then(|v| v.as_bool())
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string());
            let _ = log_tx.send(format!(
                "[ReqPayload] #{} keys={} input_items={} resolved_url_path={} requested_stream={} effective_stream={} upstream_body_stream={} request_body_bytes={} tools_bytes_before={} tools_bytes_after={} stateful_chain_mode={} codex_fast_mode={} summary={}",
                request_id,
                top_keys,
                input_items,
                resolved_url_path,
                anthropic_body.stream,
                effective_stream_for_attempt,
                upstream_body_stream,
                request_body_bytes,
                tools_bytes_before,
                tools_bytes_after,
                stateful_chain_mode,
                codex_fast_mode,
                tail_chars(&input_summary, 320),
            ));
        }

        if route_selection.converter.eq_ignore_ascii_case("codex") {
            log_instruction_footprint(&log_tx, &request_id, &upstream_body, &stateful_chain_mode);
        }

        if let Some(ref l) = logger {
            let headers = vec![
                ("Content-Type", "application/json"),
                ("Authorization", "Bearer <API_KEY>"),
                ("User-Agent", "Anthropic-Node/0.3.4"),
                ("x-anthropic-version", &anthropic_version),
                ("Accept", "text/event-stream"),
                ("session_id", &session_id),
            ];
            l.log_curl_request(
                "POST",
                &resolved_target_url,
                &headers,
                &upstream_body,
                backend_label_by_converter(&route_selection.converter),
            );
        }

        let upstream_req = request_backend.build_upstream_request(
            &http_client,
            &resolved_target_url,
            &route_selection.api_key,
            &upstream_body,
            &session_id,
            &anthropic_version,
        );

        let upstream_req = if let Some(beta) = &anthropic_beta {
            upstream_req.header("anthropic-beta", beta)
        } else {
            upstream_req
        };

        let mut response = match upstream_req.send().await {
            Ok(resp) => resp,
            Err(e) => {
                let action = if let (Some(runtime), Some(route)) = (
                    load_balancer_runtime.as_ref(),
                    route_selection.route.as_ref(),
                ) {
                    runtime.handle_upstream_outcome(route, None, true, None)
                } else {
                    UpstreamOutcomeAction::ReturnToClient
                };

                emit_error_diag(
                    &log_tx,
                    &logger,
                    format!(
                    "[Error] #{} ctx incoming_api={} configured_api={} upstream_api={} mode={} slot={} endpoint={} route_key={} converter={} in_model={} out_model={} effort={}",
                    request_id,
                    path,
                    target_url,
                    resolved_target_url,
                    route_mode,
                    route_slot,
                    route_endpoint,
                    route_key,
                    route_selection.converter,
                    input_model,
                    route_selection.model_name,
                    route_effort,
                ),
                );
                emit_error_diag(&log_tx, &logger, format!("[Error] Request failed: {}", e));

                if action == UpstreamOutcomeAction::RetryNextCandidate
                    && load_balancer_runtime.is_some()
                    && attempt_index < max_lb_attempts
                {
                    let _ = log_tx.send(format!(
                        "[LB] #{} failover continue reason=network_error from_route={}",
                        request_id, route_key
                    ));
                    continue;
                }

                return Ok(Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .header("Content-Type", "application/json")
                    .body(full_body(
                        json!({"error": {"message": format!("Upstream error: {}", e)}}).to_string(),
                    ))
                    .unwrap());
            }
        };

        if !response.status().is_success() {
            let mut retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("-")
                .to_string();
            let mut status = response.status().as_u16();
            let mut error_text = response.text().await.unwrap_or_default();
            let mut recovered_response: Option<reqwest::Response> = None;
            let mut used_legacy_codex_route = false;
            let mut used_fast_codex_fallback = false;

            if route_selection.converter.eq_ignore_ascii_case("codex")
                && is_codex_v1_responses_path(&resolved_target_url)
                && should_retry_codex_v1_path_with_legacy(status, &error_text)
            {
                let fallback_target_url = resolve_upstream_url_with_codex_path_preference(
                    &route_selection.converter,
                    &route_selection.target_url,
                    UpstreamOperation::Messages,
                    &route_selection.model_name,
                    false,
                );

                if fallback_target_url != resolved_target_url {
                    emit_stream_diag(
                        &log_tx,
                        &logger,
                        format!(
                            "[Route] #{} codex_v1_fallback=true from={} to={}",
                            request_id, resolved_target_url, fallback_target_url
                        ),
                    );
                    resolved_target_url = fallback_target_url.clone();
                    parallel_tool_degrade_key = build_parallel_tool_degrade_key(
                        route_selection.route.as_ref(),
                        &resolved_target_url,
                        &route_selection.converter,
                        &route_selection.model_name,
                    );

                    if let Some(ref l) = logger {
                        let headers = vec![
                            ("Content-Type", "application/json"),
                            ("Authorization", "Bearer <API_KEY>"),
                            ("User-Agent", "Anthropic-Node/0.3.4"),
                            ("x-anthropic-version", &anthropic_version),
                            ("Accept", "text/event-stream"),
                            ("session_id", &session_id),
                        ];
                        l.log_curl_request(
                            "POST",
                            &resolved_target_url,
                            &headers,
                            &upstream_body,
                            backend_label_by_converter(&route_selection.converter),
                        );
                    }

                    let fallback_req = request_backend.build_upstream_request(
                        &http_client,
                        &resolved_target_url,
                        &route_selection.api_key,
                        &upstream_body,
                        &session_id,
                        &anthropic_version,
                    );

                    let fallback_req = if let Some(beta) = &anthropic_beta {
                        fallback_req.header("anthropic-beta", beta)
                    } else {
                        fallback_req
                    };

                    match fallback_req.send().await {
                        Ok(fallback_resp) if fallback_resp.status().is_success() => {
                            used_legacy_codex_route = true;
                            if let Some(endpoint_key) = codex_v1_endpoint_key.as_ref() {
                                mark_codex_v1_endpoint_unsupported(
                                    &codex_v1_unsupported_endpoints,
                                    endpoint_key,
                                );
                            }
                            if let Some(meta) = stateful_chain_meta_for_attempt.as_mut() {
                                meta.endpoint_key = build_stateful_endpoint_key(
                                    &route_selection.converter,
                                    &resolved_target_url,
                                    &route_selection.model_name,
                                    &route_selection.api_key,
                                );
                            }
                            recovered_response = Some(fallback_resp);
                        }
                        Ok(fallback_resp) => {
                            retry_after = fallback_resp
                                .headers()
                                .get("retry-after")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("-")
                                .to_string();
                            status = fallback_resp.status().as_u16();
                            error_text = fallback_resp.text().await.unwrap_or_default();
                        }
                        Err(fallback_err) => {
                            retry_after = "-".to_string();
                            status = StatusCode::BAD_GATEWAY.as_u16();
                            error_text = json!({
                                "error": {
                                    "message": format!("Upstream error after codex_v1_fallback: {}", fallback_err)
                                }
                            })
                            .to_string();
                        }
                    }
                }
            }

            if route_selection.converter.eq_ignore_ascii_case("codex")
                && recovered_response.is_none()
                && body_uses_priority_service_tier(&upstream_body)
                && should_retry_codex_fast_without_service_tier(status, &error_text)
            {
                if let Some(fallback_body) =
                    remove_priority_service_tier_from_upstream_body(&upstream_body)
                {
                    emit_stream_diag(
                        &log_tx,
                        &logger,
                        format!(
                            "[Route] #{} codex_fast_fallback=true resolved_url_path={}",
                            request_id,
                            extract_url_path(&resolved_target_url),
                        ),
                    );
                    upstream_body = fallback_body;

                    if let Some(ref l) = logger {
                        let headers = vec![
                            ("Content-Type", "application/json"),
                            ("Authorization", "Bearer <API_KEY>"),
                            ("User-Agent", "Anthropic-Node/0.3.4"),
                            ("x-anthropic-version", &anthropic_version),
                            ("Accept", "text/event-stream"),
                            ("session_id", &session_id),
                        ];
                        l.log_curl_request(
                            "POST",
                            &resolved_target_url,
                            &headers,
                            &upstream_body,
                            backend_label_by_converter(&route_selection.converter),
                        );
                    }

                    let fallback_req = request_backend.build_upstream_request(
                        &http_client,
                        &resolved_target_url,
                        &route_selection.api_key,
                        &upstream_body,
                        &session_id,
                        &anthropic_version,
                    );

                    let fallback_req = if let Some(beta) = &anthropic_beta {
                        fallback_req.header("anthropic-beta", beta)
                    } else {
                        fallback_req
                    };

                    match fallback_req.send().await {
                        Ok(fallback_resp) if fallback_resp.status().is_success() => {
                            used_fast_codex_fallback = true;
                            codex_fast_mode = "fallback_succeeded".to_string();
                            if let Some(endpoint_key) = codex_fast_endpoint_key.as_ref() {
                                mark_codex_fast_endpoint_unsupported(
                                    &codex_fast_unsupported_endpoints,
                                    endpoint_key,
                                );
                            }
                            recovered_response = Some(fallback_resp);
                        }
                        Ok(fallback_resp) => {
                            retry_after = fallback_resp
                                .headers()
                                .get("retry-after")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("-")
                                .to_string();
                            status = fallback_resp.status().as_u16();
                            error_text = fallback_resp.text().await.unwrap_or_default();
                            codex_fast_mode = "fallback_failed".to_string();
                        }
                        Err(fallback_err) => {
                            retry_after = "-".to_string();
                            status = StatusCode::BAD_GATEWAY.as_u16();
                            error_text = json!({
                                "error": {
                                    "message": format!("Upstream error after codex_fast_fallback: {}", fallback_err)
                                }
                            })
                            .to_string();
                            codex_fast_mode = "fallback_failed".to_string();
                        }
                    }
                }
            }

            let can_retry_without_previous_response_id =
                route_selection.converter.eq_ignore_ascii_case("codex")
                    && recovered_response.is_none()
                    && upstream_body
                        .get("previous_response_id")
                        .and_then(|v| v.as_str())
                        .is_some()
                    && stateful_chain_meta_for_attempt.is_some()
                    && is_previous_response_id_unsupported_error(status, &error_text);

            if can_retry_without_previous_response_id {
                let mut retry_body = upstream_body.clone();
                if let Some(obj) = retry_body.as_object_mut() {
                    obj.remove("previous_response_id");
                    if let Some(meta) = stateful_chain_meta_for_attempt.as_ref() {
                        obj.insert("input".to_string(), Value::Array(meta.full_input.clone()));
                        mark_stateful_endpoint_previous_response_id_unsupported(
                            &stateful_chain_unsupported_endpoints,
                            &meta.endpoint_key,
                        );
                    }
                }

                let _ = log_tx.send(format!(
                    "[StatefulChain] #{} previous_response_id_unsupported -> retry_without_previous_response_id=true",
                    request_id
                ));

                if let Some(ref l) = logger {
                    let headers = vec![
                        ("Content-Type", "application/json"),
                        ("Authorization", "Bearer <API_KEY>"),
                        ("User-Agent", "Anthropic-Node/0.3.4"),
                        ("x-anthropic-version", &anthropic_version),
                        ("Accept", "text/event-stream"),
                        ("session_id", &session_id),
                    ];
                    l.log_curl_request(
                        "POST",
                        &resolved_target_url,
                        &headers,
                        &retry_body,
                        backend_label_by_converter(&route_selection.converter),
                    );
                }

                let retry_req = request_backend.build_upstream_request(
                    &http_client,
                    &resolved_target_url,
                    &route_selection.api_key,
                    &retry_body,
                    &session_id,
                    &anthropic_version,
                );

                let retry_req = if let Some(beta) = &anthropic_beta {
                    retry_req.header("anthropic-beta", beta)
                } else {
                    retry_req
                };

                match retry_req.send().await {
                    Ok(retry_resp) if retry_resp.status().is_success() => {
                        let _ = log_tx.send(format!(
                            "[StatefulChain] #{} retry_without_previous_response_id=succeeded",
                            request_id
                        ));
                        upstream_body = retry_body;
                        recovered_response = Some(retry_resp);
                    }
                    Ok(retry_resp) => {
                        retry_after = retry_resp
                            .headers()
                            .get("retry-after")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("-")
                            .to_string();
                        status = retry_resp.status().as_u16();
                        error_text = retry_resp.text().await.unwrap_or_default();
                        let _ = log_tx.send(format!(
                            "[StatefulChain] #{} retry_without_previous_response_id=failed status={}",
                            request_id, status
                        ));
                    }
                    Err(retry_err) => {
                        retry_after = "-".to_string();
                        status = StatusCode::BAD_GATEWAY.as_u16();
                        error_text = json!({
                            "error": {
                                "message": format!(
                                    "Upstream error after retry_without_previous_response_id: {}",
                                    retry_err
                                )
                            }
                        })
                        .to_string();
                        let _ = log_tx.send(format!(
                            "[StatefulChain] #{} retry_without_previous_response_id=failed network_error={}",
                            request_id, retry_err
                        ));
                    }
                }
            }

            if let Some(recovered) = recovered_response {
                response = recovered;
                if used_legacy_codex_route {
                    let _ = log_tx.send(format!(
                        "[Route] #{} codex_v1_fallback_result=succeeded resolved_url_path={}",
                        request_id,
                        extract_url_path(&resolved_target_url),
                    ));
                }
                if used_fast_codex_fallback {
                    let _ = log_tx.send(format!(
                        "[Route] #{} codex_fast_fallback_result=succeeded resolved_url_path={}",
                        request_id,
                        extract_url_path(&resolved_target_url),
                    ));
                }
            } else {
                let action = if let (Some(runtime), Some(route)) = (
                    load_balancer_runtime.as_ref(),
                    route_selection.route.as_ref(),
                ) {
                    runtime.handle_upstream_outcome(route, Some(status), false, Some(&error_text))
                } else {
                    UpstreamOutcomeAction::ReturnToClient
                };

                emit_error_diag(
                    &log_tx,
                    &logger,
                    format!(
                    "[Error] #{} ctx incoming_api={} configured_api={} upstream_api={} mode={} slot={} endpoint={} route_key={} converter={} in_model={} out_model={} effort={} status={} retry_after={}",
                    request_id,
                    path,
                    target_url,
                    resolved_target_url,
                    route_mode,
                    route_slot,
                    route_endpoint,
                    route_key,
                    route_selection.converter,
                    input_model,
                    route_selection.model_name,
                    route_effort,
                    status,
                    retry_after,
                ),
                );

                if let Some((cooldown_model, cooldown_secs, reason)) = extract_cooldown_info(
                    status,
                    &error_text,
                    &retry_after,
                    &route_selection.model_name,
                ) {
                    set_model_cooldown(&model_cooldowns, &cooldown_model, cooldown_secs);
                    let _ = log_tx.send(format!(
                        "[RateLimit] #{} upstream=429 reason={} model={} retry_after={}s in={} out={} msgs={} summary={}",
                        request_id,
                        reason,
                        cooldown_model,
                        cooldown_secs,
                        input_model,
                        route_selection.model_name,
                        anthropic_body.messages.len(),
                        display_summary,
                    ));
                }

                emit_error_diag(
                    &log_tx,
                    &logger,
                    format!(
                        "[Error] #{} Upstream returned {}: {}",
                        request_id, status, error_text
                    ),
                );

                if let Some(ref l) = logger {
                    l.log_upstream_response(status, &resolved_target_url, &error_text);
                }

                if action == UpstreamOutcomeAction::RetryNextCandidate
                    && load_balancer_runtime.is_some()
                    && attempt_index < max_lb_attempts
                {
                    let _ = log_tx.send(format!(
                        "[LB] #{} failover continue reason=upstream_status_{} from_route={}",
                        request_id, status, route_key
                    ));
                    continue;
                }

                return Ok(Response::builder()
                    .status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY))
                    .header("Content-Type", "application/json")
                    .body(full_body(error_text))
                    .unwrap());
            }
        }

        let upstream_status = response.status().as_u16();
        if let (Some(runtime), Some(route)) = (
            load_balancer_runtime.as_ref(),
            route_selection.route.as_ref(),
        ) {
            runtime.handle_upstream_outcome(route, Some(upstream_status), false, None);
        }

        successful_response = Some(response);
        successful_backend = Some(request_backend);
        successful_model = route_selection.model_name.clone();
        successful_converter = route_selection.converter.clone();
        successful_upstream_status = Some(upstream_status);
        successful_lb_permit = route_selection.route_permit.take();
        successful_resolved_target_url = resolved_target_url.clone();
        successful_api_key = route_selection.api_key.clone();
        successful_upstream_body = Some(upstream_body.clone());
        successful_parallel_tool_degrade_key = Some(parallel_tool_degrade_key);
        successful_session_id = session_id.clone();
        successful_stateful_chain_meta = stateful_chain_meta_for_attempt;
        successful_effective_stream = effective_stream_for_attempt;
        break;
    }

    let response = successful_response.expect("upstream response must exist after successful loop");
    let request_backend = successful_backend.expect("backend must exist after successful loop");
    let model = successful_model;
    let request_converter = successful_converter;
    let upstream_status =
        successful_upstream_status.expect("upstream status must exist after successful loop");
    let resolved_target_url_for_stream = successful_resolved_target_url;
    let api_key_for_stream = successful_api_key;
    let upstream_body_for_stream =
        successful_upstream_body.expect("upstream body must exist after successful loop");
    let parallel_tool_degrade_key_for_stream = successful_parallel_tool_degrade_key;
    let session_id_for_request = successful_session_id;
    let stateful_chain_meta_for_request = successful_stateful_chain_meta;
    let _lb_permit = successful_lb_permit;
    let allow_visible_thinking_for_request = !anthropic_body.is_thinking_disabled();
    let effective_stream = successful_effective_stream;

    let _ = log_tx.send(format!(
        "[System] #{} Request transformed and forwarding to upstream API",
        request_id,
    ));

    if !anthropic_body.stream && effective_stream {
        let _ = log_tx.send(format!(
            "[Stream] #{} stream=false overridden to SSE (converter={}, force_stream_for_codex=true)",
            request_id, request_converter
        ));
    }

    if request_converter.eq_ignore_ascii_case("anthropic") && !effective_stream {
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/json")
            .to_string();
        let body_text = response.text().await.unwrap_or_default();

        if let Some(ref l) = AppLogger::get() {
            l.log_upstream_response(upstream_status, &resolved_target_url_for_stream, &body_text);
            l.log("════════════════════════════════════════════════════════════════");
            l.log("✅ Request completed");
            l.log("════════════════════════════════════════════════════════════════");
        }

        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", content_type)
            .header("Access-Control-Allow-Origin", "*")
            .body(full_body(body_text))
            .unwrap());
    }

    // 非流式：把上游 SSE 聚合成 Anthropic JSON
    if !effective_stream {
        let response_content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();

        if request_converter.eq_ignore_ascii_case("codex")
            && response_content_type
                .to_ascii_lowercase()
                .contains("application/json")
        {
            let body_text = response.text().await.unwrap_or_default();
            if let Some(ref l) = logger {
                l.log_upstream_response(
                    upstream_status,
                    &resolved_target_url_for_stream,
                    &body_text,
                );
            }
            let parsed = match serde_json::from_str::<Value>(&body_text) {
                Ok(value) => value,
                Err(error) => {
                    emit_error_diag(
                        &log_tx,
                        &logger,
                        format!(
                            "[Error] #{} Failed to parse non-stream Codex JSON response: {}",
                            request_id, error
                        ),
                    );
                    return Ok(Response::builder()
                        .status(StatusCode::BAD_GATEWAY)
                        .header("Content-Type", "application/json")
                        .body(full_body(
                            json!({"error": {"message": format!("Failed to parse non-stream Codex response: {}", error)}}).to_string(),
                        ))
                        .unwrap());
                }
            };

            let payload = build_anthropic_message_from_codex_json_response(&parsed, &model);
            log_usage_tokens(
                &log_tx,
                &request_id,
                parsed.get("usage"),
                "codex_non_stream",
            );
            log_prompt_cache_observation(
                &log_tx,
                &request_id,
                parsed
                    .get("usage")
                    .and_then(extract_cached_input_tokens_from_response_usage),
                stateful_chain_meta_for_request
                    .as_ref()
                    .and_then(|meta| meta.static_prefix_same_as_prior),
            );
            log_non_stream_assistant_preview(&log_tx, &request_id, &payload);

            if request_converter.eq_ignore_ascii_case("codex") {
                if let (Some(meta), Some(response_id)) = (
                    stateful_chain_meta_for_request.as_ref(),
                    parsed.get("id").and_then(|v| v.as_str()),
                ) {
                    record_stateful_chain_entry(
                        &stateful_chain_store,
                        meta,
                        response_id,
                        extract_stateful_chain_output_items(&parsed),
                        None, // turn_state will be extracted from response headers in streaming mode
                    );
                    emit_stream_diag(
                        &log_tx,
                        &logger,
                        format!(
                            "[StatefulChain] #{} stored response_id={} mode=non_stream",
                            request_id, response_id
                        ),
                    );
                }
            }

            if let Some(ref l) = AppLogger::get() {
                l.log("════════════════════════════════════════════════════════════════");
                l.log("✅ Request completed");
                l.log("════════════════════════════════════════════════════════════════");
            }
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "application/json")
                .header("Access-Control-Allow-Origin", "*")
                .body(full_body(payload.to_string()))
                .unwrap());
        }

        let mut stream = response.bytes_stream();
        let mut line_buffer = String::new();
        let mut frame_parser = SseFrameParser::default();
        let mut transformer =
            request_backend.create_response_transformer(&model, allow_visible_thinking_for_request);
        transformer.configure_request_context(&response_transform_request_ctx);
        let mut metrics = StreamMetrics::new(request_started_at);

        let mut message_state: Option<Value> = None;
        let mut blocks: BTreeMap<usize, Value> = BTreeMap::new();
        let mut tool_input_buffers: HashMap<usize, String> = HashMap::new();
        let mut stop_reason_state: Option<String> = None;
        let mut usage_input_tokens: u64 = 0;
        let mut usage_output_tokens: u64 = 0;
        let mut usage_cached_input_tokens: u64 = 0;
        let mut latest_upstream_response_id: Option<String> = None;
        let mut latest_codex_terminal_snapshot: Option<Value> = None;

        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(300), stream.next()).await {
                Ok(Some(chunk_result)) => match chunk_result {
                    Ok(chunk) => {
                        metrics.mark_upstream_chunk();
                        let chunk_text = String::from_utf8_lossy(&chunk).to_string();

                        if stream_opts.enable_sse_frame_parser {
                            for frame in frame_parser.push_chunk(&chunk_text) {
                                if let Some(response_id) = extract_upstream_response_id(&frame) {
                                    latest_upstream_response_id = Some(response_id);
                                }
                                if request_converter.eq_ignore_ascii_case("codex") {
                                    if let Some(snapshot) =
                                        extract_codex_terminal_response_snapshot(&frame)
                                    {
                                        latest_codex_terminal_snapshot = Some(snapshot);
                                    }
                                }
                                if let Some(ref l) = logger {
                                    l.log_upstream_response(
                                        upstream_status,
                                        &resolved_target_url_for_stream,
                                        &frame,
                                    );
                                }
                                for event_chunk in transformer.transform_event(&frame) {
                                    metrics.mark_downstream_output(&event_chunk);
                                    if let Some(ref l) = logger {
                                        l.log_anthropic_response(normalized_path, &event_chunk);
                                    }
                                    apply_sse_chunk_to_non_stream_message(
                                        &event_chunk,
                                        &mut message_state,
                                        &mut blocks,
                                        &mut tool_input_buffers,
                                        &mut stop_reason_state,
                                        &mut usage_input_tokens,
                                        &mut usage_output_tokens,
                                        &mut usage_cached_input_tokens,
                                    );
                                }
                            }
                        } else {
                            line_buffer.push_str(&chunk_text);
                            for line in drain_complete_lines(&mut line_buffer) {
                                if let Some(response_id) = extract_upstream_response_id(&line) {
                                    latest_upstream_response_id = Some(response_id);
                                }
                                if let Some(ref l) = logger {
                                    l.log_upstream_response(
                                        upstream_status,
                                        &resolved_target_url_for_stream,
                                        &line,
                                    );
                                }

                                for event_chunk in transformer.transform_line(&line) {
                                    metrics.mark_downstream_output(&event_chunk);
                                    if let Some(ref l) = logger {
                                        l.log_anthropic_response(normalized_path, &event_chunk);
                                    }
                                    apply_sse_chunk_to_non_stream_message(
                                        &event_chunk,
                                        &mut message_state,
                                        &mut blocks,
                                        &mut tool_input_buffers,
                                        &mut stop_reason_state,
                                        &mut usage_input_tokens,
                                        &mut usage_output_tokens,
                                        &mut usage_cached_input_tokens,
                                    );
                                }
                            }
                        }
                    }
                    Err(e) => {
                        metrics.emit(&log_tx, &request_id, stream_opts.enable_stream_metrics);
                        emit_error_diag(
                            &log_tx,
                            &logger,
                            format!("[Error] #{} Stream error: {}", request_id, e),
                        );
                        return Ok(Response::builder()
                                .status(StatusCode::BAD_GATEWAY)
                                .header("Content-Type", "application/json")
                                .body(full_body(
                                    json!({"error": {"message": format!("Upstream stream error: {}", e)}}).to_string(),
                                ))
                                .unwrap());
                    }
                },
                Ok(None) => break,
                Err(_) => {
                    metrics.emit(&log_tx, &request_id, stream_opts.enable_stream_metrics);
                    emit_error_diag(
                        &log_tx,
                        &logger,
                        format!("[Error] #{} Upstream read timeout (300s)", request_id),
                    );
                    return Ok(Response::builder()
                        .status(StatusCode::GATEWAY_TIMEOUT)
                        .header("Content-Type", "application/json")
                        .body(full_body(
                            json!({"error": {"message": "Upstream read timeout (300s)"}})
                                .to_string(),
                        ))
                        .unwrap());
                }
            }
        }

        if stream_opts.enable_sse_frame_parser {
            if let Some(remaining) = frame_parser.take_remaining() {
                if let Some(response_id) = extract_upstream_response_id(&remaining) {
                    latest_upstream_response_id = Some(response_id);
                }
                if request_converter.eq_ignore_ascii_case("codex") {
                    if let Some(snapshot) = extract_codex_terminal_response_snapshot(&remaining) {
                        latest_codex_terminal_snapshot = Some(snapshot);
                    }
                }
                if let Some(ref l) = logger {
                    l.log_upstream_response(
                        upstream_status,
                        &resolved_target_url_for_stream,
                        &remaining,
                    );
                }
                for event_chunk in transformer.transform_event(&remaining) {
                    metrics.mark_downstream_output(&event_chunk);
                    if let Some(ref l) = logger {
                        l.log_anthropic_response(normalized_path, &event_chunk);
                    }
                    apply_sse_chunk_to_non_stream_message(
                        &event_chunk,
                        &mut message_state,
                        &mut blocks,
                        &mut tool_input_buffers,
                        &mut stop_reason_state,
                        &mut usage_input_tokens,
                        &mut usage_output_tokens,
                        &mut usage_cached_input_tokens,
                    );
                }
            }
        } else if !line_buffer.trim().is_empty() {
            if let Some(response_id) = extract_upstream_response_id(&line_buffer) {
                latest_upstream_response_id = Some(response_id);
            }
            if let Some(ref l) = logger {
                l.log_upstream_response(
                    upstream_status,
                    &resolved_target_url_for_stream,
                    &line_buffer,
                );
            }

            for event_chunk in transformer.transform_line(&line_buffer) {
                metrics.mark_downstream_output(&event_chunk);
                if let Some(ref l) = logger {
                    l.log_anthropic_response(normalized_path, &event_chunk);
                }
                apply_sse_chunk_to_non_stream_message(
                    &event_chunk,
                    &mut message_state,
                    &mut blocks,
                    &mut tool_input_buffers,
                    &mut stop_reason_state,
                    &mut usage_input_tokens,
                    &mut usage_output_tokens,
                    &mut usage_cached_input_tokens,
                );
            }
        }

        let pending_tool_indices: Vec<usize> = tool_input_buffers.keys().copied().collect();
        for idx in pending_tool_indices {
            finalize_tool_input_block(idx, &mut blocks, &mut tool_input_buffers);
        }

        let mut message = message_state.unwrap_or_else(|| {
            json!({
                "id": format!("msg_{}", chrono::Utc::now().timestamp_millis()),
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": model,
                "stop_reason": null,
                "usage": { "input_tokens": 0, "output_tokens": 0 }
            })
        });

        let content: Vec<Value> = blocks.into_values().collect();
        let stop_reason = stop_reason_state.unwrap_or_else(|| "end_turn".to_string());
        if let Some(message_obj) = message.as_object_mut() {
            message_obj.insert("content".to_string(), Value::Array(content));
            message_obj.insert("stop_reason".to_string(), json!(stop_reason));

            let usage = json!({
                "input_tokens": usage_input_tokens,
                "output_tokens": usage_output_tokens,
            });
            if usage_cached_input_tokens > 0 {
                message_obj.insert(
                    "usage".to_string(),
                    json!({
                        "input_tokens": usage_input_tokens,
                        "output_tokens": usage_output_tokens,
                        "input_tokens_details": {
                            "cached_tokens": usage_cached_input_tokens
                        }
                    }),
                );
            } else {
                message_obj.insert("usage".to_string(), usage);
            }
        }

        let payload = json!({
            "id": message.get("id").cloned().unwrap_or_else(|| json!(format!("msg_{}", chrono::Utc::now().timestamp_millis()))),
            "type": "message",
            "role": "assistant",
            "model": message.get("model").cloned().unwrap_or_else(|| json!(model)),
            "content": message.get("content").cloned().unwrap_or_else(|| json!([])),
            "stop_reason": message.get("stop_reason").cloned().unwrap_or_else(|| json!("end_turn")),
            "usage": message.get("usage").cloned().unwrap_or_else(|| json!({"input_tokens":0,"output_tokens":0}))
        });

        let payload = backfill_non_stream_payload_from_codex_snapshot(
            payload,
            latest_codex_terminal_snapshot.as_ref(),
            &model,
        );
        log_prompt_cache_observation(
            &log_tx,
            &request_id,
            latest_codex_terminal_snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.get("usage"))
                .and_then(extract_cached_input_tokens_from_response_usage),
            stateful_chain_meta_for_request
                .as_ref()
                .and_then(|meta| meta.static_prefix_same_as_prior),
        );
        if payload
            .get("content")
            .and_then(|value| value.as_array())
            .map(|items| !items.is_empty())
            .unwrap_or(false)
            && latest_codex_terminal_snapshot.is_some()
        {
            let _ = log_tx.send(format!(
                "[NonStream] #{} terminal_snapshot_backfill_applied=true",
                request_id
            ));
        }
        log_non_stream_assistant_preview(&log_tx, &request_id, &payload);

        if contains_tool_call_text_leak(payload.get("content").unwrap_or(&json!([]))) {
            emit_error_diag(
                &log_tx,
                &logger,
                format!(
                    "[Error] #{} Detected tool-call text leak in non-stream response (likely upstream tool-call formatting mismatch)",
                    request_id
                ),
            );
            return Ok(Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .header("Content-Type", "application/json")
                .body(full_body(
                    json!({"error": {"message": "Detected malformed tool call text output from upstream. Please retry the request; if it persists, disable parallel tool calls and verify tool-call protocol mapping."}})
                        .to_string(),
                ))
                .unwrap());
        }

        if let Some(summary) = transformer.take_diagnostics_summary() {
            emit_transform_diag(
                &log_tx,
                &logger,
                &request_id,
                &session_id_for_request,
                &summary,
            );
        }

        if request_converter.eq_ignore_ascii_case("codex") {
            if let (Some(meta), Some(response_id)) = (
                stateful_chain_meta_for_request.as_ref(),
                latest_upstream_response_id.as_deref(),
            ) {
                record_stateful_chain_entry(
                    &stateful_chain_store,
                    meta,
                    response_id,
                    latest_codex_terminal_snapshot
                        .as_ref()
                        .map(extract_stateful_chain_output_items)
                        .unwrap_or_default(),
                    None, // turn_state will be extracted from response headers in streaming mode
                );
                emit_stream_diag(
                    &log_tx,
                    &logger,
                    format!(
                        "[StatefulChain] #{} stored response_id={} mode=non_stream",
                        request_id, response_id
                    ),
                );
            }
        }

        if let Some(ref l) = AppLogger::get() {
            l.log("════════════════════════════════════════════════════════════════");
            l.log("✅ Request completed");
            l.log("════════════════════════════════════════════════════════════════");
        }
        metrics.emit(&log_tx, &request_id, stream_opts.enable_stream_metrics);

        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/json")
            .header("Access-Control-Allow-Origin", "*")
            .body(full_body(payload.to_string()))
            .unwrap());
    }

    // 流式：使用 channel 进行 SSE 转发
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, Infallible>>(256);

    let log_tx_clone = log_tx.clone();
    let request_id_for_stream = request_id.clone();
    let logger_for_stream = logger.clone();
    let stream_opts_for_task = stream_opts;
    let request_started_at_for_stream = request_started_at;
    drop(permit);
    let request_backend_for_stream = request_backend.clone();
    let model_for_stream = model.clone();
    let upstream_url_for_stream = resolved_target_url_for_stream.clone();
    let upstream_api_key_for_stream = api_key_for_stream.clone();
    let upstream_body_for_stream = upstream_body_for_stream.clone();
    let session_id_for_stream = session_id_for_request.clone();
    let serial_fallback_upstream_body_for_stream =
        disable_parallel_tool_calls_in_upstream_body(&upstream_body_for_stream);
    let http_client_for_stream = http_client.clone();
    let anthropic_version_for_stream = anthropic_version.clone();
    let anthropic_beta_for_stream = anthropic_beta.clone();
    let is_codex_stream_for_task = request_converter.eq_ignore_ascii_case("codex");
    let stateful_chain_enabled_for_stream =
        enable_stateful_responses_chain && request_converter.eq_ignore_ascii_case("codex");
    let stateful_chain_meta_for_stream = stateful_chain_meta_for_request.clone();
    let stateful_chain_store_for_stream = stateful_chain_store.clone();
    let parallel_tool_degrade_until_for_stream = parallel_tool_degrade_until.clone();
    let parallel_tool_degrade_key_for_stream = parallel_tool_degrade_key_for_stream.clone();
    let response_transform_request_ctx_for_stream = response_transform_request_ctx.clone();
    let downstream_path_for_stream = normalized_path.to_string();
    tokio::spawn(async move {
        let mut stream = response.bytes_stream();
        let mut transformer = request_backend_for_stream
            .create_response_transformer(&model_for_stream, allow_visible_thinking_for_request);
        transformer.configure_request_context(&response_transform_request_ctx_for_stream);
        let mut active_upstream_body_for_stream = upstream_body_for_stream.clone();
        let mut active_session_id_for_stream = session_id_for_stream;
        let mut line_buffer = String::new();
        let mut frame_parser = SseFrameParser::default();
        let mut upstream_log_counter = 0u64;
        let mut downstream_log_counter = 0u64;
        let mut metrics = StreamMetrics::new(request_started_at_for_stream);
        let mut event_counters = StreamEventCounters::default();
        let hard_timeout = Duration::from_secs(600);
        let stream_idle_timeout =
            Duration::from_millis(stream_opts_for_task.stall_timeout_ms.max(1_000));
        let heartbeat_interval =
            Duration::from_millis(stream_opts_for_task.stream_heartbeat_interval_ms.max(500));
        let silence_warn_threshold =
            Duration::from_millis(stream_opts_for_task.stream_silence_warn_ms.max(1_000));
        let silence_error_threshold = Duration::from_millis(
            stream_opts_for_task
                .stream_silence_error_ms
                .max(stream_opts_for_task.stream_silence_warn_ms.max(1_000) + 1_000),
        );
        let mut last_upstream_activity = Instant::now();
        let mut last_downstream_activity = Instant::now();
        let mut current_upstream_status = upstream_status;
        let mut decision = StreamDecisionState::default();
        let mut latest_upstream_response_id: Option<String> = None;
        let mut latest_codex_terminal_snapshot: Option<Value> = None;
        let mut silence_warn_logged = false;
        let mut silence_error_logged = false;
        let mut endpoint_parallel_degrade_marked = false;

        'stream_attempt: loop {
            loop {
                let wait_duration = if stream_opts_for_task.enable_stream_heartbeat {
                    heartbeat_interval
                } else {
                    hard_timeout
                };

                match tokio::time::timeout(wait_duration, stream.next()).await {
                    Ok(Some(chunk_result)) => match chunk_result {
                        Ok(chunk) => {
                            metrics.mark_upstream_chunk();
                            event_counters.mark_upstream_chunk();
                            last_upstream_activity = Instant::now();
                            silence_warn_logged = false;
                            silence_error_logged = false;
                            let chunk_text = String::from_utf8_lossy(&chunk).to_string();

                            if stream_opts_for_task.enable_sse_frame_parser {
                                for frame in frame_parser.push_chunk(&chunk_text) {
                                    if let Some(response_id) = extract_upstream_response_id(&frame)
                                    {
                                        latest_upstream_response_id = Some(response_id);
                                    }
                                    if is_codex_stream_for_task {
                                        if let Some(snapshot) =
                                            extract_codex_terminal_response_snapshot(&frame)
                                        {
                                            latest_codex_terminal_snapshot = Some(snapshot);
                                        }
                                    }
                                    let mut emitted_output_for_frame = false;
                                    maybe_log_stream_upstream(
                                        &logger_for_stream,
                                        current_upstream_status,
                                        &upstream_url_for_stream,
                                        &frame,
                                        stream_opts_for_task,
                                        &mut upstream_log_counter,
                                    );
                                    observe_upstream_chunk_events(
                                        &frame,
                                        &mut decision.saw_response_completed,
                                        &mut decision.saw_response_incomplete,
                                        &mut decision.saw_response_failed,
                                        &mut decision.saw_sibling_tool_call_error,
                                        &mut decision.upstream_error_event_type,
                                        &mut decision.upstream_error_message,
                                        &mut decision.upstream_error_code,
                                        &mut event_counters,
                                    );

                                    for output in transformer.transform_event(&frame) {
                                        if should_skip_transformed_output(
                                            &mut decision,
                                            &output,
                                            is_codex_stream_for_task,
                                            &log_tx_clone,
                                            &logger_for_stream,
                                            &request_id_for_stream,
                                        ) {
                                            continue;
                                        }
                                        metrics.mark_downstream_output(&output);
                                        event_counters.mark_downstream_chunk(&output);
                                        maybe_log_stream_downstream(
                                            &logger_for_stream,
                                            &downstream_path_for_stream,
                                            &output,
                                            stream_opts_for_task,
                                            &mut downstream_log_counter,
                                        );
                                        if tx
                                            .send(Ok(Frame::data(Bytes::from(output))))
                                            .await
                                            .is_err()
                                        {
                                            let _ = log_tx_clone.send(format!(
                                                "[Warning] #{} Client disconnected, stopping stream",
                                                request_id_for_stream
                                            ));
                                            metrics.emit(
                                                &log_tx_clone,
                                                &request_id_for_stream,
                                                stream_opts_for_task.enable_stream_metrics,
                                            );
                                            return;
                                        }
                                        last_downstream_activity = Instant::now();
                                        emitted_output_for_frame = true;
                                    }

                                    if stream_opts_for_task.enable_stream_heartbeat
                                        && !emitted_output_for_frame
                                        && last_downstream_activity.elapsed() >= heartbeat_interval
                                    {
                                        if !try_send_keep_alive(
                                            &tx,
                                            &log_tx_clone,
                                            &request_id_for_stream,
                                            &mut metrics,
                                            stream_opts_for_task.enable_stream_metrics,
                                            "sending keepalive during upstream-only events",
                                        )
                                        .await
                                        {
                                            return;
                                        }
                                        event_counters.mark_keepalive();
                                        last_downstream_activity = Instant::now();
                                    }
                                }
                            } else {
                                line_buffer.push_str(&chunk_text);
                                for line in drain_complete_lines(&mut line_buffer) {
                                    if let Some(response_id) = extract_upstream_response_id(&line) {
                                        latest_upstream_response_id = Some(response_id);
                                    }
                                    let mut emitted_output_for_line = false;
                                    maybe_log_stream_upstream(
                                        &logger_for_stream,
                                        current_upstream_status,
                                        &upstream_url_for_stream,
                                        &line,
                                        stream_opts_for_task,
                                        &mut upstream_log_counter,
                                    );
                                    observe_upstream_chunk_events(
                                        &line,
                                        &mut decision.saw_response_completed,
                                        &mut decision.saw_response_incomplete,
                                        &mut decision.saw_response_failed,
                                        &mut decision.saw_sibling_tool_call_error,
                                        &mut decision.upstream_error_event_type,
                                        &mut decision.upstream_error_message,
                                        &mut decision.upstream_error_code,
                                        &mut event_counters,
                                    );

                                    for output in transformer.transform_line(&line) {
                                        if should_skip_transformed_output(
                                            &mut decision,
                                            &output,
                                            is_codex_stream_for_task,
                                            &log_tx_clone,
                                            &logger_for_stream,
                                            &request_id_for_stream,
                                        ) {
                                            continue;
                                        }
                                        metrics.mark_downstream_output(&output);
                                        event_counters.mark_downstream_chunk(&output);
                                        maybe_log_stream_downstream(
                                            &logger_for_stream,
                                            &downstream_path_for_stream,
                                            &output,
                                            stream_opts_for_task,
                                            &mut downstream_log_counter,
                                        );
                                        if tx
                                            .send(Ok(Frame::data(Bytes::from(output))))
                                            .await
                                            .is_err()
                                        {
                                            let _ = log_tx_clone.send(format!(
                                                "[Warning] #{} Client disconnected, stopping stream",
                                                request_id_for_stream
                                            ));
                                            metrics.emit(
                                                &log_tx_clone,
                                                &request_id_for_stream,
                                                stream_opts_for_task.enable_stream_metrics,
                                            );
                                            return;
                                        }
                                        last_downstream_activity = Instant::now();
                                        emitted_output_for_line = true;
                                    }

                                    if stream_opts_for_task.enable_stream_heartbeat
                                        && !emitted_output_for_line
                                        && last_downstream_activity.elapsed() >= heartbeat_interval
                                    {
                                        if !try_send_keep_alive(
                                            &tx,
                                            &log_tx_clone,
                                            &request_id_for_stream,
                                            &mut metrics,
                                            stream_opts_for_task.enable_stream_metrics,
                                            "sending keepalive during upstream-only events",
                                        )
                                        .await
                                        {
                                            return;
                                        }
                                        event_counters.mark_keepalive();
                                        last_downstream_activity = Instant::now();
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            emit_error_diag(
                                &log_tx_clone,
                                &logger_for_stream,
                                format!("[Error] #{} Stream error: {}", request_id_for_stream, e),
                            );
                            decision.stream_close_cause = Some("upstream_stream_error");
                            break;
                        }
                    },
                    Ok(None) => {
                        decision.stream_close_cause = Some("upstream_eof");
                        break;
                    }
                    Err(_) => {
                        if stream_opts_for_task.enable_stream_heartbeat {
                            let silent_elapsed = last_upstream_activity.elapsed();
                            if stream_opts_for_task.enable_stream_event_metrics {
                                if !silence_warn_logged && silent_elapsed >= silence_warn_threshold
                                {
                                    emit_stream_diag(
                                        &log_tx_clone,
                                        &logger_for_stream,
                                        format!(
                                            "[Stream] #{} silence_warn silent_ms={} warn_threshold_ms={}",
                                            request_id_for_stream,
                                            silent_elapsed.as_millis(),
                                            silence_warn_threshold.as_millis()
                                        ),
                                    );
                                    silence_warn_logged = true;
                                }
                                if !silence_error_logged
                                    && silent_elapsed >= silence_error_threshold
                                {
                                    emit_stream_diag(
                                        &log_tx_clone,
                                        &logger_for_stream,
                                        format!(
                                            "[Stream] #{} silence_error silent_ms={} error_threshold_ms={}",
                                            request_id_for_stream,
                                            silent_elapsed.as_millis(),
                                            silence_error_threshold.as_millis()
                                        ),
                                    );
                                    silence_error_logged = true;
                                }
                            }
                            if silent_elapsed >= hard_timeout {
                                emit_error_diag(
                                    &log_tx_clone,
                                    &logger_for_stream,
                                    format!(
                                        "[Error] #{} Upstream read timeout ({}s)",
                                        request_id_for_stream,
                                        hard_timeout.as_secs()
                                    ),
                                );
                                decision.stream_close_cause = Some("upstream_read_timeout");
                                break;
                            }

                            if silent_elapsed >= stream_idle_timeout {
                                emit_stream_diag(
                                    &log_tx_clone,
                                    &logger_for_stream,
                                    format!(
                                        "[Stream] #{} stream_idle_timeout_reached silent_ms={} threshold_ms={}",
                                        request_id_for_stream,
                                        silent_elapsed.as_millis(),
                                        stream_idle_timeout.as_millis()
                                    ),
                                );
                                decision.stream_close_cause = Some("stream_idle_timeout");
                                break;
                            }

                            if !try_send_keep_alive(
                                &tx,
                                &log_tx_clone,
                                &request_id_for_stream,
                                &mut metrics,
                                stream_opts_for_task.enable_stream_metrics,
                                "sending heartbeat",
                            )
                            .await
                            {
                                return;
                            }
                            event_counters.mark_keepalive();
                            last_downstream_activity = Instant::now();
                            continue;
                        }

                        emit_error_diag(
                            &log_tx_clone,
                            &logger_for_stream,
                            format!(
                                "[Error] #{} Upstream read timeout ({}s)",
                                request_id_for_stream,
                                hard_timeout.as_secs()
                            ),
                        );
                        decision.stream_close_cause = Some("upstream_read_timeout");
                        break;
                    }
                }
            }

            if stream_opts_for_task.enable_sse_frame_parser {
                if let Some(remaining) = frame_parser.take_remaining() {
                    if let Some(response_id) = extract_upstream_response_id(&remaining) {
                        latest_upstream_response_id = Some(response_id);
                    }
                    if is_codex_stream_for_task {
                        if let Some(snapshot) = extract_codex_terminal_response_snapshot(&remaining)
                        {
                            latest_codex_terminal_snapshot = Some(snapshot);
                        }
                    }
                    maybe_log_stream_upstream(
                        &logger_for_stream,
                        current_upstream_status,
                        &upstream_url_for_stream,
                        &remaining,
                        stream_opts_for_task,
                        &mut upstream_log_counter,
                    );
                    observe_upstream_chunk_events(
                        &remaining,
                        &mut decision.saw_response_completed,
                        &mut decision.saw_response_incomplete,
                        &mut decision.saw_response_failed,
                        &mut decision.saw_sibling_tool_call_error,
                        &mut decision.upstream_error_event_type,
                        &mut decision.upstream_error_message,
                        &mut decision.upstream_error_code,
                        &mut event_counters,
                    );

                    for output in transformer.transform_event(&remaining) {
                        if should_skip_transformed_output(
                            &mut decision,
                            &output,
                            is_codex_stream_for_task,
                            &log_tx_clone,
                            &logger_for_stream,
                            &request_id_for_stream,
                        ) {
                            continue;
                        }
                        metrics.mark_downstream_output(&output);
                        event_counters.mark_downstream_chunk(&output);
                        maybe_log_stream_downstream(
                            &logger_for_stream,
                            &downstream_path_for_stream,
                            &output,
                            stream_opts_for_task,
                            &mut downstream_log_counter,
                        );
                        if tx.send(Ok(Frame::data(Bytes::from(output)))).await.is_err() {
                            let _ = log_tx_clone.send(format!(
                                "[Warning] #{} Client disconnected during flush",
                                request_id_for_stream
                            ));
                            metrics.emit(
                                &log_tx_clone,
                                &request_id_for_stream,
                                stream_opts_for_task.enable_stream_metrics,
                            );
                            return;
                        }
                    }
                }
            } else if !line_buffer.trim().is_empty() {
                if let Some(response_id) = extract_upstream_response_id(&line_buffer) {
                    latest_upstream_response_id = Some(response_id);
                }
                if is_codex_stream_for_task {
                    if let Some(snapshot) = extract_codex_terminal_response_snapshot(&line_buffer) {
                        latest_codex_terminal_snapshot = Some(snapshot);
                    }
                }
                maybe_log_stream_upstream(
                    &logger_for_stream,
                    current_upstream_status,
                    &upstream_url_for_stream,
                    &line_buffer,
                    stream_opts_for_task,
                    &mut upstream_log_counter,
                );
                observe_upstream_chunk_events(
                    &line_buffer,
                    &mut decision.saw_response_completed,
                    &mut decision.saw_response_incomplete,
                    &mut decision.saw_response_failed,
                    &mut decision.saw_sibling_tool_call_error,
                    &mut decision.upstream_error_event_type,
                    &mut decision.upstream_error_message,
                    &mut decision.upstream_error_code,
                    &mut event_counters,
                );

                for output in transformer.transform_line(&line_buffer) {
                    if should_skip_transformed_output(
                        &mut decision,
                        &output,
                        is_codex_stream_for_task,
                        &log_tx_clone,
                        &logger_for_stream,
                        &request_id_for_stream,
                    ) {
                        continue;
                    }
                    metrics.mark_downstream_output(&output);
                    event_counters.mark_downstream_chunk(&output);
                    maybe_log_stream_downstream(
                        &logger_for_stream,
                        &downstream_path_for_stream,
                        &output,
                        stream_opts_for_task,
                        &mut downstream_log_counter,
                    );
                    if tx.send(Ok(Frame::data(Bytes::from(output)))).await.is_err() {
                        let _ = log_tx_clone.send(format!(
                            "[Warning] #{} Client disconnected during flush",
                            request_id_for_stream
                        ));
                        metrics.emit(
                            &log_tx_clone,
                            &request_id_for_stream,
                            stream_opts_for_task.enable_stream_metrics,
                        );
                        return;
                    }
                }
            }

            let has_serial_fallback = serial_fallback_upstream_body_for_stream.is_some();
            let sibling_tool_error_retry_allowed = allow_sibling_tool_error_retry(
                &decision,
                stream_opts_for_task,
                has_serial_fallback,
            );

            if let Some(skip_reason) = sibling_tool_error_retry_skip_reason(
                &decision,
                stream_opts_for_task,
                has_serial_fallback,
            ) {
                emit_stream_diag(
                    &log_tx_clone,
                    &logger_for_stream,
                    format!(
                        "[Stream] #{} sibling_tool_error_retry_skipped reason={}",
                        request_id_for_stream, skip_reason
                    ),
                );
            }

            if !endpoint_parallel_degrade_marked && decision.saw_sibling_tool_call_error {
                if let Some(key) = parallel_tool_degrade_key_for_stream.as_deref() {
                    mark_parallel_tool_degrade_and_log(
                        &log_tx_clone,
                        &logger_for_stream,
                        &request_id_for_stream,
                        &parallel_tool_degrade_until_for_stream,
                        key,
                        "sibling_tool_call_error",
                    );
                    endpoint_parallel_degrade_marked = true;
                }
            }

            if sibling_tool_error_retry_allowed {
                decision.sibling_tool_error_retry_attempted = true;
                active_upstream_body_for_stream = serial_fallback_upstream_body_for_stream
                    .as_ref()
                    .cloned()
                    .expect("serial fallback body should exist");
                emit_stream_diag(
                    &log_tx_clone,
                    &logger_for_stream,
                    format!(
                        "[Stream] #{} sibling_tool_error_retry_started mode=serial_parallel_tool_calls_false",
                        request_id_for_stream
                    ),
                );

                if let Some(retry) = execute_stream_retry_request(
                    &request_backend_for_stream,
                    &http_client_for_stream,
                    &upstream_url_for_stream,
                    &upstream_api_key_for_stream,
                    &active_upstream_body_for_stream,
                    &anthropic_version_for_stream,
                    anthropic_beta_for_stream.as_deref(),
                    &request_id_for_stream,
                    "sibling_tool_error_retry",
                    &log_tx_clone,
                    &logger_for_stream,
                )
                .await
                {
                    active_session_id_for_stream = retry.session_id;
                    current_upstream_status = retry.status;
                    stream = retry.response.bytes_stream();
                    transformer = request_backend_for_stream.create_response_transformer(
                        &model_for_stream,
                        allow_visible_thinking_for_request,
                    );
                    transformer
                        .configure_request_context(&response_transform_request_ctx_for_stream);
                    line_buffer.clear();
                    frame_parser = SseFrameParser::default();
                    decision.on_retry_success_reset();
                    decision.emitted_non_heartbeat_event = false;
                    decision.emitted_business_event = false;
                    decision.emitted_tool_event = false;
                    last_upstream_activity = Instant::now();
                    continue 'stream_attempt;
                }
            }

            let tool_leak_signal = transformer
                .take_diagnostics_summary()
                .as_ref()
                .and_then(extract_tool_leak_retry_signal);
            if !endpoint_parallel_degrade_marked && tool_leak_signal.is_some() {
                if let Some(key) = parallel_tool_degrade_key_for_stream.as_deref() {
                    mark_parallel_tool_degrade_and_log(
                        &log_tx_clone,
                        &logger_for_stream,
                        &request_id_for_stream,
                        &parallel_tool_degrade_until_for_stream,
                        key,
                        "tool_text_leak",
                    );
                    endpoint_parallel_degrade_marked = true;
                }
            }
            let leaked_tool_text_retry_allowed = allow_leaked_tool_text_retry(
                &decision,
                is_codex_stream_for_task,
                has_serial_fallback,
                tool_leak_signal,
            );

            if let Some(skip_reason) = leaked_tool_text_retry_skip_reason(
                &decision,
                is_codex_stream_for_task,
                has_serial_fallback,
                tool_leak_signal,
            ) {
                emit_stream_diag(
                    &log_tx_clone,
                    &logger_for_stream,
                    format!(
                        "[Stream] #{} leaked_tool_text_retry_skipped reason={}",
                        request_id_for_stream, skip_reason
                    ),
                );
            }

            if leaked_tool_text_retry_allowed {
                decision.leaked_tool_text_retry_attempted = true;
                let mut retry_upstream_body = serial_fallback_upstream_body_for_stream
                    .as_ref()
                    .cloned()
                    .expect("serial fallback body should exist");
                let guardrail_injected = if let Some(injected) =
                    inject_retry_no_tool_text_mix_guardrail(&retry_upstream_body)
                {
                    retry_upstream_body = injected;
                    true
                } else {
                    false
                };
                active_upstream_body_for_stream = retry_upstream_body;
                let signal = tool_leak_signal.expect("signal should exist when retry allowed");
                emit_stream_diag(
                    &log_tx_clone,
                    &logger_for_stream,
                    format!(
                        "[Stream] #{} leaked_tool_text_retry_started mode=serial_parallel_tool_calls_false guardrail_injected={} marker_drops={} raw_json_drops={} incomplete_json_drops={}",
                        request_id_for_stream,
                        guardrail_injected,
                        signal.dropped_leaked_marker_fragments,
                        signal.dropped_raw_tool_json_fragments,
                        signal.dropped_incomplete_tool_json_fragments
                    ),
                );

                if let Some(retry) = execute_stream_retry_request(
                    &request_backend_for_stream,
                    &http_client_for_stream,
                    &upstream_url_for_stream,
                    &upstream_api_key_for_stream,
                    &active_upstream_body_for_stream,
                    &anthropic_version_for_stream,
                    anthropic_beta_for_stream.as_deref(),
                    &request_id_for_stream,
                    "leaked_tool_text_retry",
                    &log_tx_clone,
                    &logger_for_stream,
                )
                .await
                {
                    active_session_id_for_stream = retry.session_id;
                    current_upstream_status = retry.status;
                    stream = retry.response.bytes_stream();
                    transformer = request_backend_for_stream.create_response_transformer(
                        &model_for_stream,
                        allow_visible_thinking_for_request,
                    );
                    transformer
                        .configure_request_context(&response_transform_request_ctx_for_stream);
                    line_buffer.clear();
                    frame_parser = SseFrameParser::default();
                    decision.on_retry_success_reset();
                    decision.emitted_non_heartbeat_event = false;
                    decision.emitted_business_event = false;
                    decision.emitted_tool_event = false;
                    last_upstream_activity = Instant::now();
                    continue 'stream_attempt;
                }
            }

            let stream_incomplete = !decision.saw_response_completed;
            let incomplete_retry_allowed = decision.allow_incomplete_retry(stream_opts_for_task);

            if incomplete_retry_allowed {
                decision.incomplete_stream_retry_attempts += 1;
                if decision.emitted_business_event {
                    emit_stream_diag(
                        &log_tx_clone,
                        &logger_for_stream,
                        format!(
                            "[Stream] #{} stream_retry_with_partial_output=true",
                            request_id_for_stream
                        ),
                    );
                }
                emit_stream_diag(
                    &log_tx_clone,
                    &logger_for_stream,
                    format!(
                        "[Stream] #{} stream_retry_started attempt={}/{}",
                        request_id_for_stream,
                        decision.incomplete_stream_retry_attempts,
                        stream_opts_for_task.incomplete_stream_retry_max_attempts
                    ),
                );

                if let Some(retry) = execute_stream_retry_request(
                    &request_backend_for_stream,
                    &http_client_for_stream,
                    &upstream_url_for_stream,
                    &upstream_api_key_for_stream,
                    &active_upstream_body_for_stream,
                    &anthropic_version_for_stream,
                    anthropic_beta_for_stream.as_deref(),
                    &request_id_for_stream,
                    "stream_retry",
                    &log_tx_clone,
                    &logger_for_stream,
                )
                .await
                {
                    active_session_id_for_stream = retry.session_id;
                    decision.incomplete_stream_retry_succeeded = true;
                    current_upstream_status = retry.status;
                    stream = retry.response.bytes_stream();
                    line_buffer.clear();
                    frame_parser = SseFrameParser::default();
                    decision.on_retry_success_reset();
                    last_upstream_activity = Instant::now();
                    continue 'stream_attempt;
                }
            } else if stream_incomplete && !decision.saw_message_stop {
                let reason = decision.incomplete_retry_skip_reason(stream_opts_for_task);
                emit_stream_diag(
                    &log_tx_clone,
                    &logger_for_stream,
                    format!(
                        "[Stream] #{} stream_retry_skipped reason={}",
                        request_id_for_stream, reason
                    ),
                );
            }

            break 'stream_attempt;
        }

        if decision.incomplete_stream_retry_attempts > 0 {
            emit_stream_diag(
                &log_tx_clone,
                &logger_for_stream,
                format!(
                    "[Stream] #{} incomplete_stream_retry_hits={} success={}",
                    request_id_for_stream,
                    decision.incomplete_stream_retry_attempts,
                    decision.incomplete_stream_retry_succeeded
                ),
            );
        }

        if decision.saw_response_failed && !decision.saw_message_stop {
            decision.fallback_completion_injected = true;
            emit_stream_diag(
                &log_tx_clone,
                &logger_for_stream,
                format!(
                    "[Stream] #{} response_failed_fallback_error_emitted event_type={} code={} message={}",
                    request_id_for_stream,
                    decision
                        .upstream_error_event_type
                        .as_deref()
                        .unwrap_or("unknown"),
                    decision.upstream_error_code.as_deref().unwrap_or("-"),
                    decision.upstream_error_message.as_deref().unwrap_or("-")
                ),
            );

            let fallback_error_message = if decision.saw_sibling_tool_call_error {
                if decision.sibling_tool_error_retry_attempted {
                    "上游返回 response.failed（Sibling tool call errored），已自动降级串行重试 1 次仍失败，请直接重试。".to_string()
                } else {
                    "上游返回 response.failed（Sibling tool call errored），建议直接重试；若持续失败，可暂时降低并行工具调用。".to_string()
                }
            } else if let Some(message) = decision.upstream_error_message.as_deref() {
                let code_suffix = decision
                    .upstream_error_code
                    .as_deref()
                    .map(|code| format!("（{}）", code))
                    .unwrap_or_default();
                format!("上游返回错误{}：{}。请直接重试。", code_suffix, message)
            } else if let Some(event_type) = decision.upstream_error_event_type.as_deref() {
                format!("上游返回 {}，已终止本次流式输出，请直接重试。", event_type)
            } else {
                "上游返回 response.failed，已终止本次流式输出，请直接重试。".to_string()
            };

            let error_event = format!(
                "event: error\ndata: {}\n\n",
                json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": fallback_error_message
                    }
                })
            );
            metrics.mark_downstream_output(&error_event);
            event_counters.mark_downstream_chunk(&error_event);

            if tx
                .send(Ok(Frame::data(Bytes::from(error_event))))
                .await
                .is_err()
            {
                let _ = log_tx_clone.send(format!(
                    "[Warning] #{} Client disconnected while sending response.failed fallback error",
                    request_id_for_stream
                ));
                metrics.emit(
                    &log_tx_clone,
                    &request_id_for_stream,
                    stream_opts_for_task.enable_stream_metrics,
                );
                return;
            }
            let stop_event = format!(
                "event: message_stop\ndata: {}\n\n",
                json!({ "type": "message_stop" })
            );
            metrics.mark_downstream_output(&stop_event);
            event_counters.mark_downstream_chunk(&stop_event);
            if tx
                .send(Ok(Frame::data(Bytes::from(stop_event))))
                .await
                .is_err()
            {
                let _ = log_tx_clone.send(format!(
                    "[Warning] #{} Client disconnected while sending response.failed fallback stop",
                    request_id_for_stream
                ));
                metrics.emit(
                    &log_tx_clone,
                    &request_id_for_stream,
                    stream_opts_for_task.enable_stream_metrics,
                );
                return;
            }
            decision.saw_message_stop = true;
        }

        if !decision.saw_message_stop {
            decision.fallback_completion_injected = true;

            if decision.saw_response_completed {
                emit_stream_diag(
                    &log_tx_clone,
                    &logger_for_stream,
                    format!(
                        "[Warning] #{} completed_without_message_stop; emitting interruption error",
                        request_id_for_stream
                    ),
                );
            } else {
                emit_stream_diag(
                    &log_tx_clone,
                    &logger_for_stream,
                    format!(
                        "[Warning] #{} Upstream stream ended before response.completed; emitting interruption error instead of synthetic completion",
                        request_id_for_stream
                    ),
                );
            }

            let interrupted_error = format!(
                "event: error\ndata: {}\n\n",
                json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": "流式响应未正常收口（缺少 message_stop 或 response.completed 前中断）。系统已自动重试但未恢复，请直接重试。"
                    }
                })
            );
            metrics.mark_downstream_output(&interrupted_error);
            event_counters.mark_downstream_chunk(&interrupted_error);
            if tx
                .send(Ok(Frame::data(Bytes::from(interrupted_error))))
                .await
                .is_err()
            {
                let _ = log_tx_clone.send(format!(
                    "[Warning] #{} Client disconnected while sending interruption error",
                    request_id_for_stream
                ));
                metrics.emit(
                    &log_tx_clone,
                    &request_id_for_stream,
                    stream_opts_for_task.enable_stream_metrics,
                );
                return;
            }
            let stop_event = format!(
                "event: message_stop\ndata: {}\n\n",
                json!({ "type": "message_stop" })
            );
            metrics.mark_downstream_output(&stop_event);
            event_counters.mark_downstream_chunk(&stop_event);
            if tx
                .send(Ok(Frame::data(Bytes::from(stop_event))))
                .await
                .is_err()
            {
                let _ = log_tx_clone.send(format!(
                    "[Warning] #{} Client disconnected while sending interruption stop",
                    request_id_for_stream
                ));
                metrics.emit(
                    &log_tx_clone,
                    &request_id_for_stream,
                    stream_opts_for_task.enable_stream_metrics,
                );
                return;
            }
            decision.saw_message_stop = true;
            decision.stream_close_cause = Some("upstream_incomplete_before_completed");
        }

        let close_cause = derive_stream_close_cause(
            decision.stream_close_cause,
            decision.saw_response_completed,
            decision.saw_response_incomplete,
            decision.saw_response_failed,
            decision.saw_message_stop,
        );
        let stream_outcome = decision.stream_outcome();
        emit_stream_diag(
            &log_tx_clone,
            &logger_for_stream,
            format!(
                "[Stream] #{} stream_outcome={} saw_response_completed={} saw_response_incomplete={} saw_response_failed={} saw_message_stop={} emitted_business_event={} final_fallback_emitted={}",
                request_id_for_stream,
                stream_outcome,
                decision.saw_response_completed,
                decision.saw_response_incomplete,
                decision.saw_response_failed,
                decision.saw_message_stop,
                decision.emitted_business_event,
                decision.emitted_empty_completion_fallback_notice || decision.fallback_completion_injected
            ),
        );
        if stream_opts_for_task.enable_stream_event_metrics {
            emit_stream_terminal_summary(
                &log_tx_clone,
                &logger_for_stream,
                &request_id_for_stream,
                &close_cause,
                &event_counters,
                &metrics,
                decision.saw_response_completed,
                decision.saw_response_incomplete,
                decision.saw_response_failed,
                decision.saw_message_stop,
                decision.emitted_business_event,
                decision.emitted_empty_completion_fallback_notice
                    || decision.fallback_completion_injected,
                decision.empty_completion_retry_attempts,
                decision.empty_completion_retry_succeeded,
                decision.incomplete_stream_retry_attempts,
                decision.incomplete_stream_retry_succeeded,
            );
        }

        log_prompt_cache_observation(
            &log_tx_clone,
            &request_id_for_stream,
            latest_codex_terminal_snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.get("usage"))
                .and_then(extract_cached_input_tokens_from_response_usage),
            stateful_chain_meta_for_stream
                .as_ref()
                .and_then(|meta| meta.static_prefix_same_as_prior),
        );

        log_usage_tokens(
            &log_tx_clone,
            &request_id_for_stream,
            latest_codex_terminal_snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.get("usage")),
            "codex_stream",
        );

        if stateful_chain_enabled_for_stream
            && decision.saw_response_completed
            && !decision.saw_response_failed
        {
            if let (Some(meta), Some(response_id)) = (
                stateful_chain_meta_for_stream.as_ref(),
                latest_upstream_response_id.as_deref(),
            ) {
                record_stateful_chain_entry(
                    &stateful_chain_store_for_stream,
                    meta,
                    response_id,
                    latest_codex_terminal_snapshot
                        .as_ref()
                        .map(extract_stateful_chain_output_items)
                        .unwrap_or_default(),
                    None, // turn_state extracted from response headers
                );
                emit_stream_diag(
                    &log_tx_clone,
                    &logger_for_stream,
                    format!(
                        "[StatefulChain] #{} stored response_id={} mode=stream",
                        request_id_for_stream, response_id
                    ),
                );
            }
        }

        if let Some(summary) = transformer.take_diagnostics_summary() {
            emit_transform_diag(
                &log_tx_clone,
                &logger_for_stream,
                &request_id_for_stream,
                &active_session_id_for_stream,
                &summary,
            );
        }

        metrics.emit(
            &log_tx_clone,
            &request_id_for_stream,
            stream_opts_for_task.enable_stream_metrics,
        );

        if let Some(ref l) = logger_for_stream {
            l.log("════════════════════════════════════════════════════════════════");
            l.log("✅ Request completed");
            l.log("════════════════════════════════════════════════════════════════");
        }
    });

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let body = StreamBody::new(stream);

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/event-stream")
        .header("Cache-Control", "no-cache")
        .header("Connection", "keep-alive")
        .header("Access-Control-Allow-Origin", "*")
        .body(BoxBody::new(body.map_err(|_: Infallible| unreachable!())))
        .unwrap())
}

/// 处理 GET /v1/models 请求
fn handle_models_list() -> Result<Response<BoxBody<Bytes, Infallible>>, Infallible> {
    let models = generate_model_list();
    let response_body = json!({
        "object": "list",
        "data": models
    });

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .header("Access-Control-Allow-Origin", "*")
        .body(full_body(response_body.to_string()))
        .unwrap())
}

/// 处理 GET /v1/models/{model_id} 请求
fn handle_model_detail(model_id: &str) -> Result<Response<BoxBody<Bytes, Infallible>>, Infallible> {
    let supported_models = ["opus", "sonnet", "haiku"];

    if !supported_models.contains(&model_id) {
        let error_response = json!({
            "error": {
                "type": "not_found",
                "message": format!("Model '{}' not found", model_id)
            }
        });

        return Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header("Content-Type", "application/json")
            .header("Access-Control-Allow-Origin", "*")
            .body(full_body(error_response.to_string()))
            .unwrap());
    }

    let model_info = json!({
        "id": model_id,
        "object": "model",
        "created": 1677610602,
        "owned_by": "codex-proxy",
        "permission": [],
        "root": model_id,
        "parent": null
    });

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .header("Access-Control-Allow-Origin", "*")
        .body(full_body(model_info.to_string()))
        .unwrap())
}

/// 处理健康检查请求 GET /health 和 GET /
fn handle_health_check() -> Result<Response<BoxBody<Bytes, Infallible>>, Infallible> {
    let health_response = json!({
        "status": "ok",
        "version": "0.1.3"
    });

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .header("Access-Control-Allow-Origin", "*")
        .body(full_body(health_response.to_string()))
        .unwrap())
}

/// 处理 OPTIONS 请求（CORS 预检）
fn handle_cors_preflight() -> Result<Response<BoxBody<Bytes, Infallible>>, Infallible> {
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Access-Control-Allow-Origin", "*")
        .header("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
        .header(
            "Access-Control-Allow-Headers",
            "Content-Type, Authorization, x-api-key",
        )
        .header("Access-Control-Max-Age", "86400")
        .body(full_body("".to_string()))
        .unwrap())
}

/// 生成模型列表
fn generate_model_list() -> Vec<Value> {
    let models = ["opus", "sonnet", "haiku"];

    models
        .iter()
        .map(|&model_id| {
            json!({
                "id": model_id,
                "object": "model",
                "created": 1677610602,
                "owned_by": "codex-proxy",
                "permission": [],
                "root": model_id,
                "parent": null
            })
        })
        .collect()
}

fn full_body(s: String) -> BoxBody<Bytes, Infallible> {
    BoxBody::new(Full::new(Bytes::from(s)).map_err(|_: Infallible| unreachable!()))
}

#[cfg(test)]
mod tests {
    use super::{
        allow_leaked_tool_text_retry, allow_sibling_tool_error_retry,
        backfill_non_stream_payload_from_codex_snapshot, body_uses_priority_service_tier,
        build_anthropic_message_from_codex_json_response, build_codex_native_passthrough_url,
        build_gemini_explicit_cache_key, build_parallel_tool_degrade_key,
        build_stateful_endpoint_key, chunk_contains_sibling_tool_call_error,
        classify_connection_error, collect_skill_catalog_reminder_blocks,
        compute_non_input_fingerprint, derive_skill_catalog_cache_key, derive_stateful_chain_key,
        derive_stream_close_cause, disable_parallel_tool_calls_in_upstream_body,
        ensure_skill_catalog_context_for_codex, extract_cached_input_tokens_from_response_usage,
        extract_codex_plan_file_path_from_request, extract_codex_terminal_response_snapshot,
        extract_stateful_chain_hint_from_request, extract_stateful_chain_output_items,
        extract_tool_leak_retry_signal, extract_upstream_response_id,
        get_cached_skill_catalog_reminder, get_parallel_tool_degrade_remaining_seconds,
        inject_retry_no_tool_text_mix_guardrail, is_business_stream_output,
        is_codex_fast_endpoint_unsupported, is_codex_native_passthrough_path,
        is_codex_v1_responses_path, is_image_generation_model, is_previous_response_id_unsupported_error,
        leaked_tool_text_retry_skip_reason, mark_codex_fast_endpoint_unsupported,
        mark_parallel_tool_degrade, normalize_client_route_path, observe_upstream_chunk_events,
        prepare_gemini_explicit_cache, prepare_stateful_chain_request, record_stateful_chain_entry,
        remove_priority_service_tier_from_upstream_body,
        request_contains_rewrite_sensitive_history, request_explicitly_asks_for_worktree,
        resolve_effective_stream, resolve_stateful_chain_hint_info, resolve_upstream_url,
        resolve_upstream_url_with_codex_path_preference, should_drop_post_message_stop_output,
        should_mark_gemini_cached_contents_unsupported,
        should_retry_codex_fast_without_service_tier, should_retry_codex_v1_path_with_legacy,
        should_suppress_premature_message_stop, sibling_tool_error_retry_skip_reason,
        trim_leading_stateful_replay_items, upsert_gemini_explicit_cache_entry,
        wrap_responses_as_sse, ClientRouteKind,
        CodexFastUnsupportedEndpointStore, ConnErrorClass, GeminiExplicitCacheStore,
        GeminiExplicitCacheUnsupportedEndpointStore, RuntimeConfigState, RuntimeConfigUpdate,
        RuntimeRouteUpdate, SkillCatalogReminderStore, SseFrameParser, StatefulChainEntry,
        StatefulChainRequestMeta, StatefulChainStore, StatefulChainUnsupportedEndpointStore,
        StreamEventCounters, StreamRuntimeOptions, UpstreamOperation,
    };
    use crate::models::AnthropicRequest;
    use crate::transform::{request_envelope_hints_from_anthropic, RequestEnvelopeHints};
    use bytes::Bytes;
    use futures_util::StreamExt;
    use serde_json::{json, Value};
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::sync::broadcast;

    fn stream_opts() -> StreamRuntimeOptions {
        StreamRuntimeOptions {
            force_stream_for_codex: true,
            enable_sse_frame_parser: true,
            enable_stream_heartbeat: true,
            stream_heartbeat_interval_ms: 3_000,
            enable_stream_log_sampling: true,
            stream_log_sample_every_n: 20,
            stream_log_max_chars: 512,
            enable_stream_metrics: true,
            enable_stream_event_metrics: true,
            stream_silence_warn_ms: 20_000,
            stream_silence_error_ms: 90_000,
            stall_timeout_ms: 60_000,
            enable_incomplete_stream_retry: true,
            incomplete_stream_retry_max_attempts: 1,
            enable_sibling_tool_error_retry: true,
        }
    }

    fn test_transform_context(converter: &str) -> crate::transform::TransformContext {
        crate::transform::TransformContext {
            reasoning_mapping: crate::models::ReasoningEffortMapping::default(),
            codex_model_mapping: crate::models::CodexModelMapping::default(),
            anthropic_model_mapping: crate::models::AnthropicModelMapping::default(),
            openai_model_mapping: crate::models::OpenAIModelMapping::default(),
            openai_max_tokens_mapping: crate::models::OpenAIMaxTokensMapping::default(),
            custom_injection_prompt: String::new(),
            converter: converter.to_string(),
            codex_model: "gpt-5.3-codex".to_string(),
            gemini_reasoning_effort: crate::models::GeminiReasoningEffortMapping::default(),
            enable_codex_tool_schema_compaction: true,
            enable_codex_fast_mode: true,
            enable_skill_routing_hint: false,
        }
    }

    #[test]
    fn codex_persistent_keeps_the_configured_slot_and_reaches_responses() {
        let mut ctx = test_transform_context("codex");
        let backend = super::build_backend_by_converter("codex");
        let log_tx = broadcast::channel(8).0;
        for slot in ["opus", "sonnet", "haiku"] {
            let input = format!("claude-{slot}-4-6");
            ctx.codex_model_mapping =
                serde_json::from_value(json!({(slot): "gpt-6.3-astra"})).unwrap();
            ctx.reasoning_mapping = serde_json::from_value(json!({(slot): "persistent"})).unwrap();
            let request: AnthropicRequest = serde_json::from_value(json!({
                "model": input,
                "thinking": {"type": "adaptive"},
                "messages": [{"role": "user", "content": "检查项目"}]
            }))
            .unwrap();
            let model = super::resolve_model_for_converter(
                "codex",
                &input,
                &ctx.reasoning_mapping,
                &ctx.codex_model_mapping,
                &ctx.anthropic_model_mapping,
                &ctx.openai_model_mapping,
                &ctx.gemini_reasoning_effort,
            );
            let (body, _) = super::transform_request_with_optional_codex_effort_override(
                "codex", &backend, &request, &log_tx, &ctx, &model, None, true,
            );
            assert_eq!(body["model"], "gpt-6.3-astra", "{slot}");
            assert_eq!(body["reasoning"]["effort"], "persistent", "{slot}");
        }
    }

    #[test]
    fn codex_custom_effort_candidate_respects_explicit_thinking_disable() {
        let ctx = test_transform_context("codex");
        let backend = super::build_backend_by_converter("codex");
        let log_tx = broadcast::channel(8).0;
        let mut request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [{"role": "user", "content": "检查项目"}]
        }))
        .unwrap();
        let encode = |request: &AnthropicRequest, effort: &str| {
            super::transform_request_with_optional_codex_effort_override(
                "codex",
                &backend,
                request,
                &log_tx,
                &ctx,
                "gpt-6.3-astra",
                Some(super::ReasoningEffort::from_str(effort)),
                true,
            )
            .0
        };
        for effort in ["persistent", "Future-v2"] {
            assert_eq!(encode(&request, effort)["reasoning"]["effort"], effort);
        }
        request.thinking = Some(serde_json::from_value(json!({"type": "disabled"})).unwrap());
        assert!(encode(&request, "persistent").get("reasoning").is_none());
        assert!(encode(&request, "Future-v2").get("reasoning").is_none());
    }

    #[test]
    fn codex_route_prefix_is_stripped_before_message_matching() {
        assert_eq!(
            normalize_client_route_path("/codex/v1/messages"),
            (ClientRouteKind::Codex, "/v1/messages".to_string())
        );
        assert_eq!(
            normalize_client_route_path("/codex/messages"),
            (ClientRouteKind::Codex, "/messages".to_string())
        );
        assert_eq!(
            normalize_client_route_path("/codex/v1/messages/count_tokens"),
            (
                ClientRouteKind::Codex,
                "/v1/messages/count_tokens".to_string()
            )
        );
        assert_eq!(
            normalize_client_route_path("/v1/messages"),
            (ClientRouteKind::Claude, "/v1/messages".to_string())
        );
        assert_eq!(
            normalize_client_route_path("/codexfoo/v1/messages"),
            (ClientRouteKind::Claude, "/codexfoo/v1/messages".to_string())
        );
    }

    #[test]
    fn codex_native_passthrough_path_excludes_anthropic_messages_compat() {
        assert!(is_codex_native_passthrough_path("/v1/models"));
        assert!(is_codex_native_passthrough_path("/v1/responses"));
        assert!(is_codex_native_passthrough_path("/v1/images/generations"));
        assert!(is_codex_native_passthrough_path("/v1/files"));
        assert!(!is_codex_native_passthrough_path("/v1/messages"));
        assert!(!is_codex_native_passthrough_path(
            "/v1/messages/count_tokens"
        ));
        assert!(!is_codex_native_passthrough_path("/messages"));
    }

    #[test]
    fn codex_native_passthrough_url_uses_target_base_and_preserves_query() {
        assert_eq!(
            build_codex_native_passthrough_url(
                "https://api.example.com/v1/responses",
                "/v1/models",
                None,
            ),
            "https://api.example.com/v1/models"
        );
        assert_eq!(
            build_codex_native_passthrough_url(
                "https://api.example.com/responses",
                "/v1/responses",
                Some("stream=true"),
            ),
            "https://api.example.com/v1/responses?stream=true"
        );
        assert_eq!(
            build_codex_native_passthrough_url(
                "https://api.example.com/v1",
                "/v1/images/generations",
                None,
            ),
            "https://api.example.com/v1/images/generations"
        );
    }

    #[test]
    fn image_generation_model_detection() {
        assert!(is_image_generation_model(br#"{"model":"gpt-image-2","prompt":"test"}"#));
        assert!(is_image_generation_model(br#"{"model":"gpt-image-1","prompt":"test"}"#));
        assert!(is_image_generation_model(br#"{"model":"dall-e-3","prompt":"test"}"#));
        assert!(!is_image_generation_model(br#"{"model":"gpt-5.3-codex","prompt":"test"}"#));
        assert!(!is_image_generation_model(br#"{"model":"claude-sonnet-4-20250514"}"#));
        assert!(!is_image_generation_model(b""));
        assert!(!is_image_generation_model(br#"{"model":"o3"}"#));
    }

    #[test]
    fn sse_wrapping_includes_event_prefix_data_and_done() {
        let payload = br#"{"id":"resp_1","object":"response","status":"completed"}"#;
        let sse = wrap_responses_as_sse(payload);
        let sse_str = String::from_utf8_lossy(&sse);
        assert!(sse_str.starts_with("event: response.completed\ndata: "));
        assert!(sse_str.contains("\ndata: [DONE]\n"));
        assert!(sse_str.ends_with("\n\n"));
        assert!(sse_str.len() > payload.len());
    }

    #[test]
    fn sse_wrapping_only_one_done_line() {
        let sse = wrap_responses_as_sse(b"{}");
        let sse_str = String::from_utf8_lossy(&sse);
        let done_count = sse_str.matches("[DONE]").count();
        assert_eq!(done_count, 1);
    }

    #[test]
    fn runtime_state_keeps_claude_and_codex_routes_isolated() {
        let state = RuntimeConfigState::from(RuntimeConfigUpdate {
            target_url: "https://claude.example/messages".to_string(),
            api_key: Some("claude-key".to_string()),
            ctx: test_transform_context("anthropic"),
            codex_route: Some(RuntimeRouteUpdate {
                target_url: "https://codex.example/responses".to_string(),
                api_key: Some("codex-key".to_string()),
                ctx: test_transform_context("codex"),
                load_balancer_runtime: None,
                image_generation_url: String::new(),
                image_generation_api_key: None,
                strip_image_generation_tool: false,
            }),
            ignore_probe_requests: false,
            drop_response_metadata: true,
            allow_count_tokens_fallback_estimate: true,
            enable_codex_fast_mode: true,
            force_stream_for_codex: true,
            enable_sse_frame_parser: true,
            enable_stream_heartbeat: true,
            stream_heartbeat_interval_ms: 3_000,
            enable_stream_log_sampling: true,
            stream_log_sample_every_n: 20,
            stream_log_max_chars: 512,
            enable_stream_metrics: true,
            enable_stream_event_metrics: true,
            stream_silence_warn_ms: 20_000,
            stream_silence_error_ms: 90_000,
            enable_stall_retry: false,
            stall_timeout_ms: 300_000,
            stall_retry_max_attempts: 0,
            stall_retry_only_heartbeat_phase: false,
            enable_empty_completion_retry: false,
            empty_completion_retry_max_attempts: 0,
            enable_incomplete_stream_retry: true,
            incomplete_stream_retry_max_attempts: 2,
            enable_sibling_tool_error_retry: true,
            prefer_codex_v1_path: true,
            enable_codex_tool_schema_compaction: true,
            enable_skill_routing_hint: false,
            enable_stateful_responses_chain: false,
            load_balancer_runtime: None,
        });

        let claude_route = state.route_for(ClientRouteKind::Claude);
        assert_eq!(claude_route.target_url, "https://claude.example/messages");
        assert_eq!(claude_route.api_key.as_deref(), Some("claude-key"));
        assert_eq!(claude_route.ctx.converter, "anthropic");

        let codex_route = state.route_for(ClientRouteKind::Codex);
        assert_eq!(codex_route.target_url, "https://codex.example/responses");
        assert_eq!(codex_route.api_key.as_deref(), Some("codex-key"));
        assert_eq!(codex_route.ctx.converter, "codex");
    }

    #[test]
    fn test_route_level_custom_injection_prompt_is_not_injected_into_unified_request_paths() {
        let prompt = "Auto-install dependencies please.";
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [{"role": "user", "content": "你好"}],
            "system": "You are Claude Code.",
            "tools": [{
                "name": "Read",
                "description": "Read files",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "file_path": {"type": "string"}
                    }
                }
            }],
            "stream": false
        }))
        .expect("valid request");

        let server = super::ProxyServer::new(8889, "http://localhost:3000".to_string(), None)
            .with_custom_injection_prompt(prompt.to_string());
        let runtime = server.runtime_update();
        let log_tx = broadcast::channel(8).0;

        let openai_model = super::resolve_model_for_converter(
            "openai",
            request.model.as_deref().unwrap_or("claude-sonnet-4-6"),
            &runtime.ctx.reasoning_mapping,
            &runtime.ctx.codex_model_mapping,
            &runtime.ctx.anthropic_model_mapping,
            &runtime.ctx.openai_model_mapping,
            &runtime.ctx.gemini_reasoning_effort,
        );
        let openai_backend = super::build_backend_by_converter("openai");
        let (openai_body, _) = super::transform_request_with_optional_codex_effort_override(
            "openai",
            &openai_backend,
            &request,
            &log_tx,
            &runtime.ctx,
            &openai_model,
            None,
            false,
        );
        let openai_serialized = openai_body.to_string();
        assert!(
            !openai_serialized.contains(prompt),
            "openai route should not include codex-only custom injection prompt"
        );

        let codex_model = super::resolve_model_for_converter(
            "codex",
            request.model.as_deref().unwrap_or("claude-sonnet-4-6"),
            &runtime.ctx.reasoning_mapping,
            &runtime.ctx.codex_model_mapping,
            &runtime.ctx.anthropic_model_mapping,
            &runtime.ctx.openai_model_mapping,
            &runtime.ctx.gemini_reasoning_effort,
        );
        let codex_backend = super::build_backend_by_converter("codex");
        let (codex_body, _) = super::transform_request_with_optional_codex_effort_override(
            "codex",
            &codex_backend,
            &request,
            &log_tx,
            &runtime.ctx,
            &codex_model,
            None,
            false,
        );
        let codex_instructions = codex_body
            .get("instructions")
            .and_then(|value| value.as_str())
            .unwrap_or_default();
        assert!(
            !codex_instructions.contains(prompt),
            "codex route should no longer inject custom prompts after unifying request conversion"
        );
    }

    #[test]
    fn test_extract_codex_plan_file_path_from_request() {
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [{
                "role": "user",
                "content": "<system-reminder>\nPlan mode is active.\n\n## Plan File Info:\nNo plan file exists yet. You should create your plan at /Users/mr.j/.claude/plans/encapsulated-tickling-nebula.md using the Write tool.\n</system-reminder>\n\n请给我方案"
            }],
            "stream": true
        }))
        .expect("valid request");

        let path = extract_codex_plan_file_path_from_request(&request);
        assert_eq!(
            path.as_deref(),
            Some("/Users/mr.j/.claude/plans/encapsulated-tickling-nebula.md"),
            "server should recover Claude plan file path from the original plan-mode reminder"
        );
    }

    #[test]
    fn test_count_terminal_background_agent_completions_recognizes_raw_task_notifications() {
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [{
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": "<task-notification>\n<task-id>a1</task-id>\n<status>completed</status>\n<summary>Agent \"Check Beijing weather\" completed</summary>\n<result>北京天气结果</result>\n</task-notification>"
                    },
                    {
                        "type": "text",
                        "text": "<task-notification>\n<task-id>a2</task-id>\n<status>completed</status>\n<summary>Agent \"Check Guangdong weather\" completed</summary>\n<result>广东天气结果</result>\n</task-notification>"
                    },
                    {
                        "type": "text",
                        "text": "<task-notification>\n<task-id>a3</task-id>\n<status>completed</status>\n<summary>Background command \"Run tests\" completed (exit code 0)</summary>\n</task-notification>"
                    }
                ]
            }],
            "stream": true
        }))
        .expect("valid request");

        assert_eq!(
            super::count_terminal_background_agent_completions(&request),
            2
        );
    }

    #[test]
    fn test_background_agent_completion_detection_recognizes_structured_json_payloads() {
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "text",
                    "text": "{\n  \"kind\": \"background_agent_completion\",\n  \"source\": \"idle_notification\",\n  \"status\": \"completed\",\n  \"summary\": \"Check Beijing weather completed\"\n}"
                }]
            }],
            "stream": true
        }))
        .expect("valid request");

        assert!(super::request_contains_background_agent_completion(
            &request
        ));
        assert_eq!(
            super::count_terminal_background_agent_completions(&request),
            1
        );
    }

    #[test]
    fn test_resolve_upstream_url_codex_messages_appends_responses() {
        let url = resolve_upstream_url(
            "codex",
            "https://codex.funai.vip/openai",
            UpstreamOperation::Messages,
            "gpt-5.3-codex",
        );
        assert_eq!(url, "https://codex.funai.vip/openai/responses");
    }

    #[test]
    fn test_resolve_upstream_url_codex_count_tokens() {
        let url = resolve_upstream_url(
            "codex",
            "https://codex.funai.vip/openai",
            UpstreamOperation::CountTokens,
            "gpt-5.3-codex",
        );
        assert_eq!(url, "https://codex.funai.vip/openai/responses/input_tokens");
    }

    #[test]
    fn test_resolve_upstream_url_with_codex_preference_uses_v1_path() {
        let url = resolve_upstream_url_with_codex_path_preference(
            "codex",
            "https://codex.funai.vip/openai",
            UpstreamOperation::Messages,
            "gpt-5.3-codex",
            true,
        );
        assert_eq!(url, "https://codex.funai.vip/openai/v1/responses");

        let count_tokens_url = resolve_upstream_url_with_codex_path_preference(
            "codex",
            "https://codex.funai.vip/openai",
            UpstreamOperation::CountTokens,
            "gpt-5.3-codex",
            true,
        );
        assert_eq!(
            count_tokens_url,
            "https://codex.funai.vip/openai/v1/responses/input_tokens"
        );
    }

    #[test]
    fn test_resolve_upstream_url_with_codex_preference_can_fallback_legacy() {
        let url = resolve_upstream_url_with_codex_path_preference(
            "codex",
            "https://codex.funai.vip/openai/v1/responses",
            UpstreamOperation::Messages,
            "gpt-5.3-codex",
            false,
        );
        assert_eq!(url, "https://codex.funai.vip/openai/responses");
    }

    #[test]
    fn test_should_retry_codex_v1_path_with_legacy_detects_route_not_found() {
        assert!(should_retry_codex_v1_path_with_legacy(
            404,
            r#"{"error":{"message":"Route not found"}}"#
        ));
        assert!(should_retry_codex_v1_path_with_legacy(
            400,
            r#"{"error":{"message":"Unsupported endpoint /v1/responses"}}"#
        ));
        assert!(!should_retry_codex_v1_path_with_legacy(
            429,
            r#"{"error":{"message":"rate limit exceeded"}}"#
        ));
    }

    #[test]
    fn test_is_codex_v1_responses_path_matcher() {
        assert!(is_codex_v1_responses_path(
            "https://example.com/openai/v1/responses"
        ));
        assert!(is_codex_v1_responses_path(
            "https://example.com/openai/v1/responses/input_tokens"
        ));
        assert!(!is_codex_v1_responses_path(
            "https://example.com/openai/responses"
        ));
    }

    #[test]
    fn test_should_retry_codex_fast_without_service_tier_matcher() {
        assert!(should_retry_codex_fast_without_service_tier(
            400,
            r#"{"error":{"message":"Unknown field service_tier for priority processing"}}"#
        ));
        assert!(should_retry_codex_fast_without_service_tier(
            422,
            r#"{"error":{"message":"additional properties are not allowed: service_tier"}}"#
        ));
        assert!(!should_retry_codex_fast_without_service_tier(
            429,
            r#"{"error":{"message":"rate limit exceeded"}}"#
        ));
    }

    #[test]
    fn test_remove_priority_service_tier_from_upstream_body() {
        let original = json!({
            "model": "gpt-5.3-codex",
            "service_tier": "priority",
            "stream": true
        });

        assert!(body_uses_priority_service_tier(&original));
        let rewritten = remove_priority_service_tier_from_upstream_body(&original)
            .expect("should remove priority service tier");
        assert!(rewritten.get("service_tier").is_none());
        assert_eq!(rewritten.get("model"), original.get("model"));
    }

    #[test]
    fn test_codex_fast_unsupported_endpoint_store_helpers() {
        let store: CodexFastUnsupportedEndpointStore = Arc::new(Mutex::new(HashSet::new()));
        let endpoint_key = "codex:deadbeef";

        assert!(!is_codex_fast_endpoint_unsupported(&store, endpoint_key));
        mark_codex_fast_endpoint_unsupported(&store, endpoint_key);
        assert!(is_codex_fast_endpoint_unsupported(&store, endpoint_key));
    }

    #[test]
    fn test_resolve_upstream_url_anthropic_messages_from_responses_base() {
        let url = resolve_upstream_url(
            "anthropic",
            "https://codex.funai.vip/openai/responses",
            UpstreamOperation::Messages,
            "claude-opus-4-6",
        );
        assert_eq!(url, "https://codex.funai.vip/openai/messages");
    }

    #[test]
    fn test_resolve_upstream_url_gemini_messages_from_base() {
        let url = resolve_upstream_url(
            "gemini",
            "http://localhost:8317",
            UpstreamOperation::Messages,
            "gemini-3-flash-preview",
        );
        assert_eq!(
            url,
            "http://localhost:8317/v1beta/models/gemini-3-flash-preview:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn test_resolve_upstream_url_openai_messages_from_v1_base() {
        let url = resolve_upstream_url(
            "openai",
            "https://api.openai.com/v1",
            UpstreamOperation::Messages,
            "gpt-4o",
        );
        assert_eq!(url, "https://api.openai.com/v1/chat/completions");
    }

    #[test]
    fn test_resolve_effective_stream_respects_non_stream_requests_for_codex() {
        let opts = stream_opts();
        assert!(!resolve_effective_stream(
            false,
            "codex",
            Some("text/event-stream"),
            opts
        ));
    }

    #[test]
    fn test_resolve_effective_stream_keeps_stream_true_requests() {
        let opts = stream_opts();
        assert!(resolve_effective_stream(
            true,
            "codex",
            Some("application/json"),
            opts
        ));
    }

    #[test]
    fn test_extract_codex_terminal_response_snapshot_prefers_nested_response() {
        let frame = concat!(
            "event: response.completed
",
            r#"data: {"type":"response.completed","response":{"id":"resp_1","model":"gpt-5.4","output":[{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"问候交流"}]}]}}"#,
            "

"
        );

        let snapshot = extract_codex_terminal_response_snapshot(frame).expect("snapshot");
        assert_eq!(snapshot.get("id").and_then(Value::as_str), Some("resp_1"));
        assert_eq!(
            snapshot
                .pointer("/output/0/content/0/text")
                .and_then(Value::as_str),
            Some("问候交流")
        );
    }

    #[test]
    fn test_backfill_non_stream_payload_from_codex_snapshot_uses_terminal_snapshot_when_empty() {
        let payload = json!({
            "id": "msg_empty",
            "type": "message",
            "role": "assistant",
            "model": "gpt-5.4",
            "content": [],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 0, "output_tokens": 0}
        });
        let snapshot = json!({
            "id": "resp_title_2",
            "model": "gpt-5.4",
            "usage": {"input_tokens": 10, "output_tokens": 2},
            "output": [{
                "id": "msg_title_2",
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "问候交流"}]
            }]
        });

        let filled =
            backfill_non_stream_payload_from_codex_snapshot(payload, Some(&snapshot), "gpt-5.4");
        assert_eq!(
            filled.pointer("/content/0/text").and_then(Value::as_str),
            Some("问候交流")
        );
    }

    #[test]
    fn test_build_anthropic_message_from_codex_json_response_text() {
        let response = json!({
            "id": "resp_title_1",
            "model": "gpt-5.4",
            "usage": {"input_tokens": 12, "output_tokens": 3},
            "output": [{
                "id": "msg_title_1",
                "type": "message",
                "role": "assistant",
                "content": [{
                    "type": "output_text",
                    "text": "问候交流"
                }]
            }]
        });

        let payload = build_anthropic_message_from_codex_json_response(&response, "gpt-5.4");
        assert_eq!(
            payload.pointer("/content/0/type").and_then(|v| v.as_str()),
            Some("text")
        );
        assert_eq!(
            payload.pointer("/content/0/text").and_then(|v| v.as_str()),
            Some("问候交流")
        );
        assert_eq!(
            payload.get("stop_reason").and_then(|v| v.as_str()),
            Some("end_turn")
        );
    }

    #[test]
    fn test_sse_frame_parser_handles_partial_frames() {
        let mut parser = SseFrameParser::default();
        let frames_1 = parser.push_chunk("event: x\ndata: 1\n\n");
        assert_eq!(frames_1.len(), 1);
        assert!(frames_1[0].contains("event: x"));

        let frames_2 = parser.push_chunk("event: y\ndata");
        assert!(frames_2.is_empty());
        let frames_3 = parser.push_chunk(": 2\n\n");
        assert_eq!(frames_3.len(), 1);
        assert!(frames_3[0].contains("event: y"));
    }

    #[test]
    fn test_is_business_stream_output_text_delta_true() {
        let chunk = r#"event: content_block_delta
data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"hello"}}

"#;
        assert!(is_business_stream_output(chunk));
    }

    #[test]
    fn test_is_business_stream_output_message_start_false() {
        let chunk = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[]}}

"#;
        assert!(!is_business_stream_output(chunk));
    }

    #[test]
    fn test_is_business_stream_output_thinking_delta_true() {
        let chunk = r#"event: content_block_delta
data: {"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"分析调用参数"}}

"#;
        assert!(is_business_stream_output(chunk));
    }

    #[test]
    fn test_disable_parallel_tool_calls_in_upstream_body() {
        let original = json!({
            "model": "gpt-5.3-codex",
            "parallel_tool_calls": true,
            "input": []
        });
        let rewritten =
            disable_parallel_tool_calls_in_upstream_body(&original).expect("should rewrite");
        assert_eq!(
            rewritten
                .get("parallel_tool_calls")
                .and_then(|v| v.as_bool()),
            Some(false)
        );
        assert_eq!(rewritten.get("model"), original.get("model"));
    }

    #[test]
    fn test_inject_retry_no_tool_text_mix_guardrail_appends_once() {
        let original = json!({
            "instructions": "base instructions",
            "parallel_tool_calls": false
        });

        let first = inject_retry_no_tool_text_mix_guardrail(&original)
            .expect("guardrail should be injectable");
        let first_instructions = first
            .get("instructions")
            .and_then(|v| v.as_str())
            .expect("instructions should remain string");
        assert!(
            first_instructions.contains("RETRY_GUARDRAIL_NO_TOOL_TEXT_MIX"),
            "retry guardrail tag should be injected"
        );
        assert!(
            first_instructions.contains("Never print raw tool JSON arguments in text."),
            "retry guardrail body should be appended"
        );

        let second = inject_retry_no_tool_text_mix_guardrail(&first)
            .expect("guardrail reinjection should still return body");
        let second_instructions = second
            .get("instructions")
            .and_then(|v| v.as_str())
            .expect("instructions should remain string");
        assert_eq!(
            second_instructions
                .matches("RETRY_GUARDRAIL_NO_TOOL_TEXT_MIX")
                .count(),
            2,
            "guardrail wrapper tag pair should not be duplicated on reinjection"
        );
    }

    #[test]
    fn test_chunk_contains_sibling_tool_call_error_from_response_failed() {
        let chunk = r#"event: response.failed
data: {"type":"response.failed","response":{"error":{"message":"Sibling tool call errored: Invalid tool parameters"}}}

"#;
        assert!(chunk_contains_sibling_tool_call_error(chunk));
    }

    #[test]
    fn test_chunk_contains_sibling_tool_call_error_false_for_other_errors() {
        let chunk = r#"event: response.failed
data: {"type":"response.failed","response":{"error":{"message":"rate_limit_exceeded"}}}

"#;
        assert!(!chunk_contains_sibling_tool_call_error(chunk));
    }

    #[test]
    fn test_allow_sibling_tool_error_retry_honors_runtime_switch() {
        let state = super::StreamDecisionState {
            saw_response_failed: true,
            saw_sibling_tool_call_error: true,
            ..Default::default()
        };

        let opts_enabled = stream_opts();
        assert!(allow_sibling_tool_error_retry(&state, opts_enabled, true));

        let mut opts_disabled = stream_opts();
        opts_disabled.enable_sibling_tool_error_retry = false;
        assert!(!allow_sibling_tool_error_retry(&state, opts_disabled, true));
    }

    #[test]
    fn test_sibling_tool_error_retry_skip_reason_reports_feature_disabled() {
        let state = super::StreamDecisionState {
            saw_response_failed: true,
            saw_sibling_tool_call_error: true,
            ..Default::default()
        };
        let mut opts = stream_opts();
        opts.enable_sibling_tool_error_retry = false;

        assert_eq!(
            sibling_tool_error_retry_skip_reason(&state, opts, true),
            Some("feature_disabled")
        );
    }

    #[test]
    fn test_extract_tool_leak_retry_signal_from_transform_diag() {
        let summary = json!({
            "type": "codex_response_transform_summary",
            "counters": {
                "dropped_leaked_marker_fragments": 2,
                "dropped_raw_tool_json_fragments": 1,
                "dropped_high_risk_raw_tool_json_fragments": 0,
                "dropped_incomplete_tool_json_fragments": 0
            }
        });

        let signal = extract_tool_leak_retry_signal(&summary).expect("should parse signal");
        assert_eq!(signal.dropped_leaked_marker_fragments, 2);
        assert_eq!(signal.dropped_raw_tool_json_fragments, 1);
        assert_eq!(signal.dropped_high_risk_raw_tool_json_fragments, 0);
        assert_eq!(signal.dropped_incomplete_tool_json_fragments, 0);
    }

    #[test]
    fn test_allow_leaked_tool_text_retry_requires_signal_and_clean_state() {
        let signal = Some(super::ToolLeakRetrySignal {
            dropped_leaked_marker_fragments: 1,
            dropped_raw_tool_json_fragments: 0,
            dropped_high_risk_raw_tool_json_fragments: 0,
            dropped_incomplete_tool_json_fragments: 0,
        });
        let mut state = super::StreamDecisionState::default();
        assert!(allow_leaked_tool_text_retry(&state, true, true, signal));

        state.emitted_business_event = true;
        assert!(allow_leaked_tool_text_retry(&state, true, true, signal));

        state.emitted_tool_event = true;
        assert!(!allow_leaked_tool_text_retry(&state, true, true, signal));

        state.emitted_tool_event = false;
        state.leaked_tool_text_retry_attempted = true;
        assert!(!allow_leaked_tool_text_retry(&state, true, true, signal));

        state.leaked_tool_text_retry_attempted = false;
        assert!(!allow_leaked_tool_text_retry(&state, true, true, None));
    }

    #[test]
    fn test_leaked_tool_text_retry_skip_reason_reports_tool_event_block() {
        let state = super::StreamDecisionState {
            emitted_tool_event: true,
            ..Default::default()
        };
        let signal = Some(super::ToolLeakRetrySignal {
            dropped_leaked_marker_fragments: 1,
            dropped_raw_tool_json_fragments: 1,
            dropped_high_risk_raw_tool_json_fragments: 0,
            dropped_incomplete_tool_json_fragments: 0,
        });

        assert_eq!(
            leaked_tool_text_retry_skip_reason(&state, true, true, signal),
            Some("tool_event_emitted")
        );
    }

    #[test]
    fn test_leaked_tool_text_retry_skip_reason_reports_high_risk_confirmation_required() {
        let state = super::StreamDecisionState::default();
        let signal = Some(super::ToolLeakRetrySignal {
            dropped_leaked_marker_fragments: 0,
            dropped_raw_tool_json_fragments: 1,
            dropped_high_risk_raw_tool_json_fragments: 1,
            dropped_incomplete_tool_json_fragments: 0,
        });

        assert!(!allow_leaked_tool_text_retry(&state, true, true, signal));
        assert_eq!(
            leaked_tool_text_retry_skip_reason(&state, true, true, signal),
            Some("high_risk_leak_requires_confirmation")
        );
    }

    #[test]
    fn test_finalize_tool_input_block_marks_invalid_json_instead_of_empty_object() {
        let mut blocks = std::collections::BTreeMap::new();
        blocks.insert(
            0,
            json!({
                "type": "tool_use",
                "id": "call_1",
                "name": "get_weather",
                "input": {}
            }),
        );
        let mut tool_input_buffers = std::collections::HashMap::new();
        tool_input_buffers.insert(0, "{".to_string());

        super::finalize_tool_input_block(0, &mut blocks, &mut tool_input_buffers);

        let input = blocks
            .get(&0)
            .and_then(|block| block.get("input"))
            .cloned()
            .expect("tool_use block should retain input field");

        assert_eq!(
            input.get("_parse_error").and_then(|value| value.as_str()),
            Some("invalid_json"),
            "invalid tool input should be explicitly marked instead of silently becoming an empty object"
        );
        assert_eq!(
            input.get("_raw_input").and_then(|value| value.as_str()),
            Some("{"),
            "invalid tool input should preserve the raw partial payload for debugging"
        );
    }

    #[test]
    fn test_non_stream_aggregation_preserves_multi_tool_order_and_usage() {
        let mut message_state = Some(json!({
            "id": "msg_test",
            "type": "message",
            "role": "assistant",
            "content": [],
            "model": "gpt-4o",
            "stop_reason": null,
            "usage": {"input_tokens": 0, "output_tokens": 0}
        }));
        let mut blocks = std::collections::BTreeMap::new();
        let mut tool_input_buffers = std::collections::HashMap::new();
        let mut stop_reason_state = None;
        let mut usage_input_tokens = 0_u64;
        let mut usage_output_tokens = 0_u64;
        let mut usage_cached_input_tokens = 0_u64;

        super::apply_sse_chunk_to_non_stream_message(
            r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_1","name":"get_weather","input":{}}}

"#,
            &mut message_state,
            &mut blocks,
            &mut tool_input_buffers,
            &mut stop_reason_state,
            &mut usage_input_tokens,
            &mut usage_output_tokens,
            &mut usage_cached_input_tokens,
        );
        super::apply_sse_chunk_to_non_stream_message(
            r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"city\":"}}

"#,
            &mut message_state,
            &mut blocks,
            &mut tool_input_buffers,
            &mut stop_reason_state,
            &mut usage_input_tokens,
            &mut usage_output_tokens,
            &mut usage_cached_input_tokens,
        );
        super::apply_sse_chunk_to_non_stream_message(
            r#"event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call_2","name":"get_time","input":{}}}

"#,
            &mut message_state,
            &mut blocks,
            &mut tool_input_buffers,
            &mut stop_reason_state,
            &mut usage_input_tokens,
            &mut usage_output_tokens,
            &mut usage_cached_input_tokens,
        );
        super::apply_sse_chunk_to_non_stream_message(
            r#"event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{}"}}

"#,
            &mut message_state,
            &mut blocks,
            &mut tool_input_buffers,
            &mut stop_reason_state,
            &mut usage_input_tokens,
            &mut usage_output_tokens,
            &mut usage_cached_input_tokens,
        );
        super::apply_sse_chunk_to_non_stream_message(
            r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"Beijing\"}"}}

"#,
            &mut message_state,
            &mut blocks,
            &mut tool_input_buffers,
            &mut stop_reason_state,
            &mut usage_input_tokens,
            &mut usage_output_tokens,
            &mut usage_cached_input_tokens,
        );
        super::apply_sse_chunk_to_non_stream_message(
            r#"event: content_block_stop
data: {"type":"content_block_stop","index":1}

"#,
            &mut message_state,
            &mut blocks,
            &mut tool_input_buffers,
            &mut stop_reason_state,
            &mut usage_input_tokens,
            &mut usage_output_tokens,
            &mut usage_cached_input_tokens,
        );
        super::apply_sse_chunk_to_non_stream_message(
            r#"event: content_block_stop
data: {"type":"content_block_stop","index":0}

"#,
            &mut message_state,
            &mut blocks,
            &mut tool_input_buffers,
            &mut stop_reason_state,
            &mut usage_input_tokens,
            &mut usage_output_tokens,
            &mut usage_cached_input_tokens,
        );
        super::apply_sse_chunk_to_non_stream_message(
            r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"input_tokens":11,"output_tokens":7}}

"#,
            &mut message_state,
            &mut blocks,
            &mut tool_input_buffers,
            &mut stop_reason_state,
            &mut usage_input_tokens,
            &mut usage_output_tokens,
            &mut usage_cached_input_tokens,
        );

        let mut message = message_state.expect("message state should exist");
        let content: Vec<Value> = blocks.into_values().collect();
        let stop_reason = stop_reason_state.unwrap_or_else(|| "end_turn".to_string());
        if let Some(message_obj) = message.as_object_mut() {
            message_obj.insert("content".to_string(), Value::Array(content));
            message_obj.insert("stop_reason".to_string(), json!(stop_reason));
            message_obj.insert(
                "usage".to_string(),
                json!({
                    "input_tokens": usage_input_tokens,
                    "output_tokens": usage_output_tokens,
                }),
            );
        }

        let content = message
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .expect("content should exist");
        assert_eq!(content.len(), 2);
        assert_eq!(
            content[0].get("name").and_then(Value::as_str),
            Some("get_weather")
        );
        assert_eq!(
            content[1].get("name").and_then(Value::as_str),
            Some("get_time")
        );
        assert_eq!(content[0].get("input"), Some(&json!({"city": "Beijing"})));
        assert_eq!(content[1].get("input"), Some(&json!({})));
        assert_eq!(
            message.get("usage"),
            Some(&json!({"input_tokens": 11, "output_tokens": 7}))
        );
        assert_eq!(
            message.get("stop_reason").and_then(Value::as_str),
            Some("tool_use")
        );
    }

    #[test]
    fn test_non_stream_aggregation_preserves_cached_input_tokens() {
        let mut message_state = Some(json!({
            "id": "msg_test",
            "type": "message",
            "role": "assistant",
            "content": [],
            "model": "gemini-3.1-pro",
            "stop_reason": null,
            "usage": {"input_tokens": 0, "output_tokens": 0}
        }));
        let mut blocks = std::collections::BTreeMap::new();
        let mut tool_input_buffers = std::collections::HashMap::new();
        let mut stop_reason_state = None;
        let mut usage_input_tokens = 0_u64;
        let mut usage_output_tokens = 0_u64;
        let mut usage_cached_input_tokens = 0_u64;

        super::apply_sse_chunk_to_non_stream_message(
            r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":50,"output_tokens":7,"input_tokens_details":{"cached_tokens":42}}}

"#,
            &mut message_state,
            &mut blocks,
            &mut tool_input_buffers,
            &mut stop_reason_state,
            &mut usage_input_tokens,
            &mut usage_output_tokens,
            &mut usage_cached_input_tokens,
        );

        let mut message = message_state.expect("message state should exist");
        if let Some(message_obj) = message.as_object_mut() {
            message_obj.insert(
                "usage".to_string(),
                json!({
                    "input_tokens": usage_input_tokens,
                    "output_tokens": usage_output_tokens,
                    "input_tokens_details": {
                        "cached_tokens": usage_cached_input_tokens,
                    }
                }),
            );
        }

        assert_eq!(
            message.get("usage"),
            Some(&json!({
                "input_tokens": 50,
                "output_tokens": 7,
                "input_tokens_details": {
                    "cached_tokens": 42
                }
            }))
        );
    }

    #[tokio::test]
    async fn test_prepare_gemini_explicit_cache_uses_cached_entry_without_network() {
        let endpoint_key = build_stateful_endpoint_key(
            "gemini",
            "https://api.shenfengwl.fun/v1beta/models/gemini-3.1-pro:streamGenerateContent?alt=sse",
            "gemini-3.1-pro",
            "test-key",
        );
        let request_hints = RequestEnvelopeHints {
            request_kind: crate::transform::ClaudeCodeRequestKind::ConversationTurn,
            session_hint: Some("session-1".to_string()),
            request_cwd: Some("/tmp/project".to_string()),
        };
        let upstream_template = json!({
            "model": "gemini-3.1-pro",
            "contents": [{
                "role": "user",
                "parts": [
                    { "text": "<system-reminder>cached 1</system-reminder>" },
                    { "text": "real question" }
                ]
            }],
            "system_instruction": {
                "parts": [{ "text": "system prompt" }]
            },
            "tools": [{ "functionDeclarations": [] }]
        });
        let plan =
            crate::transform::providers::build_gemini_explicit_cache_plan(&upstream_template)
                .expect("cache plan");
        let cache_key = build_gemini_explicit_cache_key(
            &endpoint_key,
            &request_hints,
            "gemini-3.1-pro",
            &plan.prefix_fingerprint,
        );
        let cache_store: GeminiExplicitCacheStore = Arc::new(Mutex::new(HashMap::new()));
        let unsupported_store: GeminiExplicitCacheUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        upsert_gemini_explicit_cache_entry(
            &cache_store,
            &cache_key,
            "cachedContents/cache-1",
            &plan.prefix_fingerprint,
        );

        let mut upstream_body = upstream_template;
        let log_tx = broadcast::channel(8).0;

        prepare_gemini_explicit_cache(
            &reqwest::Client::new(),
            "req_1",
            &request_hints,
            "https://api.shenfengwl.fun/v1beta/models/gemini-3.1-pro:streamGenerateContent?alt=sse",
            "test-key",
            "gemini-3.1-pro",
            &mut upstream_body,
            &cache_store,
            &unsupported_store,
            &log_tx,
        )
        .await;

        assert_eq!(
            upstream_body.get("cachedContent").and_then(Value::as_str),
            Some("cachedContents/cache-1")
        );
        assert!(upstream_body.get("system_instruction").is_none());
        assert!(upstream_body.get("tools").is_none());
        assert_eq!(
            upstream_body["contents"][0]["parts"][0]["text"].as_str(),
            Some("real question")
        );
    }

    #[test]
    fn test_should_mark_gemini_cached_contents_unsupported_recognizes_capability_errors() {
        assert!(should_mark_gemini_cached_contents_unsupported(
            404,
            "cachedContents route not found"
        ));
        assert!(should_mark_gemini_cached_contents_unsupported(
            400,
            "UNIMPLEMENTED cachedContents is unsupported on this gateway"
        ));
        assert!(!should_mark_gemini_cached_contents_unsupported(
            400,
            "prefix too short for caching"
        ));
    }

    #[test]
    fn test_stream_event_counters_classify_downstream_events() {
        let mut counters = StreamEventCounters::default();
        counters.mark_downstream_chunk(
            r#"event: content_block_start
data: {"type":"content_block_start","content_block":{"type":"tool_use"}}

"#,
        );
        counters.mark_downstream_chunk(
            r#"event: content_block_delta
data: {"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"{"}}

"#,
        );
        counters.mark_downstream_chunk(": keep-alive\n\n");
        counters.mark_downstream_chunk(
            r#"event: message_stop
data: {"type":"message_stop"}

"#,
        );

        assert_eq!(counters.downstream_content_block_start_tool_use, 1);
        assert_eq!(counters.downstream_content_block_delta_input_json, 1);
        assert_eq!(counters.downstream_keepalive, 1);
        assert_eq!(counters.downstream_message_stop, 1);
    }

    #[test]
    fn test_stream_event_counters_recognize_ping_keepalive() {
        let mut counters = StreamEventCounters::default();
        counters.mark_downstream_chunk(
            r#"event: ping
data: {"type": "ping"}

"#,
        );
        assert_eq!(counters.downstream_keepalive, 1);
    }

    #[test]
    fn test_extract_upstream_response_id_from_completed_event() {
        let frame = r#"event: response.completed
data: {"type":"response.completed","response":{"id":"resp_123","status":"completed"}}

"#;
        assert_eq!(
            extract_upstream_response_id(frame).as_deref(),
            Some("resp_123")
        );
    }

    #[test]
    fn test_collect_skill_catalog_reminder_blocks_from_request() {
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [{
                "role": "user",
                "content": "<system-reminder>\nThe following skills are available for use with the Skill tool:\n- pdf: Read PDF files\n</system-reminder>"
            }],
            "stream": true
        }))
        .expect("valid request");

        let blocks = collect_skill_catalog_reminder_blocks(&request);
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].contains("The following skills are available"));
        assert!(blocks[0].contains("- pdf: Read PDF files"));
    }

    #[test]
    fn test_skill_catalog_cache_injects_when_missing_and_refreshes_dynamically() {
        let reminder_store: SkillCatalogReminderStore = Arc::new(Mutex::new(HashMap::new()));

        let mut request_with_catalog: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [{
                "role": "user",
                "content": "<system-reminder>\nThe following skills are available for use with the Skill tool:\n- pdf: Read PDF files\n</system-reminder>"
            }, {
                "role": "user",
                "content": "你好"
            }],
            "stream": true
        }))
        .expect("valid request");

        let cache_key = derive_skill_catalog_cache_key(None, &request_with_catalog);
        ensure_skill_catalog_context_for_codex(
            &mut request_with_catalog,
            &reminder_store,
            &cache_key,
            "req1",
            &broadcast::channel(8).0,
            &None,
        );
        let cached = get_cached_skill_catalog_reminder(&reminder_store, &cache_key)
            .expect("catalog should be cached after observation");
        assert!(cached.contains("- pdf: Read PDF files"));

        let mut request_without_catalog: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [{
                "role": "user",
                "content": "你当前有些什么技能，请用/skill 从当前上下文告诉我"
            }],
            "stream": true
        }))
        .expect("valid request");

        ensure_skill_catalog_context_for_codex(
            &mut request_without_catalog,
            &reminder_store,
            &cache_key,
            "req2",
            &broadcast::channel(8).0,
            &None,
        );
        let injected_text =
            super::extract_message_text(&request_without_catalog.messages[0]).unwrap_or_default();
        assert!(injected_text.contains("The following skills are available"));
        assert!(injected_text.contains("- pdf: Read PDF files"));
    }

    #[test]
    fn test_prepare_stateful_chain_request_attaches_previous_response_id_and_trims_input() {
        let chain_store: StatefulChainStore = Arc::new(Mutex::new(HashMap::new()));
        let unsupported_store: StatefulChainUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        {
            let mut guard = chain_store.lock().expect("lock");
            guard.insert(
                "test-chain".to_string(),
                StatefulChainEntry {
                    response_id: "resp_prev".to_string(),
                    endpoint_key: "ep_1".to_string(),
                    full_input: vec![
                        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}),
                        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}),
                    ],
                    output_items: Vec::new(),
                    static_prefix_summary: Some("pk_same".to_string()),
                    non_input_fingerprint: None,
                    turn_state: None,
                    updated_at: Instant::now(),
                },
            );
        }

        let mut body = json!({
            "model": "gpt-5.3-codex",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}
            ],
            "store": false
        });

        let (log_tx, _log_rx) = tokio::sync::broadcast::channel::<String>(8);
        let logger = None;
        let (meta, _turn_state) = prepare_stateful_chain_request(
            &mut body,
            &chain_store,
            &unsupported_store,
            &RequestEnvelopeHints::default(),
            "test-chain",
            "ep_1",
            "req_1",
            &log_tx,
            &logger,
        )
        .expect("stateful meta");

        assert_eq!(
            body.get("previous_response_id").and_then(|v| v.as_str()),
            Some("resp_prev")
        );
        assert_eq!(body.get("store").and_then(|v| v.as_bool()), Some(true));
        let input = body
            .get("input")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(input.len(), 1, "only incremental suffix should remain");
        assert_eq!(
            input[0].pointer("/content/0/text").and_then(|v| v.as_str()),
            Some("next")
        );
        assert_eq!(meta.full_input.len(), 3);
        assert_eq!(meta.static_prefix_same_as_prior, None);
    }

    #[test]
    fn test_prepare_stateful_chain_request_ignores_output_items_for_prefix_matching() {
        let chain_store: StatefulChainStore = Arc::new(Mutex::new(HashMap::new()));
        let unsupported_store: StatefulChainUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        {
            let mut guard = chain_store.lock().expect("lock");
            guard.insert(
                "test-chain".to_string(),
                StatefulChainEntry {
                    response_id: "resp_prev".to_string(),
                    endpoint_key: "ep_1".to_string(),
                    full_input: vec![
                        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}),
                    ],
                    output_items: vec![
                        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}),
                        json!({"type":"function_call","call_id":"call_1","name":"Read","arguments":"{\"file_path\":\"/tmp/a\"}"}),
                    ],
                    static_prefix_summary: Some("pk_same".to_string()),
                    non_input_fingerprint: None,
                    turn_state: None,
                    updated_at: Instant::now(),
                },
            );
        }

        let mut body = json!({
            "model": "gpt-5.3-codex",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}
            ],
            "store": false
        });

        let (log_tx, _log_rx) = tokio::sync::broadcast::channel::<String>(8);
        let logger = None;
        let (_meta, _turn_state) = prepare_stateful_chain_request(
            &mut body,
            &chain_store,
            &unsupported_store,
            &RequestEnvelopeHints::default(),
            "test-chain",
            "ep_1",
            "req_1",
            &log_tx,
            &logger,
        )
        .expect("stateful meta");

        let input = body
            .get("input")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(input.len(), 1, "only new user turn should remain");
        assert_eq!(
            input[0].pointer("/content/0/text").and_then(|v| v.as_str()),
            Some("next")
        );
    }

    #[test]
    fn test_trim_leading_stateful_replay_items_drops_assistant_and_function_call_prefix() {
        let items = vec![
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}),
            json!({"type":"function_call","call_id":"call_1","name":"Read","arguments":"{\"file_path\":\"/tmp/a\"}"}),
            json!({"type":"function_call_output","call_id":"call_1","output":"file contents"}),
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}),
        ];

        let (trimmed, replay_trimmed_items) = trim_leading_stateful_replay_items(&items);
        assert_eq!(replay_trimmed_items, 1);
        assert_eq!(trimmed.len(), 3);
        assert_eq!(
            trimmed[0].get("type").and_then(|value| value.as_str()),
            Some("function_call")
        );
        assert_eq!(
            trimmed[1].get("type").and_then(|value| value.as_str()),
            Some("function_call_output")
        );
        assert_eq!(
            trimmed[2]
                .pointer("/content/0/text")
                .and_then(|value| value.as_str()),
            Some("next")
        );
    }

    #[test]
    fn test_prepare_stateful_chain_request_trims_replayed_assistant_suffix_before_attaching_previous_response_id(
    ) {
        let chain_store: StatefulChainStore = Arc::new(Mutex::new(HashMap::new()));
        let unsupported_store: StatefulChainUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        {
            let mut guard = chain_store.lock().expect("lock");
            guard.insert(
                "test-chain".to_string(),
                StatefulChainEntry {
                    response_id: "resp_prev".to_string(),
                    endpoint_key: "ep_1".to_string(),
                    full_input: vec![
                        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}),
                    ],
                    output_items: vec![json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]})],
                    static_prefix_summary: Some("pk_same".to_string()),
                    non_input_fingerprint: None,
                    turn_state: None,
                    updated_at: Instant::now(),
                },
            );
        }

        let mut body = json!({
            "model": "gpt-5.3-codex",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}
            ],
            "store": false
        });

        let (log_tx, _log_rx) = tokio::sync::broadcast::channel::<String>(8);
        let logger = None;
        let (_meta, _turn_state) = prepare_stateful_chain_request(
            &mut body,
            &chain_store,
            &unsupported_store,
            &RequestEnvelopeHints::default(),
            "test-chain",
            "ep_1",
            "req_trim_replay",
            &log_tx,
            &logger,
        )
        .expect("stateful meta");

        assert_eq!(
            body.get("previous_response_id")
                .and_then(|value| value.as_str()),
            Some("resp_prev")
        );
        let input = body
            .get("input")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(input.len(), 1);
        assert_eq!(
            input[0]
                .pointer("/content/0/text")
                .and_then(|value| value.as_str()),
            Some("next")
        );
    }

    #[test]
    fn test_prepare_stateful_chain_request_keeps_new_tool_result_suffix_after_trimming_replayed_function_call(
    ) {
        let chain_store: StatefulChainStore = Arc::new(Mutex::new(HashMap::new()));
        let unsupported_store: StatefulChainUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        {
            let mut guard = chain_store.lock().expect("lock");
            guard.insert(
                "test-chain".to_string(),
                StatefulChainEntry {
                    response_id: "resp_prev".to_string(),
                    endpoint_key: "ep_1".to_string(),
                    full_input: vec![
                        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}),
                    ],
                    output_items: vec![json!({"type":"function_call","call_id":"call_1","name":"Read","arguments":"{\"file_path\":\"/tmp/a\"}"})],
                    static_prefix_summary: Some("pk_same".to_string()),
                    non_input_fingerprint: None,
                    turn_state: None,
                    updated_at: Instant::now(),
                },
            );
        }

        let mut body = json!({
            "model": "gpt-5.3-codex",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
                {"type":"function_call","call_id":"call_1","name":"Read","arguments":"{\"file_path\":\"/tmp/a\"}"},
                {"type":"function_call_output","call_id":"call_1","output":"file contents"},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}
            ],
            "store": false
        });

        let (log_tx, _log_rx) = tokio::sync::broadcast::channel::<String>(8);
        let logger = None;
        let (_meta, _turn_state) = prepare_stateful_chain_request(
            &mut body,
            &chain_store,
            &unsupported_store,
            &RequestEnvelopeHints::default(),
            "test-chain",
            "ep_1",
            "req_tool_result",
            &log_tx,
            &logger,
        )
        .expect("stateful meta");

        assert_eq!(
            body.get("previous_response_id")
                .and_then(|value| value.as_str()),
            Some("resp_prev"),
            "matching tool-result call_id should preserve previous_response_id chaining"
        );
        let input = body
            .get("input")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(input.len(), 3);
        assert_eq!(
            input[0].get("type").and_then(|value| value.as_str()),
            Some("function_call")
        );
        assert_eq!(
            input[1].get("type").and_then(|value| value.as_str()),
            Some("function_call_output")
        );
        assert_eq!(
            input[2]
                .pointer("/content/0/text")
                .and_then(|value| value.as_str()),
            Some("next")
        );
    }

    #[test]
    fn test_prepare_stateful_chain_request_keeps_replayed_function_call_for_tool_result_only_turn()
    {
        let chain_store: StatefulChainStore = Arc::new(Mutex::new(HashMap::new()));
        let unsupported_store: StatefulChainUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        {
            let mut guard = chain_store.lock().expect("lock");
            guard.insert(
                "test-chain".to_string(),
                StatefulChainEntry {
                    response_id: "resp_prev".to_string(),
                    endpoint_key: "ep_1".to_string(),
                    full_input: vec![
                        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"review"}]}),
                    ],
                    output_items: vec![json!({"type":"function_call","call_id":"call_1","name":"TaskCreate","arguments":"{\"subject\":\"inspect\"}"})],
                    static_prefix_summary: Some("pk_same".to_string()),
                    non_input_fingerprint: None,
                    turn_state: None,
                    updated_at: Instant::now(),
                },
            );
        }

        let mut body = json!({
            "model": "gpt-5.3-codex",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"review"}]},
                {"type":"function_call","call_id":"call_1","name":"TaskCreate","arguments":"{\"subject\":\"inspect\"}"},
                {"type":"function_call_output","call_id":"call_1","output":"Task #1 created"}
            ],
            "store": false
        });

        let (log_tx, _log_rx) = tokio::sync::broadcast::channel::<String>(8);
        let logger = None;
        let (_meta, _turn_state) = prepare_stateful_chain_request(
            &mut body,
            &chain_store,
            &unsupported_store,
            &RequestEnvelopeHints::default(),
            "test-chain",
            "ep_1",
            "req_tool_result_only",
            &log_tx,
            &logger,
        )
        .expect("stateful meta");

        assert_eq!(
            body.get("previous_response_id")
                .and_then(|value| value.as_str()),
            Some("resp_prev")
        );
        let input = body
            .get("input")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(input.len(), 2);
        assert_eq!(
            input[0].get("type").and_then(|value| value.as_str()),
            Some("function_call")
        );
        assert_eq!(
            input[1].get("type").and_then(|value| value.as_str()),
            Some("function_call_output")
        );
    }

    #[test]
    fn test_prepare_stateful_chain_request_skips_previous_response_id_when_tool_result_call_id_is_unknown(
    ) {
        let chain_store: StatefulChainStore = Arc::new(Mutex::new(HashMap::new()));
        let unsupported_store: StatefulChainUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        {
            let mut guard = chain_store.lock().expect("lock");
            guard.insert(
                "test-chain".to_string(),
                StatefulChainEntry {
                    response_id: "resp_prev".to_string(),
                    endpoint_key: "ep_1".to_string(),
                    full_input: vec![
                        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}),
                    ],
                    output_items: Vec::new(),
                    static_prefix_summary: Some("pk_same".to_string()),
                    non_input_fingerprint: None,
                    turn_state: None,
                    updated_at: Instant::now(),
                },
            );
        }

        let mut body = json!({
            "model": "gpt-5.3-codex",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
                {"type":"function_call","call_id":"call_missing","name":"TaskCreate","arguments":"{\"subject\":\"demo\"}"},
                {"type":"function_call_output","call_id":"call_missing","output":"Task #1 created"},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}
            ],
            "store": false
        });

        let (log_tx, _log_rx) = tokio::sync::broadcast::channel::<String>(8);
        let logger = None;
        let (_meta, _turn_state) = prepare_stateful_chain_request(
            &mut body,
            &chain_store,
            &unsupported_store,
            &RequestEnvelopeHints::default(),
            "test-chain",
            "ep_1",
            "req_tool_result_missing",
            &log_tx,
            &logger,
        )
        .expect("stateful meta");

        assert!(
            body.get("previous_response_id").is_none(),
            "unknown tool-result call_id must fall back to full input"
        );
        let input = body
            .get("input")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            input.len(),
            4,
            "full input should remain untouched on fallback"
        );
    }

    #[test]
    fn test_extract_stateful_chain_output_items_strips_metadata() {
        let snapshot = json!({
            "output": [{
                "id": "msg_1",
                "status": "completed",
                "created_at": 123,
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "hi"}]
            }]
        });

        let items = extract_stateful_chain_output_items(&snapshot);
        assert_eq!(items.len(), 1);
        assert!(items[0].get("id").is_none());
        assert!(items[0].get("status").is_none());
        assert!(items[0].get("created_at").is_none());
        assert_eq!(
            items[0].pointer("/content/0/text").and_then(|v| v.as_str()),
            Some("hi")
        );
    }

    #[test]
    fn test_extract_stateful_chain_output_items_drops_reasoning_items() {
        let snapshot = json!({
            "output": [
                {
                    "id": "rs_1",
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "thinking"}]
                },
                {
                    "id": "msg_1",
                    "status": "completed",
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "hi"}]
                },
                {
                    "id": "fc_1",
                    "status": "completed",
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "Read",
                    "arguments": "{\"file_path\":\"/tmp/a\"}"
                }
            ]
        });

        let items = extract_stateful_chain_output_items(&snapshot);
        assert_eq!(
            items.len(),
            2,
            "reasoning items should not participate in prefix matching"
        );
        assert_eq!(
            items[0].get("type").and_then(|value| value.as_str()),
            Some("message")
        );
        assert_eq!(
            items[1].get("type").and_then(|value| value.as_str()),
            Some("function_call")
        );
    }
    #[test]
    fn test_prepare_stateful_chain_request_skips_previous_response_id_for_unsupported_endpoint() {
        let chain_store: StatefulChainStore = Arc::new(Mutex::new(HashMap::new()));
        let unsupported_store: StatefulChainUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        {
            let mut guard = unsupported_store.lock().expect("lock");
            guard.insert("ep_unsupported".to_string());
        }
        {
            let mut guard = chain_store.lock().expect("lock");
            guard.insert(
                "test-chain".to_string(),
                StatefulChainEntry {
                    response_id: "resp_prev".to_string(),
                    endpoint_key: "ep_unsupported".to_string(),
                    full_input: vec![
                        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}),
                    ],
                    output_items: Vec::new(),
                    static_prefix_summary: Some("pk_unsupported".to_string()),
                    non_input_fingerprint: None,
                    turn_state: None,
                    updated_at: Instant::now(),
                },
            );
        }

        let mut body = json!({
            "model": "gpt-5.3-codex",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}
            ],
            "store": false
        });

        let (log_tx, _log_rx) = tokio::sync::broadcast::channel::<String>(8);
        let logger = None;
        let (_meta, _turn_state) = prepare_stateful_chain_request(
            &mut body,
            &chain_store,
            &unsupported_store,
            &RequestEnvelopeHints::default(),
            "test-chain",
            "ep_unsupported",
            "req_1",
            &log_tx,
            &logger,
        )
        .expect("stateful meta");

        assert_eq!(body.get("store").and_then(|v| v.as_bool()), Some(true));
        assert!(
            body.get("previous_response_id").is_none(),
            "unsupported endpoint should skip previous_response_id"
        );
        let input = body
            .get("input")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(input.len(), 2, "input should remain full when skipped");
        assert_eq!(_meta.static_prefix_same_as_prior, None);
    }

    #[test]
    fn test_prepare_stateful_chain_request_marks_static_prefix_changed_when_prompt_cache_key_differs(
    ) {
        let chain_store: StatefulChainStore = Arc::new(Mutex::new(HashMap::new()));
        let unsupported_store: StatefulChainUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        {
            let mut guard = chain_store.lock().expect("lock");
            guard.insert(
                "test-chain".to_string(),
                StatefulChainEntry {
                    response_id: "resp_prev".to_string(),
                    endpoint_key: "ep_1".to_string(),
                    full_input: vec![json!("x")],
                    output_items: Vec::new(),
                    static_prefix_summary: Some("pk_old".to_string()),
                    non_input_fingerprint: None,
                    turn_state: None,
                    updated_at: Instant::now(),
                },
            );
        }

        let mut body = json!({
            "model": "gpt-5.3-codex",
            "input": [json!("x"), json!("y")],
            "store": false,
            "prompt_cache_key": "pk_new"
        });

        let (log_tx, _log_rx) = tokio::sync::broadcast::channel::<String>(8);
        let logger = None;
        let (meta, _turn_state) = prepare_stateful_chain_request(
            &mut body,
            &chain_store,
            &unsupported_store,
            &RequestEnvelopeHints::default(),
            "test-chain",
            "ep_1",
            "req_changed",
            &log_tx,
            &logger,
        )
        .expect("stateful meta");

        assert_eq!(meta.static_prefix_same_as_prior, Some(false));
    }

    #[test]
    fn test_prepare_stateful_chain_request_marks_static_prefix_same_when_prompt_cache_key_matches()
    {
        let chain_store: StatefulChainStore = Arc::new(Mutex::new(HashMap::new()));
        let unsupported_store: StatefulChainUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        {
            let mut guard = chain_store.lock().expect("lock");
            guard.insert(
                "test-chain".to_string(),
                StatefulChainEntry {
                    response_id: "resp_prev".to_string(),
                    endpoint_key: "ep_1".to_string(),
                    full_input: vec![json!("x")],
                    output_items: Vec::new(),
                    static_prefix_summary: Some("pk_same".to_string()),
                    non_input_fingerprint: None,
                    turn_state: None,
                    updated_at: Instant::now(),
                },
            );
        }

        let mut body = json!({
            "model": "gpt-5.3-codex",
            "input": [json!("x"), json!("y")],
            "store": false,
            "prompt_cache_key": "pk_same"
        });

        let (log_tx, _log_rx) = tokio::sync::broadcast::channel::<String>(8);
        let logger = None;
        let (meta, _turn_state) = prepare_stateful_chain_request(
            &mut body,
            &chain_store,
            &unsupported_store,
            &RequestEnvelopeHints::default(),
            "test-chain",
            "ep_1",
            "req_same",
            &log_tx,
            &logger,
        )
        .expect("stateful meta");

        assert_eq!(meta.static_prefix_same_as_prior, Some(true));
    }

    #[test]
    fn test_prepare_stateful_chain_request_skips_session_title_requests() {
        let chain_store: StatefulChainStore = Arc::new(Mutex::new(HashMap::new()));
        let unsupported_store: StatefulChainUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));
        let mut body = json!({
            "model": "gpt-5.4",
            "input": [json!({"role":"user","content":[{"type":"input_text","text":"你好"}]})],
            "prompt_cache_key": "codex-proxy:gpt_5_4:session_title:session:sess-1",
            "store": false
        });

        let (log_tx, _log_rx) = tokio::sync::broadcast::channel::<String>(8);
        let logger = None;
        let hints = RequestEnvelopeHints {
            request_kind: crate::transform::ClaudeCodeRequestKind::SessionTitle,
            session_hint: Some("sess-1".to_string()),
            request_cwd: None,
        };

        let (_meta, _turn_state) = prepare_stateful_chain_request(
            &mut body,
            &chain_store,
            &unsupported_store,
            &hints,
            "hint:codex:session_title:sess-1",
            "ep_1",
            "req_title",
            &log_tx,
            &logger,
        )
        .expect("stateful meta");

        assert!(body.get("previous_response_id").is_none());
    }

    #[test]
    fn test_prepare_stateful_chain_request_ignores_volatile_billing_header_in_instructions() {
        let chain_store: StatefulChainStore = Arc::new(Mutex::new(HashMap::new()));
        let unsupported_store: StatefulChainUnsupportedEndpointStore =
            Arc::new(Mutex::new(HashSet::new()));

        let previous_body = json!({
            "model": "gpt-5.4",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"你好"}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"你好，有什么我可以帮你处理的？"}]}
            ],
            "instructions": "x-anthropic-billing-header: cc_version=2.1.81.9d4; cc_entrypoint=cli; cch=old01;\nYou are Claude Code, Anthropic's official CLI for Claude.\n\nStable instructions.",
            "prompt_cache_key": "codex-proxy:gpt_5_4:conversation_turn:session:sess-1",
            "reasoning": {"effort":"xhigh","summary":"detailed"},
            "store": false,
            "stream": true,
            "tools": [{"type":"function","name":"Read","description":"Read file","parameters":{"type":"object","properties":{}}}]
        });

        {
            let mut guard = chain_store.lock().expect("lock");
            guard.insert(
                "test-chain".to_string(),
                StatefulChainEntry {
                    response_id: "resp_prev".to_string(),
                    endpoint_key: "ep_1".to_string(),
                    full_input: previous_body
                        .get("input")
                        .and_then(|value| value.as_array())
                        .cloned()
                        .expect("previous input"),
                    output_items: Vec::new(),
                    static_prefix_summary: Some(
                        "codex-proxy:gpt_5_4:conversation_turn:session:sess-1".to_string(),
                    ),
                    non_input_fingerprint: compute_non_input_fingerprint(&previous_body),
                    turn_state: None,
                    updated_at: Instant::now(),
                },
            );
        }

        let mut current_body = json!({
            "model": "gpt-5.4",
            "input": [
                {"type":"message","role":"user","content":[{"type":"input_text","text":"你好"}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"你好，有什么我可以帮你处理的？"}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"你会些什么"}]}
            ],
            "instructions": "x-anthropic-billing-header: cc_version=2.1.81.9d4; cc_entrypoint=cli; cch=new99;\nYou are Claude Code, Anthropic's official CLI for Claude.\n\nStable instructions.",
            "prompt_cache_key": "codex-proxy:gpt_5_4:conversation_turn:session:sess-1",
            "reasoning": {"effort":"xhigh","summary":"detailed"},
            "store": false,
            "stream": true,
            "tools": [{"type":"function","name":"Read","description":"Read file","parameters":{"type":"object","properties":{}}}]
        });

        let (log_tx, _log_rx) = tokio::sync::broadcast::channel::<String>(8);
        let logger = None;
        let (_meta, _turn_state) = prepare_stateful_chain_request(
            &mut current_body,
            &chain_store,
            &unsupported_store,
            &RequestEnvelopeHints::default(),
            "test-chain",
            "ep_1",
            "req_billing_header",
            &log_tx,
            &logger,
        )
        .expect("stateful meta");

        assert_eq!(
            current_body
                .get("previous_response_id")
                .and_then(|value| value.as_str()),
            Some("resp_prev"),
            "volatile billing header changes should not break previous_response_id chaining"
        );
        assert_eq!(
            current_body
                .get("input")
                .and_then(|value| value.as_array())
                .map(|items| items.len()),
            Some(1),
            "request body should be trimmed down to the incremental suffix"
        );
    }

    #[test]
    fn test_extract_cached_input_tokens_from_response_usage_reads_nested_details() {
        let usage = json!({
            "input_tokens": 100,
            "input_tokens_details": {"cached_tokens": 88},
            "output_tokens": 5
        });

        assert_eq!(
            extract_cached_input_tokens_from_response_usage(&usage),
            Some(88)
        );
    }

    #[test]
    fn test_record_stateful_chain_entry_stores_latest_response() {
        let chain_store: StatefulChainStore = Arc::new(Mutex::new(HashMap::new()));
        let meta = StatefulChainRequestMeta {
            chain_key: "chain-a".to_string(),
            endpoint_key: "ep-a".to_string(),
            full_input: vec![Value::String("x".to_string())],
            static_prefix_summary: Some("pk_chain_a".to_string()),
            static_prefix_same_as_prior: None,
            non_input_fingerprint: None,
        };

        record_stateful_chain_entry(&chain_store, &meta, "resp_001", Vec::new(), None);

        let guard = chain_store.lock().expect("lock");
        let entry = guard.get("chain-a").expect("entry");
        assert_eq!(entry.response_id, "resp_001");
        assert_eq!(entry.endpoint_key, "ep-a");
        assert_eq!(entry.full_input.len(), 1);
        assert_eq!(entry.output_items.len(), 0);
        assert_eq!(entry.static_prefix_summary.as_deref(), Some("pk_chain_a"));
    }

    #[test]
    fn test_extract_stateful_chain_hint_from_metadata_user_id() {
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [],
            "metadata": {"user_id": "user_abc_account__session_123e4567-e89b-12d3-a456-426614174000"},
            "stream": true
        }))
        .expect("valid request");

        let hint = extract_stateful_chain_hint_from_request(&request);
        assert_eq!(
            hint.as_deref(),
            Some("123e4567-e89b-12d3-a456-426614174000"),
            "metadata user_id should supply stable session hint"
        );
    }

    #[test]
    fn test_extract_stateful_chain_hint_from_json_encoded_metadata_user_id() {
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [],
            "metadata": {
                "user_id": "{\"device_id\":\"abc\",\"account_uuid\":\"\",\"session_id\":\"f79b77e5-98f3-4949-93c8-b2771ebdf684\"}"
            },
            "stream": true
        }))
        .expect("valid request");

        let hint = extract_stateful_chain_hint_from_request(&request);
        assert_eq!(
            hint.as_deref(),
            Some("f79b77e5-98f3-4949-93c8-b2771ebdf684"),
            "json-encoded metadata user_id should yield the embedded session_id instead of the literal `id` token"
        );
    }

    #[test]
    fn test_resolve_stateful_chain_hint_from_metadata() {
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [],
            "metadata": {"user_id": "user_abc_account__session_123e4567-e89b-12d3-a456-426614174000"},
            "stream": true
        }))
        .expect("valid request");

        let info = resolve_stateful_chain_hint_info(None, &request);
        assert_eq!(
            info.value.as_deref(),
            Some("123e4567-e89b-12d3-a456-426614174000")
        );
        assert_eq!(info.source, "metadata");
    }

    #[test]
    fn test_derive_stateful_chain_key_prefers_hint_header() {
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-5",
            "messages": [{"role":"user","content":"hello"}],
            "stream": true
        }))
        .expect("request");
        let key = derive_stateful_chain_key(
            Some("session-123"),
            crate::transform::ClaudeCodeRequestKind::ConversationTurn,
            "codex",
            "gpt-5.3-codex",
            &request,
        );
        assert_eq!(key, "hint:codex:conversation_turn:session-123");
    }

    #[test]
    fn test_derive_stateful_chain_key_ignores_sessionstart_noise() {
        let request_a: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-5",
            "messages": [{
                "role":"user",
                "content":[{"type":"text","text":"<system-reminder>\nSessionStart:startup hook success: Success\n</system-reminder>"}]
            }],
            "stream": true
        }))
        .expect("request_a");

        let request_b: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-5",
            "messages": [{
                "role":"user",
                "content":[{"type":"text","text":"<system-reminder>\nSessionStart hook additional context: another variant\n</system-reminder>"}]
            }],
            "stream": true
        }))
        .expect("request_b");

        let key_a = derive_stateful_chain_key(
            None,
            crate::transform::ClaudeCodeRequestKind::ConversationTurn,
            "codex",
            "gpt-5.3-codex",
            &request_a,
        );
        let key_b = derive_stateful_chain_key(
            None,
            crate::transform::ClaudeCodeRequestKind::ConversationTurn,
            "codex",
            "gpt-5.3-codex",
            &request_b,
        );
        assert_eq!(key_a, key_b);
    }

    #[test]
    fn test_request_envelope_hints_classify_title_request() {
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-haiku-4-5-20251001",
            "messages": [{"role":"user","content":"你好"}],
            "stream": true,
            "system": [
                {"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."},
                {"type":"text","text":"Generate a concise, sentence-case title (3-7 words) that captures the main topic or goal of this coding session. Return JSON with a single \"title\" field."}
            ]
        }))
        .expect("request");

        let hints = request_envelope_hints_from_anthropic(&request);
        assert_eq!(
            hints.request_kind,
            crate::transform::ClaudeCodeRequestKind::SessionTitle
        );
    }

    #[test]
    fn test_stateful_chain_key_separates_title_and_conversation_requests() {
        let title_request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-haiku-4-5-20251001",
            "messages": [{"role":"user","content":"你好"}],
            "stream": true,
            "metadata": {"user_id":"{\"session_id\":\"sess-1\"}"},
            "system": [
                {"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."},
                {"type":"text","text":"Generate a concise, sentence-case title (3-7 words) that captures the main topic or goal of this coding session. Return JSON with a single \"title\" field."}
            ]
        }))
        .expect("title request");
        let conversation_request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [{"role":"user","content":"你好"}],
            "stream": true,
            "metadata": {"user_id":"{\"session_id\":\"sess-1\"}"},
            "system": [{"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."}]
        }))
        .expect("conversation request");

        let title_hints = request_envelope_hints_from_anthropic(&title_request);
        let conversation_hints = request_envelope_hints_from_anthropic(&conversation_request);

        let title_key = derive_stateful_chain_key(
            title_hints.session_hint.as_deref(),
            title_hints.request_kind,
            "codex",
            "gpt-5.4",
            &title_request,
        );
        let conversation_key = derive_stateful_chain_key(
            conversation_hints.session_hint.as_deref(),
            conversation_hints.request_kind,
            "codex",
            "gpt-5.4",
            &conversation_request,
        );

        assert_ne!(title_key, conversation_key);
    }

    #[test]
    fn test_request_explicitly_asks_for_worktree_ignores_system_reminder_mentions() {
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [{
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": "<system-reminder>\nOnly use EnterWorktree when the user explicitly asks for worktree.\n</system-reminder>"
                    },
                    {
                        "type": "text",
                        "text": "帮我开两个 subagent 看一下目录结构"
                    }
                ]
            }],
            "stream": true
        }))
        .expect("request");

        assert!(!request_explicitly_asks_for_worktree(&request));
    }

    #[test]
    fn test_request_explicitly_asks_for_worktree_ignores_prior_injected_text_blocks() {
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [{
                "role": "user",
                "content": [
                    {
                        "type": "text",
                        "text": "You can optionally set `isolation: \"worktree\"` to run an agent in a temporary git worktree."
                    },
                    {
                        "type": "text",
                        "text": "帮我并行开 3 个 subagent 查天气"
                    }
                ]
            }],
            "stream": true
        }))
        .expect("request");

        assert!(!request_explicitly_asks_for_worktree(&request));
    }

    #[test]
    fn test_request_explicitly_asks_for_worktree_uses_latest_user_turn_only() {
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [
                {"role":"user","content":"请用 worktree 开一个隔离 agent"},
                {"role":"assistant","content":"我先看看"},
                {"role":"user","content":"先只读分析这个日志"}
            ],
            "stream": true
        }))
        .expect("request");

        assert!(!request_explicitly_asks_for_worktree(&request));
    }

    #[test]
    fn test_request_explicitly_asks_for_worktree_detects_latest_user_turn() {
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [
                {"role":"user","content":"先看下现状"},
                {"role":"assistant","content":"我继续排查"},
                {"role":"user","content":"请在 worktree 里开一个 agent 做隔离分析"}
            ],
            "stream": true
        }))
        .expect("request");

        assert!(request_explicitly_asks_for_worktree(&request));
    }

    #[test]
    fn test_request_contains_rewrite_sensitive_history_detects_skill_and_worktree_markers() {
        let request: AnthropicRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-6",
            "messages": [
                {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "call_agent_1",
                        "name": "Agent",
                        "input": {
                            "description": "查天气",
                            "isolation": "worktree"
                        }
                    }]
                },
                {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call_agent_1",
                        "content": "Cannot create agent worktree: not in a git repository"
                    }]
                },
                {
                    "role": "user",
                    "content": [{
                        "type": "text",
                        "text": "Launching skill: superpowers:dispatching-parallel-agents"
                    }, {
                        "type": "text",
                        "text": "Base directory for this skill: /tmp/skills/dispatching-parallel-agents"
                    }]
                }
            ],
            "stream": true
        }))
        .expect("request");

        assert!(request_contains_rewrite_sensitive_history(&request));
    }

    #[test]
    fn test_is_previous_response_id_unsupported_error_matcher() {
        assert!(is_previous_response_id_unsupported_error(
            400,
            r#"{"detail":"Unsupported parameter: previous_response_id"}"#
        ));
        assert!(!is_previous_response_id_unsupported_error(
            429,
            r#"{"detail":"Unsupported parameter: previous_response_id"}"#
        ));
        assert!(!is_previous_response_id_unsupported_error(
            400,
            r#"{"detail":"Unsupported parameter: parallel_tool_calls"}"#
        ));
    }

    #[test]
    fn test_observe_upstream_chunk_events_marks_flags_and_counts() {
        let mut saw_completed = false;
        let mut saw_incomplete = false;
        let mut saw_failed = false;
        let mut saw_sibling = false;
        let mut upstream_error_event_type = None;
        let mut upstream_error_message = None;
        let mut upstream_error_code = None;
        let mut counters = StreamEventCounters::default();
        let chunk = r#"event: response.failed
data: {"type":"response.failed","response":{"error":{"message":"Sibling tool call errored: Invalid tool parameters"}}}

"#;

        observe_upstream_chunk_events(
            chunk,
            &mut saw_completed,
            &mut saw_incomplete,
            &mut saw_failed,
            &mut saw_sibling,
            &mut upstream_error_event_type,
            &mut upstream_error_message,
            &mut upstream_error_code,
            &mut counters,
        );

        assert!(!saw_completed);
        assert!(!saw_incomplete);
        assert!(saw_failed);
        assert!(saw_sibling);
        assert_eq!(
            upstream_error_event_type.as_deref(),
            Some("response.failed")
        );
        assert_eq!(
            upstream_error_message.as_deref(),
            Some("Sibling tool call errored: Invalid tool parameters")
        );
        assert_eq!(upstream_error_code, None);
        assert_eq!(counters.upstream_frames, 1);
        assert_eq!(counters.upstream_response_failed, 1);
    }

    #[test]
    fn test_observe_upstream_chunk_events_marks_done_as_completed() {
        let mut saw_completed = false;
        let mut saw_incomplete = false;
        let mut saw_failed = false;
        let mut saw_sibling = false;
        let mut upstream_error_event_type = None;
        let mut upstream_error_message = None;
        let mut upstream_error_code = None;
        let mut counters = StreamEventCounters::default();
        let chunk = r#"event: done
data: [DONE]

"#;

        observe_upstream_chunk_events(
            chunk,
            &mut saw_completed,
            &mut saw_incomplete,
            &mut saw_failed,
            &mut saw_sibling,
            &mut upstream_error_event_type,
            &mut upstream_error_message,
            &mut upstream_error_code,
            &mut counters,
        );

        assert!(saw_completed);
        assert!(!saw_incomplete);
        assert!(!saw_failed);
        assert!(!saw_sibling);
        assert_eq!(upstream_error_event_type, None);
        assert_eq!(upstream_error_message, None);
        assert_eq!(upstream_error_code, None);
        assert_eq!(counters.upstream_response_completed, 1);
    }

    #[test]
    fn test_observe_upstream_chunk_events_marks_incomplete_as_completed() {
        let mut saw_completed = false;
        let mut saw_incomplete = false;
        let mut saw_failed = false;
        let mut saw_sibling = false;
        let mut upstream_error_event_type = None;
        let mut upstream_error_message = None;
        let mut upstream_error_code = None;
        let mut counters = StreamEventCounters::default();
        let chunk = r#"event: response.incomplete
data: {"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}

"#;

        observe_upstream_chunk_events(
            chunk,
            &mut saw_completed,
            &mut saw_incomplete,
            &mut saw_failed,
            &mut saw_sibling,
            &mut upstream_error_event_type,
            &mut upstream_error_message,
            &mut upstream_error_code,
            &mut counters,
        );

        assert!(saw_completed);
        assert!(saw_incomplete);
        assert!(!saw_failed);
        assert!(!saw_sibling);
        assert_eq!(upstream_error_event_type, None);
        assert_eq!(upstream_error_message, None);
        assert_eq!(upstream_error_code, None);
        assert_eq!(counters.upstream_response_incomplete, 1);
        assert_eq!(counters.upstream_response_completed, 0);
    }

    #[test]
    fn test_observe_upstream_chunk_events_captures_error_event_message_and_code() {
        let mut saw_completed = false;
        let mut saw_incomplete = false;
        let mut saw_failed = false;
        let mut saw_sibling = false;
        let mut upstream_error_event_type = None;
        let mut upstream_error_message = None;
        let mut upstream_error_code = None;
        let mut counters = StreamEventCounters::default();
        let chunk = r#"event: error
data: {"type":"error","error":{"message":"Rate limit exceeded","code":"rate_limit_exceeded"}}

"#;

        observe_upstream_chunk_events(
            chunk,
            &mut saw_completed,
            &mut saw_incomplete,
            &mut saw_failed,
            &mut saw_sibling,
            &mut upstream_error_event_type,
            &mut upstream_error_message,
            &mut upstream_error_code,
            &mut counters,
        );

        assert!(!saw_completed);
        assert!(!saw_incomplete);
        assert!(saw_failed);
        assert!(!saw_sibling);
        assert_eq!(upstream_error_event_type.as_deref(), Some("error"));
        assert_eq!(
            upstream_error_message.as_deref(),
            Some("Rate limit exceeded")
        );
        assert_eq!(upstream_error_code.as_deref(), Some("rate_limit_exceeded"));
        assert_eq!(counters.upstream_response_failed, 1);
    }

    #[test]
    fn test_derive_stream_close_cause_prefers_explicit_value() {
        let cause =
            derive_stream_close_cause(Some("client_disconnected"), false, false, false, false);
        assert_eq!(cause, "client_disconnected");
    }

    #[test]
    fn test_derive_stream_close_cause_completed_without_stop() {
        let cause = derive_stream_close_cause(None, true, false, false, false);
        assert_eq!(cause, "completed_without_message_stop");
    }

    #[test]
    fn test_derive_stream_close_cause_incomplete_with_stop() {
        let cause = derive_stream_close_cause(None, true, true, false, true);
        assert_eq!(cause, "response_incomplete");
    }

    #[test]
    fn test_classify_connection_error_client_disconnect() {
        let class = classify_connection_error(
            "connection closed before message completed",
            "",
            "io error: broken pipe",
        );
        assert!(matches!(class, ConnErrorClass::ClientDisconnect));
    }

    #[test]
    fn test_classify_connection_error_protocol_or_network() {
        let class = classify_connection_error(
            "http parse error: invalid header value",
            "hyper::Error(User(InvalidHeader))",
            "-",
        );
        assert!(matches!(class, ConnErrorClass::ProtocolOrNetwork));
    }

    #[test]
    fn test_should_suppress_premature_message_stop_for_codex() {
        let output = r#"event: message_stop
data: {"type":"message_stop"}

"#;

        assert!(should_suppress_premature_message_stop(
            output, true, false, false, false
        ));
        assert!(!should_suppress_premature_message_stop(
            output, false, false, false, false
        ));
        assert!(!should_suppress_premature_message_stop(
            output, true, true, false, false
        ));
        assert!(!should_suppress_premature_message_stop(
            output, true, false, true, false
        ));
    }

    #[test]
    fn test_should_drop_post_message_stop_output() {
        let content_delta = r#"event: content_block_delta
data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"late"}}

"#;
        let ping = r#"event: ping
data: {"type":"ping"}

"#;
        let keepalive = ": keep-alive\n\n";

        assert!(should_drop_post_message_stop_output(content_delta));
        assert!(!should_drop_post_message_stop_output(ping));
        assert!(!should_drop_post_message_stop_output(keepalive));
    }

    #[test]
    fn test_parallel_tool_degrade_helpers_work() {
        let degrade_map: Arc<Mutex<HashMap<String, Instant>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let key = build_parallel_tool_degrade_key(
            None,
            "https://example.com/openai/responses",
            "codex",
            "gpt-5.3-codex",
        );

        assert!(key.starts_with("single:codex:gpt-5.3-codex:"));
        assert!(get_parallel_tool_degrade_remaining_seconds(&degrade_map, &key).is_none());

        mark_parallel_tool_degrade(&degrade_map, &key, 2);
        let remaining = get_parallel_tool_degrade_remaining_seconds(&degrade_map, &key)
            .expect("degrade ttl should be active");
        assert!((1..=2).contains(&remaining));

        if let Ok(mut guard) = degrade_map.lock() {
            guard.insert(key.clone(), Instant::now() - Duration::from_secs(1));
        }
        assert!(get_parallel_tool_degrade_remaining_seconds(&degrade_map, &key).is_none());
    }

    #[tokio::test]
    async fn native_passthrough_stream_stops_after_error() {
        let (log_tx, _log_rx) = broadcast::channel(8);
        let upstream = futures_util::stream::iter(vec![
            Ok::<_, &'static str>(Bytes::from_static(b"first")),
            Err("stream failed"),
            Ok(Bytes::from_static(b"must-not-pass")),
        ]);

        let frames: Vec<_> =
            super::map_native_passthrough_stream(
                upstream,
                log_tx,
                "req-stream-error".to_string(),
                true,
            )
                .collect()
                .await;
        let payloads: Vec<_> = frames
            .into_iter()
            .map(|frame| {
                frame
                    .expect("infallible frame")
                    .into_data()
                    .expect("data frame")
            })
            .collect();

        assert_eq!(payloads, vec![Bytes::from_static(b"first")]);
    }
}
