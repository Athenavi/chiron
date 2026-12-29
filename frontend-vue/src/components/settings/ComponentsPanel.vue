<script lang="ts" setup>
/**
 * 设置 →「组件管理」。
 *
 * 管理有独立端口的可选组件（知识库检索服务 / Xerj / MCP Broker / PageIndex / LangExtract）：
 *   - 总览页签：每个组件一行（状态、端口、最近错误），点击进入对应组件页签；
 *   - 每个组件一个页签：状态与自愈信息、安装/启停/重启/卸载、配置表单、日志、事件时间线。
 *
 * 数据来自 Go 网关 `/v1/admin/components*`（仅管理员）。网关本地模式下代理到主进程的
 * loopback 控制通道；团队模式返回 `managedBy=external` 的只读清单，此时所有操作按钮禁用
 * 并显示原因。轮询（8s）只刷新列表与事件，不覆盖正在编辑的配置草稿。
 */
import {computed, onBeforeUnmount, onMounted, reactive, ref, watch} from 'vue'
import {useI18n} from 'vue-i18n'
import {Alert, Button, Input, InputNumber, Popconfirm, Switch, TabPane, Tabs, Tag, message} from 'ant-design-vue'
import {useAuthStore} from '../../stores/auth'
import {errorCode, serverErrorMessage} from '../../utils/apiError'
import {
  componentAction,
  fetchComponentConfig,
  fetchComponentEvents,
  fetchComponentLogs,
  fetchManagedComponents,
  saveComponentConfig,
  type ComponentConfigValue,
  type ManagedComponent,
  type ManagedComponentConfigField,
  type ManagedComponentEvent,
} from '../../api/components'

const props = withDefaults(defineProps<{ forceManage?: boolean }>(), {forceManage: false})
const {t} = useI18n()
const authStore = useAuthStore()
// forceManage：启动中心（降级模式）没有可用的登录态，由父级显式放开组件管理视图。
const canManage = computed(() => props.forceManage || Boolean(authStore.isAdmin))

const activeTab = ref('overview')
const components = ref<ManagedComponent[]>([])
const events = ref<ManagedComponentEvent[]>([])
const managedBy = ref('')
const loading = ref(false)
const loaded = ref(false)
const loadError = ref('')

const busy = reactive<Record<string, boolean>>({})
const actionError = reactive<Record<string, string>>({})
const configByComponent = reactive<Record<string, Record<string, ComponentConfigValue>>>({})
const configSchema = reactive<Record<string, ManagedComponentConfigField[]>>({})
const configRestartNeeded = reactive<Record<string, boolean>>({})
const configSaving = reactive<Record<string, boolean>>({})
const configError = reactive<Record<string, string>>({})
const configLoaded = reactive<Record<string, boolean>>({})
const logsText = reactive<Record<string, string>>({})
const logsLoading = reactive<Record<string, boolean>>({})
const logsError = reactive<Record<string, string>>({})

let pollTimer: ReturnType<typeof setInterval> | null = null
let inFlight = false

const isExternal = computed(() => managedBy.value === 'external')
const summary = computed(() => {
  const out = {running: 0, stopped: 0, problems: 0, notInstalled: 0}
  for (const item of components.value) {
    if (item.state === 'running') out.running += 1
    else if (item.state === 'not_installed') out.notInstalled += 1
    else if (item.state === 'error' || item.state === 'gave_up') out.problems += 1
    else out.stopped += 1
  }
  return out
})

function statusLabel(state?: string): string {
  switch (state) {
    case 'running':
      return t('settings.components_status_running')
    case 'stopped':
      return t('settings.components_status_stopped')
    case 'error':
      return t('settings.components_status_error')
    case 'gave_up':
      return t('settings.components_status_gave_up')
    case 'not_installed':
      return t('settings.components_status_not_installed')
    default:
      return t('settings.components_status_unknown')
  }
}

function statusColor(state?: string): string {
  switch (state) {
    case 'running':
      return 'green'
    case 'error':
    case 'gave_up':
      return 'red'
    case 'not_installed':
      return 'default'
    default:
      return 'orange'
  }
}

function desiredLabel(desired?: string): string {
  switch (desired) {
    case 'running':
      return t('settings.components_desired_running')
    case 'stopped':
      return t('settings.components_desired_stopped')
    default:
      return t('settings.components_desired_unknown')
  }
}

function componentTitle(id: string): string {
  switch (id) {
    case 'knowledge-service':
      return t('settings.components_item_knowledge_service')
    case 'xerj':
      return t('settings.components_item_xerj')
    case 'mcp-broker':
      return t('settings.components_item_mcp_broker')
    case 'pageindex':
      return t('settings.components_item_pageindex')
    case 'langextract':
      return t('settings.components_item_langextract')
    default:
      return id
  }
}

function configFieldLabel(componentId: string, key: string): string {
  if (componentId === 'knowledge-service' && key === 'summaryConcurrency') {
    return t('settings.components_cfg_knowledge_service_summary_concurrency')
  }
  if (componentId === 'mcp-broker' && key === 'maxClients') {
    return t('settings.components_cfg_mcp_broker_max_clients')
  }
  if (componentId === 'pageindex' && key === 'logLevel') {
    return t('settings.components_cfg_pageindex_log_level')
  }
  if (componentId === 'langextract' && key === 'logLevel') {
    return t('settings.components_cfg_langextract_log_level')
  }
  return key
}

function actionList(component: ManagedComponent): string[] {
  if (Array.isArray(component.actions)) return component.actions
  if (Array.isArray(component.availableActions)) return component.availableActions
  return []
}

function hasAction(component: ManagedComponent, action: string): boolean {
  return actionList(component).includes(action)
}

function canOperate(component: ManagedComponent): boolean {
  return component.managedBy === 'local-controller' && !isExternal.value
}

function canUninstall(component: ManagedComponent): boolean {
  return component.installed === true && component.state !== 'running'
}

function isBusy(id: string): boolean {
  return Boolean(busy[id])
}

function eventsFor(id: string): ManagedComponentEvent[] {
  return events.value
      .filter(event => event.componentId === id)
      .slice(-20)
      .reverse()
}

function formattedTime(iso?: string): string {
  if (!iso) return ''
  const date = new Date(iso)
  return Number.isNaN(date.getTime()) ? iso : date.toLocaleTimeString()
}

function describeError(err: unknown, fallback: string): string {
  const base = serverErrorMessage(err, fallback)
  const code = errorCode(err)
  const data = (err as { response?: { data?: { hint?: unknown } } })?.response?.data
  const hint = typeof data?.hint === 'string' ? data.hint.trim() : ''
  let text = code && !base.includes(code) ? `${base} (${code})` : base
  if (hint && !text.includes(hint)) text = `${text} — ${hint}`
  return text
}

function ensureConfigSlot(id: string): void {
  if (!configByComponent[id]) configByComponent[id] = {}
}

function configValue(component: ManagedComponent, key: string): ComponentConfigValue {
  const value = configByComponent[component.id]?.[key]
  if (typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean' || value === null) {
    return value
  }
  return null
}

function configNumber(component: ManagedComponent, key: string): number | undefined {
  const value = configValue(component, key)
  if (typeof value === 'number') return value
  if (typeof value === 'string' && value.trim() !== '') {
    const parsed = Number(value)
    return Number.isFinite(parsed) ? parsed : undefined
  }
  return undefined
}

function configString(component: ManagedComponent, key: string): string {
  const value = configValue(component, key)
  return value === null ? '' : String(value)
}

function configBoolean(component: ManagedComponent, key: string): boolean {
  return Boolean(configValue(component, key))
}

function setConfigNumber(component: ManagedComponent, key: string, value: unknown): void {
  ensureConfigSlot(component.id)
  if (typeof value === 'number' && Number.isFinite(value)) {
    configByComponent[component.id][key] = value
  } else if (typeof value === 'string' && value.trim() !== '' && Number.isFinite(Number(value))) {
    configByComponent[component.id][key] = Number(value)
  }
}

function setConfigString(component: ManagedComponent, key: string, value: unknown): void {
  ensureConfigSlot(component.id)
  configByComponent[component.id][key] = typeof value === 'string' ? value : String(value ?? '')
}

function setConfigBoolean(component: ManagedComponent, key: string, value: unknown): void {
  ensureConfigSlot(component.id)
  configByComponent[component.id][key] = Boolean(value)
}

async function load(quiet = false): Promise<void> {
  if (!canManage.value || inFlight) return
  inFlight = true
  if (!quiet) loading.value = true
  try {
    const [list, recentEvents] = await Promise.all([
      fetchManagedComponents(),
      fetchComponentEvents(0).catch(() => [] as ManagedComponentEvent[]),
    ])
    components.value = list.components
    managedBy.value = list.managedBy
    events.value = recentEvents
    for (const item of components.value) ensureConfigSlot(item.id)
    loadError.value = ''
    loaded.value = true
  } catch (err) {
    if (!quiet) loadError.value = describeError(err, t('settings.components_load_failed'))
  } finally {
    inFlight = false
    loading.value = false
  }
}

async function ensureConfig(id: string, force = false): Promise<void> {
  if (!canManage.value) return
  if (!force && configLoaded[id]) return
  try {
    const config = await fetchComponentConfig(id)
    ensureConfigSlot(id)
    configByComponent[id] = {...config.config}
    configSchema[id] = config.schema
    configRestartNeeded[id] = Boolean(config.restartNeeded)
    configError[id] = ''
    configLoaded[id] = true
  } catch (err) {
    configError[id] = describeError(err, t('settings.components_config_failed'))
  }
}

async function saveConfig(component: ManagedComponent): Promise<void> {
  if (!canOperate(component) || configSaving[component.id]) return
  configSaving[component.id] = true
  configError[component.id] = ''
  try {
    const saved = await saveComponentConfig(component.id, {...(configByComponent[component.id] || {})})
    configByComponent[component.id] = {...saved.config}
    configSchema[component.id] = saved.schema
    configRestartNeeded[component.id] = Boolean(saved.restartNeeded)
    message.success(
        saved.restartNeeded
            ? t('settings.components_config_restart_needed')
            : t('settings.components_config_saved'),
    )
    void load(true)
  } catch (err) {
    configError[component.id] = describeError(err, t('settings.components_config_failed'))
  } finally {
    configSaving[component.id] = false
  }
}

async function loadLogs(id: string): Promise<void> {
  if (logsLoading[id]) return
  logsLoading[id] = true
  logsError[id] = ''
  try {
    const logs = await fetchComponentLogs(id, 200)
    logsText[id] = logs.text ?? logs.lines.join('\n')
  } catch (err) {
    logsError[id] = describeError(err, t('settings.components_logs_failed'))
  } finally {
    logsLoading[id] = false
  }
}

async function runAction(component: ManagedComponent, action: string): Promise<void> {
  if (!canOperate(component) || isBusy(component.id)) return
  busy[component.id] = true
  actionError[component.id] = ''
  try {
    await componentAction(component.id, action)
    message.success(t('settings.components_action_success'))
    await load(true)
    if (activeTab.value === component.id) {
      if (['install', 'uninstall', 'restart', 'self-heal-reset'].includes(action)) {
        await ensureConfig(component.id, true)
      }
      await loadLogs(component.id)
    }
  } catch (err) {
    const text = describeError(err, t('settings.components_action_failed'))
    actionError[component.id] = text
    message.error(text)
    await load(true)
  } finally {
    busy[component.id] = false
  }
}

watch(activeTab, tab => {
  if (!tab || tab === 'overview') return
  void ensureConfig(tab)
  void loadLogs(tab)
})

onMounted(() => {
  if (!canManage.value) return
  void load()
  pollTimer = setInterval(() => {
    if (document.visibilityState === 'visible') void load(true)
  }, 8000)
})

onBeforeUnmount(() => {
  if (pollTimer) {
    clearInterval(pollTimer)
    pollTimer = null
  }
})
</script>

<template>
  <div class="components-panel" data-testid="components-panel">
    <div v-if="!canManage" class="components-empty">
      {{ $t('settings.components_admin_only') }}
    </div>

    <template v-else>
      <Alert
          v-if="loadError"
          :message="loadError"
          class="components-alert"
          show-icon
          type="error"
      >
        <template #action>
          <Button size="small" @click="load()">{{ $t('settings.components_retry') }}</Button>
        </template>
      </Alert>

      <div class="components-head">
        <div class="components-head-text">
          <div class="components-title">{{ $t('settings.components_overview') }}</div>
          <div class="components-hint">
            {{ isExternal ? $t('settings.components_managed_external') : $t('settings.components_managed_local') }}
          </div>
          <div class="components-summary">
            <Tag color="green">{{ $t('settings.components_summary_running') }} {{ summary.running }}</Tag>
            <Tag color="orange">{{ $t('settings.components_summary_stopped') }} {{ summary.stopped }}</Tag>
            <Tag color="red">{{ $t('settings.components_summary_problems') }} {{ summary.problems }}</Tag>
            <Tag>{{ $t('settings.components_summary_not_installed') }} {{ summary.notInstalled }}</Tag>
          </div>
        </div>
        <Button :loading="loading" @click="load()">{{ $t('settings.components_refresh') }}</Button>
      </div>

      <div v-if="loading && !loaded" class="components-empty">
        {{ $t('settings.components_loading') }}
      </div>

      <Tabs v-else v-model:active-key="activeTab" class="components-tabs">
        <TabPane key="overview" :tab="$t('settings.components_overview')">
          <div class="components-overview">
            <div v-for="c in components" :key="c.id" class="component-row">
              <div class="component-row-main">
                <button class="component-link" type="button" @click="activeTab = c.id">
                  {{ componentTitle(c.id) }}
                </button>
                <Tag :color="statusColor(c.state)">{{ statusLabel(c.state) }}</Tag>
                <span v-if="c.port" class="component-meta">
                  {{ $t('settings.components_port') }} {{ c.port }}
                </span>
                <span class="component-meta">{{ desiredLabel(c.desiredState) }}</span>
              </div>
              <div v-if="c.lastError && c.managedBy !== 'external'" class="component-row-error">
                <span class="component-error-code">{{ c.lastError.code }}</span>
                <span>{{ c.lastError.message }}</span>
              </div>
              <div class="component-row-actions">
                <Button size="small" @click="activeTab = c.id">{{ $t('settings.components_open') }}</Button>
              </div>
            </div>
          </div>
        </TabPane>

        <TabPane v-for="c in components" :key="c.id" :tab="componentTitle(c.id)">
          <div class="component-detail">
            <div class="component-detail-head">
              <Tag :color="statusColor(c.state)">{{ statusLabel(c.state) }}</Tag>
              <span v-if="c.version" class="component-meta">
                {{ $t('settings.components_version') }} {{ c.version }}
              </span>
              <span v-if="c.port" class="component-meta">
                {{ $t('settings.components_port') }} {{ c.port }}
              </span>
              <span v-if="c.pid" class="component-meta">{{ $t('settings.components_pid') }} {{ c.pid }}</span>
              <span class="component-meta">{{ desiredLabel(c.desiredState) }}</span>
            </div>

            <div v-if="!canOperate(c)" class="component-hint">
              {{ $t('settings.components_external_hint') }}
            </div>

            <div class="component-actions">
              <Button
                  v-if="hasAction(c, 'install') && !c.installed"
                  :disabled="!canOperate(c) || isBusy(c.id)"
                  size="small"
                  type="primary"
                  @click="runAction(c, 'install')"
              >{{ $t('settings.components_install') }}
              </Button>

              <Button
                  v-if="hasAction(c, 'start')"
                  :disabled="!canOperate(c) || isBusy(c.id) || c.state === 'running' || c.installed === false"
                  size="small"
                  @click="runAction(c, 'start')"
              >{{ $t('settings.components_start') }}
              </Button>

              <Button
                  v-if="hasAction(c, 'stop')"
                  :disabled="!canOperate(c) || isBusy(c.id) || c.state !== 'running'"
                  size="small"
                  @click="runAction(c, 'stop')"
              >{{ $t('settings.components_stop') }}
              </Button>

              <Button
                  v-if="hasAction(c, 'restart')"
                  :disabled="!canOperate(c) || isBusy(c.id) || c.state !== 'running'"
                  size="small"
                  @click="runAction(c, 'restart')"
              >{{ $t('settings.components_restart') }}
              </Button>

              <Button
                  v-if="hasAction(c, 'self-heal-reset') && c.selfHeal?.gaveUp"
                  :disabled="!canOperate(c) || isBusy(c.id)"
                  size="small"
                  @click="runAction(c, 'self-heal-reset')"
              >{{ $t('settings.components_self_heal_reset') }}
              </Button>

              <Popconfirm
                  v-if="hasAction(c, 'uninstall') && canUninstall(c) && canOperate(c)"
                  :title="$t('settings.components_uninstall_confirm')"
                  @confirm="runAction(c, 'uninstall')"
              >
                <Button :disabled="isBusy(c.id)" danger size="small">
                  {{ $t('settings.components_uninstall') }}
                </Button>
              </Popconfirm>
              <Button
                  v-else-if="hasAction(c, 'uninstall') && c.installed"
                  danger
                  disabled
                  size="small"
              >{{ $t('settings.components_uninstall') }}
              </Button>
            </div>

            <Alert
                v-if="actionError[c.id]"
                :message="actionError[c.id]"
                class="components-alert"
                show-icon
                type="error"
            />

            <div v-if="c.selfHeal && (c.selfHeal.restarts || 0) > 0" class="component-hint">
              {{ $t('settings.components_self_heal_restarts', {count: c.selfHeal.restarts}) }}
            </div>
            <Alert
                v-if="c.selfHeal?.gaveUp"
                :message="$t('settings.components_self_heal_gave_up', { reason: c.selfHeal.reason || '' })"
                class="components-alert"
                show-icon
                type="warning"
            />

            <div v-if="c.lastError && c.managedBy !== 'external'" class="component-error">
              <div class="component-section-title">
                {{ $t('settings.components_last_error') }}
                <code v-if="c.lastError.code">{{ c.lastError.code }}</code>
              </div>
              <div v-if="c.lastError.message" class="component-error-message">
                {{ c.lastError.message }}
              </div>
              <div v-if="c.lastError.hint" class="component-hint">
                {{ $t('settings.components_error_hint') }}: {{ c.lastError.hint }}
              </div>
              <pre v-if="c.lastError.stderrTail" class="component-pre">{{ c.lastError.stderrTail }}</pre>
            </div>

            <section class="component-section">
              <div class="component-section-title">{{ $t('settings.components_config') }}</div>
              <template v-if="(configSchema[c.id] || []).length">
                <div v-for="field in configSchema[c.id]" :key="field.key" class="config-row">
                  <label :for="`cfg-${c.id}-${field.key}`" class="config-label">
                    {{ configFieldLabel(c.id, field.key) }}
                  </label>
                  <InputNumber
                      v-if="field.type === 'number'"
                      :id="`cfg-${c.id}-${field.key}`"
                      :disabled="!canOperate(c) || configSaving[c.id]"
                      :max="field.max"
                      :min="field.min"
                      :value="configNumber(c, field.key)"
                      @update:value="(v: unknown) => setConfigNumber(c, field.key, v)"
                  />
                  <Switch
                      v-else-if="field.type === 'boolean'"
                      :id="`cfg-${c.id}-${field.key}`"
                      :checked="configBoolean(c, field.key)"
                      :disabled="!canOperate(c) || configSaving[c.id]"
                      @update:checked="(v: unknown) => setConfigBoolean(c, field.key, v)"
                  />
                  <Input
                      v-else
                      :id="`cfg-${c.id}-${field.key}`"
                      :disabled="!canOperate(c) || configSaving[c.id]"
                      :value="configString(c, field.key)"
                      @update:value="(v: unknown) => setConfigString(c, field.key, v)"
                  />
                </div>
                <div class="component-actions">
                  <Button
                      :disabled="!canOperate(c)"
                      :loading="configSaving[c.id]"
                      size="small"
                      type="primary"
                      @click="saveConfig(c)"
                  >{{ $t('settings.components_config_save') }}
                  </Button>
                  <span v-if="configRestartNeeded[c.id]" class="component-hint">
                    {{ $t('settings.components_config_restart_needed') }}
                  </span>
                </div>
              </template>
              <div v-else class="component-hint">{{ $t('settings.components_config_empty') }}</div>
              <Alert
                  v-if="configError[c.id]"
                  :message="configError[c.id]"
                  class="components-alert"
                  show-icon
                  type="error"
              />
            </section>

            <section class="component-section">
              <div class="component-section-head">
                <div class="component-section-title">{{ $t('settings.components_logs') }}</div>
                <Button :loading="logsLoading[c.id]" size="small" @click="loadLogs(c.id)">
                  {{ $t('settings.components_logs_refresh') }}
                </Button>
              </div>
              <pre v-if="logsText[c.id]" class="component-pre component-logs">{{ logsText[c.id] }}</pre>
              <div v-else class="component-hint">{{ $t('settings.components_logs_empty') }}</div>
              <Alert
                  v-if="logsError[c.id]"
                  :message="logsError[c.id]"
                  class="components-alert"
                  show-icon
                  type="error"
              />
            </section>

            <section class="component-section">
              <div class="component-section-title">{{ $t('settings.components_events') }}</div>
              <ul v-if="eventsFor(c.id).length" class="component-events">
                <li v-for="event in eventsFor(c.id)" :key="event.seq" class="component-event">
                  <span class="component-event-time">{{ formattedTime(event.at) }}</span>
                  <span class="component-event-type">{{ event.type }}</span>
                  <span class="component-event-message">{{ event.message }}</span>
                </li>
              </ul>
              <div v-else class="component-hint">{{ $t('settings.components_events_empty') }}</div>
            </section>
          </div>
        </TabPane>
      </Tabs>
    </template>
  </div>
</template>

<style scoped>
.components-panel {
  display: flex;
  flex-direction: column;
  gap: var(--space-4);
}

.components-empty {
  color: var(--text-secondary);
  font-size: var(--fs-sm);
  padding-block: var(--space-4);
}

.components-alert {
  margin-top: var(--space-2);
}

.components-head {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: var(--space-4);
  flex-wrap: wrap;
}

.components-head-text {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  min-width: 0;
}

.components-title {
  font-size: var(--fs-base);
  font-weight: var(--fw-semibold);
  color: var(--text-primary);
}

.components-hint,
.components-summary {
  font-size: var(--fs-sm);
  color: var(--text-secondary);
  line-height: 1.6;
}

.components-summary {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-wrap: wrap;
}

.components-overview {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}

.component-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-3);
  flex-wrap: wrap;
  padding: var(--space-3) var(--space-4);
  border: var(--hairline-width) solid var(--border-card, var(--border));
  border-radius: 8px;
}

.component-row-main {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-wrap: wrap;
  min-width: 0;
}

.component-row-error {
  flex-basis: 100%;
  display: flex;
  gap: var(--space-2);
  font-size: var(--fs-sm);
  color: var(--text-secondary);
}

.component-row-actions {
  display: flex;
  gap: var(--space-2);
}

.component-link {
  border: none;
  background: transparent;
  padding: 0;
  cursor: pointer;
  color: var(--primary);
  font-size: var(--fs-base);
  font-weight: var(--fw-medium);
  text-align: start;
}

.component-detail {
  display: flex;
  flex-direction: column;
  gap: var(--space-3);
  padding-block: var(--space-2);
}

.component-detail-head {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-wrap: wrap;
}

.component-meta {
  font-size: var(--fs-sm);
  color: var(--text-secondary);
}

.component-hint {
  font-size: var(--fs-sm);
  color: var(--text-secondary);
  line-height: 1.6;
}

.component-actions {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-wrap: wrap;
  margin-top: var(--space-2);
}

.component-error {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  padding: var(--space-3) var(--space-4);
  border: var(--hairline-width) solid var(--border-card, var(--border));
  border-radius: 8px;
}

.component-error-code {
  font-size: var(--fs-sm);
  color: var(--text-tertiary);
}

.component-error-message {
  font-size: var(--fs-sm);
  color: var(--text-primary);
  line-height: 1.6;
  white-space: pre-wrap;
}

.component-section {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  padding-top: var(--space-3);
  border-top: var(--hairline-width) solid var(--border-card, var(--border));
}

.component-section-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-3);
  flex-wrap: wrap;
}

.component-section-title {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  font-size: var(--fs-base);
  font-weight: var(--fw-semibold);
  color: var(--text-primary);
}

.config-row {
  display: flex;
  align-items: center;
  gap: var(--space-3);
  flex-wrap: wrap;
}

.config-label {
  min-width: 160px;
  font-size: var(--fs-sm);
  color: var(--text-secondary);
}

.component-pre {
  margin: 0;
  padding: var(--space-3);
  overflow-x: auto;
  font-size: var(--fs-sm);
  line-height: 1.5;
  color: var(--text-secondary);
  border: var(--hairline-width) solid var(--border-card, var(--border));
  border-radius: 8px;
  white-space: pre-wrap;
  word-break: break-word;
}

.component-logs {
  max-height: 280px;
  overflow-y: auto;
}

.component-events {
  margin: 0;
  padding: 0;
  list-style: none;
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}

.component-event {
  display: flex;
  align-items: baseline;
  gap: var(--space-2);
  flex-wrap: wrap;
  font-size: var(--fs-sm);
}

.component-event-time {
  color: var(--text-tertiary);
}

.component-event-type {
  color: var(--text-primary);
  font-weight: var(--fw-medium);
}

.component-event-message {
  color: var(--text-secondary);
}
</style>
