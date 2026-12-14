<script setup lang="ts">
/**
 * 项目级隔离默认值：网络 / git 网络命令 / 凭证三个属性，`inherit` = 跟全局默认。
 *
 * 放在工作台标题栏：项目级默认属于项目，不应该塞进设备设置页；会话覆盖在
 * 对话工具栏里。改动只影响后续回合。
 */
import { computed, onMounted, ref, watch } from 'vue'
import { message } from 'ant-design-vue'
import { SafetyCertificateOutlined } from '@ant-design/icons-vue'
import { useI18n } from 'vue-i18n'
import {
  getProjectIsolation,
  setProjectIsolation,
  type CredentialPolicy,
  type GitNetworkPolicy,
  type NetworkPolicy,
  type ProjectIsolation,
} from '../../api'
import { serverErrorMessage } from '../../utils/apiError'

const props = defineProps<{ projectId: string; projectName?: string }>()
const { t } = useI18n()

const open = ref(false)
const saving = ref(false)
const status = ref<ProjectIsolation | null>(null)
const network = ref<'inherit' | NetworkPolicy>('inherit')
const gitNetwork = ref<'inherit' | GitNetworkPolicy>('inherit')
const credential = ref<'inherit' | CredentialPolicy>('inherit')

const shadowActive = computed(() => status.value?.effective?.workspace_mode === 'shadow')
const label = computed(() => {
  const effective = status.value?.effective
  if (!effective) return t('settings.isolation_project_title')
  return `${effective.network_policy} · ${effective.credential_policy}`
})

function sync(data: ProjectIsolation) {
  status.value = data
  network.value = (data.network_policy || 'inherit') as 'inherit' | NetworkPolicy
  gitNetwork.value = (data.git_network || 'inherit') as 'inherit' | GitNetworkPolicy
  credential.value = (data.credential_policy || 'inherit') as 'inherit' | CredentialPolicy
}

async function load() {
  if (!props.projectId) return
  try {
    sync(await getProjectIsolation(props.projectId))
  } catch {
    status.value = null
  }
}

async function persist() {
  if (!props.projectId || saving.value) return
  saving.value = true
  try {
    const next = await setProjectIsolation(props.projectId, {
      network_policy: network.value,
      git_network: gitNetwork.value,
      credential_policy: credential.value,
    })
    sync(next)
    message.success(t('settings.isolation_project_saved'))
  } catch (err) {
    message.error(serverErrorMessage(err, t('settings.isolation_project_failed')))
  } finally {
    saving.value = false
  }
}

onMounted(load)
watch(() => props.projectId, load)
</script>

<template>
  <a-popover
    v-model:open="open"
    trigger="click"
    placement="bottomLeft"
    :disabled="!projectId"
  >
    <template #content>
      <div class="iso-menu">
        <div class="iso-row">
          <span class="iso-label">{{ t('settings.network_policy_title') }}</span>
          <a-select v-model:value="network" size="small" style="width: 150px" @change="persist">
            <a-select-option value="inherit">
              {{ t('settings.isolation_session_inherit') }}
            </a-select-option>
            <a-select-option value="default">
              {{ t('settings.network_policy_default') }}
            </a-select-option>
            <a-select-option value="offline">
              {{ t('settings.network_policy_offline') }}
            </a-select-option>
          </a-select>
        </div>
        <div class="iso-row">
          <span class="iso-label">{{ t('settings.git_network_title') }}</span>
          <a-select v-model:value="gitNetwork" size="small" style="width: 150px" @change="persist">
            <a-select-option value="inherit">
              {{ t('settings.isolation_session_inherit') }}
            </a-select-option>
            <a-select-option value="allow">
              {{ t('settings.git_network_allow') }}
            </a-select-option>
            <a-select-option value="deny">
              {{ t('settings.git_network_deny') }}
            </a-select-option>
          </a-select>
        </div>
        <div class="iso-row">
          <span class="iso-label">{{ t('settings.credential_policy_title') }}</span>
          <a-select v-model:value="credential" size="small" style="width: 150px" @change="persist">
            <a-select-option value="inherit">
              {{ t('settings.isolation_session_inherit') }}
            </a-select-option>
            <a-select-option value="standard">
              {{ t('settings.credential_policy_standard') }}
            </a-select-option>
            <a-select-option value="isolated" :disabled="!shadowActive">
              {{ t('settings.credential_policy_isolated') }}
            </a-select-option>
          </a-select>
        </div>
        <p class="iso-hint">
          {{ shadowActive ? t('settings.isolation_project_hint') : t('settings.credential_requires_shadow') }}
        </p>
      </div>
    </template>
    <button
      type="button"
      class="wb-btn iso-trigger"
      :title="`${t('settings.isolation_project_title')} · ${label}`"
      :aria-label="`${t('settings.isolation_project_title')} · ${label}`"
    >
      <SafetyCertificateOutlined />
    </button>
  </a-popover>
</template>

<style scoped>
.iso-menu { width: 270px; }
.iso-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  margin-bottom: 10px;
}
.iso-label {
  font-size: var(--fs-sm);
  color: var(--text-secondary);
}
.iso-hint {
  margin: 6px 0 0;
  font-size: var(--fs-xs);
  line-height: 1.5;
  color: var(--text-tertiary);
}
.iso-trigger { display: inline-flex; align-items: center; justify-content: center; }
</style>
