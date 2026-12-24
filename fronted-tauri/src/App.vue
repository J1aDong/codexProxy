<template>
  <div class="app-container" :class="{ 'dark': isDarkMode }">
    <div class="main-content max-w-3xl mx-auto px-5 py-10">
      <!-- Header -->
      <Header
        :isRunning="isRunning"
        :isDarkMode="isDarkMode"
        :clientMode="activeClientMode"
        @toggleLang="toggleLang"
        @toggleDarkMode="toggleDarkMode"
        @update:clientMode="setActiveClientMode"
        @showAbout="showAbout = true"
        @showSettings="showSettings = true"
        @showAdvancedSettings="openAdvancedSettings"
        @showImportExport="showImportExport = true"
        @showLogs="showLogs = true"
      />

      <!-- Config Card -->
      <ConfigCard
        :form="activeForm"
        :clientMode="activeClientMode"
        :isRunning="isRunning"
        :lbAvailabilityMap="lbAvailabilityMap"
        :isDarkMode="isDarkMode"
        :testingEndpointId="testingEndpointId"
        @update:form="updateForm"
        @reset="resetDefaults"
        @toggle="toggleProxy"
        @addEndpoint="openAddEndpointDialog"
        @editEndpoint="handleEditEndpoint"
        @testEndpoint="handleTestEndpoint"
        @addImageGenEndpoint="openAddImageGenEndpointDialog"
        @editImageGenEndpoint="handleEditImageGenEndpoint"
      />

      <!-- Guide Section -->
      <GuideSection
        :port="form.port"
        :clientMode="activeClientMode"
        :isDarkMode="isDarkMode"
      />
    </div>

    <!-- Logs Panel -->
    <LogsPanel
      :visible="showLogs"
      :logs="logs"
      :modelRequestStats="modelRequestStats"
      @close="showLogs = false"
      @clear="clearLogs"
    />

    <!-- Endpoint Dialog -->
    <EndpointDialog
      :visible="showEndpointDialog"
      :initial-data="currentEditingEndpoint"
      @close="closeEndpointDialog"
      @add="handleEndpointSubmit"
      @delete="handleDeleteEndpoint"
    />

    <!-- Settings Dialog -->
    <SettingsDialog
      :visible="showSettings"
      :customInjectionPrompt="form.customInjectionPrompt"
      @close="showSettings = false"
      @update="updateCustomInjectionPrompt"
      @useDefault="handleSettingsUseDefault"
    />

    <!-- About Dialog -->
    <AboutDialog
      :visible="showAbout"
      :appVersion="appVersion"
      :updateStatus="updateStatus"
      :latestVersion="latestVersion"
      :updateError="updateError"
      @close="showAbout = false"
      @checkUpdate="fetchLatestRelease"
      @openReleases="openReleasePage"
    />

    <!-- Import/Export Dialog -->
    <ImportExportDialog
      :visible="showImportExport"
      @close="showImportExport = false"
      @imported="handleConfigImported"
    />

    <!-- Advanced Settings Dialog -->
    <Dialog
      :visible="showAdvancedSettings"
      :title="t('advancedSettingsTitle')"
      @close="showAdvancedSettings = false"
    >
      <div class="space-y-4">
        <div class="space-y-2">
          <label class="text-sm font-medium text-apple-text-primary dark:text-dark-text-primary">{{ t('advancedMaxConcurrencyLabel') }}</label>
          <input
            type="number"
            v-model.number="localMaxConcurrency"
            min="0"
            max="100"
            class="w-full px-3 py-2.5 rounded-lg bg-gray-100 dark:bg-dark-tertiary dark:border-dark-border dark:text-dark-text-primary border border-transparent focus:bg-white dark:focus:bg-dark-tertiary focus:border-apple-blue dark:focus:border-accent-blue focus:ring-2 focus:ring-apple-blue focus:ring-opacity-20 transition-all duration-200 outline-none"
            :placeholder="t('advancedMaxConcurrencyPlaceholder')"
          />
          <div class="text-apple-text-secondary dark:text-dark-text-secondary text-xs">{{ t('advancedMaxConcurrencyTip') }}</div>
        </div>

        <div class="space-y-2">
          <label class="text-sm font-medium text-apple-text-primary dark:text-dark-text-primary">{{ t('advancedLbModelCooldownLabel') }}</label>
          <input
            type="number"
            v-model.number="localLbModelCooldownSeconds"
            min="1"
            max="86400"
            class="w-full px-3 py-2.5 rounded-lg bg-gray-100 dark:bg-dark-tertiary dark:border-dark-border dark:text-dark-text-primary border border-transparent focus:bg-white dark:focus:bg-dark-tertiary focus:border-apple-blue dark:focus:border-accent-blue focus:ring-2 focus:ring-apple-blue focus:ring-opacity-20 transition-all duration-200 outline-none"
            :placeholder="t('advancedLbModelCooldownPlaceholder')"
          />
          <div class="text-apple-text-secondary dark:text-dark-text-secondary text-xs">{{ t('advancedLbModelCooldownTip') }}</div>
        </div>

        <div class="space-y-2">
          <label class="text-sm font-medium text-apple-text-primary dark:text-dark-text-primary">{{ t('advancedLbTransientBackoffLabel') }}</label>
          <input
            type="number"
            v-model.number="localLbTransientBackoffSeconds"
            min="1"
            max="120"
            class="w-full px-3 py-2.5 rounded-lg bg-gray-100 dark:bg-dark-tertiary dark:border-dark-border dark:text-dark-text-primary border border-transparent focus:bg-white dark:focus:bg-dark-tertiary focus:border-apple-blue dark:focus:border-accent-blue focus:ring-2 focus:ring-apple-blue focus:ring-opacity-20 transition-all duration-200 outline-none"
            :placeholder="t('advancedLbTransientBackoffPlaceholder')"
          />
          <div class="text-apple-text-secondary dark:text-dark-text-secondary text-xs">{{ t('advancedLbTransientBackoffTip') }}</div>
        </div>

        <div class="space-y-2">
          <label class="text-sm font-medium text-apple-text-primary dark:text-dark-text-primary">{{ t('advancedTestModelIdLabel') }}</label>
          <input
            type="text"
            v-model="localTestModelId"
            class="w-full px-3 py-2.5 rounded-lg bg-gray-100 dark:bg-dark-tertiary dark:border-dark-border dark:text-dark-text-primary border border-transparent focus:bg-white dark:focus:bg-dark-tertiary focus:border-apple-blue dark:focus:border-accent-blue focus:ring-2 focus:ring-apple-blue focus:ring-opacity-20 transition-all duration-200 outline-none"
            :placeholder="t('advancedTestModelIdPlaceholder')"
          />
          <div class="text-apple-text-secondary dark:text-dark-text-secondary text-xs">{{ t('advancedTestModelIdTip') }}</div>
        </div>

        <label
          class="flex items-start gap-3 p-3 rounded-lg border cursor-pointer dark:border-dark-border"
          :class="form.proxyMode === 'load_balancer' ? 'border-dark-border' : 'border-gray-200'"
        >
          <input v-model="localIgnoreProbeRequests" type="checkbox" class="mt-1" />
          <div class="flex-1">
            <div class="text-sm font-medium text-apple-text-primary dark:text-dark-text-primary">{{ t('advancedIgnoreProbeLabel') }}</div>
            <div class="text-xs text-apple-text-secondary dark:text-dark-text-secondary mt-1">{{ t('advancedIgnoreProbeTip') }}</div>
          </div>
        </label>

        <label
          class="flex items-start gap-3 p-3 rounded-lg border cursor-pointer dark:border-dark-border"
          :class="form.proxyMode === 'load_balancer' ? 'border-dark-border' : 'border-gray-200'"
        >
          <input v-model="localDropResponseMetadata" type="checkbox" class="mt-1" />
          <div class="flex-1">
            <div class="text-sm font-medium text-apple-text-primary dark:text-dark-text-primary">{{ t('advancedDropResponseMetadataLabel') }}</div>
            <div class="text-xs text-apple-text-secondary dark:text-dark-text-secondary mt-1">{{ t('advancedDropResponseMetadataTip') }}</div>
          </div>
        </label>

        <label
          class="flex items-start gap-3 p-3 rounded-lg border cursor-pointer dark:border-dark-border"
          :class="form.proxyMode === 'load_balancer' ? 'border-dark-border' : 'border-gray-200'"
        >
          <input v-model="localAllowCountTokensFallbackEstimate" type="checkbox" class="mt-1" />
          <div class="flex-1">
            <div class="text-sm font-medium text-apple-text-primary dark:text-dark-text-primary">{{ t('advancedCountTokensFallbackLabel') }}</div>
            <div class="text-xs text-apple-text-secondary dark:text-dark-text-secondary mt-1">{{ t('advancedCountTokensFallbackTip') }}</div>
          </div>
        </label>

        <label
          class="flex items-start gap-3 p-3 rounded-lg border cursor-pointer dark:border-dark-border"
          :class="form.proxyMode === 'load_balancer' ? 'border-dark-border' : 'border-gray-200'"
        >
          <input v-model="localEnableCodexFastMode" type="checkbox" class="mt-1" />
          <div class="flex-1">
            <div class="text-sm font-medium text-apple-text-primary dark:text-dark-text-primary">{{ t('advancedCodexFastModeLabel') }}</div>
            <div class="text-xs text-apple-text-secondary dark:text-dark-text-secondary mt-1">{{ t('advancedCodexFastModeTip') }}</div>
          </div>
        </label>

        <label
          class="flex items-start gap-3 p-3 rounded-lg border cursor-pointer dark:border-dark-border"
          :class="form.proxyMode === 'load_balancer' ? 'border-dark-border' : 'border-gray-200'"
        >
          <input v-model="localAllowExternalAccess" type="checkbox" class="mt-1" />
          <div class="flex-1">
            <div class="text-sm font-medium text-apple-text-primary dark:text-dark-text-primary">{{ t('advancedAllowExternalAccessLabel') }}</div>
            <div class="text-xs text-apple-text-secondary dark:text-dark-text-secondary mt-1">{{ t('advancedAllowExternalAccessTip') }}</div>
          </div>
        </label>

        <div class="space-y-2">
          <div class="flex items-center justify-between">
            <label class="text-sm font-medium text-apple-text-primary dark:text-dark-text-primary">{{ t('advancedCodexCapabilityPresetLabel') }}</label>
            <button
              class="text-xs text-apple-blue dark:text-accent-blue hover:text-blue-700 dark:hover:text-blue-400 transition-colors"
              @click="resetCodexCapabilityPreset"
            >
              {{ t('restoreDefaults') }}
            </button>
          </div>
          <textarea
            v-model="localCodexCapabilityJson"
            rows="8"
            class="w-full px-3 py-2 rounded-lg bg-gray-100 dark:bg-dark-tertiary dark:border-dark-border dark:text-dark-text-primary border border-transparent focus:bg-white dark:focus:bg-dark-tertiary focus:border-apple-blue dark:focus:border-accent-blue focus:ring-2 focus:ring-apple-blue focus:ring-opacity-20 transition-all duration-200 outline-none font-mono text-xs"
          />
          <div class="text-xs text-apple-text-secondary dark:text-dark-text-secondary">{{ t('advancedCodexCapabilityPresetTip') }}</div>
          <div v-if="advancedSettingsError" class="text-xs text-red-500">{{ advancedSettingsError }}</div>
        </div>

        <div class="space-y-2">
          <div class="flex items-center justify-between">
            <label class="text-sm font-medium text-apple-text-primary dark:text-dark-text-primary">{{ t('advancedGeminiModelPresetLabel') }}</label>
            <button
              class="text-xs text-apple-blue dark:text-accent-blue hover:text-blue-700 dark:hover:text-blue-400 transition-colors"
              @click="resetGeminiModelPreset"
            >
              {{ t('restoreDefaults') }}
            </button>
          </div>
          <textarea
            v-model="localGeminiModelPresetJson"
            rows="5"
            class="w-full px-3 py-2 rounded-lg bg-gray-100 dark:bg-dark-tertiary dark:border-dark-border dark:text-dark-text-primary border border-transparent focus:bg-white dark:focus:bg-dark-tertiary focus:border-apple-blue dark:focus:border-accent-blue focus:ring-2 focus:ring-apple-blue focus:ring-opacity-20 transition-all duration-200 outline-none font-mono text-xs"
          />
          <div class="text-xs text-apple-text-secondary dark:text-dark-text-secondary">{{ t('advancedGeminiModelPresetTip') }}</div>
          <div v-if="advancedGeminiPresetError" class="text-xs text-red-500">{{ advancedGeminiPresetError }}</div>
        </div>

        <div class="text-xs text-amber-600 dark:text-amber-400 bg-amber-50 dark:bg-amber-900/20 border border-amber-200 dark:border-amber-800 rounded-lg px-3 py-2">
          {{ t('advancedSettingsRiskTip') }}
        </div>
      </div>

      <template #footer>
        <div class="p-4 flex justify-end">
          <button
            class="px-4 py-2 bg-apple-blue text-white rounded-lg text-sm font-medium hover:bg-blue-600 transition-colors"
            @click="saveAdvancedSettings"
          >
            {{ t('save') }}
          </button>
        </div>
      </template>
    </Dialog>
  </div>
</template>

<script lang="ts" setup>
import { reactive, ref, onMounted, computed, onUnmounted, watch, nextTick } from 'vue'
import { useI18n } from 'vue-i18n'
import { listen, UnlistenFn } from '@tauri-apps/api/event'
import { open } from '@tauri-apps/plugin-shell'
import { fetch } from '@tauri-apps/plugin-http'
import { applyProxyConfig, loadConfig, restartProxy, saveConfig, startProxy, stopProxy, saveLang, testEndpointModel } from './bridge/configBridge'
import type {
  AnthropicModelMapping,
  CodexClientConfig,
  CodexEffortCapabilityMap,
  ConverterType,
  EndpointOption,
  GeminiModelPreset,
  OpenAIModelMapping,
  ProxyConfigV2,
} from './types/configTypes'
import { DEFAULT_PROXY_CONFIG_V2 } from './types/configTypes'

import Header from './components/features/Header.vue'
import ConfigCard from './components/features/ConfigCard.vue'
import GuideSection from './components/features/GuideSection.vue'
import LogsPanel from './components/features/LogsPanel.vue'
import EndpointDialog from './components/features/EndpointDialog.vue'
import SettingsDialog from './components/features/SettingsDialog.vue'
import AboutDialog from './components/features/AboutDialog.vue'
import ImportExportDialog from './components/features/ImportExportDialog.vue'
import Dialog from './components/base/Dialog.vue'

const { t, locale } = useI18n()

// 暗黑模式状态管理
const isDarkMode = ref(false)

// 初始化暗黑模式
onMounted(() => {
  // 从 localStorage 读取用户偏好
  const savedTheme = localStorage.getItem('theme')
  if (savedTheme === 'dark') {
    isDarkMode.value = true
  } else if (savedTheme === 'light') {
    isDarkMode.value = false
  } else {
    // 如果没有保存的偏好，使用系统偏好
    isDarkMode.value = window.matchMedia('(prefers-color-scheme: dark)').matches
  }
})

// 监听暗黑模式变化，保存到 localStorage
watch(isDarkMode, (newValue) => {
  localStorage.setItem('theme', newValue ? 'dark' : 'light')
})

// 切换暗黑模式的方法
const toggleDarkMode = () => {
  isDarkMode.value = !isDarkMode.value
}

const isRunning = ref(false)
const showLogs = ref(false)
const showAbout = ref(false)
const showSettings = ref(false)
const showAdvancedSettings = ref(false)
const showImportExport = ref(false)
const showEndpointDialog = ref(false)
type ClientMode = 'claude' | 'codex'
const activeClientMode = ref<ClientMode>('claude')
const testingEndpointId = ref('')

const localMaxConcurrency = ref<number | null>(null)
const localTestModelId = ref('gpt-5.6-terra')
const localLbModelCooldownSeconds = ref<number | null>(3600)
const localLbTransientBackoffSeconds = ref<number | null>(6)
const localIgnoreProbeRequests = ref(false)
const localDropResponseMetadata = ref(true)
const localAllowCountTokensFallbackEstimate = ref(true)
const localEnableCodexFastMode = ref(true)
const localAllowExternalAccess = ref(false)
const localCodexCapabilityJson = ref('')
const localGeminiModelPresetJson = ref('')
const advancedSettingsError = ref('')
const advancedGeminiPresetError = ref('')



type LogItem = {
  time: string
  content: string
}

const logs = ref<LogItem[]>([])
const lbAvailabilityMap = ref<Record<string, boolean>>({})
const modelRequestStats = reactive({
  opus: 0,
  sonnet: 0,
  haiku: 0,
})

const appVersion = __APP_VERSION__
const updateStatus = ref<'idle' | 'checking' | 'latest' | 'available' | 'failed'>('idle')
const latestVersion = ref('')
const updateError = ref('')
const updateRequestId = ref(0)

const RELEASES_URL = 'https://github.com/J1aDong/codexProxy/releases'

// Event listeners
const unlisteners: UnlistenFn[] = []
let restartApplyTimer: ReturnType<typeof setTimeout> | null = null
let lastAppliedConfigHash = ''

// Language Support
const toggleLang = () => {
  locale.value = locale.value === 'zh' ? 'en' : 'zh'
  saveLangPreference()
}

const saveLangPreference = () => {
  saveLang(locale.value).catch(console.error)
}


const DEFAULT_ENDPOINT_OPTION: EndpointOption = {
  id: 'aicodemirror-default',
  alias: 'aicodemirror',
  url: 'https://api.aicodemirror.com/api/codex/backend-api/codex/responses',
  apiKey: '',
}

const DEFAULT_CODEX_ENDPOINT_OPTION: EndpointOption = {
  id: 'codex-default',
  alias: 'CodebuddyProxy',
  url: DEFAULT_ENDPOINT_OPTION.url,
  apiKey: '',
  converter: 'codex',
}

const DEFAULT_CODEX_CLIENT_CONFIG: CodexClientConfig = {
  targetUrl: DEFAULT_CODEX_ENDPOINT_OPTION.url,
  apiKey: '',
  endpointOptions: [DEFAULT_CODEX_ENDPOINT_OPTION],
  selectedEndpointId: DEFAULT_CODEX_ENDPOINT_OPTION.id,
  converter: 'codex',
  proxyMode: 'single',
  imageGenerationEndpointOptions: [],
  selectedImageGenerationEndpointId: '',
}

const ASTRA_MODEL = 'gpt-6.3-astra'
const ASTRA_EFFORTS = ['low', 'medium', 'high', 'xhigh', 'max', 'ultra', 'persistent']

const DEFAULT_CONFIG = {
  port: 8889,
  targetUrl: DEFAULT_ENDPOINT_OPTION.url,
  apiKey: '',
  endpointOptions: [DEFAULT_ENDPOINT_OPTION],
  selectedEndpointId: DEFAULT_ENDPOINT_OPTION.id,
  converter: 'codex' as ConverterType,
  codexModel: 'gpt-5.3-codex',
  codexModelMapping: {
    opus: 'gpt-5.3-codex',
    sonnet: 'gpt-5.2-codex',
    haiku: 'gpt-5.1-codex-mini',
  },
  anthropicModelMapping: {
    opus: '',
    sonnet: '',
    haiku: '',
  } as AnthropicModelMapping,
  openaiModelMapping: {
    opus: '',
    sonnet: '',
    haiku: '',
  } as OpenAIModelMapping,
  openaiMaxTokensMapping: {
    opus: null as number | null,
    sonnet: null as number | null,
    haiku: null as number | null,
  },
  codexEffortCapabilityMap: {
    [ASTRA_MODEL]: ASTRA_EFFORTS,
    'gpt-5.3-codex': ['low', 'medium', 'high', 'xhigh'],
    'gpt-5.4': ['low', 'medium', 'high', 'xhigh'],
    'gpt-5.2-codex': ['low', 'medium', 'high', 'xhigh'],
    'gpt-5-codex': ['medium', 'high'],
    'gpt-5.1-codex-max': ['low', 'medium', 'high', 'xhigh'],
    'gpt-5.1-codex': ['medium', 'high'],
    'gpt-5.1-codex-mini': ['medium', 'high'],
  } as CodexEffortCapabilityMap,
  geminiModelPreset: [
    'gemini-2.5-flash-lite',
    'gemini-3-pro-preview',
    'gemini-3-pro-image-preview',
    'gemini-3-flash-preview',
    'gemini-2.5-flash',
    'gemini-2.5-pro',
  ] as GeminiModelPreset,
  maxConcurrency: 0,
  testModelId: 'gpt-5.6-terra',
  lbModelCooldownSeconds: 3600,
  lbTransientBackoffSeconds: 6,
  ignoreProbeRequests: false,
  dropResponseMetadata: true,
  allowCountTokensFallbackEstimate: true,
  enableCodexFastMode: true,
  allowExternalAccess: false,
  reasoningEffort: {
    opus: 'xhigh',
    sonnet: 'medium',
    haiku: 'low',
  },
  geminiReasoningEffort: {
    opus: 'gemini-3-pro-preview',
    sonnet: 'gemini-3-flash-preview',
    haiku: 'gemini-3-flash-preview',
  },
  customInjectionPrompt: '',
}

const DEFAULT_PROMPT_ZH = `回复前先看下skills是否有一个skill符合的，可以执行。

skills里的技能如果需要依赖，先安装，不要先用其他方案，如果还有问题告知用户解决方案让用户选择。

如果你收到 <tool_use_error>Sibling tool call errored</tool_use_error>，请不要将其作为普通文本输出，而是分析导致该错误的原始Sibling的报错原因并继续工作。`

const form = reactive({
  ...DEFAULT_CONFIG,
  ...DEFAULT_PROXY_CONFIG_V2,
  endpointOptions: [...DEFAULT_CONFIG.endpointOptions],
  selectedEndpointId: DEFAULT_CONFIG.selectedEndpointId,
  maxConcurrency: DEFAULT_CONFIG.maxConcurrency,
  testModelId: DEFAULT_CONFIG.testModelId,
  lbModelCooldownSeconds: DEFAULT_CONFIG.lbModelCooldownSeconds,
  lbTransientBackoffSeconds: DEFAULT_CONFIG.lbTransientBackoffSeconds,
  ignoreProbeRequests: DEFAULT_CONFIG.ignoreProbeRequests,
  dropResponseMetadata: DEFAULT_CONFIG.dropResponseMetadata,
  allowCountTokensFallbackEstimate: DEFAULT_CONFIG.allowCountTokensFallbackEstimate,
  enableCodexFastMode: DEFAULT_CONFIG.enableCodexFastMode,
  allowExternalAccess: DEFAULT_CONFIG.allowExternalAccess,
  reasoningEffort: { ...DEFAULT_CONFIG.reasoningEffort },
  converter: DEFAULT_CONFIG.converter,
  codexModel: DEFAULT_CONFIG.codexModel,
  codexModelMapping: { ...DEFAULT_CONFIG.codexModelMapping },
  anthropicModelMapping: { ...DEFAULT_CONFIG.anthropicModelMapping },
  openaiModelMapping: { ...DEFAULT_CONFIG.openaiModelMapping },
  openaiMaxTokensMapping: { ...DEFAULT_CONFIG.openaiMaxTokensMapping },
  codexEffortCapabilityMap: JSON.parse(JSON.stringify(DEFAULT_CONFIG.codexEffortCapabilityMap)),
  geminiModelPreset: [...DEFAULT_CONFIG.geminiModelPreset],
  geminiReasoningEffort: { ...DEFAULT_CONFIG.geminiReasoningEffort },
  loadBalancer: {
    ...DEFAULT_PROXY_CONFIG_V2.loadBalancer,
    lbProfiles: [...DEFAULT_PROXY_CONFIG_V2.loadBalancer.lbProfiles],
    lbEndpointConfigs: { ...DEFAULT_PROXY_CONFIG_V2.loadBalancer.lbEndpointConfigs },
  },
})

const cloneEndpointOptions = (options: EndpointOption[]) =>
  options.map((item) => ({
    ...item,
    codexModelMapping: item.codexModelMapping ? { ...item.codexModelMapping } : item.codexModelMapping,
    anthropicModelMapping: item.anthropicModelMapping ? { ...item.anthropicModelMapping } : item.anthropicModelMapping,
    openaiModelMapping: item.openaiModelMapping ? { ...item.openaiModelMapping } : item.openaiModelMapping,
    openaiMaxTokensMapping: item.openaiMaxTokensMapping ? { ...item.openaiMaxTokensMapping } : item.openaiMaxTokensMapping,
    codexEffortCapabilityMap: item.codexEffortCapabilityMap ? JSON.parse(JSON.stringify(item.codexEffortCapabilityMap)) : item.codexEffortCapabilityMap,
    geminiModelPreset: item.geminiModelPreset ? [...item.geminiModelPreset] : item.geminiModelPreset,
    reasoningEffort: item.reasoningEffort ? { ...item.reasoningEffort } : item.reasoningEffort,
    geminiReasoningEffort: item.geminiReasoningEffort ? { ...item.geminiReasoningEffort } : item.geminiReasoningEffort,
  }))

const codexForm = reactive({
  ...DEFAULT_CONFIG,
  ...DEFAULT_PROXY_CONFIG_V2,
  port: form.port,
  targetUrl: DEFAULT_CODEX_CLIENT_CONFIG.targetUrl,
  apiKey: DEFAULT_CODEX_CLIENT_CONFIG.apiKey,
  endpointOptions: cloneEndpointOptions(DEFAULT_CODEX_CLIENT_CONFIG.endpointOptions),
  selectedEndpointId: DEFAULT_CODEX_CLIENT_CONFIG.selectedEndpointId,
  converter: DEFAULT_CODEX_CLIENT_CONFIG.converter,
  proxyMode: 'single' as const,
  imageGenerationEndpointOptions: cloneEndpointOptions(DEFAULT_CODEX_CLIENT_CONFIG.imageGenerationEndpointOptions || []),
  selectedImageGenerationEndpointId: DEFAULT_CODEX_CLIENT_CONFIG.selectedImageGenerationEndpointId || '',
  stripImageGenerationTool: DEFAULT_CODEX_CLIENT_CONFIG.stripImageGenerationTool || false,
  loadBalancer: {
    ...DEFAULT_PROXY_CONFIG_V2.loadBalancer,
    lbProfiles: [...DEFAULT_PROXY_CONFIG_V2.loadBalancer.lbProfiles],
    lbEndpointConfigs: { ...DEFAULT_PROXY_CONFIG_V2.loadBalancer.lbEndpointConfigs },
  },
  reasoningEffort: { ...DEFAULT_CONFIG.reasoningEffort },
  codexModelMapping: { ...DEFAULT_CONFIG.codexModelMapping },
  anthropicModelMapping: { ...DEFAULT_CONFIG.anthropicModelMapping },
  openaiModelMapping: { ...DEFAULT_CONFIG.openaiModelMapping },
  openaiMaxTokensMapping: { ...DEFAULT_CONFIG.openaiMaxTokensMapping },
  codexEffortCapabilityMap: JSON.parse(JSON.stringify(DEFAULT_CONFIG.codexEffortCapabilityMap)),
  geminiModelPreset: [...DEFAULT_CONFIG.geminiModelPreset],
  geminiReasoningEffort: { ...DEFAULT_CONFIG.geminiReasoningEffort },
})

const activeForm = computed(() => activeClientMode.value === 'codex' ? codexForm : form)

const setActiveClientMode = (mode: ClientMode) => {
  activeClientMode.value = mode
}

watch(() => form.port, (port) => {
  if (codexForm.port !== port) codexForm.port = port
})

watch(() => codexForm.port, (port) => {
  if (form.port !== port) form.port = port
})


const migrateCodexModel = (model: string): string => {
  return model === 'codex-mini-latest' ? 'gpt-5.1-codex-mini' : model
}

const migrateCodexModelMapping = (mapping: { opus: string; sonnet: string; haiku: string }) => ({
  opus: migrateCodexModel(mapping.opus),
  sonnet: migrateCodexModel(mapping.sonnet),
  haiku: migrateCodexModel(mapping.haiku),
})

const normalizeCapabilityMap = (input: unknown): CodexEffortCapabilityMap => {
  const allowedEfforts = new Set(ASTRA_EFFORTS)
  const fallback = JSON.parse(JSON.stringify(DEFAULT_CONFIG.codexEffortCapabilityMap)) as CodexEffortCapabilityMap
  if (!input || typeof input !== 'object' || Array.isArray(input)) {
    return fallback
  }

  const result: CodexEffortCapabilityMap = {}
  for (const [model, effortsValue] of Object.entries(input as Record<string, unknown>)) {
    if (!model.trim() || !Array.isArray(effortsValue)) continue
    const normalizedEfforts = effortsValue
      .map((effort) => (typeof effort === 'string' ? effort.toLowerCase() : ''))
      .filter((effort, index, arr) => effort && allowedEfforts.has(effort) && arr.indexOf(effort) === index)

    if (normalizedEfforts.length > 0) {
      result[model] = normalizedEfforts
    }
  }

  if (Object.keys(result).length === 0) {
    return fallback
  }

  // 给旧预设补上新模型，保留用户为该模型指定的档位范围。
  result[ASTRA_MODEL] ??= [...ASTRA_EFFORTS]
  return result
}

const normalizeGeminiModelPreset = (input: unknown): GeminiModelPreset => {
  const fallback = [...DEFAULT_CONFIG.geminiModelPreset]
  if (!Array.isArray(input)) return fallback

  const result = input
    .map((item) => (typeof item === 'string' ? item.trim() : ''))
    .filter((item, index, arr) => item.length > 0 && arr.indexOf(item) === index)

  return result.length > 0 ? result : fallback
}

const normalizeAnthropicModelMapping = (input: unknown): AnthropicModelMapping => {
  const fallback = { ...DEFAULT_CONFIG.anthropicModelMapping }
  if (!input || typeof input !== 'object' || Array.isArray(input)) {
    return fallback
  }

  const source = input as Record<string, unknown>
  const normalizeItem = (value: unknown) => (typeof value === 'string' ? value.trim() : '')

  return {
    opus: normalizeItem(source.opus),
    sonnet: normalizeItem(source.sonnet),
    haiku: normalizeItem(source.haiku),
  }
}

const normalizeOpenaiModelMapping = (input: unknown): OpenAIModelMapping => {
  const fallback = { ...DEFAULT_CONFIG.openaiModelMapping }
  if (!input || typeof input !== 'object' || Array.isArray(input)) {
    return fallback
  }

  const source = input as Record<string, unknown>
  const normalizeItem = (value: unknown) => (typeof value === 'string' ? value.trim() : '')

  return {
    opus: normalizeItem(source.opus),
    sonnet: normalizeItem(source.sonnet),
    haiku: normalizeItem(source.haiku),
  }
}

const normalizeConverter = (value: unknown, fallback: ConverterType): ConverterType => {
  if (value === 'codex' || value === 'gemini' || value === 'anthropic' || value === 'openai') {
    return value
  }
  return fallback
}

const normalizeEndpointOptions = (
  options: unknown,
  fallbackOptions: EndpointOption[],
): EndpointOption[] => {
  if (!Array.isArray(options) || options.length === 0) {
    return cloneEndpointOptions(fallbackOptions)
  }

  return cloneEndpointOptions(options as EndpointOption[]).map((item) => ({
    ...item,
    converter: item.converter ? normalizeConverter(item.converter, DEFAULT_CONFIG.converter) : item.converter,
    codexModel: item.codexModel ? migrateCodexModel(item.codexModel) : item.codexModel,
    codexModelMapping: item.codexModelMapping
      ? migrateCodexModelMapping(item.codexModelMapping)
      : item.codexModelMapping,
    anthropicModelMapping: item.anthropicModelMapping
      ? normalizeAnthropicModelMapping(item.anthropicModelMapping)
      : item.anthropicModelMapping,
    openaiModelMapping: item.openaiModelMapping
      ? normalizeOpenaiModelMapping(item.openaiModelMapping)
      : item.openaiModelMapping,
  }))
}

const forceCodexEndpointOptions = (options: EndpointOption[]): EndpointOption[] =>
  cloneEndpointOptions(options).map((item) => ({
    ...item,
    converter: 'codex' as ConverterType,
  }))

const normalizeCodexClientConfig = (input: ProxyConfigV2['codexConfig']): CodexClientConfig => {
  const raw = input || DEFAULT_CODEX_CLIENT_CONFIG
  const endpointOptions = forceCodexEndpointOptions(normalizeEndpointOptions(
    raw.endpointOptions,
    DEFAULT_CODEX_CLIENT_CONFIG.endpointOptions,
  ))
  const selectedEndpointId = raw.selectedEndpointId
    && endpointOptions.some((item) => item.id === raw.selectedEndpointId)
    ? raw.selectedEndpointId
    : endpointOptions[0]?.id || DEFAULT_CODEX_CLIENT_CONFIG.selectedEndpointId
  const selected = endpointOptions.find((item) => item.id === selectedEndpointId)

  const imageGenOptions = normalizeEndpointOptions(
    raw.imageGenerationEndpointOptions,
    DEFAULT_CODEX_CLIENT_CONFIG.imageGenerationEndpointOptions || [],
  )
  const selectedImageGenId = raw.selectedImageGenerationEndpointId
    && imageGenOptions.some((item) => item.id === raw.selectedImageGenerationEndpointId)
    ? raw.selectedImageGenerationEndpointId
    : imageGenOptions[0]?.id || ''

  return {
    targetUrl: selected?.url || raw.targetUrl || DEFAULT_CODEX_CLIENT_CONFIG.targetUrl,
    apiKey: selected?.apiKey || raw.apiKey || '',
    endpointOptions,
    selectedEndpointId,
    converter: 'codex',
    proxyMode: 'single',
    imageGenerationEndpointOptions: imageGenOptions,
    selectedImageGenerationEndpointId: selectedImageGenId,
    stripImageGenerationTool: !!raw.stripImageGenerationTool,
  }
}

const applyCodexClientConfig = (input: ProxyConfigV2['codexConfig']) => {
  const next = normalizeCodexClientConfig(input)
  codexForm.targetUrl = next.targetUrl
  codexForm.apiKey = next.apiKey
  codexForm.endpointOptions = cloneEndpointOptions(next.endpointOptions)
  codexForm.selectedEndpointId = next.selectedEndpointId
  codexForm.converter = next.converter
  codexForm.proxyMode = 'single'
  codexForm.imageGenerationEndpointOptions = cloneEndpointOptions(next.imageGenerationEndpointOptions || [])
  codexForm.selectedImageGenerationEndpointId = next.selectedImageGenerationEndpointId || ''
  codexForm.stripImageGenerationTool = !!next.stripImageGenerationTool
  syncEndpointFromSelection(codexForm)
}

const resolveSavedDefaultConverter = (savedConfig: ProxyConfigV2): ConverterType => {
  const configConverter = normalizeConverter(savedConfig.converter, DEFAULT_CONFIG.converter)
  const endpointConverter = savedConfig.endpointOptions
    ?.find((item) => item.id === savedConfig.selectedEndpointId)
    ?.converter
  return normalizeConverter(endpointConverter, configConverter)
}

const normalizeLoadBalancerConfig = (
  input: ProxyConfigV2['loadBalancer'],
  fallbackConverter: ConverterType = DEFAULT_CONFIG.converter,
) => {
  const fallback = DEFAULT_PROXY_CONFIG_V2.loadBalancer
  const normalizedConverter = normalizeConverter(fallbackConverter, DEFAULT_CONFIG.converter)
  const rawProfiles = Array.isArray(input?.lbProfiles) ? input.lbProfiles : [...fallback.lbProfiles]
  const lbProfiles = rawProfiles.map((profile) => {
    const normalizeSlot = (items: any[] | undefined) => (
      Array.isArray(items)
        ? items.map((candidate) => ({
          ...candidate,
          converterOverride: normalizeConverter(candidate?.converterOverride, normalizedConverter),
        }))
        : []
    )

    return {
      ...profile,
      modelMapping: {
        opus: normalizeSlot((profile as any)?.modelMapping?.opus),
        sonnet: normalizeSlot((profile as any)?.modelMapping?.sonnet),
        haiku: normalizeSlot((profile as any)?.modelMapping?.haiku),
      },
    }
  })
  const lbEndpointConfigs = input?.lbEndpointConfigs && typeof input.lbEndpointConfigs === 'object'
    ? input.lbEndpointConfigs
    : { ...fallback.lbEndpointConfigs }
  const selectedLbProfileId = input?.selectedLbProfileId
    && lbProfiles.some((item) => item.id === input.selectedLbProfileId)
    ? input.selectedLbProfileId
    : lbProfiles[0]?.id

  return {
    ...fallback,
    ...input,
    lbProfiles,
    lbEndpointConfigs,
    selectedLbProfileId,
  }
}

const updateCustomInjectionPrompt = (prompt: string) => {
  form.customInjectionPrompt = prompt
  persistConfig(buildProxyConfig())
}

const openAdvancedSettings = () => {
  localMaxConcurrency.value = form.maxConcurrency
  localTestModelId.value = form.testModelId
  localLbModelCooldownSeconds.value = form.lbModelCooldownSeconds
  localLbTransientBackoffSeconds.value = form.lbTransientBackoffSeconds
  localIgnoreProbeRequests.value = form.ignoreProbeRequests
  localDropResponseMetadata.value = form.dropResponseMetadata
  localAllowCountTokensFallbackEstimate.value = form.allowCountTokensFallbackEstimate
  localEnableCodexFastMode.value = form.enableCodexFastMode
  localAllowExternalAccess.value = form.allowExternalAccess
  localCodexCapabilityJson.value = JSON.stringify(form.codexEffortCapabilityMap, null, 2)
  localGeminiModelPresetJson.value = JSON.stringify(form.geminiModelPreset, null, 2)
  advancedSettingsError.value = ''
  advancedGeminiPresetError.value = ''
  showAdvancedSettings.value = true
}

const saveAdvancedSettings = async () => {
  try {
    const parsed = JSON.parse(localCodexCapabilityJson.value || '{}')
    form.codexEffortCapabilityMap = normalizeCapabilityMap(parsed)
    advancedSettingsError.value = ''
  } catch {
    advancedSettingsError.value = t('advancedCapabilityJsonError')
    return
  }

  try {
    const parsed = JSON.parse(localGeminiModelPresetJson.value || '[]')
    form.geminiModelPreset = normalizeGeminiModelPreset(parsed)
    advancedGeminiPresetError.value = ''
  } catch {
    advancedGeminiPresetError.value = t('advancedGeminiPresetJsonError')
    return
  }

  form.maxConcurrency = localMaxConcurrency.value ?? 0
  form.testModelId = localTestModelId.value.trim() || DEFAULT_CONFIG.testModelId
  form.lbModelCooldownSeconds = Math.max(1, Math.floor(localLbModelCooldownSeconds.value ?? DEFAULT_CONFIG.lbModelCooldownSeconds))
  form.lbTransientBackoffSeconds = Math.max(1, Math.floor(localLbTransientBackoffSeconds.value ?? DEFAULT_CONFIG.lbTransientBackoffSeconds))
  form.ignoreProbeRequests = localIgnoreProbeRequests.value
  form.dropResponseMetadata = localDropResponseMetadata.value
  form.allowCountTokensFallbackEstimate = localAllowCountTokensFallbackEstimate.value
  form.enableCodexFastMode = localEnableCodexFastMode.value
  const bindModeChanged = form.allowExternalAccess !== localAllowExternalAccess.value
  form.allowExternalAccess = localAllowExternalAccess.value
  showAdvancedSettings.value = false

  // 避免由字段联动 watch 引发重复保存
  isSyncing.value = true
  updateSelectedEndpointConfig()
  const config = buildProxyConfig()
  isSyncing.value = false

  if (bindModeChanged && isRunning.value) {
    if (restartApplyTimer) {
      clearTimeout(restartApplyTimer)
      restartApplyTimer = null
    }
    lastAppliedConfigHash = ''
    try {
      await saveConfig(config)
      await restartProxy(config)
      lastAppliedConfigHash = configRuntimeHash({ ...config, force: false })
    } catch (error) {
      console.error(error)
    }
    return
  }

  persistConfig(config)
}

const resetCodexCapabilityPreset = () => {
  localCodexCapabilityJson.value = JSON.stringify(DEFAULT_CONFIG.codexEffortCapabilityMap, null, 2)
}

const resetGeminiModelPreset = () => {
  localGeminiModelPresetJson.value = JSON.stringify(DEFAULT_CONFIG.geminiModelPreset, null, 2)
}

const useDefaultPrompt = () => {
  form.customInjectionPrompt = DEFAULT_PROMPT_ZH
}

const handleSettingsUseDefault = () => {
  useDefaultPrompt()
}

const handleConfigImported = async () => {
  // 重新加载配置
  const savedConfig = await loadConfig()
  if (savedConfig) {
    const savedDefaultConverter = resolveSavedDefaultConverter(savedConfig as ProxyConfigV2)
    applyCodexClientConfig((savedConfig as ProxyConfigV2).codexConfig)
    // V2 defaults (non-breaking for old configs)
    form.proxyMode = (savedConfig as ProxyConfigV2).proxyMode || DEFAULT_PROXY_CONFIG_V2.proxyMode
    form.loadBalancer = normalizeLoadBalancerConfig(
      (savedConfig as ProxyConfigV2).loadBalancer,
      savedDefaultConverter,
    )
    if (savedConfig.port) form.port = savedConfig.port
    if (savedConfig.codexModel) {
      form.codexModel = migrateCodexModel(savedConfig.codexModel)
    }
    if (savedConfig.endpointOptions && savedConfig.endpointOptions.length > 0) {
      form.endpointOptions = savedConfig.endpointOptions.map((item) => ({
        ...item,
        codexModel: item.codexModel ? migrateCodexModel(item.codexModel) : item.codexModel,
        codexModelMapping: item.codexModelMapping
          ? migrateCodexModelMapping(item.codexModelMapping)
          : item.codexModelMapping,
        anthropicModelMapping: item.anthropicModelMapping
          ? normalizeAnthropicModelMapping(item.anthropicModelMapping)
          : item.anthropicModelMapping,
        openaiModelMapping: item.openaiModelMapping
          ? normalizeOpenaiModelMapping(item.openaiModelMapping)
          : item.openaiModelMapping,
      }))
      if (savedConfig.selectedEndpointId) {
        form.selectedEndpointId = savedConfig.selectedEndpointId
      }
      const hasSelected = form.endpointOptions.some((item) => item.id === form.selectedEndpointId)
      if (!hasSelected) {
        form.selectedEndpointId = form.endpointOptions[0].id
      }
    } else {
      const legacyOption: EndpointOption = {
        id: DEFAULT_ENDPOINT_OPTION.id,
        alias: 'aicodemirror',
        url: savedConfig.targetUrl || DEFAULT_ENDPOINT_OPTION.url,
        apiKey: savedConfig.apiKey || '',
      }
      form.endpointOptions = [legacyOption]
      form.selectedEndpointId = legacyOption.id
    }
    syncEndpointFromSelection(form)
    if (typeof savedConfig.customInjectionPrompt === 'string' && savedConfig.customInjectionPrompt.trim()) {
      form.customInjectionPrompt = savedConfig.customInjectionPrompt
    } else {
      useDefaultPrompt()
    }
    if (savedConfig.lang && (savedConfig.lang === 'zh' || savedConfig.lang === 'en')) {
      locale.value = savedConfig.lang
    }
    if (typeof savedConfig.maxConcurrency === 'number') {
      form.maxConcurrency = savedConfig.maxConcurrency
    }
    form.testModelId = typeof savedConfig.testModelId === 'string' && savedConfig.testModelId.trim()
      ? savedConfig.testModelId.trim()
      : DEFAULT_CONFIG.testModelId
    if (typeof savedConfig.lbModelCooldownSeconds === 'number') {
      form.lbModelCooldownSeconds = Math.max(1, Math.floor(savedConfig.lbModelCooldownSeconds))
    }
    if (typeof savedConfig.lbTransientBackoffSeconds === 'number') {
      form.lbTransientBackoffSeconds = Math.max(1, Math.floor(savedConfig.lbTransientBackoffSeconds))
    }
    if (savedConfig.codexModelMapping) {
      form.codexModelMapping = migrateCodexModelMapping({
        opus: savedConfig.codexModelMapping.opus || DEFAULT_CONFIG.codexModelMapping.opus,
        sonnet: savedConfig.codexModelMapping.sonnet || DEFAULT_CONFIG.codexModelMapping.sonnet,
        haiku: savedConfig.codexModelMapping.haiku || DEFAULT_CONFIG.codexModelMapping.haiku,
      })
    }
    if (savedConfig.reasoningEffort) {
      form.reasoningEffort = {
        opus: savedConfig.reasoningEffort.opus || DEFAULT_CONFIG.reasoningEffort.opus,
        sonnet: savedConfig.reasoningEffort.sonnet || DEFAULT_CONFIG.reasoningEffort.sonnet,
        haiku: savedConfig.reasoningEffort.haiku || DEFAULT_CONFIG.reasoningEffort.haiku,
      }
    }
    form.anthropicModelMapping = savedConfig.anthropicModelMapping
      ? normalizeAnthropicModelMapping(savedConfig.anthropicModelMapping)
      : { ...DEFAULT_CONFIG.anthropicModelMapping }
    form.openaiModelMapping = savedConfig.openaiModelMapping
      ? normalizeOpenaiModelMapping(savedConfig.openaiModelMapping)
      : { ...DEFAULT_CONFIG.openaiModelMapping }
    if (savedConfig.geminiReasoningEffort) {
      form.geminiReasoningEffort = {
        opus: savedConfig.geminiReasoningEffort.opus || DEFAULT_CONFIG.geminiReasoningEffort.opus,
        sonnet: savedConfig.geminiReasoningEffort.sonnet || DEFAULT_CONFIG.geminiReasoningEffort.sonnet,
        haiku: savedConfig.geminiReasoningEffort.haiku || DEFAULT_CONFIG.geminiReasoningEffort.haiku,
      }
    }
    if (savedConfig.codexEffortCapabilityMap) {
      form.codexEffortCapabilityMap = normalizeCapabilityMap(savedConfig.codexEffortCapabilityMap)
    }
    if (savedConfig.geminiModelPreset && Array.isArray(savedConfig.geminiModelPreset)) {
      form.geminiModelPreset = savedConfig.geminiModelPreset
    }
    if (typeof savedConfig.ignoreProbeRequests === 'boolean') {
      form.ignoreProbeRequests = savedConfig.ignoreProbeRequests
    }
    if (typeof savedConfig.dropResponseMetadata === 'boolean') {
      form.dropResponseMetadata = savedConfig.dropResponseMetadata
    }
    if (typeof savedConfig.allowCountTokensFallbackEstimate === 'boolean') {
      form.allowCountTokensFallbackEstimate = savedConfig.allowCountTokensFallbackEstimate
    }
    if (typeof savedConfig.enableCodexFastMode === 'boolean') {
      form.enableCodexFastMode = savedConfig.enableCodexFastMode
    }
    if (typeof savedConfig.allowExternalAccess === 'boolean') {
      form.allowExternalAccess = savedConfig.allowExternalAccess
    }
  }
}

const isSyncing = ref(false)

const selectedEndpointFor = (targetForm: typeof form | typeof codexForm) => {
  const matched = targetForm.endpointOptions.find((item) => item.id === targetForm.selectedEndpointId)
  return matched ?? targetForm.endpointOptions[0] ?? DEFAULT_ENDPOINT_OPTION
}

const isCodexTargetForm = (targetForm: typeof form | typeof codexForm) => targetForm === codexForm

const promoteEndpointToFront = (targetForm: typeof form | typeof codexForm, id: string) => {
  const index = targetForm.endpointOptions.findIndex((item) => item.id === id)
  if (index <= 0) return

  const selected = targetForm.endpointOptions[index]
  targetForm.endpointOptions = [selected, ...targetForm.endpointOptions.filter((item) => item.id !== id)]
}

const syncEndpointFromSelection = (targetForm: typeof form | typeof codexForm = activeForm.value) => {
  const endpoint = selectedEndpointFor(targetForm)
  targetForm.targetUrl = endpoint.url
  targetForm.apiKey = endpoint.apiKey
  if (isCodexTargetForm(targetForm)) {
    targetForm.converter = 'codex'
  } else if (endpoint.converter) {
    targetForm.converter = endpoint.converter
  }
  if (endpoint.codexModel) targetForm.codexModel = migrateCodexModel(endpoint.codexModel)
  if (endpoint.codexModelMapping) targetForm.codexModelMapping = migrateCodexModelMapping(endpoint.codexModelMapping)
  targetForm.anthropicModelMapping = endpoint.anthropicModelMapping
    ? normalizeAnthropicModelMapping(endpoint.anthropicModelMapping)
    : { ...DEFAULT_CONFIG.anthropicModelMapping }
  targetForm.openaiModelMapping = endpoint.openaiModelMapping
    ? normalizeOpenaiModelMapping(endpoint.openaiModelMapping)
    : { ...DEFAULT_CONFIG.openaiModelMapping }
  targetForm.openaiMaxTokensMapping = endpoint.openaiMaxTokensMapping
    ? { opus: endpoint.openaiMaxTokensMapping.opus ?? null, sonnet: endpoint.openaiMaxTokensMapping.sonnet ?? null, haiku: endpoint.openaiMaxTokensMapping.haiku ?? null }
    : { opus: null as number | null, sonnet: null as number | null, haiku: null as number | null }
  if (endpoint.codexEffortCapabilityMap) {
    targetForm.codexEffortCapabilityMap = normalizeCapabilityMap(endpoint.codexEffortCapabilityMap)
  }
  if (endpoint.geminiModelPreset) {
    targetForm.geminiModelPreset = normalizeGeminiModelPreset(endpoint.geminiModelPreset)
  }
  if (endpoint.reasoningEffort) targetForm.reasoningEffort = { ...endpoint.reasoningEffort }
  if (endpoint.geminiReasoningEffort) targetForm.geminiReasoningEffort = { ...endpoint.geminiReasoningEffort }
}

const handleSelectedEndpointChange = async (targetForm: typeof form | typeof codexForm) => {
  isSyncing.value = true
  promoteEndpointToFront(targetForm, targetForm.selectedEndpointId)
  syncEndpointFromSelection(targetForm)
  await nextTick()
  isSyncing.value = false
  persistConfig(buildProxyConfig())
}

// Watch for endpoint selection changes to load corresponding config
watch(() => form.selectedEndpointId, () => handleSelectedEndpointChange(form))
watch(() => codexForm.selectedEndpointId, () => handleSelectedEndpointChange(codexForm))

const updateSelectedEndpointConfig = (targetForm: typeof form | typeof codexForm = activeForm.value) => {
  targetForm.endpointOptions = targetForm.endpointOptions.map((item) => {
    if (item.id !== targetForm.selectedEndpointId) return item
    return {
      ...item,
      url: targetForm.targetUrl,
      apiKey: targetForm.apiKey,
      converter: isCodexTargetForm(targetForm) ? 'codex' : targetForm.converter,
      codexModel: targetForm.codexModel,
      codexModelMapping: { ...targetForm.codexModelMapping },
      anthropicModelMapping: { ...targetForm.anthropicModelMapping },
      openaiModelMapping: { ...targetForm.openaiModelMapping },
      openaiMaxTokensMapping: { ...targetForm.openaiMaxTokensMapping },
      codexEffortCapabilityMap: JSON.parse(JSON.stringify(targetForm.codexEffortCapabilityMap)),
      geminiModelPreset: [...targetForm.geminiModelPreset],
      reasoningEffort: { ...targetForm.reasoningEffort },
      geminiReasoningEffort: { ...targetForm.geminiReasoningEffort },
    }
  })
}

// Watch for changes in current form fields to update back to endpoint options
watch(
  [
    () => form.targetUrl,
    () => form.apiKey,
    () => form.converter,
    () => form.codexModel,
    () => form.codexModelMapping,
    () => form.anthropicModelMapping,
    () => form.openaiModelMapping,
    () => form.openaiMaxTokensMapping,
    () => form.codexEffortCapabilityMap,
    () => form.geminiModelPreset,
    () => form.reasoningEffort,
    () => form.geminiReasoningEffort,
  ],
  () => {
    if (isSyncing.value) return
    updateSelectedEndpointConfig(form)
    persistConfig(buildProxyConfig())
  },
  { deep: true }
)

watch(
  [
    () => codexForm.targetUrl,
    () => codexForm.apiKey,
    () => codexForm.imageGenerationEndpointOptions,
    () => codexForm.selectedImageGenerationEndpointId,
    () => codexForm.stripImageGenerationTool,
  ],
  () => {
    if (isSyncing.value) return
    updateSelectedEndpointConfig(codexForm)
    persistConfig(buildProxyConfig())
  },
  { deep: true }
)

const updateForm = (newForm: any) => {
  Object.assign(activeForm.value, newForm)
}

const editingEndpointId = ref('')
const editingImageGenEndpointId = ref('')
const isImageGenDialogMode = ref(false)

const currentEditingEndpoint = computed(() => {
  if (editingImageGenEndpointId.value) {
    const options = (codexForm as any).imageGenerationEndpointOptions || []
    return options.find((opt: any) => opt.id === editingImageGenEndpointId.value)
  }
  if (!editingEndpointId.value) return undefined
  return activeForm.value.endpointOptions.find(opt => opt.id === editingEndpointId.value)
})

const openAddEndpointDialog = () => {
  editingEndpointId.value = ''
  editingImageGenEndpointId.value = ''
  isImageGenDialogMode.value = false
  showEndpointDialog.value = true
}

const openAddImageGenEndpointDialog = () => {
  editingEndpointId.value = ''
  editingImageGenEndpointId.value = ''
  isImageGenDialogMode.value = true
  showEndpointDialog.value = true
}

const handleEditEndpoint = (id: string) => {
  editingEndpointId.value = id
  editingImageGenEndpointId.value = ''
  isImageGenDialogMode.value = false
  showEndpointDialog.value = true
}

const handleEditImageGenEndpoint = (id: string) => {
  editingEndpointId.value = ''
  editingImageGenEndpointId.value = id
  isImageGenDialogMode.value = true
  showEndpointDialog.value = true
}

const handleTestEndpoint = async (id: string) => {
  if (testingEndpointId.value) return
  const targetForm = activeForm.value
  const endpoint = targetForm.endpointOptions.find(opt => opt.id === id)
  if (!endpoint) return

  testingEndpointId.value = id
  try {
    updateSelectedEndpointConfig(targetForm)
    const result = await testEndpointModel(buildProxyConfig(false), id, activeClientMode.value)
    const elapsed = result.responseTimeMs != null ? `${result.responseTimeMs}ms` : '-'
    if (result.success) {
      const message = t('modelTestSuccess', {
        name: endpoint.alias,
        model: result.modelUsed,
        ms: elapsed,
      })
      pushLog(`[Test] ${message}`)
      alert(message)
      return
    }

    const reason = result.message || result.errorCategory || t('modelTestUnknownError')
    const message = t('modelTestFailed', {
      name: endpoint.alias,
      reason,
    })
    pushLog(`[Test][Error] ${message}`)
    alert(message)
  } catch (error) {
    const reason = typeof error === 'string'
      ? error
      : error instanceof Error
        ? error.message
        : JSON.stringify(error)
    const message = t('modelTestFailed', {
      name: endpoint.alias,
      reason,
    })
    pushLog(`[Test][Error] ${message}`)
    alert(message)
  } finally {
    testingEndpointId.value = ''
  }
}

const closeEndpointDialog = () => {
  showEndpointDialog.value = false
  editingEndpointId.value = ''
  editingImageGenEndpointId.value = ''
  isImageGenDialogMode.value = false
}

const handleEndpointSubmit = (endpointData: any) => {
  if (isImageGenDialogMode.value) {
    const codexFormRef = codexForm as any
    let options = codexFormRef.imageGenerationEndpointOptions || []
    if (editingImageGenEndpointId.value) {
      const index = options.findIndex((opt: any) => opt.id === editingImageGenEndpointId.value)
      if (index !== -1) {
        options[index] = { ...options[index], ...endpointData }
        codexFormRef.imageGenerationEndpointOptions = [...options]
      }
    } else {
      const nextId = `imgen-endpoint-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`
      options = [...options, { id: nextId, ...endpointData }]
      codexFormRef.imageGenerationEndpointOptions = options
      codexFormRef.selectedImageGenerationEndpointId = nextId
    }
    closeEndpointDialog()
    persistConfig(buildProxyConfig())
    return
  }

  const targetForm = activeForm.value
  if (editingEndpointId.value) {
    // Edit mode
    const index = targetForm.endpointOptions.findIndex(opt => opt.id === editingEndpointId.value)
    if (index !== -1) {
      targetForm.endpointOptions[index] = {
        ...targetForm.endpointOptions[index],
        ...endpointData,
        converter: isCodexTargetForm(targetForm) ? 'codex' : targetForm.endpointOptions[index].converter,
      }
      if (targetForm.selectedEndpointId === editingEndpointId.value) {
        syncEndpointFromSelection(targetForm)
      }
    }
  } else {
    // Add mode
    const nextId = `endpoint-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`
    const nextOption: EndpointOption = {
      id: nextId,
      ...endpointData,
      converter: isCodexTargetForm(targetForm) ? 'codex' : endpointData.converter || targetForm.converter,
      codexModel: endpointData.codexModel || targetForm.codexModel,
      codexModelMapping: endpointData.codexModelMapping || { ...targetForm.codexModelMapping },
      anthropicModelMapping: endpointData.anthropicModelMapping || { ...targetForm.anthropicModelMapping },
      openaiModelMapping: endpointData.openaiModelMapping || { ...targetForm.openaiModelMapping },
      codexEffortCapabilityMap: endpointData.codexEffortCapabilityMap || JSON.parse(JSON.stringify(targetForm.codexEffortCapabilityMap)),
      geminiModelPreset: endpointData.geminiModelPreset || [...targetForm.geminiModelPreset],
      reasoningEffort: endpointData.reasoningEffort || { ...targetForm.reasoningEffort },
      geminiReasoningEffort: endpointData.geminiReasoningEffort || { ...targetForm.geminiReasoningEffort },
    }

    targetForm.endpointOptions = [...targetForm.endpointOptions, nextOption]
    targetForm.selectedEndpointId = nextId
    syncEndpointFromSelection(targetForm)
  }
  closeEndpointDialog()
  persistConfig(buildProxyConfig())
}

const handleDeleteEndpoint = (id: string) => {
  if (isImageGenDialogMode.value) {
    const codexFormRef = codexForm as any
    let options = codexFormRef.imageGenerationEndpointOptions || []
    const index = options.findIndex((opt: any) => opt.id === id)
    if (index !== -1) {
      options.splice(index, 1)
      codexFormRef.imageGenerationEndpointOptions = [...options]
      if (codexFormRef.selectedImageGenerationEndpointId === id) {
        codexFormRef.selectedImageGenerationEndpointId = options.length > 0 ? options[0].id : ''
      }
      persistConfig(buildProxyConfig())
    }
    closeEndpointDialog()
    return
  }

  const targetForm = activeForm.value
  if (targetForm.endpointOptions.length <= 1) {
    alert(t('deleteLastEndpointError'))
    return
  }

  const index = targetForm.endpointOptions.findIndex(opt => opt.id === id)
  if (index !== -1) {
    targetForm.endpointOptions.splice(index, 1)
    if (targetForm.selectedEndpointId === id) {
      targetForm.selectedEndpointId = targetForm.endpointOptions[0].id
      syncEndpointFromSelection(targetForm)
    }
    persistConfig(buildProxyConfig())
  }
  closeEndpointDialog()
}

const shouldShowLog = (message: string) => {
  if (message.startsWith('[Stat]')) return false
  if (message.includes('[Error]')) return true
  if (message.includes('[Warn]') || message.includes('[Warning]')) return true
  if (message.startsWith('[Req]')) return true
  if (message.startsWith('[Route]')) return true
  if (message.startsWith('[LBStatus]')) return true
  if (message.startsWith('[LB]')) return true
  if (message.startsWith('[ReqPayload]')) return true
  if (message.startsWith('[RateLimit]')) return true
  if (message.startsWith('[Tokens]')) return true
  if (message.startsWith('[Metrics]')) return true
  if (message.includes('[System] Init success')) return true
  if (message.includes('Runtime config hot-updated')) return true
  if (message.includes('[Request] Sending request')) return true
  return false
}

const pushLog = (message: string) => {
  if (!shouldShowLog(message)) return
  const nextLog: LogItem = {
    time: new Date().toLocaleTimeString(),
    content: message,
  }
  logs.value = [...logs.value, nextLog].slice(-50)
}

const tryCountModelStat = (message: string) => {
  if (!message.startsWith('[Stat] model_request:')) return
  const family = message.replace('[Stat] model_request:', '').trim()
  if (family === 'opus') modelRequestStats.opus += 1
  if (family === 'sonnet') modelRequestStats.sonnet += 1
  if (family === 'haiku') modelRequestStats.haiku += 1
}

const tryUpdateLbAvailability = (message: string) => {
  if (!message.startsWith('[LBStatus]')) return

  const payload = message.replace('[LBStatus]', '').trim()
  if (!payload) return

  const kv: Record<string, string> = {}
  payload.split(/\s+/).forEach((token) => {
    const index = token.indexOf('=')
    if (index <= 0) return
    const key = token.slice(0, index)
    const value = token.slice(index + 1)
    if (key) kv[key] = value
  })

  const routeKey = kv.key
  const state = (kv.state || '').toLowerCase()
  if (!routeKey || !state) return

  const nextAvailability = state !== 'unavailable'
  lbAvailabilityMap.value = {
    ...lbAvailabilityMap.value,
    [routeKey]: nextAvailability,
  }
}

const resetDefaults = () => {
  if (activeClientMode.value === 'codex') {
    codexForm.endpointOptions = cloneEndpointOptions(DEFAULT_CODEX_CLIENT_CONFIG.endpointOptions)
    codexForm.selectedEndpointId = DEFAULT_CODEX_CLIENT_CONFIG.selectedEndpointId
    codexForm.targetUrl = DEFAULT_CODEX_CLIENT_CONFIG.targetUrl
    codexForm.apiKey = DEFAULT_CODEX_CLIENT_CONFIG.apiKey
    codexForm.converter = DEFAULT_CODEX_CLIENT_CONFIG.converter
    codexForm.proxyMode = 'single'
    codexForm.imageGenerationEndpointOptions = cloneEndpointOptions(DEFAULT_CODEX_CLIENT_CONFIG.imageGenerationEndpointOptions || [])
    codexForm.selectedImageGenerationEndpointId = DEFAULT_CODEX_CLIENT_CONFIG.selectedImageGenerationEndpointId || ''
    codexForm.stripImageGenerationTool = DEFAULT_CODEX_CLIENT_CONFIG.stripImageGenerationTool || false
    syncEndpointFromSelection(codexForm)
    persistConfig(buildProxyConfig())
    return
  }

  form.port = DEFAULT_CONFIG.port
  form.endpointOptions = [...DEFAULT_CONFIG.endpointOptions]
  form.selectedEndpointId = DEFAULT_CONFIG.selectedEndpointId
  syncEndpointFromSelection(form)
  form.converter = DEFAULT_CONFIG.converter
  form.codexModel = DEFAULT_CONFIG.codexModel
  form.codexModelMapping = { ...DEFAULT_CONFIG.codexModelMapping }
  form.anthropicModelMapping = { ...DEFAULT_CONFIG.anthropicModelMapping }
  form.openaiModelMapping = { ...DEFAULT_CONFIG.openaiModelMapping }
  form.codexEffortCapabilityMap = JSON.parse(JSON.stringify(DEFAULT_CONFIG.codexEffortCapabilityMap))
  form.geminiModelPreset = [...DEFAULT_CONFIG.geminiModelPreset]
  form.reasoningEffort = { ...DEFAULT_CONFIG.reasoningEffort }
  form.geminiReasoningEffort = { ...DEFAULT_CONFIG.geminiReasoningEffort }
  form.maxConcurrency = DEFAULT_CONFIG.maxConcurrency
  form.lbModelCooldownSeconds = DEFAULT_CONFIG.lbModelCooldownSeconds
  form.lbTransientBackoffSeconds = DEFAULT_CONFIG.lbTransientBackoffSeconds
  form.ignoreProbeRequests = DEFAULT_CONFIG.ignoreProbeRequests
  form.dropResponseMetadata = DEFAULT_CONFIG.dropResponseMetadata
  form.allowCountTokensFallbackEstimate = DEFAULT_CONFIG.allowCountTokensFallbackEstimate
  form.enableCodexFastMode = DEFAULT_CONFIG.enableCodexFastMode
  form.allowExternalAccess = DEFAULT_CONFIG.allowExternalAccess
  form.proxyMode = DEFAULT_PROXY_CONFIG_V2.proxyMode
  form.loadBalancer = {
    ...DEFAULT_PROXY_CONFIG_V2.loadBalancer,
    lbProfiles: [...DEFAULT_PROXY_CONFIG_V2.loadBalancer.lbProfiles],
    lbEndpointConfigs: { ...DEFAULT_PROXY_CONFIG_V2.loadBalancer.lbEndpointConfigs },
  }
  useDefaultPrompt()
}

const buildCodexConfig = (): CodexClientConfig => ({
  targetUrl: codexForm.targetUrl,
  apiKey: codexForm.apiKey,
  endpointOptions: forceCodexEndpointOptions(codexForm.endpointOptions),
  selectedEndpointId: codexForm.selectedEndpointId,
  converter: 'codex',
  proxyMode: 'single',
  imageGenerationEndpointOptions: cloneEndpointOptions(codexForm.imageGenerationEndpointOptions || []),
  selectedImageGenerationEndpointId: codexForm.selectedImageGenerationEndpointId || '',
  stripImageGenerationTool: codexForm.stripImageGenerationTool,
})

const buildProxyConfig = (force = false): ProxyConfigV2 => ({
  port: form.port,
  targetUrl: form.targetUrl,
  apiKey: form.apiKey,
  endpointOptions: form.endpointOptions,
  selectedEndpointId: form.selectedEndpointId,
  converter: form.converter,
  codexModel: form.codexModel,
  codexModelMapping: form.codexModelMapping,
  anthropicModelMapping: form.anthropicModelMapping,
  openaiModelMapping: form.openaiModelMapping,
  openaiMaxTokensMapping: form.openaiMaxTokensMapping,
  codexEffortCapabilityMap: form.codexEffortCapabilityMap,
  geminiModelPreset: form.geminiModelPreset,
  maxConcurrency: form.maxConcurrency,
  testModelId: form.testModelId,
  lbModelCooldownSeconds: form.lbModelCooldownSeconds,
  lbTransientBackoffSeconds: form.lbTransientBackoffSeconds,
  ignoreProbeRequests: form.ignoreProbeRequests,
  dropResponseMetadata: form.dropResponseMetadata,
  allowCountTokensFallbackEstimate: form.allowCountTokensFallbackEstimate,
  enableCodexFastMode: form.enableCodexFastMode,
  allowExternalAccess: form.allowExternalAccess,
  reasoningEffort: form.reasoningEffort,
  geminiReasoningEffort: form.geminiReasoningEffort,
  customInjectionPrompt: form.customInjectionPrompt,
  lang: locale.value,
  force,
  proxyMode: form.proxyMode,
  loadBalancer: form.loadBalancer,
  codexConfig: buildCodexConfig(),
})

const configRuntimeHash = (config: ProxyConfigV2) => JSON.stringify(config)

const scheduleApplyRunningConfig = (config: ProxyConfigV2) => {
  if (!isRunning.value) return

  const nextConfig = { ...config, force: false }
  const nextHash = configRuntimeHash(nextConfig)
  if (nextHash === lastAppliedConfigHash) return

  if (restartApplyTimer) {
    clearTimeout(restartApplyTimer)
  }

  restartApplyTimer = setTimeout(() => {
    if (!isRunning.value) return
    applyProxyConfig(nextConfig)
      .then(() => {
        lastAppliedConfigHash = nextHash
      })
      .catch(console.error)
  }, 350)
}

const persistConfig = (config: ProxyConfigV2 = buildProxyConfig()) => {
  saveConfig(config).catch(console.error)
  scheduleApplyRunningConfig(config)
}

const toggleProxy = () => {
  if (isRunning.value) {
    if (restartApplyTimer) {
      clearTimeout(restartApplyTimer)
      restartApplyTimer = null
    }
    lastAppliedConfigHash = ''
    stopProxy().catch(console.error)
  } else {
    const config = buildProxyConfig(false)
    startProxy(config)
      .then(() => {
        lastAppliedConfigHash = configRuntimeHash(config)
      })
      .catch(console.error)
  }
}

const clearLogs = () => {
  logs.value = []
}

// Version checking
const parseVersionParts = (version: string) => {
  const cleaned = version.trim().replace(/^v/i, '')
  const parts = cleaned.split('.')
  const normalized = [0, 0, 0]
  for (let i = 0; i < 3; i += 1) {
    const value = Number(parts[i])
    normalized[i] = Number.isFinite(value) ? value : 0
  }
  return normalized
}

const compareSemver = (current: string, latest: string) => {
  const currentParts = parseVersionParts(current)
  const latestParts = parseVersionParts(latest)
  for (let i = 0; i < 3; i += 1) {
    if (latestParts[i] > currentParts[i]) return 1
    if (latestParts[i] < currentParts[i]) return -1
  }
  return 0
}

const extractTagName = (value: string) => {
  const match = value.match(/\/tag\/(v?\d+\.\d+\.\d+)/i)
  return match ? match[1] : ''
}

const fetchLatestReleaseFromWeb = () => {
  const url = 'https://github.com/J1aDong/codexProxy/releases/latest'
  return fetch(url, {
    method: 'GET',
    redirect: 'follow'
  })
    .then((response) => {
      if (!response.ok) {
        throw new Error(`status ${response.status}`)
      }
      const tagFromUrl = extractTagName(response.url)
      if (tagFromUrl) return tagFromUrl
      return response.text().then((html) => {
        const tagFromHtml = extractTagName(html)
        if (!tagFromHtml) {
          throw new Error('missing tag')
        }
        return tagFromHtml
      })
    })
}

const fetchLatestRelease = () => {
  updateStatus.value = 'checking'
  updateError.value = ''
  updateRequestId.value += 1
  const requestId = updateRequestId.value
  const apiUrl = 'https://api.github.com/repos/J1aDong/codexProxy/releases/latest'
  return fetch(apiUrl, {
    method: 'GET',
    headers: {
      Accept: 'application/vnd.github+json',
      'X-GitHub-Api-Version': '2022-11-28',
      'User-Agent': 'codex-proxy-tauri'
    }
  })
    .then((response) => {
      if (!response.ok) {
        if (response.status === 403) {
          const remaining = response.headers.get('x-ratelimit-remaining')
          if (remaining === '0') {
            throw new Error('rate_limited')
          }
        }
        throw new Error(`status ${response.status}`)
      }
      return response.json()
    })
    .then((data) => {
      const tagName = typeof data?.tag_name === 'string' ? data.tag_name : ''
      if (!tagName) {
        throw new Error('missing tag')
      }
      return tagName
    })
    .catch((error) => {
      if (error instanceof Error && error.message === 'rate_limited') {
        return fetchLatestReleaseFromWeb()
      }
      throw error
    })
    .then((tagName) => {
      if (requestId !== updateRequestId.value) return
      latestVersion.value = tagName.replace(/^v/i, '')
      updateStatus.value = compareSemver(appVersion, latestVersion.value) === 1
        ? 'available'
        : 'latest'
    })
    .catch((error) => {
      if (requestId !== updateRequestId.value) return
      updateStatus.value = 'failed'
      updateError.value = typeof error === 'string'
        ? error
        : error instanceof Error
          ? error.message
          : JSON.stringify(error)
    })
}

const openReleasePage = () => {
  open(RELEASES_URL).catch(console.error)
}

onMounted(() => {
  loadConfig()
    .then((savedConfig) => {
      if (savedConfig) {
        const savedDefaultConverter = resolveSavedDefaultConverter(savedConfig as ProxyConfigV2)
        applyCodexClientConfig((savedConfig as ProxyConfigV2).codexConfig)
        if (savedConfig.port) form.port = savedConfig.port
        if (savedConfig.codexModel) {
          form.codexModel = migrateCodexModel(savedConfig.codexModel)
        }
        if (savedConfig.proxyMode) {
          form.proxyMode = savedConfig.proxyMode
        }
        form.loadBalancer = normalizeLoadBalancerConfig(
          savedConfig.loadBalancer,
          savedDefaultConverter,
        )
        if (savedConfig.endpointOptions && savedConfig.endpointOptions.length > 0) {
          form.endpointOptions = savedConfig.endpointOptions.map((item) => ({
            ...item,
            codexModel: item.codexModel ? migrateCodexModel(item.codexModel) : item.codexModel,
            codexModelMapping: item.codexModelMapping
              ? migrateCodexModelMapping(item.codexModelMapping)
              : item.codexModelMapping,
            anthropicModelMapping: item.anthropicModelMapping
              ? normalizeAnthropicModelMapping(item.anthropicModelMapping)
              : item.anthropicModelMapping,
            openaiModelMapping: item.openaiModelMapping
              ? normalizeOpenaiModelMapping(item.openaiModelMapping)
              : item.openaiModelMapping,
          }))
          if (savedConfig.selectedEndpointId) {
            form.selectedEndpointId = savedConfig.selectedEndpointId
          }
          const hasSelected = form.endpointOptions.some((item) => item.id === form.selectedEndpointId)
          if (!hasSelected) {
            form.selectedEndpointId = form.endpointOptions[0].id
          }
        } else {
          const legacyOption: EndpointOption = {
            id: DEFAULT_ENDPOINT_OPTION.id,
            alias: 'aicodemirror',
            url: savedConfig.targetUrl || DEFAULT_ENDPOINT_OPTION.url,
            apiKey: savedConfig.apiKey || '',
          }
          form.endpointOptions = [legacyOption]
          form.selectedEndpointId = legacyOption.id
        }
        syncEndpointFromSelection(form)
        if (typeof savedConfig.customInjectionPrompt === 'string' && savedConfig.customInjectionPrompt.trim()) {
          form.customInjectionPrompt = savedConfig.customInjectionPrompt
        } else {
          useDefaultPrompt()
        }
        if (savedConfig.lang && (savedConfig.lang === 'zh' || savedConfig.lang === 'en')) {
          locale.value = savedConfig.lang
        }
        if (typeof savedConfig.maxConcurrency === 'number') {
          form.maxConcurrency = savedConfig.maxConcurrency
        }
        if (typeof savedConfig.testModelId === 'string' && savedConfig.testModelId.trim()) {
          form.testModelId = savedConfig.testModelId.trim()
        }
        if (typeof savedConfig.lbModelCooldownSeconds === 'number') {
          form.lbModelCooldownSeconds = Math.max(1, Math.floor(savedConfig.lbModelCooldownSeconds))
        }
        if (typeof savedConfig.lbTransientBackoffSeconds === 'number') {
          form.lbTransientBackoffSeconds = Math.max(1, Math.floor(savedConfig.lbTransientBackoffSeconds))
        }
        if (savedConfig.codexModelMapping) {
          form.codexModelMapping = migrateCodexModelMapping({
            opus: savedConfig.codexModelMapping.opus || DEFAULT_CONFIG.codexModelMapping.opus,
            sonnet: savedConfig.codexModelMapping.sonnet || DEFAULT_CONFIG.codexModelMapping.sonnet,
            haiku: savedConfig.codexModelMapping.haiku || DEFAULT_CONFIG.codexModelMapping.haiku,
          })
        }
        if (savedConfig.reasoningEffort) {
          form.reasoningEffort = { ...form.reasoningEffort, ...savedConfig.reasoningEffort }
        }
        form.anthropicModelMapping = savedConfig.anthropicModelMapping
          ? normalizeAnthropicModelMapping(savedConfig.anthropicModelMapping)
          : { ...DEFAULT_CONFIG.anthropicModelMapping }
        form.openaiModelMapping = savedConfig.openaiModelMapping
          ? normalizeOpenaiModelMapping(savedConfig.openaiModelMapping)
          : { ...DEFAULT_CONFIG.openaiModelMapping }
        if (savedConfig.codexEffortCapabilityMap) {
          form.codexEffortCapabilityMap = normalizeCapabilityMap(savedConfig.codexEffortCapabilityMap)
        }
        if (savedConfig.geminiModelPreset) {
          form.geminiModelPreset = normalizeGeminiModelPreset(savedConfig.geminiModelPreset)
        }
        if (typeof savedConfig.ignoreProbeRequests === 'boolean') {
          form.ignoreProbeRequests = savedConfig.ignoreProbeRequests
        }
        if (typeof savedConfig.dropResponseMetadata === 'boolean') {
          form.dropResponseMetadata = savedConfig.dropResponseMetadata
        }
        if (typeof savedConfig.allowCountTokensFallbackEstimate === 'boolean') {
          form.allowCountTokensFallbackEstimate = savedConfig.allowCountTokensFallbackEstimate
        }
        if (typeof savedConfig.enableCodexFastMode === 'boolean') {
          form.enableCodexFastMode = savedConfig.enableCodexFastMode
        }
        if (typeof savedConfig.allowExternalAccess === 'boolean') {
          form.allowExternalAccess = savedConfig.allowExternalAccess
        }
        localMaxConcurrency.value = form.maxConcurrency
        localTestModelId.value = form.testModelId
        localLbModelCooldownSeconds.value = form.lbModelCooldownSeconds
        localLbTransientBackoffSeconds.value = form.lbTransientBackoffSeconds
        localIgnoreProbeRequests.value = form.ignoreProbeRequests
        localDropResponseMetadata.value = form.dropResponseMetadata
        localAllowCountTokensFallbackEstimate.value = form.allowCountTokensFallbackEstimate
        localEnableCodexFastMode.value = form.enableCodexFastMode
        localAllowExternalAccess.value = form.allowExternalAccess
      } else {
        syncEndpointFromSelection(form)
        syncEndpointFromSelection(codexForm)
        useDefaultPrompt()
        persistConfig(buildProxyConfig())
      }
    })
    .catch(console.error)

  // Listen for proxy status
  listen<string>('proxy-status', (event) => {
    isRunning.value = event.payload === 'running'
    if (!isRunning.value) {
      lastAppliedConfigHash = ''
      if (restartApplyTimer) {
        clearTimeout(restartApplyTimer)
        restartApplyTimer = null
      }
    } else if (!lastAppliedConfigHash) {
      lastAppliedConfigHash = configRuntimeHash(buildProxyConfig(false))
    }
  }).then(unlisten => unlisteners.push(unlisten))

  // Listen for proxy logs
  listen<string>('proxy-log', (event) => {
    const message = event.payload
    tryCountModelStat(message)
    tryUpdateLbAvailability(message)
    pushLog(message)
  }).then(unlisten => unlisteners.push(unlisten))

  // Listen for port-in-use
  listen<number>('port-in-use', (event) => {
    const port = event.payload
    const confirmed = confirm(
      t('portInUse', { port })
    )
    if (confirmed) {
      const config = buildProxyConfig(true)
      startProxy(config)
        .then(() => {
          lastAppliedConfigHash = configRuntimeHash({ ...config, force: false })
        })
        .catch(console.error)
    } else {
      isRunning.value = false
    }
  }).then(unlisten => unlisteners.push(unlisten))
})

onUnmounted(() => {
  if (restartApplyTimer) {
    clearTimeout(restartApplyTimer)
    restartApplyTimer = null
  }
  unlisteners.forEach(unlisten => unlisten())
})

watch(
  [
    () => form.port,
    () => form.maxConcurrency,
    () => form.lbModelCooldownSeconds,
    () => form.lbTransientBackoffSeconds,
    () => form.ignoreProbeRequests,
    () => form.dropResponseMetadata,
    () => form.allowCountTokensFallbackEstimate,
    () => form.proxyMode,
    () => form.loadBalancer,
  ],
  () => {
    if (!isSyncing.value) {
      persistConfig(buildProxyConfig())
    }
  },
  { deep: true }
)
</script>

<style scoped>
.app-container {
  min-height: 100vh;
  background-color: #f5f5f7;
  font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", "Helvetica Neue", Arial, sans-serif;
}

.app-container.dark {
  background-color: #0a0a0f;
}

.main-content {
  max-width: 600px;
  margin: 0 auto;
  padding: 40px 20px;
}
</style>
