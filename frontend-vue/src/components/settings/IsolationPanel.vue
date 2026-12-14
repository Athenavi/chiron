<script setup lang="ts">
/**
 * 工作区隔离设置。
 *
 * 四个独立属性，而不是旧的四挡"执行隔离"：
 *   · 工作区：无 / 影子（设备级；影子按项目自动创建）；
 *   · 网络：默认 / 禁外网；
 *   · git 网络命令：允许 / 禁止（**独立于网络**，默认允许）；
 *   · 凭证：标准 / 隔离（项目密钥脱敏，需要影子）。
 *
 * 说明必须写清"挡得住什么、挡不住什么"：影子保护项目文件，不是整机沙箱。
 */
import { computed, onMounted, ref } from 'vue'
import { message } from 'ant-design-vue'
import { useI18n } from 'vue-i18n'
import {
  checkShadowRoot,
  getWorkspaceIsolation,
  listShadows,
  setWorkspaceIsolation,
  sweepShadows,
  type CredentialPolicy,
  type GitNetworkPolicy,
  type NetworkPolicy,
  type ShadowUsageList,
  type ShadowVolumeInfo,
  type WorkspaceMode,
} from '../../api'
import { useAuthStore } from '../../stores/auth'
import { serverErrorMessage } from '../../utils/apiError'

const { t } = useI18n()
const authStore = useAuthStore()

const loading = ref(false)
const saving = ref(false)
const loadError = ref('')
const workspaceMode = ref<WorkspaceMode>('none')
const networkPolicy = ref<NetworkPolicy>('default')
// git 的网络子命令是独立一挡：默认允许。它与 networkPolicy 互不牵连 ——
// 两者混在一起会让"禁外网"顺带把 clone/fetch 也关掉（历史缺陷）。
const gitNetwork = ref<GitNetworkPolicy>('allow')
const credentialPolicy = ref<CredentialPolicy>('standard')
// D3：影子根目录。空 = 引擎侧默认（沙箱根/环境变量），所以留空是合法配置。
const shadowRoot = ref('')
const checking = ref(false)
const volume = ref<ShadowVolumeInfo | null>(null)
const configError = ref('')
// 影子管理（事前可见）：配额/TTL 是"事后清理"，用户还需要知道"现在占了什么"。
const usage = ref<ShadowUsageList | null>(null)
const usageLoading = ref(false)
const sweeping = ref(false)

const credentialDisabled = computed(() => workspaceMode.value !== 'shadow')

// 列定义放在脚本里：`a-table` 的列要跨语言，写死在模板里就得复制三份文案。
const usageColumns = computed(() => [
  { key: 'project', title: t('settings.shadow_usage_col_project'), dataIndex: 'project_id' },
  { key: 'size', title: t('settings.shadow_usage_col_size'), width: 110 },
  { key: 'changes', title: t('settings.shadow_usage_col_changes'), width: 110 },
  { key: 'age', title: t('settings.shadow_usage_col_age'), width: 110 },
  { key: 'state', title: t('settings.shadow_usage_col_state'), width: 120 },
])

function formatBytes(bytes?: number): string {
  const value = Number(bytes || 0)
  if (!value) return '—'
  const gb = value / 1024 / 1024 / 1024
  return gb >= 1 ? `${gb.toFixed(1)} GB` : `${Math.round(value / 1024 / 1024)} MB`
}

const volumeSummary = computed(() => {
  const info = volume.value
  if (!info) return ''
  const parts: string[] = []
  if (info.fs) parts.push(info.fs.toUpperCase())
  if (info.free_bytes) parts.push(t('settings.shadow_volume_free', { size: formatBytes(info.free_bytes) }))
  parts.push(
    info.same_volume_as_source
      ? t('settings.shadow_volume_same')
      : t('settings.shadow_volume_cross'),
  )
  if (info.cow && info.cow !== 'none') parts.push(`CoW: ${info.cow}`)
  return parts.join(' · ')
})

async function loadUsage() {
  usageLoading.value = true
  try {
    usage.value = await withLocalAuth(() => listShadows())
  } catch {
    // 影子管理是"附加可见性"：读不到不该让整个设置页报错。
    usage.value = null
  } finally {
    usageLoading.value = false
  }
}

async function sweep() {
  if (sweeping.value) return
  sweeping.value = true
  try {
    const result = await withLocalAuth(() => sweepShadows())
    message.success(
      t('settings.shadow_sweep_done', {
        count: result.removed.length,
        size: formatBytes(result.freed_bytes),
      }),
    )
    await loadUsage()
  } catch (err) {
    message.error(serverErrorMessage(err, t('settings.shadow_sweep_failed')))
  } finally {
    sweeping.value = false
  }
}

function formatAgo(seconds: number): string {
  const value = Number(seconds || 0)
  if (!value) return '—'
  const diff = Math.max(0, Date.now() / 1000 - value)
  if (diff < 3600) return `${Math.round(diff / 60)} min`
  if (diff < 86400) return `${Math.round(diff / 3600)} h`
  return `${Math.round(diff / 86400)} d`
}

function apply(data: {
  workspace_mode: WorkspaceMode
  network_policy: NetworkPolicy
  credential_policy: CredentialPolicy
  git_network?: GitNetworkPolicy
  shadow_root?: string
}) {
  workspaceMode.value = data.workspace_mode
  networkPolicy.value = data.network_policy
  // 老网关没有这个字段：缺省按 allow 显示（与引擎默认值同口径，不谎报成 deny）。
  gitNetwork.value = data.git_network ?? 'allow'
  credentialPolicy.value = data.credential_policy
  shadowRoot.value = data.shadow_root || ''
}

/** 问引擎这块盘行不行（卷类型/剩余空间/可写性只有它看得见）。 */
async function checkRoot() {
  if (checking.value) return
  checking.value = true
  configError.value = ''
  try {
    const result = await withLocalAuth(() => checkShadowRoot(shadowRoot.value))
    if (!result.ok) {
      volume.value = null
      configError.value = result.error || t('settings.shadow_root_invalid')
      return
    }
    volume.value = result.volume || null
    if (result.shadow_root) shadowRoot.value = result.shadow_root
  } catch (err) {
    configError.value = serverErrorMessage(err, t('settings.shadow_root_check_failed'))
  } finally {
    checking.value = false
  }
}

async function withLocalAuth<T>(fn: () => Promise<T>): Promise<T> {
  try {
    return await fn()
  } catch (err) {
    const is401 = (err as { response?: { status?: number } })?.response?.status === 401
    if (!is401) throw err
    const ready = await authStore.ensureLocalSession(true)
    if (!ready) throw err
    return await fn()
  }
}

async function load() {
  loading.value = true
  loadError.value = ''
  try {
    apply(await withLocalAuth(() => getWorkspaceIsolation()))
    await loadUsage()
  } catch (err) {
    loadError.value = serverErrorMessage(err, t('settings.workspace_load_failed'))
  } finally {
    loading.value = false
  }
}

async function save() {
  if (saving.value) return
  if (workspaceMode.value !== 'shadow' && credentialPolicy.value === 'isolated') {
    credentialPolicy.value = 'standard'
  }
  saving.value = true
  try {
    const next = await withLocalAuth(() =>
      setWorkspaceIsolation({
        workspace_mode: workspaceMode.value,
        network_policy: networkPolicy.value,
        git_network: gitNetwork.value,
        credential_policy: credentialPolicy.value,
        shadow_root: shadowRoot.value.trim(),
      }),
    )
    apply(next)
    message.success(t('settings.workspace_saved'))
    // 换根后旧目录里的影子不会被迁移也不会自动删：不提示就会静默占盘。
    if (next.previous_shadow_root) {
      message.warning(
        t('settings.shadow_root_orphan', { path: next.previous_shadow_root }),
        10,
      )
    }
    await loadUsage()
  } catch (err) {
    message.error(serverErrorMessage(err, t('settings.workspace_save_failed')))
  } finally {
    saving.value = false
  }
}

onMounted(load)
</script>

<template>
  <div class="workspace-isolation">
    <a-spin :spinning="loading">
      <a-alert
        v-if="loadError"
        type="error"
        show-icon
        :message="loadError"
        class="block"
      />

      <section class="block">
        <h3>{{ t('settings.workspace_mode_title') }}</h3>
        <p class="hint">{{ t('settings.workspace_mode_hint') }}</p>
        <a-radio-group v-model:value="workspaceMode" class="options">
          <a-radio value="none">
            <strong>{{ t('settings.workspace_mode_none') }}</strong>
            <span class="desc">{{ t('settings.workspace_mode_none_desc') }}</span>
          </a-radio>
          <a-radio value="shadow">
            <strong>{{ t('settings.workspace_mode_shadow') }}</strong>
            <span class="desc">{{ t('settings.workspace_mode_shadow_desc') }}</span>
          </a-radio>
        </a-radio-group>
      </section>

      <section class="block">
        <h3>{{ t('settings.network_policy_title') }}</h3>
        <p class="hint">{{ t('settings.network_policy_hint') }}</p>
        <a-radio-group v-model:value="networkPolicy" class="options">
          <a-radio value="default">
            <strong>{{ t('settings.network_policy_default') }}</strong>
            <span class="desc">{{ t('settings.network_policy_default_desc') }}</span>
          </a-radio>
          <a-radio value="offline">
            <strong>{{ t('settings.network_policy_offline') }}</strong>
            <span class="desc">{{ t('settings.network_policy_offline_desc') }}</span>
          </a-radio>
        </a-radio-group>
      </section>

      <section class="block">
        <h3>{{ t('settings.git_network_title') }}</h3>
        <p class="hint">{{ t('settings.git_network_hint') }}</p>
        <a-radio-group v-model:value="gitNetwork" class="options">
          <a-radio value="allow">
            <strong>{{ t('settings.git_network_allow') }}</strong>
            <span class="desc">{{ t('settings.git_network_allow_desc') }}</span>
          </a-radio>
          <a-radio value="deny">
            <strong>{{ t('settings.git_network_deny') }}</strong>
            <span class="desc">{{ t('settings.git_network_deny_desc') }}</span>
          </a-radio>
        </a-radio-group>
      </section>

      <section class="block">
        <h3>{{ t('settings.credential_policy_title') }}</h3>
        <p class="hint">{{ t('settings.credential_policy_hint') }}</p>
        <a-radio-group v-model:value="credentialPolicy" class="options">
          <a-radio value="standard">
            <strong>{{ t('settings.credential_policy_standard') }}</strong>
            <span class="desc">{{ t('settings.credential_policy_standard_desc') }}</span>
          </a-radio>
          <a-radio value="isolated" :disabled="credentialDisabled">
            <strong>{{ t('settings.credential_policy_isolated') }}</strong>
            <span class="desc">{{ t('settings.credential_policy_isolated_desc') }}</span>
          </a-radio>
        </a-radio-group>
        <p v-if="credentialDisabled" class="hint warn">
          {{ t('settings.credential_requires_shadow') }}
        </p>
      </section>

      <section class="block">
        <h3>{{ t('settings.shadow_root_title') }}</h3>
        <p class="hint">{{ t('settings.shadow_root_hint') }}</p>
        <div class="root-row">
          <a-input
            v-model:value="shadowRoot"
            :placeholder="t('settings.shadow_root_placeholder')"
            allow-clear
            @blur="checkRoot"
          />
          <a-button :loading="checking" @click="checkRoot">
            {{ t('settings.shadow_root_check') }}
          </a-button>
        </div>
        <p v-if="configError" class="hint warn">{{ configError }}</p>
        <p v-else-if="volumeSummary" class="hint">{{ volumeSummary }}</p>
        <p v-if="volume?.tight_free" class="hint warn">
          {{ t('settings.shadow_volume_tight') }}
        </p>
        <p v-if="volume?.quota_exceeds_free" class="hint warn">
          {{ t('settings.shadow_volume_quota') }}
        </p>
      </section>

      <section class="block">
        <h3>{{ t('settings.shadow_usage_title') }}</h3>
        <p class="hint">{{ t('settings.shadow_usage_hint') }}</p>
        <a-spin :spinning="usageLoading">
          <p v-if="usage" class="hint">
            {{ t('settings.shadow_usage_total', {
              used: formatBytes(usage.total_bytes),
              quota: formatBytes(usage.quota_bytes),
              count: usage.items.length,
              ttl: Math.round(usage.ttl_seconds / 86400),
            }) }}
          </p>
          <a-table
            v-if="usage && usage.items.length"
            size="small"
            :pagination="false"
            :row-key="(row: ShadowUsageList['items'][number]) => row.project_id"
            :columns="usageColumns"
            :data-source="usage.items"
          >
            <template #bodyCell="{ column, record }">
              <template v-if="column.key === 'project'">
                <div class="proj">{{ record.project_id }}</div>
                <div class="path">{{ record.real_root }}</div>
              </template>
              <template v-else-if="column.key === 'size'">
                {{ formatBytes(record.size_bytes) }}
              </template>
              <template v-else-if="column.key === 'changes'">
                {{ record.changes < 0 ? '—' : record.changes }}
              </template>
              <template v-else-if="column.key === 'age'">
                {{ formatAgo(record.updated_at) }}
              </template>
              <template v-else-if="column.key === 'state'">
                {{ record.busy ? t('settings.shadow_usage_busy') : record.state }}
              </template>
            </template>
          </a-table>
          <p v-else-if="usage" class="hint">{{ t('settings.shadow_usage_empty') }}</p>
        </a-spin>
        <div class="actions">
          <a-button :loading="usageLoading" @click="loadUsage">
            {{ t('settings.shadow_usage_refresh') }}
          </a-button>
          <a-button :loading="sweeping" @click="sweep">
            {{ t('settings.shadow_usage_sweep') }}
          </a-button>
        </div>
        <p class="hint">{{ t('settings.shadow_usage_sweep_hint') }}</p>
      </section>

      <div class="actions">
        <a-button type="primary" :loading="saving" @click="save">
          {{ t('settings.workspace_save') }}
        </a-button>
      </div>

      <p class="hint scope">{{ t('settings.workspace_scope_note') }}</p>
    </a-spin>
  </div>
</template>

<style scoped>
.workspace-isolation {
  max-width: 760px;
}
.block {
  margin-bottom: 22px;
}
h3 {
  margin: 0 0 6px;
  font-size: var(--fs-md);
}
.hint {
  margin: 0 0 10px;
  color: var(--text-secondary, #6b7280);
  font-size: var(--fs-sm);
  line-height: 1.6;
}
.hint.warn {
  color: var(--color-warning, #b45309);
}
.options {
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.desc {
  display: block;
  margin-top: 2px;
  color: var(--text-secondary, #6b7280);
  font-size: var(--fs-xs);
  line-height: 1.5;
}
.actions {
  margin: 18px 0;
}
.root-row {
  display: flex;
  gap: 8px;
  align-items: center;
}
.scope {
  border-top: 1px solid var(--border-color, #e5e7eb);
  padding-top: 12px;
}
</style>
