<script setup lang="ts">
/**
 * API Key / 服务提供商管理。
 *
 * 「添加」入口按 Go 网关的服务提供商目录（GET /v1/admin/llm-providers）呈现：
 * 目录式选型（国际 / 国内 / 聚合网关 / 自托管）+ 自定义端点两段式，
 * 避免把提供商写成前端硬编码下拉（旧版仅 Anthropic / OpenAI / DeepSeek 三项）。
 * 目录 id 与 llm_provider_keys.provider、引擎 keyset(llm:keys:{id}) 同名。
 */
import { ref, onMounted, computed } from 'vue'
import { Card, Row, Col, Statistic, Modal, Form, FormItem, Input, InputPassword, InputNumber, Tag, Button, Spin, Empty, message } from 'ant-design-vue'
import AdminPage from '@/components/admin/AdminPage.vue'
import AdminTable from '@/components/admin/AdminTable.vue'
import AdminErrorState from '@/components/admin/AdminErrorState.vue'
import { PlusOutlined, CheckCircleOutlined, WarningOutlined, CloseCircleOutlined } from '@ant-design/icons-vue'
import {
  listApiKeys,
  addApiKey,
  updateApiKey,
  deleteApiKey,
  listLlmProviders,
  saveLlmProviderBaseURL,
  updateApiKeyWeight,
  type LlmProviderPreset,
  type LlmProviderCategory,
  type ApiKey,
} from '@/api/admin'

import { useI18n } from 'vue-i18n'
import { serverErrorMessage, errorMessageText } from '../../utils/apiError'
const { t } = useI18n()
const loading = ref(false)
const keysError = ref('')
const catalogError = ref('')
const addLoading = ref(false)
const baseSaving = ref(false)
const showAddModal = ref(false)
const providersLoading = ref(false)

type AddMode = 'catalog' | 'custom'
const addMode = ref<AddMode>('catalog')

const formData = ref({
  provider: '',
  key: '',
  remark: '',
  base_url: '',
})

const apiKeys = ref<ApiKey[]>([])
const providers = ref<LlmProviderPreset[]>([])

const CATEGORY_META: { key: LlmProviderCategory; labelKey: string; hintKey: string }[] = [
  { key: 'international', labelKey: 'admin.keyCategories.international', hintKey: 'admin.keyCategories.internationalHint' },
  { key: 'china', labelKey: 'admin.keyCategories.china', hintKey: 'admin.keyCategories.chinaHint' },
  { key: 'aggregator', labelKey: 'admin.keyCategories.aggregator', hintKey: 'admin.keyCategories.aggregatorHint' },
  { key: 'self_hosted', labelKey: 'admin.keyCategories.selfHosted', hintKey: 'admin.keyCategories.selfHostedHint' },
]

const catalogGroups = computed(() =>
  CATEGORY_META.map(meta => ({
    ...meta,
    providers: providers.value.filter(p => p.category === meta.key),
  })).filter(group => group.providers.length > 0))

const providerLabels = computed(() => {
  const map = new Map<string, string>()
  for (const p of providers.value) map.set(p.id, p.label)
  return map
})

const selectedProvider = computed(() =>
  providers.value.find(p => p.id === formData.value.provider) ?? null)

const stats = computed(() => {
  const keys = apiKeys.value
  return {
    total: keys.length,
    active: keys.filter(k => k.status === 'active').length,
    rateLimited: keys.filter(k => k.status === 'rate_limited').length,
    circuitOpen: keys.filter(k => k.status === 'circuit_open').length,
  }
})

const columns = computed(() => [
  { title: 'ID', dataIndex: 'id', width: 120 },
  { title: t('admin.providers.col_provider'), dataIndex: 'provider', width: 200 },
  { title: t('admin.providers.col_key'), dataIndex: 'key_preview', width: 180 },
  { title: t('common.status'), dataIndex: 'status', width: 100 },
  { title: t('common.weight'), dataIndex: 'weight', width: 80 },
  { title: t('memory.note'), dataIndex: 'remark' },
  { title: t('common.action'), dataIndex: 'actions', width: 150, fixed: 'right' as const },
])

function providerLabel(id: string): string {
  return providerLabels.value.get(id) ?? id
}

async function fetchApiKeys() {
  loading.value = true
  keysError.value = ''
  try {
    const keys = await listApiKeys()
    apiKeys.value = keys
  } catch (err) {
    keysError.value = serverErrorMessage(err, t('errors.failed_to_get_api_key'))
    message.error(keysError.value)
  } finally {
    loading.value = false
  }
}

async function loadProviders() {
  providersLoading.value = true
  catalogError.value = ''
  try {
    providers.value = await listLlmProviders()
  } catch (err) {
    // 目录拉取失败不阻断密钥管理：自定义模式仍可用
    catalogError.value = serverErrorMessage(err, t('errors.failed_to_load_provider_catalog'))
    message.error(catalogError.value)
  } finally {
    providersLoading.value = false
  }
}

// ── 添加面板 ──

function resetForm() {
  formData.value = { provider: '', key: '', remark: '', base_url: '' }
}

async function openAdd() {
  resetForm()
  addMode.value = 'catalog'
  showAddModal.value = true
  if (!providers.value.length) await loadProviders()
}

function closeAdd() {
  showAddModal.value = false
  resetForm()
}

function setMode(mode: AddMode) {
  addMode.value = mode
  resetForm()
  if (mode === 'catalog' && !providers.value.length) void loadProviders()
}

function chooseProvider(p: LlmProviderPreset) {
  formData.value.provider = p.id
  // 端点预填生效值（目录默认或管理端覆盖），便于核对/改写
  formData.value.base_url = p.effective_base_url
}

const keyPlaceholder = computed(() => {
  const prefix = selectedProvider.value?.api_key_prefix
  if (prefix) return `${prefix}…`
  return selectedProvider.value && !selectedProvider.value.requires_key
    ? t('common.local_endpoints_need_no_key_can_be_left_empty')
    : 'sk-…'
})

/** 校验 provider id（与网关 validLLMProviderName 一致） */
const PROVIDER_ID_RE = /^[a-z0-9._-]{1,64}$/

function isValidBaseURL(value: string): boolean {
  return /^https?:\/\/[^\s]+$/i.test(value)
}

function buildBody(): { provider: string; key: string; remark: string; base_url?: string } | null {
  const provider = formData.value.provider.trim().toLowerCase()
  if (!PROVIDER_ID_RE.test(provider)) {
    message.warning(t('common.provider_name_allows_only_lowercase_letters_digits_and_max_64_chars'))
    return null
  }

  let key = formData.value.key.trim()
  const preset = selectedProvider.value
  const requiresKey = addMode.value === 'catalog' ? (preset?.requires_key ?? true) : true
  if (!key) {
    if (requiresKey) {
      message.warning(t('common.please_enter_api_key'))
      return null
    }
    // 本地/自托管端点无需真实 key：用占位值满足网关的必填校验
    key = 'local'
  }

  const baseUrl = formData.value.base_url.trim()
  if (baseUrl && !isValidBaseURL(baseUrl)) {
    message.warning(t('common.endpoint_must_be_an_http_s_address'))
    return null
  }
  // 目录里没有默认端点的提供商（自建网关、本地推理等）必须手填，否则引擎无法注册
  if (addMode.value === 'catalog' && preset && !preset.base_url && !baseUrl) {
    message.warning(t('common.this_provider_has_no_default_endpoint_please_fill_in_the_base_url'))
    return null
  }

  const body: { provider: string; key: string; remark: string; base_url?: string } = {
    provider,
    key,
    remark: formData.value.remark.trim(),
  }
  // 与目录默认/既有覆盖一致时不写覆盖，保持目录演进可继承
  if (baseUrl && baseUrl.replace(/\/+$/, '') !== (preset?.effective_base_url ?? '').replace(/\/+$/, '')) {
    body.base_url = baseUrl
  }
  if (addMode.value === 'custom') body.base_url = baseUrl || undefined
  return body
}

async function handleAdd() {
  const body = buildBody()
  if (!body) return

  addLoading.value = true
  try {
    await addApiKey(body)
    message.success(t('common.api_key_added'))
    closeAdd()
    await Promise.all([fetchApiKeys(), loadProviders()])
  } catch (err) {
    const apiErr = serverErrorMessage(err, '')
    if (typeof apiErr === 'string' && apiErr.includes('already exists')) {
      message.error(t('common.this_key_already_exists_you_can_update_the_endpoint_with_save_endpoint_only'))
    } else {
      message.error(apiErr || t('errors.failed_to_add'))
    }
  } finally {
    addLoading.value = false
  }
}

/** 只为目录内 provider 保存端点覆盖（不动 Key），供已配置提供商改端点 */
async function handleSaveBaseURL() {
  const preset = selectedProvider.value
  if (!preset) return
  const baseUrl = formData.value.base_url.trim()
  if (baseUrl && !isValidBaseURL(baseUrl)) {
    message.warning(t('common.endpoint_must_be_an_http_s_address'))
    return
  }
  baseSaving.value = true
  try {
    await saveLlmProviderBaseURL(preset.id, baseUrl)
    message.success(baseUrl ? t('common.endpoint_saved') : t('common.default_endpoint_restored'))
    await loadProviders()
  } catch (err) {
    message.error(serverErrorMessage(err, '') || t('errors.endpoint_save_failed'))
  } finally {
    baseSaving.value = false
  }
}

/**
 * M27：改分配权重（smooth WRR 的比例）。`0` = 不参与选择但保留状态（灰度摘流量）。
 *
 * 成功时不弹提示：输入框的值本身变了就是反馈，多一个 toast 只是噪声；**失败必须提示** ——
 * 那时显示的值与实际值不一致，不提示就是在骗人。
 */
async function handleWeightChange(row: ApiKey, raw: number | string | null) {
  // InputNumber 的 change 给的是 ValueType（可能带 string）⇒ 在这里收窄，别把类型转换
  // 散到 template 里去。
  const weight = typeof raw === 'number' ? raw : null
  if (weight === null || weight === row.weight) return
  try {
    await updateApiKeyWeight(row.id, weight)
    row.weight = weight
  } catch (err) {
    message.error(serverErrorMessage(err, ''))
  }
}

async function handleEdit(row: ApiKey) {
  const newStatus = row.status === 'active' ? 'rate_limited' : 'active'
  try {
    await updateApiKey(row.id, { status: newStatus })
    message.success(t('common.status_updated'))
    await fetchApiKeys()
  } catch (err) {
    message.error(t('admin.updateFailed', { msg: errorMessageText(err, t('common.unknownError')) }))
  }
}

async function handleDelete(row: ApiKey) {
  try {
    await deleteApiKey(row.id)
    message.success(t('common.api_key_deleted'))
    await fetchApiKeys()
  } catch (err) {
    message.error(t('admin.deleteFailed', { msg: errorMessageText(err, t('common.unknownError')) }))
  }
}

onMounted(() => {
  fetchApiKeys()
  loadProviders()
})
</script>

<template>
  <AdminPage
    :title="$t('admin.providers.page_title')"
    :description="$t('admin.providers.page_desc')"
  >
    <template #actions>
      <Button
        type="primary"
        @click="openAdd"
      >
        <template #icon>
          <PlusOutlined />
        </template>
        {{ $t('common.add_provider') }}
      </Button>
    </template>
    <AdminErrorState
      v-if="keysError"
      :message="keysError"
      :retrying="loading"
      @retry="fetchApiKeys"
    />
    <Spin
      v-else
      :spinning="loading"
    >
      <Card class="admin-provider-stats">
        <!-- 统计卡片 -->
        <Row :gutter="16">
          <Col :span="6">
            <Statistic
              :title="$t('common.total_keys')"
              :value="stats.total"
            />
          </Col>
          <Col :span="6">
            <Statistic
              :title="$t('common.normal_2')"
              :value="stats.active"
            >
              <template #prefix>
                <CheckCircleOutlined class="status-ok" />
              </template>
            </Statistic>
          </Col>
          <Col :span="6">
            <Statistic
              :title="$t('common.rate_limiting')"
              :value="stats.rateLimited"
            >
              <template #prefix>
                <WarningOutlined class="status-warn" />
              </template>
            </Statistic>
          </Col>
          <Col :span="6">
            <Statistic
              :title="$t('common.circuit_breaker')"
              :value="stats.circuitOpen"
            >
              <template #prefix>
                <CloseCircleOutlined class="status-error" />
              </template>
            </Statistic>
          </Col>
        </Row>

        <AdminTable
          :columns="columns"
          :data-source="apiKeys"
          :pagination="false"
          :scroll="{ x: 1060 }"
        >
          <template #emptyText>
            <Empty>
              <template #description>
                <div class="admin-table-empty-hint">
                  <p>{{ $t('admin.providers.empty') }}</p>
                  <p>{{ $t('admin.providers.empty_hint') }}</p>
                </div>
              </template>
            </Empty>
          </template>
          <template #bodyCell="{ column, record }">
            <template v-if="column.dataIndex === 'provider'">
              <span>{{ providerLabel(record.provider) }}</span>
              <div
                v-if="providerLabel(record.provider) !== record.provider"
                class="provider-id"
              >
                {{ record.provider }}
              </div>
            </template>
            <template v-else-if="column.dataIndex === 'status'">
              <Tag :color="record.status === 'active' ? 'success' : record.status === 'rate_limited' ? 'warning' : 'error'">
                {{ record.status === 'active' ? $t('admin.keyStatus.active') : record.status === 'rate_limited' ? $t('admin.keyStatus.rateLimited') : $t('admin.keyStatus.circuitOpen') }}
              </Tag>
            </template>
            <template v-else-if="column.dataIndex === 'weight'">
              <!-- M27：分配权重（smooth WRR 的比例）。0 = 不参与选择但保留状态（灰度摘流量）。 -->
              <InputNumber
                :value="record.weight"
                :min="0"
                :max="100"
                size="small"
                style="width: 72px"
                @change="(v: string | number | null) => handleWeightChange(record as ApiKey, v)"
              />
            </template>
            <template v-else-if="column.dataIndex === 'actions'">
              <Button
                type="link"
                size="small"
                @click="handleEdit(record as ApiKey)"
              >
                {{ $t('common.edit_2') }}
              </Button>
              <Button
                type="link"
                danger
                size="small"
                @click="handleDelete(record as ApiKey)"
              >
                {{ $t('common.delete') }}
              </Button>
            </template>
          </template>
        </AdminTable>
      </Card>
    </Spin>

    <!-- 添加服务提供商 -->
    <Modal
      v-model:visible="showAddModal"
      :title="$t('common.add_provider')"
      :footer="null"
      width="720px"
      destroy-on-close
    >
      <div class="provider-mode">
        <Button
          size="small"
          :type="addMode === 'catalog' ? 'primary' : 'default'"
          :aria-pressed="addMode === 'catalog'"
          @click="setMode('catalog')"
        >
          {{ $t('common.provider_catalog') }}
        </Button>
        <Button
          size="small"
          :type="addMode === 'custom' ? 'primary' : 'default'"
          :aria-pressed="addMode === 'custom'"
          @click="setMode('custom')"
        >
          {{ $t('common.custom_endpoint') }}
        </Button>
        <span class="provider-mode-hint">
          {{ addMode === 'catalog' ? $t('common.select_a_provider_from_the_built_in_catalog_endpoints_can_be_overridden_as_needed') : $t('common.manually_enter_the_provider_name_and_openai_compatible_anthropic_endpoint') }}
        </span>
      </div>

      <Spin :spinning="providersLoading">
        <!-- 目录模式 -->
        <template v-if="addMode === 'catalog'">
          <template v-if="catalogGroups.length">
            <div
              v-for="group in catalogGroups"
              :key="group.key"
              class="provider-group"
            >
              <div class="provider-group-head">
                <strong>{{ $t(group.labelKey) }}</strong>
                <span class="provider-group-hint">{{ $t(group.hintKey) }}</span>
              </div>
              <div class="provider-cards">
                <button
                  v-for="p in group.providers"
                  :key="p.id"
                  type="button"
                  class="provider-card"
                  :class="{ active: formData.provider === p.id }"
                  :aria-pressed="formData.provider === p.id"
                  @click="chooseProvider(p)"
                >
                  <span class="provider-card-title">
                    {{ p.label }}
                    <Tag :color="p.kind === 'anthropic' ? 'purple' : 'blue'">
                      {{ p.kind === 'anthropic' ? 'Anthropic' : $t('admin.keyKind.openaiCompatible') }}
                    </Tag>
                  </span>
                  <span class="provider-card-line">{{ p.vendor }}</span>
                  <span class="provider-card-line endpoint">{{ p.effective_base_url || $t('common.endpoint_must_be_filled_manually') }}</span>
                  <span
                    v-if="p.configured"
                    class="provider-card-state"
                  >
                    {{ $t('common.configured') }} {{ p.key_count }} {{ $t('common.keys') }}
                  </span>
                </button>
              </div>
            </div>
          </template>
          <AdminErrorState
            v-else-if="catalogError"
            :message="catalogError"
            :retrying="providersLoading"
            @retry="loadProviders"
          />
          <div
            v-else-if="!providersLoading && !catalogGroups.length"
            class="provider-empty"
          >
            {{ $t('common.catalog_unavailable_please_switch_to_custom_endpoint_and_fill_in_manually') }}
          </div>
        </template>

        <!-- 自定义模式 -->
        <template v-else>
          <div class="provider-custom-note">
            {{ $t('common.custom_provider_connects_via_openai_compatible_protocol_by_default_choose_custom_anthropic_protocol_from_the_catalog_if_you_need_the_anthropic_protocol') }}
          </div>
          <Form
            :model="formData"
            layout="vertical"
            class="provider-form"
          >
            <FormItem :label="$t('common.provider_name_lowercase_used_as_the_key_partition_identifier')">
              <Input
                v-model:value="formData.provider"
                placeholder="my-gateway"
              />
            </FormItem>
          </Form>
        </template>

        <!-- 选中 provider 后的凭证与端点 -->
        <Form
          v-if="addMode === 'catalog' && selectedProvider"
          :model="formData"
          layout="vertical"
          class="provider-form"
        >
          <div class="provider-form-head">
            <strong>{{ selectedProvider.label }}</strong>
            <a
              v-if="selectedProvider.docs_url"
              :href="selectedProvider.docs_url"
              target="_blank"
              rel="noopener noreferrer"
            >{{ $t('common.get_api_key') }}</a>
          </div>
          <FormItem :label="$t('admin.providers.api_key')">
            <InputPassword
              v-model:value="formData.key"
              autocomplete="new-password"
              :placeholder="keyPlaceholder"
            />
          </FormItem>
          <FormItem :label="$t('admin.providers.base_url')">
            <Input
              v-model:value="formData.base_url"
              :placeholder="selectedProvider?.base_url || 'https://…'"
            />
          </FormItem>
          <FormItem :label="$t('memory.note')">
            <Input
              v-model:value="formData.remark"
              :placeholder="$t('common.optional')"
            />
          </FormItem>
        </Form>

        <Form
          v-if="addMode === 'custom'"
          :model="formData"
          layout="vertical"
          class="provider-form"
        >
          <FormItem :label="$t('admin.providers.base_url')">
            <Input
              v-model:value="formData.base_url"
              placeholder="https://…/v1"
            />
          </FormItem>
          <FormItem :label="$t('admin.providers.api_key')">
            <InputPassword
              v-model:value="formData.key"
              autocomplete="new-password"
              placeholder="sk-…"
            />
          </FormItem>
          <FormItem :label="$t('memory.note')">
            <Input
              v-model:value="formData.remark"
              :placeholder="$t('common.optional')"
            />
          </FormItem>
        </Form>
      </Spin>

      <div class="provider-actions">
        <span class="provider-actions-hint">{{ $t('common.key_and_endpoint_encrypted_at_rest_take_effect_after_engine_restart') }}</span>
        <Button
          v-if="addMode === 'catalog' && selectedProvider"
          :loading="baseSaving"
          :disabled="addLoading"
          @click="handleSaveBaseURL"
        >
          {{ $t('common.save_endpoint_only') }}
        </Button>
        <Button @click="closeAdd">
          {{ $t('common.cancel') }}
        </Button>
        <Button
          type="primary"
          :loading="addLoading"
          :disabled="!formData.provider"
          @click="handleAdd"
        >
          {{ $t('common.add') }}
        </Button>
      </div>
    </Modal>
  </AdminPage>
</template>

<style scoped>
.status-ok { color: var(--success, var(--success)); }
.status-warn { color: var(--warning, var(--warning)); }
.status-error { color: var(--error, var(--error)); }

.provider-id {
  font-size: var(--fs-sm);
  color: var(--text-tertiary, #8c8c8c);
}

/* ── 添加服务提供商面板 ── */
.provider-mode {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-bottom: 12px;
}
.provider-mode-hint {
  font-size: var(--fs-sm);
  color: var(--text-tertiary, #8c8c8c);
}
.provider-group { margin-bottom: 14px; }
.provider-group-head {
  display: flex;
  align-items: baseline;
  gap: 8px;
  margin-bottom: 6px;
}
.provider-group-hint {
  font-size: var(--fs-sm);
  color: var(--text-tertiary, #8c8c8c);
}
.provider-cards {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(220px, 1fr));
  gap: 8px;
}
.provider-card {
  display: flex;
  flex-direction: column;
  gap: 2px;
  padding: 8px 10px;
  text-align: start;
  background: var(--bg-secondary);
  border: var(--hairline-width) solid var(--border);
  border-radius: var(--radius-lg);
  cursor: pointer;
  transition: border-color var(--dur-fast) ease, background var(--dur-fast) ease;
}
.provider-card:hover { border-color: var(--primary); }
.provider-card.active {
  border-color: var(--primary);
  background: var(--primary-bg);
}
.provider-card-title {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 6px;
  font-weight: var(--fw-semibold);
}
.provider-card-line {
  font-size: var(--fs-sm);
  color: var(--text-tertiary, #8c8c8c);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.provider-card-line.endpoint { font-family: var(--font-mono, monospace); }
.provider-card-state {
  font-size: var(--fs-sm);
  color: var(--success, var(--success));
}
.provider-empty {
  padding: 16px;
  text-align: center;
  color: var(--text-tertiary, #8c8c8c);
}
.provider-form { margin-top: 12px; }
.provider-custom-note {
  margin-top: 8px;
  font-size: var(--fs-sm);
  line-height: 1.6;
  color: var(--text-tertiary, #8c8c8c);
}
.provider-form-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-bottom: 8px;
}
.provider-actions {
  display: flex;
  align-items: center;
  justify-content: flex-end;
  gap: 8px;
  margin-top: 16px;
}
.provider-actions-hint {
  margin-inline-end: auto;
  font-size: var(--fs-sm);
  color: var(--text-tertiary, #8c8c8c);
}

/* 移动端：统计四列改两列 */
@media (max-width: 640px) {
  .admin-provider-stats :deep(.ant-col) { flex: 0 0 50%; max-width: 50%; margin-bottom: 12px; }
}

/* 窄屏：按钮提高触控高度 */
@media (max-width: 576px) {
  .admin-page-actions :deep(.ant-btn) { min-height: 40px; }
}
</style>
