import {
    DEFAULT_LOAD_BALANCER_CONFIG,
    DEFAULT_PROXY_MODE,
    type LoadBalancerConfigV2,
    type ProxyMode,
} from './loadBalancerTypes'

export type ConverterType = 'codex' | 'gemini' | 'anthropic' | 'openai'

export interface EndpointOption {
    id: string
    alias: string
    url: string
    apiKey: string
    converter?: ConverterType
    codexModel?: string
    codexModelMapping?: CodexModelMapping
    codexEffortCapabilityMap?: CodexEffortCapabilityMap
    geminiModelPreset?: GeminiModelPreset
    reasoningEffort?: ReasoningEffort
    geminiReasoningEffort?: ReasoningEffort
    anthropicModelMapping?: AnthropicModelMapping
    openaiModelMapping?: OpenAIModelMapping
    openaiMaxTokensMapping?: OpenAIMaxTokensMapping
}

export interface ReasoningEffort {
    opus: string
    sonnet: string
    haiku: string
}

export interface CodexModelMapping {
    opus: string
    sonnet: string
    haiku: string
}

export interface AnthropicModelMapping {
    opus: string
    sonnet: string
    haiku: string
}

export interface OpenAIModelMapping {
    opus: string
    sonnet: string
    haiku: string
}

export interface OpenAIMaxTokensMapping {
    opus: number | null
    sonnet: number | null
    haiku: number | null
}

export type CodexEffortCapabilityMap = Record<string, string[]>
export type GeminiModelPreset = string[]

export interface ProxyConfig {
    port: number
    targetUrl: string
    apiKey: string
    endpointOptions: EndpointOption[]
    selectedEndpointId: string
    converter: ConverterType
    codexModel: string
    codexModelMapping: CodexModelMapping
    anthropicModelMapping: AnthropicModelMapping
    openaiModelMapping: OpenAIModelMapping
    openaiMaxTokensMapping?: OpenAIMaxTokensMapping
    codexEffortCapabilityMap: CodexEffortCapabilityMap
    geminiModelPreset: GeminiModelPreset
    maxConcurrency: number
    ignoreProbeRequests: boolean
    dropResponseMetadata: boolean
    testModelId: string
    allowCountTokensFallbackEstimate: boolean
    enableCodexFastMode: boolean
    allowExternalAccess: boolean
    lbModelCooldownSeconds: number
    lbTransientBackoffSeconds: number
    reasoningEffort: ReasoningEffort
    geminiReasoningEffort: ReasoningEffort
    customInjectionPrompt: string
    lang: string
    force: boolean
}

export interface CodexClientConfig {
    targetUrl: string
    apiKey: string
    endpointOptions: EndpointOption[]
    selectedEndpointId: string
    converter: ConverterType
    proxyMode?: ProxyMode
    imageGenerationEndpointOptions?: EndpointOption[]
    selectedImageGenerationEndpointId?: string
    stripImageGenerationTool?: boolean
}

export interface ProxyConfigV2 extends ProxyConfig {
    proxyMode?: ProxyMode
    loadBalancer?: LoadBalancerConfigV2
    codexConfig?: CodexClientConfig
}

export interface EndpointTestResult {
    success: boolean
    message: string
    responseTimeMs?: number | null
    httpStatus?: number | null
    modelUsed: string
    converter: ConverterType
    errorCategory?: string | null
}

export const DEFAULT_PROXY_CONFIG_V2: Pick<Required<ProxyConfigV2>, 'proxyMode' | 'loadBalancer'> = {
    proxyMode: DEFAULT_PROXY_MODE,
    loadBalancer: DEFAULT_LOAD_BALANCER_CONFIG,
}
