<script setup lang="ts">
import { ref, computed, onMounted, onBeforeUnmount, markRaw } from 'vue'
import { useRouter } from 'vue-router'
import {
  Button, Input, Modal, Switch, Tag, Popconfirm, Tabs, TabPane, message, Select,
} from 'ant-design-vue'
import {
  ThunderboltOutlined, DeleteOutlined, SearchOutlined,
  EditOutlined, ExperimentOutlined, DownOutlined, UpOutlined, ShopOutlined, ApiOutlined,
  MessageOutlined, RobotOutlined,
} from '@ant-design/icons-vue'
import { api, listAgents } from '../api'
import PageSkeleton from '../components/common/PageSkeleton.vue'
import EmptyState from '../components/common/EmptyState.vue'
import AttachToAgentDialog from '../components/common/AttachToAgentDialog.vue'
import PluginSurface from '../components/plugins/PluginSurface.vue'
import { pluginUiEntry } from '../components/plugins/pluginEntry'
import { bindingUsageOf, collectBindingUsage, type BindingUsage } from '../utils/kbUsage'
import { getPluginAllowlist, updatePluginAllowlist } from '../api/admin'
import { listZcodePlugins, type ZcodePluginPackage } from '../api/zcodePlugins'
import { listBuiltinPlugins, type BuiltinPlugin } from '../api/plugins'

import { useI18n } from 'vue-i18n'
import { serverErrorMessage, serverErrorDetail, errorDetail } from '../utils/apiError'
import { useAuthStore } from '../stores/auth'

import { errorMessageText, errorStatus } from '../utils/apiError'
const { t } = useI18n()
interface Plugin {
  name: string
  /** 传输方式：空串 = stdio（与后端 `pluginTransport` 的归一化口径一致）。 */
  transport?: string
  command: string
  args?: string[]
  env?: Record<string, string>
  /** http_sse 传输的 MCP 端点；可能与 command 互斥。 */
  url?: string
  description?: string
  version?: string
  status: string
  /** 用户级「每插件一次性授权」：是否已被本用户确认可执行（后端 plugins.json 的 approved）。 */
  approved?: boolean
  /** 插件级 OAuth 客户端配置（仅 http_sse 有意义）。client_secret 列表返回时已脱敏。 */
  oauth?: {
    client_id?: string
    client_secret?: string
    scopes?: string
    redirect_uri?: string
  }
}

const router = useRouter()
const loading = ref(true)
const error = ref(false)
const plugins = ref<Plugin[]>([])
const searchQuery = ref('')
const expanded = ref<Set<string>>(new Set())
const activeTab = ref('plugins')

// ── 内置 MCP 插件（xerj 等）：随应用分发，只读展示可用性 ──
const builtinPlugins = ref<BuiltinPlugin[]>([])

async function loadBuiltinPlugins() {
  try {
    builtinPlugins.value = await listBuiltinPlugins()
  } catch {
    builtinPlugins.value = []
  }
}

// ── 内置 ZCode 插件包（只读清单 + 许可证门禁结果） ──
const zcodeLoading = ref(false)
const zcodeError = ref(false)
const zcodePackages = ref<ZcodePluginPackage[]>([])
const zcodeSurfaceOpen = ref(false)
const zcodeSurfacePlugin = ref('')
const zcodeSurfaceEntry = ref('index.html')
const zcodeSurfaceTitle = ref('')

async function loadZcodePackages() {
  zcodeLoading.value = true
  zcodeError.value = false
  try {
    zcodePackages.value = await listZcodePlugins()
  } catch {
    zcodeError.value = true
    zcodePackages.value = []
  } finally {
    zcodeLoading.value = false
  }
}

function zcodeEntryOf(pkg: ZcodePluginPackage): string {
  // 入口解析与聊天侧栏共用一份（components/plugins/pluginEntry.ts）：
  // 同一个包在两处打开时不能落到不同的入口文件。
  return pluginUiEntry(pkg.ui_meta)
}

function openZcodeSurface(pkg: ZcodePluginPackage) {
  zcodeSurfacePlugin.value = pkg.name
  zcodeSurfaceEntry.value = zcodeEntryOf(pkg)
  zcodeSurfaceTitle.value = `${pkg.name} ${pkg.version}`
  zcodeSurfaceOpen.value = true
}

// ── 反向引用：这些插件被哪些 Agent 装配（agents.plugins）──
// 与知识库用同一套实现（utils/kbUsage 的 collectBindingUsage）；拉失败只让这一项为空，
// 不影响插件列表本身。
const pluginUsage = ref<Map<string, BindingUsage>>(new Map())

async function loadPluginUsage() {
  try {
    const agents = (await listAgents()) as unknown as readonly Record<string, unknown>[]
    pluginUsage.value = collectBindingUsage(agents, 'plugins')
  } catch {
    pluginUsage.value = new Map()
  }
}

/** 卡片上的用量摘要；没有被引用时返回空串（不显示空徽标） */
function usageLabel(name: string): string {
  const { agents } = bindingUsageOf(pluginUsage.value, name)
  return agents.length ? t('agent.n_agents', { n: agents.length }) : ''
}

/** 悬浮提示：具体是谁在用 */
function usageTitle(name: string): string {
  const { agents } = bindingUsageOf(pluginUsage.value, name)
  return agents.length ? `Agent：${agents.join('、')}` : ''
}

// 新建/编辑
const editorOpen = ref(false)
const editingName = ref('')
const form = ref({
  name: '',
  /** "" = stdio；"http_sse" = HTTP 端点。与后端 `pluginTransport` 的归一化一致。 */
  transport: '',
  command: '', argsText: '', envText: '',
  url: '',
  description: '', version: '1.0.0',
  /** OAuth（仅 http_sse）：这些字段属于插件条目，不是全局配置。 */
  oauthClientId: '', oauthClientSecret: '', oauthScopes: '', oauthRedirectUri: '',
})
/** 当前编辑的是否为 HTTP 传输（决定显示 command/args 还是 url）。 */
const isHttp = computed(() => form.value.transport === 'http_sse')
const saving = ref(false)

// 测试
const testingName = ref('')
interface TestResult {
  ok: boolean
  message: string
  /** 后端结构化返回：命令被放行名单挡下（code = plugin_command_not_allowed） */
  command?: string
  /** 该命令的放行来自部署 env（后台改不了，需改环境变量并重启） */
  fromEnv?: boolean
}
const testResults = ref<Record<string, TestResult>>({})

// 「一键加入白名单」：装完市场插件点测试连接被拒时，管理员可在原地加白，
// 不必去改部署 env 再重启网关 + 引擎（见 internal/api/plugin_allowlist.go）。
const authStore = useAuthStore()
const allowlistingName = ref('')

async function addToAllowlist(p: Plugin) {
  const result = testResults.value[p.name]
  const command = result?.command?.trim()
  if (!command) return
  if (result.fromEnv) {
    message.warning(t('common.plugin_command_allowlist_env_locked'))
    return
  }
  allowlistingName.value = p.name
  try {
    // 读当前**文件**部分再追加：后端 PUT 是整体替换，直接传 [command] 会
    // 把管理员之前加白的其它命令一并删掉。
    const current = await getPluginAllowlist()
    const next = Array.from(new Set([...(current.file_commands || []), command]))
    await updatePluginAllowlist(next)
    message.success(t('common.plugin_command_added_to_allowlist', { command }))
    // 立刻重试，让用户看到真实的连接结果（而不是只看到"已加入白名单"）
    await testPlugin(p)
  } catch (e) {
    message.error(serverErrorMessage(e, t('errors.operation_failed')))
  } finally {
    allowlistingName.value = ''
  }
}

onMounted(() => {
  loadPlugins()
  loadPluginUsage()
  loadAuthorization()
  loadZcodePackages()
  loadBuiltinPlugins()
  // OAuth 授权在**系统浏览器**里完成（第三方域名不留在应用内）。用户切回来时
  // 窗口重新获得焦点，正是刷新授权状态的时机 —— 否则徽标会一直停在「需授权」，
  // 让人以为授权没成功。
  window.addEventListener('focus', refreshOAuthStatus)
})

onBeforeUnmount(() => {
  window.removeEventListener('focus', refreshOAuthStatus)
})

/** 窗口回到前台时刷新 OAuth 状态（失败静默，同 loadOAuthStatus）。 */
function refreshOAuthStatus() {
  if (!plugins.value.length) return
  void loadOAuthStatus(plugins.value)
}


const filtered = computed(() => {
  const q = searchQuery.value.trim().toLowerCase()
  if (!q) return plugins.value
  return plugins.value.filter(p =>
    (p.name || '').toLowerCase().includes(q) || (p.description || '').toLowerCase().includes(q))
})

async function loadPlugins() {
  loading.value = true
  error.value = false
  try {
    const res = await api.get('/v1/plugins')
    plugins.value = res.data?.data || []
    await loadOAuthStatus(plugins.value)
  } catch {
    error.value = true
    message.error(t('errors.failed_to_fetch_plugin_list'))
  } finally {
    loading.value = false
  }
}

// ── #10 MCP OAuth：授权状态 / 发起 / 撤销 ──
//
// 与上面的「授权插件执行」（approved）是**两件事**：
//   approved  = 用户同意在这台机器上运行该 server（本地闸）；
//   oauth     = server 的远端要求 OAuth，浏览器跳一次第三方同意（远端闸）。
// 顺序固定：先 approved，才能发起 oauth（后端 begin 会 409）。
interface OAuthStatus {
  authorized: boolean
  scope?: string
  expired?: boolean
}

const oauthStatus = ref<Record<string, OAuthStatus>>({})
const oauthBusy = ref('')

/**
 * 拉取 http_sse 插件的授权状态。
 *
 * 失败**静默**：状态只是个徽标，引擎未就绪时不该让整个插件页报错。
 */
async function loadOAuthStatus(list: Plugin[]) {
  // 只查真正配了 OAuth 的插件：没配 client_id 的 server 不涉及远端授权，
  // 给它显示「需授权」会误导用户去点一个用不上的按钮。
  const oauthPlugins = list.filter(p => p.transport === 'http_sse' && p.oauth?.client_id)
  await Promise.all(oauthPlugins.map(async (p) => {
    try {
      const res = await api.get(`/v1/plugins/${encodeURIComponent(p.name)}/oauth/status`)
      oauthStatus.value[p.name] = res.data?.data || { authorized: false }
    } catch {
      oauthStatus.value[p.name] = { authorized: false }
    }
  }))
}

/** 该插件是否走远端 OAuth（决定徽标/按钮是否出现）。 */
function hasOAuth(p: Plugin): boolean {
  return p.transport === 'http_sse' && !!p.oauth?.client_id
}

/**
 * 发起 OAuth：后端返回授权地址，交给系统浏览器打开。
 *
 * 用 `window.open` 而不是应用内跳转：授权服务器是第三方域名，主进程的
 * `setWindowOpenHandler` 会把它交给系统浏览器（见 AboutPanel 的注释），
 * 会话不会离开本应用。
 */
async function authorizeOAuth(p: Plugin) {
  oauthBusy.value = p.name
  try {
    const res = await api.post(`/v1/plugins/${encodeURIComponent(p.name)}/oauth/begin`, {})
    const authorizeUrl = res.data?.data?.authorize_url
    if (!authorizeUrl) {
      message.error(t('errors.operation_failed'))
      return
    }
    window.open(String(authorizeUrl), '_blank', 'noopener')
    message.info(t('common.mcp_oauth_browser_hint'))
  } catch (e) {
    message.error(serverErrorMessage(e, t('errors.operation_failed')))
  } finally {
    oauthBusy.value = ''
  }
}

async function revokeOAuth(p: Plugin) {
  oauthBusy.value = p.name
  try {
    const res = await api.delete(`/v1/plugins/${encodeURIComponent(p.name)}/oauth`)
    oauthStatus.value[p.name] = { authorized: false }
    // 引擎返回 remote 三态：远端撤销成功 / 该 server 未声明撤销端点 / 远端失败。
    // 后两种都不能说成「已撤销」—— 用户会以为第三方那边也没了。
    const remote = res.data?.data?.remote
    if (remote === 'remote_failed') {
      message.warning(t('common.mcp_oauth_revoked_local_only'))
    } else if (remote === 'local_only') {
      message.info(t('common.mcp_oauth_revoked_local_only'))
    } else {
      message.success(t('common.mcp_oauth_revoked'))
    }
  } catch (e) {
    message.error(serverErrorMessage(e, t('errors.operation_failed')))
  } finally {
    oauthBusy.value = ''
  }
}

// ── 用户级授权：总开关 + 每插件一次性授权 ──
// 语义（见 internal/api/plugin_handler.go 的 checkPluginExecutionAllowed）：
//   执行插件 = 命令形态合法 ∧ 运维白名单（若配置）命中 ∧ 本用户总开关开启 ∧ 该插件已授权。
// 创建/更新不再受此限制 —— 插件可先存下来（未授权状态），真正执行时才需要全部通过。
const commandsEnabled = ref(false)

async function loadAuthorization() {
  try {
    const res = await api.get('/v1/plugins/authorization')
    commandsEnabled.value = !!res.data?.data?.commands_enabled
  } catch {
    commandsEnabled.value = false
  }
}

async function toggleCommandsEnabled(v: boolean) {
  try {
    const res = await api.put('/v1/plugins/authorization', { commands_enabled: v })
    commandsEnabled.value = !!res.data?.data?.commands_enabled
    message.success(commandsEnabled.value ? t('common.allow_plugin_commands') : t('common.disabled'))
  } catch (e) {
    message.error(serverErrorMessage(e, t('errors.operation_failed')))
    await loadAuthorization()
  }
}

async function approvePlugin(p: Plugin, v: boolean) {
  try {
    const res = await api.post(`/v1/plugins/${encodeURIComponent(p.name)}/approve`, { approved: v })
    p.approved = !!res.data?.data?.approved
    message.success(p.approved ? t('common.authorized') : t('common.revoke_authorization'))
  } catch (e) {
    message.error(serverErrorMessage(e, t('errors.operation_failed')))
  }
}

function toggleExpanded(name: string) {
  const next = new Set(expanded.value)
  if (next.has(name)) next.delete(name)
  else next.add(name)
  expanded.value = next
}

/**
 * 把这个插件带进对话：本次对话只放它提供的工具（内置工具仍可用）。
 * 语义是"限定工具集"而非单纯跳转 —— 见 python-engine/app/agent/runtime.py
 * 的 _restrict_tools_to_plugins。
 */
function useInChat(p: Plugin) {
  void router.push({ path: '/chat', query: { plugin: p.name } })
}

// ── 互联互通：装配到 Agent ──
// 与"在对话中使用"的区别：这里写回 Agent 的 plugins 列，是**持久**绑定 ——
// 之后每次派发该 Agent 都只放这些插件提供的工具（见 agents.plugins 迁移）。
const attachOpen = ref(false)
const attachPlugin = ref('')

function openAttach(p: Plugin) {
  attachPlugin.value = p.name
  attachOpen.value = true
}

// ── 编辑 ──
/**
 * 空状态引导去市场装插件。
 *
 * 新建入口已撤下：插件的安装参数（command / args / env）与「装进来」这件事
 * 统一由市场承担，页面上只保留已有插件的编辑、启停、装配、卸载。
 */
function goToMarket() {
  void router.push({ path: '/market', query: { kind: 'plugin' } })
}

function openEdit(p: Plugin) {
  editingName.value = p.name
  form.value = {
    name: p.name,
    transport: p.transport || '',
    command: p.command || '',
    argsText: (p.args || []).join('\n'),
    envText: Object.entries(p.env || {}).map(([k, v]) => `${k}=${v}`).join('\n'),
    url: p.url || '',
    description: p.description || '',
    version: p.version || '1.0.0',
    oauthClientId: p.oauth?.client_id || '',
    // 列表返回的是脱敏值（`redacted`）；不回填它，否则用户一保存就把真实 secret 覆盖成占位符。
    oauthClientSecret: '',
    oauthScopes: p.oauth?.scopes || '',
    oauthRedirectUri: p.oauth?.redirect_uri || '',
  }
  editorOpen.value = true
}

function parseLines(text: string): string[] {
  return text.split('\n').map(s => s.trim()).filter(Boolean)
}

function parseEnv(text: string): Record<string, string> {
  const out: Record<string, string> = {}
  for (const line of parseLines(text)) {
    const i = line.indexOf('=')
    if (i > 0) out[line.slice(0, i).trim()] = line.slice(i + 1).trim()
  }
  return out
}

async function savePlugin() {
  if (!form.value.name.trim()) { message.warning(t('common.please_enter_a_name')); return }
  // 传输方式决定必填字段：stdio 要 command、http_sse 要 url，二者互斥。
  // 与后端 `validatePluginTransportShape` 同口径 —— 前端先挡一次，避免白跑往返。
  if (isHttp.value) {
    if (!form.value.url.trim()) { message.warning(t('common.please_enter_url')); return }
  } else if (!form.value.command.trim()) {
    message.warning(t('common.please_enter_command'))
    return
  }
  const body = {
    name: form.value.name.trim(),
    transport: form.value.transport,
    command: form.value.command.trim(),
    args: parseLines(form.value.argsText),
    env: parseEnv(form.value.envText),
    url: form.value.url.trim(),
    description: form.value.description,
    version: form.value.version || '1.0.0',
  }
  saving.value = true
  try {
    // 只有编辑路径：新建入口已撤下，编辑器只由 openEdit 打开；名称不可改
    //
    // oauth 只在 http_sse 下提交；secret 留空表示「保持原值」（后端按 provided 覆盖，
    // 空串会清掉它 —— 所以这里显式传 undefined 让字段缺席）。
    const oauth = isHttp.value && form.value.oauthClientId.trim()
      ? {
          client_id: form.value.oauthClientId.trim(),
          client_secret: form.value.oauthClientSecret.trim() || undefined,
          scopes: form.value.oauthScopes.trim(),
          redirect_uri: form.value.oauthRedirectUri.trim(),
        }
      : null
    await api.put(`/v1/plugins/${encodeURIComponent(editingName.value)}`, {
      transport: body.transport, command: body.command, args: body.args, env: body.env,
      url: body.url, description: body.description, version: body.version,
      oauth,
    })
    message.success(t('common.saved'))
    editorOpen.value = false
    await loadPlugins()
  } catch (e) {
    message.error(serverErrorDetail(e, t('errors.save_failed')))
  } finally {
    saving.value = false
  }
}

// ── 启停 ──
async function toggleStatus(p: Plugin, v: boolean) {
  try {
    await api.put(`/v1/plugins/${encodeURIComponent(p.name)}`, { status: v ? 'active' : 'inactive' })
    p.status = v ? 'active' : 'inactive'
    if (v) message.success(t('common.enabled_name', { name: p.name }))
    else message.success(t('common.name_disabled', { name: p.name }))
  } catch (e) {
    message.error(serverErrorMessage(e, t('errors.operation_failed')))
  }
}

// ── 卸载 ──
function requestUninstall(p: Plugin) {
  Modal.confirm({
    title: t('common.uninstall_plugin'),
    content: t('agent.uninstall_name_its_mcp_config_will_be_removed', { name: p.name }),
    okText: t('common.uninstall'),
    okButtonProps: { danger: true },
    cancelText: t('common.cancel'),
    onOk: async () => {
      try {
        await api.delete(`/v1/plugins/${encodeURIComponent(p.name)}`)
        message.success(t('common.uninstalled'))
        await loadPlugins()
      } catch {
        message.error(t('errors.uninstall_failed'))
      }
    },
  })
}

// ── 连接测试 ──
async function testPlugin(p: Plugin) {
  testingName.value = p.name
  testResults.value = { ...testResults.value, [p.name]: { ok: false, message: t('common.testing') } }
  try {
    const res = await api.post(`/v1/plugins/${encodeURIComponent(p.name)}/test`)
    const data = res.data?.data || {}
    testResults.value = {
      ...testResults.value,
      [p.name]: {
        ok: !!data.ok,
        message: data.message || '',
        // 结构化信息只在命令被放行名单挡下时出现，供「加入白名单」按钮使用。
        command: data.code === 'plugin_command_not_allowed' ? data.command : undefined,
        fromEnv: data.code === 'plugin_command_not_allowed' ? !!data.from_env : undefined,
      },
    }
    if (data.ok) message.success(t('common.name_connection_ok', { name: p.name }))
    else message.error(t('errors.name_connection_failed', { name: p.name }))
  } catch (e) {
    testResults.value = { ...testResults.value, [p.name]: { ok: false, message: errorDetail(e, t('errors.test_failed')) } }
  } finally {
    testingName.value = ''
  }
}
</script>

<template>
  <div class="plugins-page">
    <div class="page-header">
      <div class="page-header-text">
        <h1 class="page-title">
          {{ $t('common.plugin') }}
        </h1>
        <p class="page-sub">
          {{ $t('agent.manage_mcp_server_config_to_extend_agent_tool_capabilities') }}
        </p>
      </div>
      <div class="page-header-actions">
        <label class="auth-label">
          <span>{{ $t('common.allow_plugin_commands') }}</span>
          <Switch
            :checked="commandsEnabled"
            size="small"
            :checked-children="$t('common.on')"
            :un-checked-children="$t('common.off')"
            @change="(v: any) => toggleCommandsEnabled(Boolean(v))"
          />
        </label>
      </div>
    </div>

    <Tabs
      v-model:active-key="activeTab"
      class="plugins-tabs"
    >
      <!-- ── 插件列表 ── -->
      <TabPane
        key="plugins"
        :tab="$t('common.plugin')"
      >
        <div class="list-toolbar">
          <Input
            v-model:value="searchQuery"
            :placeholder="$t('common.search_plugins_name_description')"
            allow-clear
            class="search-input"
          >
            <template #prefix>
              <SearchOutlined />
            </template>
          </Input>
        </div>

        <!-- 内置插件：xerj 等随应用分发，不提供安装/卸载；缺二进制时给出修复提示。 -->
        <div
          v-if="builtinPlugins.length"
          class="builtin-plugins"
        >
          <div class="builtin-head">
            <span>{{ $t('common.builtin_plugins') }}</span>
            <span class="builtin-hint">{{ $t('common.builtin_plugins_hint') }}</span>
          </div>
          <div class="plugin-grid">
            <div
              v-for="p in builtinPlugins"
              :key="`builtin-${p.name}`"
              class="plugin-card"
              :class="{ inactive: !p.available }"
            >
              <div class="card-top">
                <span class="card-icon-tile"><ApiOutlined /></span>
                <div class="card-titles">
                  <span class="plugin-name">{{ p.name }}</span>
                  <span class="plugin-desc">{{ p.description }}</span>
                </div>
                <Tag :color="p.available ? 'green' : 'default'">
                  {{ p.available ? $t('common.available') : $t('common.not_installed') }}
                </Tag>
              </div>
              <div
                v-if="!p.available && p.install_hint"
                class="builtin-install-hint"
              >
                {{ p.install_hint }}
              </div>
            </div>
          </div>
        </div>

        <PageSkeleton
          v-if="loading"
          variant="cards"
          :columns="3"
          :rows="6"
          :header="false"
        />
        <EmptyState
          v-else-if="error"
          size="page"
          :icon="markRaw(ApiOutlined)"
          :description="$t('errors.failed_to_load')"
          :hint="$t('common.unable_to_fetch_plugin_list_please_retry_later')"
        >
          <Button
            type="primary"
            @click="loadPlugins"
          >
            {{ $t('common.retry') }}
          </Button>
        </EmptyState>
        <EmptyState
          v-else-if="filtered.length === 0"
          size="page"
          :icon="markRaw(ApiOutlined)"
          :description="searchQuery ? $t('common.no_matching_plugins') : $t('common.no_plugins')"
          :hint="searchQuery ? $t('common.try_adjusting_your_search_keywords') : $t('agent.install_plugins_from_the_market_to_get_started')"
        >
          <Button
            v-if="!searchQuery"
            type="primary"
            data-testid="plugins-browse-market"
            @click="goToMarket"
          >
            <template #icon>
              <ShopOutlined />
            </template>
            {{ $t('agent.browse_market') }}
          </Button>
        </EmptyState>

        <div
          v-else
          class="plugin-grid stagger-in"
        >
          <div
            v-for="p in filtered"
            :key="p.name"
            class="plugin-card"
            :class="{ inactive: p.status !== 'active' }"
          >
            <div class="card-top">
              <span class="card-icon-tile"><ApiOutlined /></span>
              <div class="card-titles">
                <span class="plugin-name">{{ p.name }}</span>
                <span class="plugin-desc">{{ p.description || $t('common.no_description') }}</span>
              </div>
              <Switch
                :checked="p.status === 'active'"
                size="small"
                :checked-children="$t('common.on')"
                :un-checked-children="$t('common.off')"
                @change="(v: any) => toggleStatus(p, Boolean(v))"
              />
            </div>
            <div class="card-meta">
              <Tag :color="p.status === 'active' ? 'green' : 'default'">
                {{ p.status === 'active' ? $t('common.enable') : $t('common.disabled') }}
              </Tag>
              <Tag>v{{ p.version || '1.0.0' }}</Tag>
              <span class="card-command">{{ p.command }}</span>
              <!-- #10：OAuth 状态徽标（只对 http_sse 有意义）。 -->
              <Tag
                v-if="hasOAuth(p)"
                :color="oauthStatus[p.name]?.authorized ? 'green' : 'orange'"
              >
                {{ oauthStatus[p.name]?.authorized ? $t('common.mcp_oauth_authorized') : $t('common.mcp_oauth_needs_auth') }}
              </Tag>
              <Tag
                v-if="usageLabel(p.name)"
                color="blue"
                :title="usageTitle(p.name)"
              >
                {{ $t('common.used_by_label', { label: usageLabel(p.name) }) }}
              </Tag>
            </div>
            <div class="card-actions">
              <Button
                size="small"
                :type="p.approved ? 'default' : 'primary'"
                :title="$t('common.allow_plugin_commands')"
                @click="approvePlugin(p, !p.approved)"
              >
                {{ p.approved ? $t('common.revoke_authorization') : $t('common.authorize') }}
              </Button>
              <Button
                size="small"
                :loading="testingName === p.name"
                @click="testPlugin(p)"
              >
                <template #icon>
                  <ExperimentOutlined />
                </template>
                {{ $t('common.test_connection') }}
              </Button>
              <!-- #10：OAuth 授权（仅 http_sse）。未授权执行时按钮置灰并提示顺序。 -->
              <Button
                v-if="hasOAuth(p)"
                size="small"
                :type="oauthStatus[p.name]?.authorized ? 'default' : 'primary'"
                :loading="oauthBusy === p.name"
                :disabled="!p.approved"
                :title="!p.approved
                  ? $t('common.mcp_oauth_approve_first')
                  : $t('common.mcp_oauth_authorize_hint')"
                @click="oauthStatus[p.name]?.authorized ? revokeOAuth(p) : authorizeOAuth(p)"
              >
                {{ oauthStatus[p.name]?.authorized
                  ? $t('common.mcp_oauth_revoke')
                  : $t('common.mcp_oauth_authorize') }}
              </Button>
              <Button
                size="small"
                :title="$t('agent.bring_this_plugin_into_the_conversation_only_its_tools_are_available_in_this_conversation')"
                @click="useInChat(p)"
              >
                <template #icon>
                  <MessageOutlined />
                </template>
                {{ $t('chat.use_in_the_conversation') }}
              </Button>
              <Button
                size="small"
                :title="$t('agent.assemble_this_plugin_into_an_agent_persistent_binding')"
                @click="openAttach(p)"
              >
                <template #icon>
                  <RobotOutlined />
                </template>
                {{ $t('agent.assemble_to_agent') }}
              </Button>
              <Button
                size="small"
                type="text"
                @click="toggleExpanded(p.name)"
              >
                {{ expanded.has(p.name) ? $t('common.collapse_config') : $t('common.view_config') }}
                <UpOutlined
                  v-if="expanded.has(p.name)"
                  class="mini-icon"
                />
                <DownOutlined
                  v-else
                  class="mini-icon"
                />
              </Button>
              <div class="action-right">
                <Button
                  type="text"
                  size="small"
                  :title="$t('common.edit_2')"
                  @click="openEdit(p)"
                >
                  <template #icon>
                    <EditOutlined />
                  </template>
                </Button>
                <Popconfirm
                  :title="$t('common.confirm_uninstall')"
                  @confirm="requestUninstall(p)"
                >
                  <Button
                    type="text"
                    danger
                    size="small"
                    :title="$t('common.uninstall')"
                  >
                    <template #icon>
                      <DeleteOutlined />
                    </template>
                  </Button>
                </Popconfirm>
              </div>
            </div>

            <!-- 测试结果 -->
            <div
              v-if="testResults[p.name]"
              class="test-result"
              :class="{ ok: testResults[p.name].ok }"
            >
              <span>{{ testResults[p.name].ok ? '✅' : '❌' }} {{ testResults[p.name].message }}</span>
              <!-- 命令被放行名单挡下时，管理员可就地加白（改 env 需重启两侧，不现实） -->
              <template v-if="!testResults[p.name].ok && testResults[p.name].command">
                <Button
                  v-if="authStore.isAdmin"
                  size="small"
                  type="primary"
                  class="allowlist-cta"
                  :loading="allowlistingName === p.name"
                  :title="$t('common.plugin_command_allowlist_hint')"
                  @click="addToAllowlist(p)"
                >
                  {{ $t('common.add_to_plugin_allowlist') }}
                </Button>
                <span
                  v-else
                  class="allowlist-hint"
                >{{ $t('common.plugin_command_allowlist_hint') }}</span>
              </template>
            </div>

            <!-- 配置详情 -->
            <div
              v-if="expanded.has(p.name)"
              class="plugin-detail"
            >
              <div class="detail-row">
                <span class="detail-label">Command</span>
                <code class="detail-code">{{ p.command }}</code>
              </div>
              <div
                v-if="p.args?.length"
                class="detail-row"
              >
                <span class="detail-label">Args</span>
                <div class="detail-code-block">
                  <div
                    v-for="a in p.args"
                    :key="a"
                    class="detail-line"
                  >
                    {{ a }}
                  </div>
                </div>
              </div>
              <div
                v-if="p.env && Object.keys(p.env).length"
                class="detail-row"
              >
                <span class="detail-label">Env</span>
                <div class="detail-code-block">
                  <div
                    v-for="(v, k) in p.env"
                    :key="k"
                    class="detail-line"
                  >
                    {{ k }}={{ v }}
                  </div>
                </div>
              </div>
            </div>
          </div>
        </div>
      </TabPane>
      <TabPane
        key="zcode"
        tab="ZCode"
      >
        <PageSkeleton
          v-if="zcodeLoading"
          variant="cards"
          :columns="3"
          :rows="3"
          :header="false"
        />
        <EmptyState
          v-else-if="zcodeError"
          size="page"
          :icon="markRaw(ApiOutlined)"
          :description="$t('errors.failed_to_load')"
        >
          <Button
            type="primary"
            @click="loadZcodePackages"
          >
            {{ $t('common.retry') }}
          </Button>
        </EmptyState>
        <div
          v-else
          class="plugin-grid stagger-in"
        >
          <div
            v-for="pkg in zcodePackages"
            :key="pkg.name"
            class="plugin-card"
          >
            <div>
              <span class="plugin-name">{{ pkg.name }}</span>
              <span class="plugin-desc">{{ pkg.version }} · {{ pkg.license }} · {{ pkg.tier }}</span>
            </div>
            <div class="card-meta">
              <Tag
                :color="pkg.loadable ? 'green' : 'red'"
                data-testid="zcode-license-tag"
              >
                {{ pkg.license_status }}
              </Tag>
              <Tag v-if="pkg.skills">
                skills
              </Tag>
              <Tag v-if="pkg.mcp">
                MCP
              </Tag>
              <Tag v-if="pkg.ui">
                UI
              </Tag>
            </div>
            <div
              v-if="pkg.blocked_reason"
              class="plugin-desc"
              data-testid="zcode-blocked-reason"
            >
              {{ pkg.blocked_reason }}
            </div>
            <div
              v-if="pkg.load_error"
              class="test-result"
              data-testid="zcode-load-error"
            >
              {{ pkg.load_error }}
            </div>
            <div class="card-actions">
              <Button
                v-if="pkg.ui && pkg.loadable"
                size="small"
                @click="openZcodeSurface(pkg)"
              >
                {{ $t('common.preview') }}
              </Button>
            </div>
          </div>
        </div>
      </TabPane>
    </Tabs>

    <!-- 编辑 Modal（新建入口已撤下，只保留编辑） -->
    <Modal
      :open="editorOpen"
      :title="$t('common.edit_name', { name: editingName })"
      :confirm-loading="saving"
      width="520px"
      :ok-text="$t('common.save')"
      :cancel-text="$t('common.cancel')"
      @ok="savePlugin"
      @cancel="editorOpen = false"
    >
      <div class="editor-form">
        <div class="form-row">
          <label class="form-label">{{ $t('common.name_2') }}</label>
          <Input
            v-model:value="form.name"
            :placeholder="$t('agent.e_g_github_mcp')"
            :disabled="!!editingName"
            :maxlength="60"
          />
        </div>
        <div class="form-row">
          <label class="form-label">{{ $t('common.transport') }}</label>
          <Select v-model:value="form.transport" style="width: 100%">
            <Select.Option value="">{{ $t('common.transport_stdio') }}</Select.Option>
            <Select.Option value="http_sse">{{ $t('common.transport_http_sse') }}</Select.Option>
          </Select>
        </div>
        <!-- stdio：要 command + args；http_sse：要 url。两者互斥，按传输方式切换。 -->
        <template v-if="!isHttp">
          <div class="form-row">
            <label class="form-label">Command *</label>
            <Input
              v-model:value="form.command"
              :placeholder="$t('agent.mcp_server_start_command_e_g_npx_python_path_to_server')"
            />
          </div>
          <div class="form-row">
            <label class="form-label">{{ $t('common.args_one_per_line') }}</label>
            <Input.TextArea
              v-model:value="form.argsText"
              :rows="3"
              placeholder="-y&#10;@modelcontextprotocol/server-github"
              class="mono-input"
            />
          </div>
        </template>
        <div v-else class="form-row">
          <label class="form-label">{{ $t('common.mcp_endpoint_url') }} *</label>
          <Input
            v-model:value="form.url"
            placeholder="https://mcp.example.com/mcp"
            class="mono-input"
          />
          <div class="form-hint">{{ $t('common.mcp_endpoint_url_hint') }}</div>
        </div>
        <!-- OAuth 客户端：只有 http_sse 才有意义；留空 client_id 即"不使用 OAuth"。 -->
        <template v-if="isHttp">
          <div class="form-row">
            <label class="form-label">{{ $t('common.mcp_oauth_client_id') }}</label>
            <Input
              v-model:value="form.oauthClientId"
              placeholder="chiron"
              class="mono-input"
            />
            <div class="form-hint">{{ $t('common.mcp_oauth_hint') }}</div>
          </div>
          <div class="form-row">
            <label class="form-label">{{ $t('common.mcp_oauth_client_secret') }}</label>
            <Input.Password
              v-model:value="form.oauthClientSecret"
              :placeholder="$t('common.mcp_oauth_secret_placeholder')"
              class="mono-input"
            />
          </div>
          <div class="form-row">
            <label class="form-label">{{ $t('common.mcp_oauth_scopes') }}</label>
            <Input
              v-model:value="form.oauthScopes"
              placeholder="mcp.read mcp.write"
              class="mono-input"
            />
          </div>
        </template>
        <div class="form-row">
          <label class="form-label">{{ $t('common.env_one_key_value_per_line') }}</label>
          <Input.TextArea
            v-model:value="form.envText"
            :rows="3"
            placeholder="GITHUB_TOKEN=ghp_xxx"
            class="mono-input"
          />
        </div>
        <div class="form-row">
          <label class="form-label">{{ $t('common.description') }}</label>
          <Input
            v-model:value="form.description"
            :maxlength="200"
          />
        </div>
        <div class="form-row">
          <label class="form-label">{{ $t('common.version') }}</label>
          <Input
            v-model:value="form.version"
            placeholder="1.0.0"
          />
        </div>
      </div>
    </Modal>

    <!-- 装配到 Agent：写回 Agent 的 plugins 列（持久绑定，区别于"在对话中使用"） -->
    <AttachToAgentDialog
      v-model:open="attachOpen"
      kind="plugin"
      :value="attachPlugin"
      :label="attachPlugin"
    />

    <!-- 插件 UI：chiron-plugin:// 只读协议 + 沙箱 iframe；blocked 包不会出现按钮 -->
    <Modal
      v-model:open="zcodeSurfaceOpen"
      :title="zcodeSurfaceTitle"
      :footer="null"
      width="min(1100px, 92vw)"
      destroy-on-close
    >
      <PluginSurface
        :plugin="zcodeSurfacePlugin"
        :entry="zcodeSurfaceEntry"
        :title="zcodeSurfaceTitle"
        style="height: 70vh"
      />
    </Modal>
  </div>
</template>

<style scoped>
.plugins-page { max-width: 1080px; margin: 0 auto; padding: 28px 24px 60px; }
.page-header-actions { display: flex; align-items: center; gap: 16px; }
.auth-label { display: inline-flex; align-items: center; gap: 8px; font-size: var(--fs-sm); color: var(--text-tertiary); }
.page-sub { margin: 4px 0 0; color: var(--text-tertiary); font-size: var(--fs-sm); }
.plugins-tabs :deep(.ant-tabs-nav) { margin-bottom: 16px; }
.list-toolbar { margin-bottom: 16px; }
.page-empty { padding: 60px 0; }
.plugin-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(340px, 1fr)); gap: 14px; }
.builtin-plugins { margin-bottom: 16px; }
.builtin-head {
  display: flex; align-items: baseline; gap: 10px;
  margin-bottom: 8px; font-size: var(--fs-sm); color: var(--text-primary);
}
.builtin-hint { font-size: var(--fs-xs); color: var(--text-tertiary); }
.builtin-install-hint {
  margin-top: 8px; padding: 6px 10px; border-radius: var(--sig-radius-button);
  font-size: var(--fs-xs); color: var(--warning, var(--text-secondary));
  background: var(--warning-bg, var(--bg-secondary));
}
.plugin-card {
  display: flex; flex-direction: column; gap: 10px;
  padding: 16px;
  border: var(--hairline-width) solid var(--border-card);
  border-radius: var(--radius-lg);
  background: var(--bg-card);
  box-shadow: var(--shadow-md);
  transition: transform var(--dur-normal) ease, border-color var(--dur-normal) ease, box-shadow var(--dur-normal) ease;
}
.plugin-card:hover { transform: translateY(-2px); border-color: var(--primary); box-shadow: var(--shadow-lg); }
.plugin-card.inactive { opacity: 0.65; }
.plugin-name { display: block; font-size: var(--fs-base); font-weight: var(--fw-semibold); color: var(--text-primary); }
.plugin-desc { display: block; margin-top: 3px; font-size: var(--fs-sm); color: var(--text-tertiary); overflow: hidden; text-overflow: ellipsis; display: -webkit-box; -webkit-line-clamp: 1; -webkit-box-orient: vertical; }
.card-meta { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
.card-command { font-family: var(--font-mono); font-size: var(--fs-xs); color: var(--text-secondary); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.card-actions { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
.mini-icon { font-size: var(--fs-xs); }
.action-right { margin-inline-start: auto; display: flex; gap: 2px; }
.test-result { font-size: var(--fs-sm); padding: 6px 10px; border-radius: var(--radius-lg); background: var(--error-bg); color: var(--error); display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
.test-result.ok { background: var(--success-bg); color: var(--success); }
.allowlist-cta { margin-inline-start: auto; }
.allowlist-hint { margin-inline-start: auto; font-size: var(--fs-xs); opacity: 0.8; }
.plugin-detail { display: flex; flex-direction: column; gap: 8px; border-top: var(--hairline-width) solid var(--border-card); padding-top: 10px; }
.detail-row { display: flex; flex-direction: column; gap: 4px; }
.detail-label { font-size: var(--fs-xs); color: var(--text-tertiary); font-weight: var(--fw-medium); }
.detail-code { font-family: var(--font-mono); font-size: var(--fs-sm); color: var(--text-primary); word-break: break-all; }
.detail-code-block { background: var(--bg-secondary); border-radius: var(--radius-lg); padding: 8px; }
.detail-line { font-family: var(--font-mono); font-size: var(--fs-xs); color: var(--text-secondary); word-break: break-all; }
.editor-form { display: flex; flex-direction: column; gap: 12px; }
.mono-input :deep(textarea) { font-family: var(--font-mono); font-size: var(--fs-sm); }
@media (max-width: 768px) {
  .plugins-page { padding: 20px 16px 48px; }
  .card-actions { flex-wrap: wrap; }
}

@media (max-width: 640px) {
  .plugin-grid { grid-template-columns: 1fr; }
  .page-header-actions { width: 100%; flex-direction: column; align-items: stretch; gap: 10px; }
  .page-header-actions > .ant-btn { width: 100%; }
}
</style>
