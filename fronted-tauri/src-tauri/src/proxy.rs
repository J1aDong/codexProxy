use codex_proxy_core::load_balancer::{
    EndpointPolicy as CoreEndpointPolicy, LoadBalancerConfig as CoreLoadBalancerConfig,
    LoadBalancerEndpoint as CoreLoadBalancerEndpoint,
    LoadBalancerProfile as CoreLoadBalancerProfile, LoadBalancerRuntime,
    SlotEndpointRef as CoreSlotEndpointRef, SlotMapping as CoreSlotMapping,
};
use codex_proxy_core::models::{Message, MessageContent};
use codex_proxy_core::transform::{CodexBackend, GeminiBackend, OpenAIChatBackend};
use codex_proxy_core::{
    AnthropicBackend, AnthropicModelMapping, AnthropicRequest, CodexModelMapping,
    GeminiReasoningEffortMapping, OpenAIMaxTokensMapping, OpenAIModelMapping, ProxyRuntimeHandle,
    ProxyServer, ReasoningEffort, ReasoningEffortMapping, RuntimeConfigUpdate, RuntimeRouteUpdate,
    TransformBackend, TransformContext,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::broadcast;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ReasoningEffortConfig {
    pub opus: String,
    pub sonnet: String,
    pub haiku: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CodexModelMappingConfig {
    pub opus: String,
    pub sonnet: String,
    pub haiku: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AnthropicModelMappingConfig {
    pub opus: String,
    pub sonnet: String,
    pub haiku: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct OpenAIModelMappingConfig {
    pub opus: String,
    pub sonnet: String,
    pub haiku: String,
}

/// Per-slot max_tokens configuration for OpenAI Chat API.
/// None means pass-through (use the value from Anthropic request).
#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OpenAIMaxTokensMappingConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sonnet: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub haiku: Option<u32>,
}

impl From<OpenAIMaxTokensMappingConfig> for OpenAIMaxTokensMapping {
    fn from(config: OpenAIMaxTokensMappingConfig) -> Self {
        OpenAIMaxTokensMapping {
            opus: config.opus,
            sonnet: config.sonnet,
            haiku: config.haiku,
        }
    }
}

impl Default for CodexModelMappingConfig {
    fn default() -> Self {
        Self {
            opus: "gpt-5.3-codex".to_string(),
            sonnet: "gpt-5.2-codex".to_string(),
            haiku: "gpt-5.1-codex-mini".to_string(),
        }
    }
}

impl Default for ReasoningEffortConfig {
    fn default() -> Self {
        Self {
            opus: "xhigh".to_string(),
            sonnet: "medium".to_string(),
            haiku: "low".to_string(),
        }
    }
}

impl ReasoningEffortConfig {
    pub fn to_mapping(&self) -> ReasoningEffortMapping {
        ReasoningEffortMapping::new()
            .with_opus(ReasoningEffort::from_str(&self.opus))
            .with_sonnet(ReasoningEffort::from_str(&self.sonnet))
            .with_haiku(ReasoningEffort::from_str(&self.haiku))
    }

    pub fn to_gemini_mapping(&self) -> GeminiReasoningEffortMapping {
        GeminiReasoningEffortMapping {
            opus: self.opus.clone(),
            sonnet: self.sonnet.clone(),
            haiku: self.haiku.clone(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct LbSlotEndpointRef {
    pub endpoint_id: String,
    pub custom_model_name: Option<String>,
    pub custom_reasoning_effort: Option<String>,
    pub converter_override: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModelSlotMapping {
    pub opus: Vec<LbSlotEndpointRef>,
    pub sonnet: Vec<LbSlotEndpointRef>,
    pub haiku: Vec<LbSlotEndpointRef>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LbFailoverStrategy {
    pub error_threshold: u32,
    pub error_window_seconds: u32,
    pub cooldown_seconds: u32,
    pub degraded_concurrency: u32,
}

impl Default for LbFailoverStrategy {
    fn default() -> Self {
        Self {
            error_threshold: 5,
            error_window_seconds: 60,
            cooldown_seconds: 3600,
            degraded_concurrency: 4,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct LoadBalancerProfile {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub model_mapping: ModelSlotMapping,
    pub strategy: LbFailoverStrategy,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct LbEndpointConfig {
    pub endpoint_id: String,
    pub enabled: bool,
    pub max_concurrency: u32,
    pub priority: u32,
    pub weight: u32,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct LoadBalancerConfig {
    pub lb_profiles: Vec<LoadBalancerProfile>,
    pub selected_lb_profile_id: Option<String>,
    pub lb_endpoint_configs: std::collections::HashMap<String, LbEndpointConfig>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EndpointOption {
    pub id: String,
    pub alias: String,
    pub url: String,
    #[serde(rename = "apiKey")]
    pub api_key: String,

    #[serde(default)]
    pub converter: Option<String>,

    #[serde(rename = "codexModel", default)]
    pub codex_model: Option<String>,

    #[serde(rename = "codexModelMapping", default)]
    pub codex_model_mapping: Option<CodexModelMappingConfig>,

    #[serde(rename = "codexEffortCapabilityMap", default)]
    pub codex_effort_capability_map: Option<std::collections::HashMap<String, Vec<String>>>,

    #[serde(rename = "geminiModelPreset", default)]
    pub gemini_model_preset: Option<Vec<String>>,

    #[serde(rename = "anthropicModelMapping", default)]
    pub anthropic_model_mapping: Option<AnthropicModelMappingConfig>,

    #[serde(rename = "openaiModelMapping", default)]
    pub openai_model_mapping: Option<OpenAIModelMappingConfig>,

    #[serde(rename = "openaiMaxTokensMapping", default)]
    pub openai_max_tokens_mapping: Option<OpenAIMaxTokensMappingConfig>,

    #[serde(rename = "reasoningEffort", default)]
    pub reasoning_effort: Option<ReasoningEffortConfig>,

    #[serde(rename = "geminiReasoningEffort", default)]
    pub gemini_reasoning_effort: Option<ReasoningEffortConfig>,
}

fn default_endpoint_options() -> Vec<EndpointOption> {
    vec![EndpointOption {
        id: "aicodemirror-default".to_string(),
        alias: "aicodemirror".to_string(),
        url: "https://api.aicodemirror.com/api/codex/backend-api/codex/responses".to_string(),
        api_key: String::new(),
        converter: None,
        codex_model: None,
        codex_model_mapping: None,
        codex_effort_capability_map: None,
        gemini_model_preset: None,
        anthropic_model_mapping: None,
        openai_model_mapping: None,
        openai_max_tokens_mapping: None,
        reasoning_effort: None,
        gemini_reasoning_effort: None,
    }]
}

fn default_selected_endpoint_id() -> String {
    "aicodemirror-default".to_string()
}

fn default_codex_endpoint_options() -> Vec<EndpointOption> {
    vec![EndpointOption {
        id: "codex-default".to_string(),
        alias: "CodebuddyProxy".to_string(),
        url: "https://api.aicodemirror.com/api/codex/backend-api/codex/responses".to_string(),
        api_key: String::new(),
        converter: Some(default_converter()),
        codex_model: None,
        codex_model_mapping: None,
        codex_effort_capability_map: None,
        gemini_model_preset: None,
        anthropic_model_mapping: None,
        openai_model_mapping: None,
        openai_max_tokens_mapping: None,
        reasoning_effort: None,
        gemini_reasoning_effort: None,
    }]
}

fn default_codex_selected_endpoint_id() -> String {
    "codex-default".to_string()
}

fn default_proxy_mode() -> String {
    "single".to_string()
}

fn default_image_gen_endpoint_options() -> Vec<EndpointOption> {
    Vec::new()
}

fn default_selected_image_gen_endpoint_id() -> String {
    String::new()
}

fn default_load_balancer() -> LoadBalancerConfig {
    LoadBalancerConfig::default()
}

fn default_lb_model_cooldown_seconds() -> u32 {
    3600
}

fn default_lb_transient_backoff_seconds() -> u32 {
    6
}

fn default_anthropic_model_mapping() -> AnthropicModelMappingConfig {
    AnthropicModelMappingConfig::default()
}

fn default_openai_model_mapping() -> OpenAIModelMappingConfig {
    OpenAIModelMappingConfig::default()
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CodexClientConfig {
    #[serde(rename = "targetUrl")]
    pub target_url: String,
    #[serde(rename = "apiKey")]
    pub api_key: String,
    #[serde(rename = "endpointOptions", default = "default_codex_endpoint_options")]
    pub endpoint_options: Vec<EndpointOption>,
    #[serde(
        rename = "selectedEndpointId",
        default = "default_codex_selected_endpoint_id"
    )]
    pub selected_endpoint_id: String,
    #[serde(default = "default_converter")]
    pub converter: String,
    #[serde(rename = "proxyMode", default = "default_proxy_mode")]
    pub proxy_mode: String,
    #[serde(
        rename = "imageGenerationEndpointOptions",
        default = "default_image_gen_endpoint_options"
    )]
    pub image_generation_endpoint_options: Vec<EndpointOption>,
    #[serde(
        rename = "selectedImageGenerationEndpointId",
        default = "default_selected_image_gen_endpoint_id"
    )]
    pub selected_image_generation_endpoint_id: String,
    #[serde(rename = "stripImageGenerationTool", default)]
    pub strip_image_generation_tool: bool,
}

impl Default for CodexClientConfig {
    fn default() -> Self {
        let endpoint_options = default_codex_endpoint_options();
        Self {
            target_url: endpoint_options
                .first()
                .map(|item| item.url.clone())
                .unwrap_or_default(),
            api_key: String::new(),
            endpoint_options,
            selected_endpoint_id: default_codex_selected_endpoint_id(),
            converter: default_converter(),
            proxy_mode: default_proxy_mode(),
            image_generation_endpoint_options: default_image_gen_endpoint_options(),
            selected_image_generation_endpoint_id: default_selected_image_gen_endpoint_id(),
            strip_image_generation_tool: false,
        }
    }
}

fn default_codex_config() -> CodexClientConfig {
    CodexClientConfig::default()
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ProxyConfig {
    pub port: u16,
    #[serde(rename = "targetUrl")]
    pub target_url: String,
    #[serde(rename = "apiKey")]
    pub api_key: String,
    #[serde(rename = "endpointOptions", default = "default_endpoint_options")]
    pub endpoint_options: Vec<EndpointOption>,
    #[serde(
        rename = "selectedEndpointId",
        default = "default_selected_endpoint_id"
    )]
    pub selected_endpoint_id: String,
    #[serde(rename = "codexConfig", default = "default_codex_config")]
    pub codex_config: CodexClientConfig,
    #[serde(default = "default_converter")]
    pub converter: String,
    #[serde(rename = "codexModel", default = "default_codex_model")]
    pub codex_model: String,
    #[serde(rename = "codexModelMapping", default)]
    pub codex_model_mapping: CodexModelMappingConfig,
    #[serde(
        rename = "anthropicModelMapping",
        default = "default_anthropic_model_mapping"
    )]
    pub anthropic_model_mapping: AnthropicModelMappingConfig,

    #[serde(
        rename = "openaiModelMapping",
        default = "default_openai_model_mapping"
    )]
    pub openai_model_mapping: OpenAIModelMappingConfig,

    #[serde(rename = "codexEffortCapabilityMap", default)]
    pub codex_effort_capability_map: Option<std::collections::HashMap<String, Vec<String>>>,

    #[serde(rename = "geminiModelPreset", default = "default_gemini_model_preset")]
    pub gemini_model_preset: Vec<String>,

    #[serde(rename = "maxConcurrency", default)]
    pub max_concurrency: u32,
    #[serde(rename = "ignoreProbeRequests", default)]
    pub ignore_probe_requests: bool,
    /// Grok compatibility switch. Native Codex Responses streams keep only the
    /// event names Grok's Responses parser accepts and drop every other SSE event.
    #[serde(
        rename = "dropResponseMetadata",
        default = "default_drop_response_metadata"
    )]
    pub drop_response_metadata: bool,
    #[serde(rename = "testModelId", default = "default_test_model_id")]
    pub test_model_id: String,
    #[serde(
        rename = "allowCountTokensFallbackEstimate",
        default = "default_allow_count_tokens_fallback_estimate"
    )]
    pub allow_count_tokens_fallback_estimate: bool,
    #[serde(
        rename = "enableCodexFastMode",
        default = "default_enable_codex_fast_mode"
    )]
    pub enable_codex_fast_mode: bool,
    #[serde(
        rename = "forceStreamForCodex",
        default = "default_force_stream_for_codex"
    )]
    pub force_stream_for_codex: bool,
    #[serde(
        rename = "enableSseFrameParser",
        default = "default_enable_sse_frame_parser"
    )]
    pub enable_sse_frame_parser: bool,
    #[serde(
        rename = "enableStreamHeartbeat",
        default = "default_enable_stream_heartbeat"
    )]
    pub enable_stream_heartbeat: bool,
    #[serde(
        rename = "streamHeartbeatIntervalMs",
        default = "default_stream_heartbeat_interval_ms"
    )]
    pub stream_heartbeat_interval_ms: u64,
    #[serde(
        rename = "enableStreamLogSampling",
        default = "default_enable_stream_log_sampling"
    )]
    pub enable_stream_log_sampling: bool,
    #[serde(
        rename = "streamLogSampleEveryN",
        default = "default_stream_log_sample_every_n"
    )]
    pub stream_log_sample_every_n: u32,
    #[serde(rename = "streamLogMaxChars", default = "default_stream_log_max_chars")]
    pub stream_log_max_chars: usize,
    #[serde(
        rename = "enableStreamMetrics",
        default = "default_enable_stream_metrics"
    )]
    pub enable_stream_metrics: bool,
    #[serde(
        rename = "enableStreamEventMetrics",
        default = "default_enable_stream_event_metrics"
    )]
    pub enable_stream_event_metrics: bool,
    #[serde(
        rename = "streamSilenceWarnMs",
        default = "default_stream_silence_warn_ms"
    )]
    pub stream_silence_warn_ms: u64,
    #[serde(
        rename = "streamSilenceErrorMs",
        default = "default_stream_silence_error_ms"
    )]
    pub stream_silence_error_ms: u64,
    #[serde(rename = "enableStallRetry", default = "default_enable_stall_retry")]
    pub enable_stall_retry: bool,
    #[serde(rename = "stallTimeoutMs", default = "default_stall_timeout_ms")]
    pub stall_timeout_ms: u64,
    #[serde(
        rename = "stallRetryMaxAttempts",
        default = "default_stall_retry_max_attempts"
    )]
    pub stall_retry_max_attempts: u32,
    #[serde(
        rename = "stallRetryOnlyHeartbeatPhase",
        default = "default_stall_retry_only_heartbeat_phase"
    )]
    pub stall_retry_only_heartbeat_phase: bool,
    #[serde(
        rename = "enableEmptyCompletionRetry",
        default = "default_enable_empty_completion_retry"
    )]
    pub enable_empty_completion_retry: bool,
    #[serde(
        rename = "emptyCompletionRetryMaxAttempts",
        default = "default_empty_completion_retry_max_attempts"
    )]
    pub empty_completion_retry_max_attempts: u32,
    #[serde(
        rename = "enableIncompleteStreamRetry",
        default = "default_enable_incomplete_stream_retry"
    )]
    pub enable_incomplete_stream_retry: bool,
    #[serde(
        rename = "incompleteStreamRetryMaxAttempts",
        default = "default_incomplete_stream_retry_max_attempts"
    )]
    pub incomplete_stream_retry_max_attempts: u32,
    #[serde(
        rename = "enableSiblingToolErrorRetry",
        default = "default_enable_sibling_tool_error_retry"
    )]
    pub enable_sibling_tool_error_retry: bool,
    #[serde(rename = "preferCodexV1Path", default = "default_prefer_codex_v1_path")]
    pub prefer_codex_v1_path: bool,
    #[serde(
        rename = "enableCodexToolSchemaCompaction",
        default = "default_enable_codex_tool_schema_compaction"
    )]
    pub enable_codex_tool_schema_compaction: bool,
    #[serde(
        rename = "enableSkillRoutingHint",
        default = "default_enable_skill_routing_hint"
    )]
    pub enable_skill_routing_hint: bool,
    #[serde(
        rename = "enableStatefulResponsesChain",
        default = "default_enable_stateful_responses_chain"
    )]
    pub enable_stateful_responses_chain: bool,
    #[serde(rename = "allowExternalAccess", default)]
    pub allow_external_access: bool,
    #[serde(default)]
    pub force: bool,
    #[serde(rename = "proxyMode", default = "default_proxy_mode")]
    pub proxy_mode: String,
    #[serde(rename = "loadBalancer", default = "default_load_balancer")]
    pub load_balancer: LoadBalancerConfig,
    #[serde(
        rename = "lbModelCooldownSeconds",
        default = "default_lb_model_cooldown_seconds"
    )]
    pub lb_model_cooldown_seconds: u32,
    #[serde(
        rename = "lbTransientBackoffSeconds",
        default = "default_lb_transient_backoff_seconds"
    )]
    pub lb_transient_backoff_seconds: u32,
    #[serde(rename = "reasoningEffort", default)]
    pub reasoning_effort: ReasoningEffortConfig,
    #[serde(rename = "geminiReasoningEffort", default)]
    pub gemini_reasoning_effort: ReasoningEffortConfig,
    #[serde(
        rename = "customInjectionPrompt",
        alias = "skillInjectionPrompt",
        default = "default_custom_injection_prompt"
    )]
    pub custom_injection_prompt: String,
    #[serde(default = "default_lang")]
    pub lang: String,
}

fn default_lang() -> String {
    "zh".to_string()
}

const DEFAULT_CUSTOM_INJECTION_PROMPT: &str = "回复前先看下skills是否有一个skill符合的，可以执行。\n\nskills里的技能如果需要依赖，先安装，不要先用其他方案，如果还有问题告知用户解决方案让用户选择。\n\n如果你收到 <tool_use_error>Sibling tool call errored</tool_use_error>，请不要将其作为普通文本输出，而是分析导致该错误的原始Sibling的报错原因并继续工作。";

fn default_custom_injection_prompt() -> String {
    DEFAULT_CUSTOM_INJECTION_PROMPT.to_string()
}

fn resolve_custom_injection_prompt(raw: &str) -> String {
    if raw.trim().is_empty() {
        default_custom_injection_prompt()
    } else {
        raw.to_string()
    }
}

fn default_converter() -> String {
    "codex".to_string()
}

fn default_codex_model() -> String {
    "gpt-5.3-codex".to_string()
}

fn default_test_model_id() -> String {
    "gpt-5.6-terra".to_string()
}

fn default_allow_count_tokens_fallback_estimate() -> bool {
    true
}

fn default_enable_codex_fast_mode() -> bool {
    true
}

fn default_force_stream_for_codex() -> bool {
    true
}

fn default_drop_response_metadata() -> bool {
    true
}

fn default_enable_sse_frame_parser() -> bool {
    true
}

fn default_enable_stream_heartbeat() -> bool {
    true
}

fn default_stream_heartbeat_interval_ms() -> u64 {
    3_000
}

fn default_enable_stream_log_sampling() -> bool {
    true
}

fn default_stream_log_sample_every_n() -> u32 {
    20
}

fn default_stream_log_max_chars() -> usize {
    512
}

fn default_enable_stream_metrics() -> bool {
    true
}

fn default_enable_stream_event_metrics() -> bool {
    true
}

fn default_stream_silence_warn_ms() -> u64 {
    20_000
}

fn default_stream_silence_error_ms() -> u64 {
    90_000
}

fn default_enable_stall_retry() -> bool {
    false
}

fn default_stall_timeout_ms() -> u64 {
    300_000
}

fn default_stall_retry_max_attempts() -> u32 {
    0
}

fn default_stall_retry_only_heartbeat_phase() -> bool {
    false
}

fn default_enable_empty_completion_retry() -> bool {
    false
}

fn default_empty_completion_retry_max_attempts() -> u32 {
    0
}

fn default_enable_incomplete_stream_retry() -> bool {
    true
}

fn default_incomplete_stream_retry_max_attempts() -> u32 {
    2
}

fn default_enable_sibling_tool_error_retry() -> bool {
    true
}

fn default_prefer_codex_v1_path() -> bool {
    true
}

fn default_enable_codex_tool_schema_compaction() -> bool {
    true
}

fn default_enable_skill_routing_hint() -> bool {
    false
}

fn default_enable_stateful_responses_chain() -> bool {
    false
}

fn default_gemini_model_preset() -> Vec<String> {
    vec![
        "gemini-2.5-flash-lite".to_string(),
        "gemini-3-pro-preview".to_string(),
        "gemini-3-pro-image-preview".to_string(),
        "gemini-3-flash-preview".to_string(),
        "gemini-2.5-flash".to_string(),
        "gemini-2.5-pro".to_string(),
    ]
}

fn default_proxy_config() -> ProxyConfig {
    ProxyConfig {
        port: 8889,
        target_url: default_endpoint_options()
            .into_iter()
            .next()
            .map(|item| item.url)
            .unwrap_or_default(),
        api_key: String::new(),
        endpoint_options: default_endpoint_options(),
        selected_endpoint_id: default_selected_endpoint_id(),
        codex_config: default_codex_config(),
        converter: default_converter(),
        codex_model: default_codex_model(),
        codex_model_mapping: CodexModelMappingConfig::default(),
        anthropic_model_mapping: default_anthropic_model_mapping(),
        openai_model_mapping: default_openai_model_mapping(),
        codex_effort_capability_map: None,
        gemini_model_preset: default_gemini_model_preset(),
        max_concurrency: 0,
        ignore_probe_requests: false,
        drop_response_metadata: default_drop_response_metadata(),
        test_model_id: default_test_model_id(),
        allow_count_tokens_fallback_estimate: default_allow_count_tokens_fallback_estimate(),
        enable_codex_fast_mode: default_enable_codex_fast_mode(),
        force_stream_for_codex: default_force_stream_for_codex(),
        enable_sse_frame_parser: default_enable_sse_frame_parser(),
        enable_stream_heartbeat: default_enable_stream_heartbeat(),
        stream_heartbeat_interval_ms: default_stream_heartbeat_interval_ms(),
        enable_stream_log_sampling: default_enable_stream_log_sampling(),
        stream_log_sample_every_n: default_stream_log_sample_every_n(),
        stream_log_max_chars: default_stream_log_max_chars(),
        enable_stream_metrics: default_enable_stream_metrics(),
        enable_stream_event_metrics: default_enable_stream_event_metrics(),
        stream_silence_warn_ms: default_stream_silence_warn_ms(),
        stream_silence_error_ms: default_stream_silence_error_ms(),
        enable_stall_retry: default_enable_stall_retry(),
        stall_timeout_ms: default_stall_timeout_ms(),
        stall_retry_max_attempts: default_stall_retry_max_attempts(),
        stall_retry_only_heartbeat_phase: default_stall_retry_only_heartbeat_phase(),
        enable_empty_completion_retry: default_enable_empty_completion_retry(),
        empty_completion_retry_max_attempts: default_empty_completion_retry_max_attempts(),
        enable_incomplete_stream_retry: default_enable_incomplete_stream_retry(),
        incomplete_stream_retry_max_attempts: default_incomplete_stream_retry_max_attempts(),
        enable_sibling_tool_error_retry: default_enable_sibling_tool_error_retry(),
        prefer_codex_v1_path: default_prefer_codex_v1_path(),
        enable_codex_tool_schema_compaction: default_enable_codex_tool_schema_compaction(),
        enable_skill_routing_hint: default_enable_skill_routing_hint(),
        enable_stateful_responses_chain: default_enable_stateful_responses_chain(),
        allow_external_access: false,
        force: false,
        proxy_mode: default_proxy_mode(),
        load_balancer: default_load_balancer(),
        lb_model_cooldown_seconds: default_lb_model_cooldown_seconds(),
        lb_transient_backoff_seconds: default_lb_transient_backoff_seconds(),
        reasoning_effort: ReasoningEffortConfig::default(),
        gemini_reasoning_effort: ReasoningEffortConfig::default(),
        custom_injection_prompt: default_custom_injection_prompt(),
        lang: default_lang(),
    }
}

fn build_lb_runtime(
    config: &ProxyConfig,
    log_tx: Option<broadcast::Sender<String>>,
) -> Option<LoadBalancerRuntime> {
    let selected_profile_id = config.load_balancer.selected_lb_profile_id.clone();
    let selected_profile_strategy = selected_profile_id
        .as_ref()
        .and_then(|profile_id| {
            config
                .load_balancer
                .lb_profiles
                .iter()
                .find(|p| &p.id == profile_id)
        })
        .map(|p| p.strategy.clone())
        .unwrap_or_default();

    let error_threshold = selected_profile_strategy.error_threshold.max(1);
    let error_window_seconds = selected_profile_strategy.error_window_seconds.max(1);
    let degraded_concurrency = selected_profile_strategy.degraded_concurrency.max(1);
    let cooldown_seconds = if config.lb_model_cooldown_seconds == 0 {
        default_lb_model_cooldown_seconds()
    } else {
        config.lb_model_cooldown_seconds
    };
    let transient_backoff_seconds = if config.lb_transient_backoff_seconds == 0 {
        default_lb_transient_backoff_seconds()
    } else {
        config.lb_transient_backoff_seconds
    };

    let profiles: Vec<CoreLoadBalancerProfile> = config
        .load_balancer
        .lb_profiles
        .iter()
        .map(|profile| CoreLoadBalancerProfile {
            id: profile.id.clone(),
            name: profile.name.clone(),
            model_mapping: CoreSlotMapping {
                opus: profile
                    .model_mapping
                    .opus
                    .iter()
                    .map(|item| CoreSlotEndpointRef {
                        endpoint_id: item.endpoint_id.clone(),
                        custom_model_name: item.custom_model_name.clone(),
                        custom_reasoning_effort: item.custom_reasoning_effort.clone(),
                        converter_override: item.converter_override.clone(),
                    })
                    .collect(),
                sonnet: profile
                    .model_mapping
                    .sonnet
                    .iter()
                    .map(|item| CoreSlotEndpointRef {
                        endpoint_id: item.endpoint_id.clone(),
                        custom_model_name: item.custom_model_name.clone(),
                        custom_reasoning_effort: item.custom_reasoning_effort.clone(),
                        converter_override: item.converter_override.clone(),
                    })
                    .collect(),
                haiku: profile
                    .model_mapping
                    .haiku
                    .iter()
                    .map(|item| CoreSlotEndpointRef {
                        endpoint_id: item.endpoint_id.clone(),
                        custom_model_name: item.custom_model_name.clone(),
                        custom_reasoning_effort: item.custom_reasoning_effort.clone(),
                        converter_override: item.converter_override.clone(),
                    })
                    .collect(),
            },
        })
        .collect();

    if profiles.is_empty() || selected_profile_id.is_none() {
        return None;
    }

    let endpoint_directory: HashMap<String, CoreLoadBalancerEndpoint> = config
        .endpoint_options
        .iter()
        .map(|item| {
            let converter = item
                .converter
                .clone()
                .unwrap_or_else(|| config.converter.clone());
            let api_key = if item.api_key.is_empty() {
                if config.api_key.is_empty() {
                    None
                } else {
                    Some(config.api_key.clone())
                }
            } else {
                Some(item.api_key.clone())
            };

            (
                item.id.clone(),
                CoreLoadBalancerEndpoint {
                    id: item.id.clone(),
                    target_url: item.url.clone(),
                    api_key,
                    converter,
                },
            )
        })
        .collect();

    let endpoint_policies: HashMap<String, CoreEndpointPolicy> = config
        .endpoint_options
        .iter()
        .map(|endpoint| {
            let endpoint_cfg = config.load_balancer.lb_endpoint_configs.get(&endpoint.id);
            let enabled = endpoint_cfg.map(|cfg| cfg.enabled).unwrap_or(true);
            let max_concurrency = endpoint_cfg.map(|cfg| cfg.max_concurrency).unwrap_or(16);

            (
                endpoint.id.clone(),
                CoreEndpointPolicy {
                    enabled,
                    max_concurrency: if max_concurrency == 0 {
                        1
                    } else {
                        max_concurrency
                    },
                    error_threshold,
                    error_window_seconds,
                    cooldown_seconds,
                    degraded_concurrency,
                    transient_backoff_seconds,
                },
            )
        })
        .collect();

    Some(LoadBalancerRuntime::new(
        CoreLoadBalancerConfig {
            selected_profile_id,
            profiles,
            endpoint_policies,
        },
        endpoint_directory,
        log_tx,
    ))
}

fn selected_endpoint_from<'a>(
    endpoint_options: &'a [EndpointOption],
    selected_endpoint_id: &str,
) -> Option<&'a EndpointOption> {
    endpoint_options
        .iter()
        .find(|item| item.id == selected_endpoint_id)
}

fn selected_endpoint<'a>(config: &'a ProxyConfig) -> Option<&'a EndpointOption> {
    selected_endpoint_from(&config.endpoint_options, &config.selected_endpoint_id)
}

fn selected_codex_endpoint<'a>(config: &'a ProxyConfig) -> Option<&'a EndpointOption> {
    selected_endpoint_from(
        &config.codex_config.endpoint_options,
        &config.codex_config.selected_endpoint_id,
    )
}

fn selected_image_gen_endpoint<'a>(config: &'a ProxyConfig) -> Option<&'a EndpointOption> {
    selected_endpoint_from(
        &config.codex_config.image_generation_endpoint_options,
        &config.codex_config.selected_image_generation_endpoint_id,
    )
}

fn resolve_target_and_api_key(config: &ProxyConfig) -> (String, Option<String>) {
    let selected = selected_endpoint(config);
    let target_url = selected
        .map(|item| item.url.clone())
        .unwrap_or_else(|| config.target_url.clone());
    let resolved_api_key = selected
        .map(|item| item.api_key.clone())
        .unwrap_or_else(|| config.api_key.clone());
    let api_key = if resolved_api_key.is_empty() {
        None
    } else {
        Some(resolved_api_key)
    };
    (target_url, api_key)
}

fn resolve_codex_target_api_key_and_converter(
    config: &ProxyConfig,
) -> (String, Option<String>, String, String, Option<String>) {
    let selected = selected_codex_endpoint(config);
    let target_url = selected
        .map(|item| item.url.clone())
        .unwrap_or_else(|| config.codex_config.target_url.clone());
    let resolved_api_key = selected
        .map(|item| item.api_key.clone())
        .unwrap_or_else(|| config.codex_config.api_key.clone());
    let api_key = if resolved_api_key.is_empty() {
        None
    } else {
        Some(resolved_api_key)
    };

    // Resolve image generation endpoint
    let image_gen_selected = selected_image_gen_endpoint(config);
    let image_generation_url = image_gen_selected
        .map(|item| item.url.clone())
        .unwrap_or_default();
    let image_generation_api_key = image_gen_selected
        .and_then(|item| {
            let key = item.api_key.clone();
            if key.is_empty() { None } else { Some(key) }
        });

    (
        target_url,
        api_key,
        default_converter(),
        image_generation_url,
        image_generation_api_key,
    )
}

fn build_transform_context(
    config: &ProxyConfig,
    converter: String,
    openai_max_tokens_mapping: OpenAIMaxTokensMapping,
) -> TransformContext {
    let custom_injection_prompt = resolve_custom_injection_prompt(&config.custom_injection_prompt);
    TransformContext {
        reasoning_mapping: config.reasoning_effort.to_mapping(),
        codex_model_mapping: CodexModelMapping {
            opus: config.codex_model_mapping.opus.clone(),
            sonnet: config.codex_model_mapping.sonnet.clone(),
            haiku: config.codex_model_mapping.haiku.clone(),
        },
        anthropic_model_mapping: AnthropicModelMapping {
            opus: config.anthropic_model_mapping.opus.clone(),
            sonnet: config.anthropic_model_mapping.sonnet.clone(),
            haiku: config.anthropic_model_mapping.haiku.clone(),
        },
        openai_model_mapping: OpenAIModelMapping {
            opus: config.openai_model_mapping.opus.clone(),
            sonnet: config.openai_model_mapping.sonnet.clone(),
            haiku: config.openai_model_mapping.haiku.clone(),
        },
        openai_max_tokens_mapping,
        custom_injection_prompt,
        converter,
        codex_model: config.codex_model.clone(),
        gemini_reasoning_effort: config.gemini_reasoning_effort.to_gemini_mapping(),
        enable_codex_tool_schema_compaction: config.enable_codex_tool_schema_compaction,
        enable_codex_fast_mode: config.enable_codex_fast_mode,
        enable_skill_routing_hint: config.enable_skill_routing_hint,
    }
}

fn build_runtime_update(
    config: &ProxyConfig,
    log_tx: Option<broadcast::Sender<String>>,
) -> RuntimeConfigUpdate {
    let (target_url, api_key) = resolve_target_and_api_key(config);
    let (codex_target_url, codex_api_key, codex_converter, image_generation_url, image_generation_api_key) =
        resolve_codex_target_api_key_and_converter(config);
    let load_balancer_runtime = if config.proxy_mode.eq_ignore_ascii_case("load_balancer") {
        build_lb_runtime(config, log_tx)
    } else {
        None
    };

    // Get openai_max_tokens_mapping from selected endpoint
    let selected = selected_endpoint(config);
    let openai_max_tokens_mapping = selected
        .and_then(|ep| ep.openai_max_tokens_mapping.clone())
        .map(|m| m.into())
        .unwrap_or_default();
    let codex_selected = selected_codex_endpoint(config);
    let codex_openai_max_tokens_mapping = codex_selected
        .and_then(|ep| ep.openai_max_tokens_mapping.clone())
        .map(|m| m.into())
        .unwrap_or_default();

    RuntimeConfigUpdate {
        target_url,
        api_key,
        ctx: build_transform_context(config, config.converter.clone(), openai_max_tokens_mapping),
        codex_route: Some(RuntimeRouteUpdate {
            target_url: codex_target_url,
            api_key: codex_api_key,
            ctx: build_transform_context(config, codex_converter, codex_openai_max_tokens_mapping),
            load_balancer_runtime: None,
            image_generation_url,
            image_generation_api_key,
            strip_image_generation_tool: config.codex_config.strip_image_generation_tool,
        }),
        ignore_probe_requests: config.ignore_probe_requests,
        drop_response_metadata: config.drop_response_metadata,
        allow_count_tokens_fallback_estimate: config.allow_count_tokens_fallback_estimate,
        enable_codex_fast_mode: config.enable_codex_fast_mode,
        force_stream_for_codex: config.force_stream_for_codex,
        enable_sse_frame_parser: config.enable_sse_frame_parser,
        enable_stream_heartbeat: config.enable_stream_heartbeat,
        stream_heartbeat_interval_ms: config.stream_heartbeat_interval_ms,
        enable_stream_log_sampling: config.enable_stream_log_sampling,
        stream_log_sample_every_n: config.stream_log_sample_every_n,
        stream_log_max_chars: config.stream_log_max_chars,
        enable_stream_metrics: config.enable_stream_metrics,
        enable_stream_event_metrics: config.enable_stream_event_metrics,
        stream_silence_warn_ms: config.stream_silence_warn_ms,
        stream_silence_error_ms: config.stream_silence_error_ms,
        enable_stall_retry: config.enable_stall_retry,
        stall_timeout_ms: config.stall_timeout_ms,
        stall_retry_max_attempts: config.stall_retry_max_attempts,
        stall_retry_only_heartbeat_phase: config.stall_retry_only_heartbeat_phase,
        enable_empty_completion_retry: config.enable_empty_completion_retry,
        empty_completion_retry_max_attempts: config.empty_completion_retry_max_attempts,
        enable_incomplete_stream_retry: config.enable_incomplete_stream_retry,
        incomplete_stream_retry_max_attempts: config.incomplete_stream_retry_max_attempts,
        enable_sibling_tool_error_retry: config.enable_sibling_tool_error_retry,
        prefer_codex_v1_path: config.prefer_codex_v1_path,
        enable_codex_tool_schema_compaction: config.enable_codex_tool_schema_compaction,
        enable_skill_routing_hint: config.enable_skill_routing_hint,
        enable_stateful_responses_chain: config.enable_stateful_responses_chain,
        load_balancer_runtime,
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EndpointTestResult {
    pub success: bool,
    pub message: String,
    pub response_time_ms: Option<u64>,
    pub http_status: Option<u16>,
    pub model_used: String,
    pub converter: String,
    pub error_category: Option<String>,
}

const TEST_INPUT_MODEL: &str = "claude-sonnet-4-6";
const TEST_PROMPT: &str = "Who are you?";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestUpstreamOperation {
    Messages,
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

fn strip_query(url: String) -> String {
    url.split('?').next().unwrap_or(url.as_str()).to_string()
}

fn build_gemini_test_endpoint(target_url: &str, model: &str) -> String {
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

fn build_codex_test_input_tokens_endpoint(target_url: &str) -> String {
    let clean = strip_query(target_url.to_string());
    if let Some(idx) = clean.rfind("/responses") {
        let mut endpoint = clean;
        endpoint.replace_range(idx..idx + "/responses".len(), "/responses/input_tokens");
        return endpoint;
    }

    let base = clean.trim_end_matches('/');
    format!("{}/responses/input_tokens", base)
}

fn build_codex_test_messages_endpoint(target_url: &str) -> String {
    let endpoint = build_codex_test_input_tokens_endpoint(target_url);
    if let Some(idx) = endpoint.rfind("/responses/input_tokens") {
        let mut normalized = endpoint;
        normalized.replace_range(idx..idx + "/responses/input_tokens".len(), "/responses");
        return normalized;
    }
    endpoint
}

fn build_codex_test_endpoint_with_path_preference(
    target_url: &str,
    operation: TestUpstreamOperation,
    prefer_v1: bool,
) -> String {
    let legacy_endpoint = match operation {
        TestUpstreamOperation::Messages => build_codex_test_messages_endpoint(target_url),
    };
    let desired_suffix = match operation {
        TestUpstreamOperation::Messages => {
            if prefer_v1 {
                "/v1/responses"
            } else {
                "/responses"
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

fn build_anthropic_test_endpoint(target_url: &str) -> String {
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

fn build_openai_test_endpoint(target_url: &str) -> String {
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

fn resolve_test_upstream_url(
    converter: &str,
    target_url: &str,
    model: &str,
    prefer_codex_v1_path: bool,
) -> String {
    if converter.eq_ignore_ascii_case("anthropic") {
        return build_anthropic_test_endpoint(target_url);
    }
    if converter.eq_ignore_ascii_case("gemini") {
        return build_gemini_test_endpoint(target_url, model);
    }
    if converter.eq_ignore_ascii_case("openai") {
        return build_openai_test_endpoint(target_url);
    }
    build_codex_test_endpoint_with_path_preference(
        target_url,
        TestUpstreamOperation::Messages,
        prefer_codex_v1_path,
    )
}

fn should_retry_codex_test_v1_path_with_legacy(status: u16, error_text: &str) -> bool {
    if status == 404 {
        let lower = error_text.to_ascii_lowercase();
        return lower.contains("route ") && lower.contains(" not found")
            || lower.contains("route_not_found")
            || lower.contains("no route")
            || lower.contains("unknown route");
    }

    if status == 400 || status == 422 || status == 405 {
        let lower = error_text.to_ascii_lowercase();
        return lower.contains("unsupported")
            && (lower.contains("path")
                || lower.contains("endpoint")
                || lower.contains("url")
                || lower.contains("/v1/responses"))
            || (status == 405 && lower.contains("method not allowed"));
    }

    false
}

fn describe_test_path(url: &str) -> String {
    let without_query = url.split('?').next().unwrap_or(url);
    if let Some(protocol_idx) = without_query.find("://") {
        let after_scheme = &without_query[protocol_idx + 3..];
        if let Some(path_idx) = after_scheme.find('/') {
            return after_scheme[path_idx..].to_string();
        }
        return "/".to_string();
    }
    without_query.to_string()
}

fn first_non_empty(values: &[&str], fallback: &str) -> String {
    values
        .iter()
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn non_empty_mapping_value(value: Option<&String>) -> &str {
    value.map(|item| item.as_str()).unwrap_or("")
}

fn normalize_gemini_model_value(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("low")
        || trimmed.eq_ignore_ascii_case("medium")
        || trimmed.eq_ignore_ascii_case("high")
        || trimmed.eq_ignore_ascii_case("xhigh")
    {
        ""
    } else {
        trimmed
    }
}

fn build_endpoint_test_context(
    config: &ProxyConfig,
    endpoint: &EndpointOption,
    converter: String,
) -> TransformContext {
    let default_codex_mapping = CodexModelMappingConfig::default();
    let default_reasoning = ReasoningEffortConfig::default();
    let default_gemini_models = default_gemini_model_preset();
    let endpoint_codex_mapping = endpoint.codex_model_mapping.as_ref();
    let endpoint_anthropic_mapping = endpoint.anthropic_model_mapping.as_ref();
    let endpoint_openai_mapping = endpoint.openai_model_mapping.as_ref();
    let endpoint_reasoning = endpoint.reasoning_effort.as_ref();
    let endpoint_gemini_reasoning = endpoint.gemini_reasoning_effort.as_ref();
    let endpoint_gemini_preset = endpoint
        .gemini_model_preset
        .as_ref()
        .and_then(|items| items.iter().find(|item| !item.trim().is_empty()))
        .map(|item| item.as_str())
        .unwrap_or("");
    let config_gemini_preset = config
        .gemini_model_preset
        .iter()
        .find(|item| !item.trim().is_empty())
        .map(|item| item.as_str())
        .unwrap_or("");
    let default_gemini_model = default_gemini_models
        .first()
        .map(|item| item.as_str())
        .unwrap_or("gemini-3-pro-preview");
    let openai_max_tokens_mapping = endpoint
        .openai_max_tokens_mapping
        .clone()
        .map(|mapping| mapping.into())
        .unwrap_or_default();

    let mut ctx = build_transform_context(config, converter, openai_max_tokens_mapping);
    ctx.codex_model = first_non_empty(
        &[
            non_empty_mapping_value(endpoint.codex_model.as_ref()),
            config.codex_model.as_str(),
            default_codex_mapping.sonnet.as_str(),
        ],
        default_codex_mapping.sonnet.as_str(),
    );
    ctx.codex_model_mapping = CodexModelMapping {
        opus: first_non_empty(
            &[
                non_empty_mapping_value(endpoint_codex_mapping.map(|mapping| &mapping.opus)),
                config.codex_model_mapping.opus.as_str(),
                default_codex_mapping.opus.as_str(),
            ],
            default_codex_mapping.opus.as_str(),
        ),
        sonnet: first_non_empty(
            &[
                non_empty_mapping_value(endpoint_codex_mapping.map(|mapping| &mapping.sonnet)),
                config.codex_model_mapping.sonnet.as_str(),
                default_codex_mapping.sonnet.as_str(),
            ],
            default_codex_mapping.sonnet.as_str(),
        ),
        haiku: first_non_empty(
            &[
                non_empty_mapping_value(endpoint_codex_mapping.map(|mapping| &mapping.haiku)),
                config.codex_model_mapping.haiku.as_str(),
                default_codex_mapping.haiku.as_str(),
            ],
            default_codex_mapping.haiku.as_str(),
        ),
    };
    ctx.reasoning_mapping = ReasoningEffortConfig {
        opus: first_non_empty(
            &[
                non_empty_mapping_value(endpoint_reasoning.map(|mapping| &mapping.opus)),
                config.reasoning_effort.opus.as_str(),
                default_reasoning.opus.as_str(),
            ],
            default_reasoning.opus.as_str(),
        ),
        sonnet: first_non_empty(
            &[
                non_empty_mapping_value(endpoint_reasoning.map(|mapping| &mapping.sonnet)),
                config.reasoning_effort.sonnet.as_str(),
                default_reasoning.sonnet.as_str(),
            ],
            default_reasoning.sonnet.as_str(),
        ),
        haiku: first_non_empty(
            &[
                non_empty_mapping_value(endpoint_reasoning.map(|mapping| &mapping.haiku)),
                config.reasoning_effort.haiku.as_str(),
                default_reasoning.haiku.as_str(),
            ],
            default_reasoning.haiku.as_str(),
        ),
    }
    .to_mapping();
    ctx.anthropic_model_mapping = AnthropicModelMapping {
        opus: first_non_empty(
            &[
                non_empty_mapping_value(endpoint_anthropic_mapping.map(|mapping| &mapping.opus)),
                config.anthropic_model_mapping.opus.as_str(),
            ],
            "",
        ),
        sonnet: first_non_empty(
            &[
                non_empty_mapping_value(endpoint_anthropic_mapping.map(|mapping| &mapping.sonnet)),
                config.anthropic_model_mapping.sonnet.as_str(),
            ],
            "",
        ),
        haiku: first_non_empty(
            &[
                non_empty_mapping_value(endpoint_anthropic_mapping.map(|mapping| &mapping.haiku)),
                config.anthropic_model_mapping.haiku.as_str(),
            ],
            "",
        ),
    };
    ctx.openai_model_mapping = OpenAIModelMapping {
        opus: first_non_empty(
            &[
                non_empty_mapping_value(endpoint_openai_mapping.map(|mapping| &mapping.opus)),
                config.openai_model_mapping.opus.as_str(),
            ],
            "",
        ),
        sonnet: first_non_empty(
            &[
                non_empty_mapping_value(endpoint_openai_mapping.map(|mapping| &mapping.sonnet)),
                config.openai_model_mapping.sonnet.as_str(),
            ],
            "",
        ),
        haiku: first_non_empty(
            &[
                non_empty_mapping_value(endpoint_openai_mapping.map(|mapping| &mapping.haiku)),
                config.openai_model_mapping.haiku.as_str(),
            ],
            "",
        ),
    };
    ctx.gemini_reasoning_effort = ReasoningEffortConfig {
        opus: first_non_empty(
            &[
                normalize_gemini_model_value(non_empty_mapping_value(
                    endpoint_gemini_reasoning.map(|mapping| &mapping.opus),
                )),
                normalize_gemini_model_value(config.gemini_reasoning_effort.opus.as_str()),
                endpoint_gemini_preset,
                config_gemini_preset,
                default_gemini_model,
            ],
            default_gemini_model,
        ),
        sonnet: first_non_empty(
            &[
                normalize_gemini_model_value(non_empty_mapping_value(
                    endpoint_gemini_reasoning.map(|mapping| &mapping.sonnet),
                )),
                normalize_gemini_model_value(config.gemini_reasoning_effort.sonnet.as_str()),
                endpoint_gemini_preset,
                config_gemini_preset,
                default_gemini_model,
            ],
            default_gemini_model,
        ),
        haiku: first_non_empty(
            &[
                normalize_gemini_model_value(non_empty_mapping_value(
                    endpoint_gemini_reasoning.map(|mapping| &mapping.haiku),
                )),
                normalize_gemini_model_value(config.gemini_reasoning_effort.haiku.as_str()),
                endpoint_gemini_preset,
                config_gemini_preset,
                default_gemini_model,
            ],
            default_gemini_model,
        ),
    }
    .to_gemini_mapping();
    ctx
}

fn resolve_test_model_for_sonnet(
    converter: &str,
    ctx: &TransformContext,
    test_model_id: &str,
) -> String {
    if converter.eq_ignore_ascii_case("anthropic") {
        let mapped = ctx.anthropic_model_mapping.sonnet.trim();
        return if mapped.is_empty() {
            TEST_INPUT_MODEL.to_string()
        } else {
            mapped.to_string()
        };
    }

    if converter.eq_ignore_ascii_case("openai") {
        let mapped = ctx.openai_model_mapping.sonnet.trim();
        return if mapped.is_empty() {
            TEST_INPUT_MODEL.to_string()
        } else {
            mapped.to_string()
        };
    }

    if converter.eq_ignore_ascii_case("gemini") {
        return ctx.gemini_reasoning_effort.sonnet.clone();
    }

    let trimmed = test_model_id.trim();
    if trimmed.is_empty() {
        default_test_model_id()
    } else {
        trimmed.to_string()
    }
}

fn build_endpoint_test_request() -> AnthropicRequest {
    AnthropicRequest {
        model: Some(TEST_INPUT_MODEL.to_string()),
        messages: vec![Message {
            role: "user".to_string(),
            content: Some(MessageContent::Text(TEST_PROMPT.to_string())),
        }],
        system: None,
        tools: None,
        metadata: None,
        tool_choice: None,
        thinking: None,
        stream: true,
        max_tokens: Some(16),
        temperature: None,
        top_p: None,
        top_k: None,
        stop_sequences: None,
    }
}

fn truncate_error_body(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.chars().count() <= 500 {
        trimmed.to_string()
    } else {
        format!("{}...", trimmed.chars().take(500).collect::<String>())
    }
}

fn detect_error_category(http_status: Option<u16>, message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    if matches!(http_status, Some(401) | Some(403))
        || lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("invalid_api_key")
        || lower.contains("forbidden")
    {
        return "auth".to_string();
    }
    if http_status == Some(429)
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
    {
        return "rateLimited".to_string();
    }
    if lower.contains("quota") || lower.contains("insufficient") || lower.contains("exceeded") {
        return "quotaExceeded".to_string();
    }
    if lower.contains("model")
        && (lower.contains("not found")
            || lower.contains("not_found")
            || lower.contains("does not exist")
            || lower.contains("unsupported"))
    {
        return "modelNotFound".to_string();
    }
    if http_status.map(|status| status >= 500).unwrap_or(false) {
        return "server".to_string();
    }
    if lower.contains("connect")
        || lower.contains("dns")
        || lower.contains("network")
        || lower.contains("timed out")
        || lower.contains("timeout")
    {
        return "network".to_string();
    }
    "http".to_string()
}

fn endpoint_test_failure(
    message: String,
    response_time_ms: Option<u64>,
    http_status: Option<u16>,
    model_used: String,
    converter: String,
    error_category: Option<String>,
) -> EndpointTestResult {
    EndpointTestResult {
        success: false,
        message,
        response_time_ms,
        http_status,
        model_used,
        converter,
        error_category,
    }
}

fn build_test_failure_message(
    status_code: u16,
    reason: &str,
    body_text: &str,
    test_url: &str,
) -> String {
    let body_summary = truncate_error_body(body_text);
    let path = describe_test_path(test_url);
    let prefix = if status_code == 405 {
        format!("HTTP {status_code} {reason}: 目标地址存在，但不接受当前测试路径/方法（{path}）")
    } else {
        format!("HTTP {status_code} {reason}: 测试路径 {path}")
    };
    if body_summary.is_empty() {
        prefix
    } else {
        format!("{prefix}: {body_summary}")
    }
}

async fn wait_for_first_response_chunk(response: reqwest::Response) -> Result<bool, String> {
    let mut stream = response.bytes_stream();
    for _ in 0..8 {
        match tokio::time::timeout(Duration::from_secs(45), stream.next()).await {
            Ok(Some(Ok(bytes))) => {
                if !bytes.is_empty() {
                    return Ok(true);
                }
            }
            Ok(Some(Err(error))) => return Err(format!("读取响应失败: {error}")),
            Ok(None) => return Ok(false),
            Err(_) => return Err("等待模型响应超时".to_string()),
        }
    }
    Ok(false)
}

enum EndpointTestAttempt {
    Success {
        response_time_ms: u64,
        http_status: u16,
    },
    HttpFailure {
        message: String,
        response_time_ms: u64,
        http_status: u16,
        body_text: String,
    },
    TransportFailure {
        message: String,
        response_time_ms: u64,
    },
    EmptyResponse {
        message: String,
        response_time_ms: u64,
        http_status: u16,
    },
}

async fn run_endpoint_test_attempt(
    client: &reqwest::Client,
    backend: &Arc<dyn TransformBackend>,
    target_url: &str,
    api_key: &str,
    body: &serde_json::Value,
    session_id: &str,
) -> EndpointTestAttempt {
    let started_at = Instant::now();
    let response = match backend
        .build_upstream_request(client, target_url, api_key, body, session_id, "2023-06-01")
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            let elapsed = started_at.elapsed().as_millis() as u64;
            let message = if error.is_timeout() {
                "请求超时".to_string()
            } else if error.is_connect() {
                format!("网络连接失败: {error}")
            } else {
                format!("请求失败: {error}")
            };
            return EndpointTestAttempt::TransportFailure {
                message,
                response_time_ms: elapsed,
            };
        }
    };

    let status = response.status();
    let status_code = status.as_u16();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();
        let reason = status.canonical_reason().unwrap_or("Upstream error");
        let message = build_test_failure_message(status_code, reason, &body_text, target_url);
        return EndpointTestAttempt::HttpFailure {
            message,
            response_time_ms: started_at.elapsed().as_millis() as u64,
            http_status: status_code,
            body_text,
        };
    }

    match wait_for_first_response_chunk(response).await {
        Ok(true) => EndpointTestAttempt::Success {
            response_time_ms: started_at.elapsed().as_millis() as u64,
            http_status: status_code,
        },
        Ok(false) => EndpointTestAttempt::EmptyResponse {
            message: format!(
                "上游连接成功，但未收到响应数据（测试路径 {}）",
                describe_test_path(target_url)
            ),
            response_time_ms: started_at.elapsed().as_millis() as u64,
            http_status: status_code,
        },
        Err(message) => EndpointTestAttempt::EmptyResponse {
            message: format!("{}（测试路径 {}）", message, describe_test_path(target_url)),
            response_time_ms: started_at.elapsed().as_millis() as u64,
            http_status: status_code,
        },
    }
}

#[tauri::command]
pub async fn test_endpoint_model(
    app: AppHandle,
    config: ProxyConfig,
    endpoint_id: String,
    client_mode: Option<String>,
) -> Result<EndpointTestResult, String> {
    let is_codex_mode = client_mode
        .as_deref()
        .map(|mode| mode.eq_ignore_ascii_case("codex"))
        .unwrap_or(false);
    let endpoints = if is_codex_mode {
        &config.codex_config.endpoint_options
    } else {
        &config.endpoint_options
    };
    let endpoint = endpoints
        .iter()
        .find(|item| item.id == endpoint_id)
        .ok_or_else(|| "未找到目标地址配置".to_string())?;
    let converter = if is_codex_mode {
        default_converter()
    } else {
        endpoint
            .converter
            .clone()
            .unwrap_or_else(|| config.converter.clone())
    };
    let fallback_api_key = if is_codex_mode {
        config.codex_config.api_key.as_str()
    } else {
        config.api_key.as_str()
    };
    let api_key = if endpoint.api_key.trim().is_empty() {
        fallback_api_key
    } else {
        endpoint.api_key.as_str()
    };
    let ctx = build_endpoint_test_context(&config, endpoint, converter.clone());
    let model_used = resolve_test_model_for_sonnet(&converter, &ctx, &config.test_model_id);
    let backend = build_backend_by_converter(&converter);
    let test_request = build_endpoint_test_request();
    let (body, session_id) =
        backend.transform_request(&test_request, None, &ctx, true, Some(model_used.clone()));
    let mut test_url = resolve_test_upstream_url(
        &converter,
        &endpoint.url,
        &model_used,
        config.prefer_codex_v1_path,
    );

    let _ = app.emit(
        "proxy-log",
        format!(
            "[Test] Testing endpoint={} converter={} model={} path={}",
            endpoint.alias,
            converter,
            model_used,
            describe_test_path(&test_url)
        ),
    );

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(|error| error.to_string())?;
    let mut attempt =
        run_endpoint_test_attempt(&client, &backend, &test_url, api_key, &body, &session_id).await;

    if converter.eq_ignore_ascii_case("codex") {
        if let EndpointTestAttempt::HttpFailure {
            http_status,
            body_text,
            ..
        } = &attempt
        {
            if config.prefer_codex_v1_path
                && should_retry_codex_test_v1_path_with_legacy(*http_status, body_text)
            {
                let fallback_url =
                    resolve_test_upstream_url(&converter, &endpoint.url, &model_used, false);
                let _ = app.emit(
                    "proxy-log",
                    format!(
                        "[Test] Codex v1 path unsupported, retrying path={}",
                        describe_test_path(&fallback_url)
                    ),
                );
                test_url = fallback_url;
                attempt = run_endpoint_test_attempt(
                    &client,
                    &backend,
                    &test_url,
                    api_key,
                    &body,
                    &session_id,
                )
                .await;
            }
        }
    }

    match attempt {
        EndpointTestAttempt::TransportFailure {
            message,
            response_time_ms,
        } => {
            let category = detect_error_category(None, &message);
            let _ = app.emit("proxy-log", format!("[Test][Error] {message}"));
            Ok(endpoint_test_failure(
                message,
                Some(response_time_ms),
                None,
                model_used,
                converter,
                Some(category),
            ))
        }
        EndpointTestAttempt::HttpFailure {
            message,
            response_time_ms,
            http_status,
            ..
        } => {
            let category = detect_error_category(Some(http_status), &message);
            let _ = app.emit("proxy-log", format!("[Test][Error] {message}"));
            Ok(endpoint_test_failure(
                message,
                Some(response_time_ms),
                Some(http_status),
                model_used,
                converter,
                Some(category),
            ))
        }
        EndpointTestAttempt::Success {
            response_time_ms,
            http_status,
        } => {
            let message = "测试通过，已收到上游响应".to_string();
            let _ = app.emit(
                "proxy-log",
                format!(
                    "[Test] {message} ({}ms path={})",
                    response_time_ms,
                    describe_test_path(&test_url)
                ),
            );
            Ok(EndpointTestResult {
                success: true,
                message,
                response_time_ms: Some(response_time_ms),
                http_status: Some(http_status),
                model_used,
                converter,
                error_category: None,
            })
        }
        EndpointTestAttempt::EmptyResponse {
            message,
            response_time_ms,
            http_status,
        } => {
            let _ = app.emit("proxy-log", format!("[Test][Error] {message}"));
            Ok(endpoint_test_failure(
                message,
                Some(response_time_ms),
                Some(http_status),
                model_used,
                converter,
                Some("emptyResponse".to_string()),
            ))
        }
    }
}

pub struct ProxyManager {
    running: bool,
    shutdown_tx: Option<broadcast::Sender<()>>,
    log_tx: Option<broadcast::Sender<String>>,
    server_handle: Option<tokio::task::JoinHandle<()>>,
    runtime_handle: Option<ProxyRuntimeHandle>,
    current_port: Option<u16>,
}

impl Default for ProxyManager {
    fn default() -> Self {
        Self {
            running: false,
            shutdown_tx: None,
            log_tx: None,
            server_handle: None,
            runtime_handle: None,
            current_port: None,
        }
    }
}

impl ProxyManager {
    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn set_running(&mut self, running: bool) {
        self.running = running;
    }

    pub fn set_shutdown_tx(&mut self, tx: broadcast::Sender<()>) {
        self.shutdown_tx = Some(tx);
    }

    pub fn set_runtime_handle(&mut self, handle: ProxyRuntimeHandle) {
        self.runtime_handle = Some(handle);
    }

    pub fn runtime_handle(&self) -> Option<ProxyRuntimeHandle> {
        self.runtime_handle.clone()
    }

    pub fn current_port(&self) -> Option<u16> {
        self.current_port
    }

    pub fn set_current_port(&mut self, port: u16) {
        self.current_port = Some(port);
    }

    pub fn stop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.server_handle.take() {
            handle.abort();
        }
        self.running = false;
        self.log_tx = None;
        self.runtime_handle = None;
        self.current_port = None;
    }
}

fn get_config_path() -> Result<std::path::PathBuf, String> {
    dirs::config_dir()
        .map(|p| p.join("com.codex.proxy").join("proxy-config.json"))
        .ok_or_else(|| "Cannot find config directory".to_string())
}

#[tauri::command]
pub fn load_config() -> Result<Option<ProxyConfig>, String> {
    let path = get_config_path()?;
    if path.exists() {
        let content = fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let config: ProxyConfig = serde_json::from_str(&content).map_err(|e| e.to_string())?;
        Ok(Some(config))
    } else {
        Ok(None)
    }
}

#[tauri::command]
pub fn save_config(config: ProxyConfig) -> Result<(), String> {
    let path = get_config_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let content = serde_json::to_string_pretty(&config).map_err(|e| e.to_string())?;
    fs::write(&path, content).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_lang(lang: String) -> Result<(), String> {
    let path = get_config_path()?;
    let mut config = if path.exists() {
        let content = fs::read_to_string(&path).map_err(|e| e.to_string())?;
        serde_json::from_str(&content).unwrap_or_else(|_| default_proxy_config())
    } else {
        default_proxy_config()
    };
    config.lang = lang;
    save_config(config)
}

#[tauri::command]
pub fn check_port(port: u16) -> bool {
    check_port_for_bind(port, false)
}

fn check_port_for_bind(port: u16, allow_external_access: bool) -> bool {
    let bind_host = if allow_external_access {
        "0.0.0.0"
    } else {
        "127.0.0.1"
    };
    TcpListener::bind((bind_host, port)).is_err()
}

#[tauri::command]
pub async fn kill_port(port: u16) -> Result<(), String> {
    let command = if cfg!(target_os = "windows") {
        format!(
            "for /f \"tokens=5\" %a in ('netstat -aon ^| findstr :{port}') do taskkill /f /pid %a"
        )
    } else {
        format!("lsof -i :{port} -t | xargs kill -9 2>/dev/null || true")
    };

    if cfg!(target_os = "windows") {
        Command::new("cmd")
            .args(["/c", &command])
            .output()
            .map_err(|e| e.to_string())?;
    } else {
        Command::new("sh")
            .args(["-c", &command])
            .output()
            .map_err(|e| e.to_string())?;
    }

    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
    Ok(())
}

#[tauri::command]
pub async fn start_proxy(app: AppHandle, config: ProxyConfig) -> Result<(), String> {
    // Save config
    save_config(config.clone())?;

    // Check port
    if !config.force && check_port_for_bind(config.port, config.allow_external_access) {
        app.emit("port-in-use", config.port)
            .map_err(|e| e.to_string())?;
        return Ok(());
    }

    if config.force {
        app.emit(
            "proxy-log",
            format!("[System] Stopping process on port {}...", config.port),
        )
        .map_err(|e| e.to_string())?;
        kill_port(config.port).await?;
    }

    // Get state
    let state = app.state::<crate::AppState>();
    let mut manager = state.proxy_manager.lock().await;

    if manager.is_running() {
        return Err("Proxy is already running".to_string());
    }

    start_proxy_with_manager(&app, config, &mut manager).await
}

async fn start_proxy_with_manager(
    app: &AppHandle,
    config: ProxyConfig,
    manager: &mut ProxyManager,
) -> Result<(), String> {
    app.emit(
        "proxy-log",
        format!("[System] Starting proxy on port {}...", config.port),
    )
    .map_err(|e| e.to_string())?;
    app.emit(
        "proxy-log",
        format!(
            "[System] Bind mode: {}",
            if config.allow_external_access {
                "external (0.0.0.0)"
            } else {
                "local only (127.0.0.1)"
            }
        ),
    )
    .map_err(|e| e.to_string())?;
    let (resolved_target_url, api_key) = resolve_target_and_api_key(&config);
    let (resolved_codex_target_url, codex_api_key, codex_converter, image_generation_url, image_generation_api_key) =
        resolve_codex_target_api_key_and_converter(&config);

    app.emit(
        "proxy-log",
        format!("[System] Target: {}", resolved_target_url),
    )
    .map_err(|e| e.to_string())?;
    app.emit(
        "proxy-log",
        format!("[System] Codex Target: {}", resolved_codex_target_url),
    )
    .map_err(|e| e.to_string())?;
    app.emit(
        "proxy-log",
        format!("[System] Codex Image Generation URL: [{}] api_key={}", image_generation_url, image_generation_api_key.as_deref().unwrap_or("(none)")),
    )
    .map_err(|e| e.to_string())?;
    let custom_injection_prompt = resolve_custom_injection_prompt(&config.custom_injection_prompt);

    // 创建日志通道（容量 2048 减少高频场景下的 lag）
    let (log_tx, mut log_rx) = broadcast::channel::<String>(2048);
    manager.log_tx = Some(log_tx.clone());

    let server = ProxyServer::new(config.port, resolved_target_url.clone(), api_key)
        .with_reasoning_mapping(config.reasoning_effort.to_mapping())
        .with_custom_injection_prompt(custom_injection_prompt)
        .with_converter(config.converter.clone())
        .with_codex_model(config.codex_model.clone())
        .with_codex_model_mapping(CodexModelMapping {
            opus: config.codex_model_mapping.opus.clone(),
            sonnet: config.codex_model_mapping.sonnet.clone(),
            haiku: config.codex_model_mapping.haiku.clone(),
        })
        .with_anthropic_model_mapping(AnthropicModelMapping {
            opus: config.anthropic_model_mapping.opus.clone(),
            sonnet: config.anthropic_model_mapping.sonnet.clone(),
            haiku: config.anthropic_model_mapping.haiku.clone(),
        })
        .with_openai_model_mapping(OpenAIModelMapping {
            opus: config.openai_model_mapping.opus.clone(),
            sonnet: config.openai_model_mapping.sonnet.clone(),
            haiku: config.openai_model_mapping.haiku.clone(),
        })
        .with_gemini_reasoning_effort(config.gemini_reasoning_effort.to_gemini_mapping())
        .with_ignore_probe_requests(config.ignore_probe_requests)
        .with_drop_response_metadata(config.drop_response_metadata)
        .with_allow_count_tokens_fallback_estimate(config.allow_count_tokens_fallback_estimate)
        .with_enable_codex_fast_mode(config.enable_codex_fast_mode)
        .with_force_stream_for_codex(config.force_stream_for_codex)
        .with_enable_sse_frame_parser(config.enable_sse_frame_parser)
        .with_enable_stream_heartbeat(config.enable_stream_heartbeat)
        .with_stream_heartbeat_interval_ms(config.stream_heartbeat_interval_ms)
        .with_enable_stream_log_sampling(config.enable_stream_log_sampling)
        .with_stream_log_sample_every_n(config.stream_log_sample_every_n)
        .with_stream_log_max_chars(config.stream_log_max_chars)
        .with_enable_stream_metrics(config.enable_stream_metrics)
        .with_enable_stream_event_metrics(config.enable_stream_event_metrics)
        .with_stream_silence_warn_ms(config.stream_silence_warn_ms)
        .with_stream_silence_error_ms(config.stream_silence_error_ms)
        .with_enable_stall_retry(config.enable_stall_retry)
        .with_stall_timeout_ms(config.stall_timeout_ms)
        .with_stall_retry_max_attempts(config.stall_retry_max_attempts)
        .with_stall_retry_only_heartbeat_phase(config.stall_retry_only_heartbeat_phase)
        .with_enable_empty_completion_retry(config.enable_empty_completion_retry)
        .with_empty_completion_retry_max_attempts(config.empty_completion_retry_max_attempts)
        .with_enable_incomplete_stream_retry(config.enable_incomplete_stream_retry)
        .with_incomplete_stream_retry_max_attempts(config.incomplete_stream_retry_max_attempts)
        .with_enable_sibling_tool_error_retry(config.enable_sibling_tool_error_retry)
        .with_prefer_codex_v1_path(config.prefer_codex_v1_path)
        .with_enable_codex_tool_schema_compaction(config.enable_codex_tool_schema_compaction)
        .with_enable_skill_routing_hint(config.enable_skill_routing_hint)
        .with_enable_stateful_responses_chain(config.enable_stateful_responses_chain)
        .with_codex_route(resolved_codex_target_url, codex_api_key, codex_converter, image_generation_url, image_generation_api_key, config.codex_config.strip_image_generation_tool)
        .with_allow_external_access(config.allow_external_access)
        .with_max_concurrency(config.max_concurrency);

    let server = if config.proxy_mode.eq_ignore_ascii_case("load_balancer") {
        if let Some(runtime) = build_lb_runtime(&config, Some(log_tx.clone())) {
            app.emit("proxy-log", "[System] Load balancer mode enabled")
                .map_err(|e| e.to_string())?;
            server.with_load_balancer_runtime(runtime)
        } else {
            app.emit(
                "proxy-log",
                "[Warning] Load balancer config incomplete, fallback to single mode",
            )
            .map_err(|e| e.to_string())?;
            server
        }
    } else {
        server
    };

    // 启动日志转发（Lagged 时跳过丢失的消息继续接收，不退出）
    let app_clone = app.clone();
    tokio::spawn(async move {
        loop {
            match log_rx.recv().await {
                Ok(msg) => {
                    let _ = app_clone.emit("proxy-log", msg);
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    let lag_msg = format!("[Warning] Log receiver lagged, skipped {} messages", n);
                    let _ = app_clone.emit("proxy-log", lag_msg);
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // 启动代理服务器
    let app_clone = app.clone();
    match server.start(log_tx).await {
        Ok((shutdown_tx, server_handle, runtime_handle)) => {
            manager.set_shutdown_tx(shutdown_tx);
            manager.server_handle = Some(server_handle);
            manager.set_runtime_handle(runtime_handle);
            manager.set_current_port(config.port);
            manager.set_running(true);
            app.emit("proxy-status", "running")
                .map_err(|e| e.to_string())?;
        }
        Err(e) => {
            manager.set_running(false);
            let _ = app_clone.emit("proxy-log", format!("[Error] Server error: {}", e));
            let _ = app_clone.emit("proxy-status", "stopped");
            return Err(e.to_string());
        }
    }

    Ok(())
}

#[tauri::command]
pub async fn apply_proxy_config(app: AppHandle, config: ProxyConfig) -> Result<(), String> {
    save_config(config.clone())?;

    let state = app.state::<crate::AppState>();
    let manager = state.proxy_manager.lock().await;

    if !manager.is_running() {
        app.emit("proxy-log", "[System] Proxy not running, config saved only")
            .map_err(|e| e.to_string())?;
        return Ok(());
    }

    if manager.current_port() != Some(config.port) {
        app.emit(
            "proxy-log",
            format!(
                "[Warning] Port change {} -> {} requires restart, hot apply skipped",
                manager.current_port().unwrap_or(config.port),
                config.port
            ),
        )
        .map_err(|e| e.to_string())?;
        return Ok(());
    }

    let Some(runtime_handle) = manager.runtime_handle() else {
        return Err("Proxy runtime handle missing".to_string());
    };
    let update = build_runtime_update(&config, manager.log_tx.clone());
    if config.proxy_mode.eq_ignore_ascii_case("load_balancer")
        && update.load_balancer_runtime.is_none()
    {
        app.emit(
            "proxy-log",
            "[Warning] Load balancer config incomplete, hot fallback to single mode",
        )
        .map_err(|e| e.to_string())?;
    }
    runtime_handle.apply_update(update);

    app.emit(
        "proxy-log",
        "[System] Runtime config hot-updated (no restart)",
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn restart_proxy(app: AppHandle, config: ProxyConfig) -> Result<(), String> {
    save_config(config.clone())?;

    let state = app.state::<crate::AppState>();
    let mut manager = state.proxy_manager.lock().await;

    if manager.is_running() {
        app.emit(
            "proxy-log",
            "[System] Applying config changes and restarting proxy...",
        )
        .map_err(|e| e.to_string())?;
        manager.stop();
    }

    if !config.force && check_port_for_bind(config.port, config.allow_external_access) {
        app.emit("port-in-use", config.port)
            .map_err(|e| e.to_string())?;
        app.emit("proxy-status", "stopped")
            .map_err(|e| e.to_string())?;
        return Ok(());
    }

    if config.force {
        app.emit(
            "proxy-log",
            format!("[System] Stopping process on port {}...", config.port),
        )
        .map_err(|e| e.to_string())?;
        kill_port(config.port).await?;
    }

    start_proxy_with_manager(&app, config, &mut manager).await
}

#[tauri::command]
pub async fn stop_proxy(app: AppHandle) -> Result<(), String> {
    let state = app.state::<crate::AppState>();
    let mut manager = state.proxy_manager.lock().await;

    manager.stop();

    app.emit("proxy-status", "stopped")
        .map_err(|e| e.to_string())?;
    app.emit("proxy-log", "[System] Proxy stopped")
        .map_err(|e| e.to_string())?;

    Ok(())
}

#[tauri::command]
pub fn export_config() -> Result<String, String> {
    let path = get_config_path()?;
    if path.exists() {
        let content = fs::read_to_string(&path).map_err(|e| format!("读取配置文件失败: {}", e))?;
        let config: ProxyConfig =
            serde_json::from_str(&content).map_err(|e| format!("解析配置文件失败: {}", e))?;
        serde_json::to_string_pretty(&config).map_err(|e| format!("序列化配置失败: {}", e))
    } else {
        let default_config = default_proxy_config();
        serde_json::to_string_pretty(&default_config)
            .map_err(|e| format!("序列化默认配置失败: {}", e))
    }
}

#[tauri::command]
pub fn import_config(config_json: String) -> Result<(), String> {
    let config: ProxyConfig =
        serde_json::from_str(&config_json).map_err(|e| format!("JSON 格式无效: {}", e))?;

    if config.endpoint_options.is_empty() {
        return Err("配置无效: endpoint_options 不能为空".to_string());
    }
    if config.codex_config.endpoint_options.is_empty() {
        return Err("配置无效: codexConfig.endpointOptions 不能为空".to_string());
    }

    let path = get_config_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {}", e))?;
    }

    let content =
        serde_json::to_string_pretty(&config).map_err(|e| format!("序列化配置失败: {}", e))?;
    fs::write(&path, content).map_err(|e| format!("写入配置文件失败: {}", e))
}

/// 获取 Claude Code 配置文件路径：~/.claude/settings.json
fn get_claude_settings_path() -> Result<std::path::PathBuf, String> {
    dirs::home_dir()
        .map(|p| p.join(".claude").join("settings.json"))
        .ok_or_else(|| "无法定位用户主目录".to_string())
}

/// 获取 Codex CLI 配置文件路径：~/.codex/config.toml
fn get_codex_config_path() -> Result<std::path::PathBuf, String> {
    dirs::home_dir()
        .map(|p| p.join(".codex").join("config.toml"))
        .ok_or_else(|| "无法定位用户主目录".to_string())
}

/// 一键写入 Claude Code 配置（merge，不覆盖用户已有的其他字段）
#[tauri::command]
pub fn apply_claude_config(port: u16, auth_token: String) -> Result<String, String> {
    let path = get_claude_settings_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {}", e))?;
    }

    // 读取现有配置（不存在则空对象）
    let mut root: serde_json::Value = if path.exists() {
        let content = fs::read_to_string(&path).map_err(|e| format!("读取配置失败: {}", e))?;
        serde_json::from_str(&content).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };

    // 确保是对象
    if !root.is_object() {
        root = serde_json::json!({});
    }
    let obj = root.as_object_mut().ok_or_else(|| "配置根不是对象".to_string())?;

    // 合并 env 字段
    let env_entry = obj
        .entry("env".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !env_entry.is_object() {
        *env_entry = serde_json::json!({});
    }
    let env_obj = env_entry
        .as_object_mut()
        .ok_or_else(|| "env 字段不是对象".to_string())?;
    env_obj.insert(
        "ANTHROPIC_BASE_URL".to_string(),
        serde_json::json!(format!("http://localhost:{}", port)),
    );
    env_obj.insert(
        "ANTHROPIC_AUTH_TOKEN".to_string(),
        serde_json::json!(auth_token),
    );

    // forceLoginMethod
    obj.insert(
        "forceLoginMethod".to_string(),
        serde_json::json!("claudeai"),
    );

    let content =
        serde_json::to_string_pretty(&root).map_err(|e| format!("序列化配置失败: {}", e))?;
    fs::write(&path, content).map_err(|e| format!("写入配置文件失败: {}", e))?;
    Ok(path.to_string_lossy().to_string())
}

/// 一键写入 Codex CLI 配置（merge，不覆盖用户已有的其他字段）
#[tauri::command]
pub fn apply_codex_config(port: u16) -> Result<String, String> {
    let path = get_codex_config_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {}", e))?;
    }

    // 读取现有 TOML（不存在则空表）
    let mut doc: toml::Table = if path.exists() {
        let content = fs::read_to_string(&path).map_err(|e| format!("读取配置失败: {}", e))?;
        toml::from_str(&content).unwrap_or_default()
    } else {
        toml::Table::new()
    };

    // model_provider = "codex-proxy"
    doc.insert(
        "model_provider".to_string(),
        toml::Value::String("codex-proxy".to_string()),
    );

    // [model_providers.codex-proxy]
    let provider_name = "codex-proxy".to_string();
    let mut provider_table = toml::Table::new();
    provider_table.insert(
        "name".to_string(),
        toml::Value::String("Codex Proxy".to_string()),
    );
    provider_table.insert(
        "base_url".to_string(),
        toml::Value::String(format!("http://localhost:{}/codex/v1", port)),
    );
    provider_table.insert(
        "env_key".to_string(),
        toml::Value::String("OPENAI_API_KEY".to_string()),
    );
    provider_table.insert(
        "wire_api".to_string(),
        toml::Value::String("responses".to_string()),
    );

    // 合并到 model_providers 表（保留已有的其他 provider）
    let model_providers_entry = doc
        .entry("model_providers".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if !model_providers_entry.is_table() {
        *model_providers_entry = toml::Value::Table(toml::Table::new());
    }
    if let Some(providers) = model_providers_entry.as_table_mut() {
        providers.insert(provider_name, toml::Value::Table(provider_table));
    }

    let content = toml::to_string_pretty(&doc).map_err(|e| format!("序列化配置失败: {}", e))?;
    fs::write(&path, content).map_err(|e| format!("写入配置文件失败: {}", e))?;
    Ok(path.to_string_lossy().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn custom_injection_prompt_uses_default_when_field_missing() {
        let config: ProxyConfig = serde_json::from_value(json!({
            "port": 8889,
            "targetUrl": "http://127.0.0.1:3000",
            "apiKey": "test-key"
        }))
        .expect("config should deserialize");

        assert_eq!(
            config.custom_injection_prompt,
            DEFAULT_CUSTOM_INJECTION_PROMPT
        );
        assert!(
            config.enable_codex_fast_mode,
            "missing config field should default Codex fast mode to enabled"
        );
        assert_eq!(config.test_model_id, "gpt-5.6-terra");
    }

    #[test]
    fn codex_endpoint_test_uses_configured_model_and_falls_back_for_blank_value() {
        let config = default_proxy_config();
        let endpoint = selected_endpoint(&config).expect("default endpoint");
        let ctx = build_endpoint_test_context(&config, endpoint, "codex".to_string());

        assert_eq!(
            resolve_test_model_for_sonnet("codex", &ctx, "custom-test-model"),
            "custom-test-model"
        );
        assert_eq!(
            resolve_test_model_for_sonnet("codex", &ctx, "  "),
            "gpt-5.6-terra"
        );
    }

    #[test]
    fn custom_test_model_does_not_override_non_codex_provider_models() {
        let mut config = default_proxy_config();
        config.anthropic_model_mapping.sonnet = "claude-test-model".to_string();
        config.openai_model_mapping.sonnet = "openai-test-model".to_string();
        config.gemini_reasoning_effort.sonnet = "gemini-test-model".to_string();
        let endpoint = selected_endpoint(&config).expect("default endpoint");

        let anthropic_ctx =
            build_endpoint_test_context(&config, endpoint, "anthropic".to_string());
        assert_eq!(
            resolve_test_model_for_sonnet(
                "anthropic",
                &anthropic_ctx,
                "custom-codex-test-model"
            ),
            "claude-test-model"
        );

        let openai_ctx = build_endpoint_test_context(&config, endpoint, "openai".to_string());
        assert_eq!(
            resolve_test_model_for_sonnet("openai", &openai_ctx, "custom-codex-test-model"),
            "openai-test-model"
        );

        let gemini_ctx = build_endpoint_test_context(&config, endpoint, "gemini".to_string());
        assert_eq!(
            resolve_test_model_for_sonnet("gemini", &gemini_ctx, "custom-codex-test-model"),
            "gemini-test-model"
        );
    }

    #[test]
    fn custom_test_model_round_trips_through_config_json() {
        let mut config = default_proxy_config();
        config.test_model_id = "custom-test-model".to_string();

        let serialized = serde_json::to_value(&config).expect("config should serialize");
        assert_eq!(serialized["testModelId"], "custom-test-model");

        let deserialized: ProxyConfig =
            serde_json::from_value(serialized).expect("config should deserialize");
        assert_eq!(deserialized.test_model_id, "custom-test-model");
    }

    #[test]
    fn old_config_deserializes_with_default_codex_config() {
        let config: ProxyConfig = serde_json::from_value(json!({
            "port": 8889,
            "targetUrl": "https://claude.example/messages",
            "apiKey": "claude-key",
            "endpointOptions": [{
                "id": "claude-1",
                "alias": "Claude",
                "url": "https://claude.example/messages",
                "apiKey": "claude-key"
            }],
            "selectedEndpointId": "claude-1"
        }))
        .expect("old config should deserialize");

        assert_eq!(config.target_url, "https://claude.example/messages");
        assert_eq!(config.api_key, "claude-key");
        assert_eq!(config.selected_endpoint_id, "claude-1");
        assert_eq!(config.codex_config.selected_endpoint_id, "codex-default");
        assert_eq!(config.codex_config.converter, "codex");
        assert_eq!(config.codex_config.endpoint_options.len(), 1);
        assert!(config.drop_response_metadata);
    }

    #[test]
    fn build_runtime_update_falls_back_for_blank_prompt_and_keeps_custom_prompt() {
        let mut blank = default_proxy_config();
        blank.target_url = "http://127.0.0.1:3000".to_string();
        blank.custom_injection_prompt = "   ".to_string();
        let blank_update = build_runtime_update(&blank, None);
        assert_eq!(
            blank_update.ctx.custom_injection_prompt,
            DEFAULT_CUSTOM_INJECTION_PROMPT
        );
        assert!(blank_update.enable_codex_fast_mode);
        assert!(blank_update.ctx.enable_codex_fast_mode);

        let mut custom = default_proxy_config();
        custom.target_url = "http://127.0.0.1:3000".to_string();
        custom.custom_injection_prompt = "user custom prompt".to_string();
        let custom_update = build_runtime_update(&custom, None);
        assert_eq!(
            custom_update.ctx.custom_injection_prompt,
            "user custom prompt"
        );

        let mut disabled_fast = default_proxy_config();
        disabled_fast.target_url = "http://127.0.0.1:3000".to_string();
        disabled_fast.enable_codex_fast_mode = false;
        let disabled_fast_update = build_runtime_update(&disabled_fast, None);
        assert!(!disabled_fast_update.enable_codex_fast_mode);
        assert!(!disabled_fast_update.ctx.enable_codex_fast_mode);
    }

    #[test]
    fn build_runtime_update_keeps_codex_target_separate_and_forces_codex_converter() {
        let mut config = default_proxy_config();
        config.target_url = "https://claude.example/messages".to_string();
        config.api_key = "claude-key".to_string();
        config.endpoint_options = vec![EndpointOption {
            id: "claude-1".to_string(),
            alias: "Claude".to_string(),
            url: "https://claude.example/messages".to_string(),
            api_key: "claude-key".to_string(),
            converter: Some("anthropic".to_string()),
            codex_model: None,
            codex_model_mapping: None,
            codex_effort_capability_map: None,
            gemini_model_preset: None,
            anthropic_model_mapping: None,
            openai_model_mapping: None,
            openai_max_tokens_mapping: None,
            reasoning_effort: None,
            gemini_reasoning_effort: None,
        }];
        config.selected_endpoint_id = "claude-1".to_string();
        config.codex_config.target_url = "https://codex.example/responses".to_string();
        config.codex_config.api_key = "codex-key".to_string();
        config.codex_config.converter = "gemini".to_string();
        config.codex_config.endpoint_options = vec![EndpointOption {
            id: "codex-1".to_string(),
            alias: "Codex".to_string(),
            url: "https://codex-selected.example/responses".to_string(),
            api_key: "codex-selected-key".to_string(),
            converter: Some("anthropic".to_string()),
            codex_model: None,
            codex_model_mapping: None,
            codex_effort_capability_map: None,
            gemini_model_preset: None,
            anthropic_model_mapping: None,
            openai_model_mapping: None,
            openai_max_tokens_mapping: None,
            reasoning_effort: None,
            gemini_reasoning_effort: None,
        }];
        config.codex_config.selected_endpoint_id = "codex-1".to_string();

        let update = build_runtime_update(&config, None);
        assert_eq!(update.target_url, "https://claude.example/messages");
        assert_eq!(update.api_key.as_deref(), Some("claude-key"));

        let codex_route = update.codex_route.expect("codex route");
        assert_eq!(
            codex_route.target_url,
            "https://codex-selected.example/responses"
        );
        assert_eq!(codex_route.api_key.as_deref(), Some("codex-selected-key"));
        assert_eq!(codex_route.ctx.converter, "codex");
    }
}
