<script setup lang="ts">
/**
 * Git 凭据管理（N8）。
 *
 * 交互与 `UserApiKeysView` 同一条纪律：**密钥只在提交时出现一次**，保存后列表
 * 只显示元数据。编辑只能改 label / 项目绑定；换密钥必须走「轮换」。
 *
 * 这里刻意不把密钥放进任何响应式状态之外的持久位置：`form.secret` 在弹窗关闭时
 * 立刻清空，避免用户切页/切标签后还留在内存里。
 */
import { computed, onMounted, reactive, ref } from 'vue'
import { Button, Form, Input, Modal, Select, Spin, Tag, message } from 'ant-design-vue'
import { useI18n } from 'vue-i18n'
import {
  createGitCredential,
  deleteGitCredential,
  listGitCredentials,
  rotateGitCredential,
  type GitCredential,
  type GitCredentialKind,
} from '../../api/gitCredentials'
import { listProjects } from '../../views/sessionmap/projectsApi'
import { serverErrorMessage } from '../../utils/apiError'

const { t } = useI18n()

const loading = ref(false)
const saving = ref(false)
const credentials = ref<GitCredential[]>([])
const projectOptions = ref<{ label: string; value: string }[]>([])
const modalOpen = ref(false)
const mode = ref<'create' | 'rotate'>('create')
const editing = ref<GitCredential | null>(null)

const form = reactive({
  label: '',
  kind: 'https_token' as GitCredentialKind,
  host: '',
  username: '',
  secret: '',
  passphrase: '',
  project_ids: [] as string[],
})

const kindOptions = computed(() => [
  { value: 'https_token', label: t('settings.git_credentials_kind_https_token') },
  { value: 'https_basic', label: t('settings.git_credentials_kind_https_basic') },
  { value: 'ssh_key', label: t('settings.git_credentials_kind_ssh_key') },
])

const isSSH = computed(() => form.kind === 'ssh_key')

function kindLabel(kind: string): string {
  return kindOptions.value.find(o => o.value === kind)?.label || kind
}

function projectsLabel(c: GitCredential): string {
  if (!c.project_ids.length) return t('settings.git_credentials_not_bound')
  return t('settings.git_credentials_bound_n', { n: c.project_ids.length })
}

function resetForm() {
  form.label = ''
  form.kind = 'https_token'
  form.host = ''
  form.username = ''
  form.secret = ''
  form.passphrase = ''
  form.project_ids = []
}

function openCreate() {
  resetForm()
  mode.value = 'create'
  editing.value = null
  modalOpen.value = true
}

function openRotate(c: GitCredential) {
  resetForm()
  form.kind = c.kind
  form.host = c.host
  form.username = c.username
  editing.value = c
  mode.value = 'rotate'
  modalOpen.value = true
}

async function load() {
  loading.value = true
  try {
    const [list, projects] = await Promise.all([listGitCredentials(), listProjects()])
    credentials.value = list
    projectOptions.value = projects.map(p => ({ label: p.name || p.id, value: p.id }))
  } catch (e) {
    message.error(serverErrorMessage(e, t('settings.git_credentials_load_failed')))
  } finally {
    loading.value = false
  }
}

async function submit() {
  if (saving.value) return
  if (mode.value === 'create' && (!form.label.trim() || !form.host.trim())) {
    message.warning(t('settings.git_credentials_required'))
    return
  }
  if (!form.secret.trim()) {
    message.warning(t('settings.git_credentials_secret_required'))
    return
  }
  saving.value = true
  try {
    if (mode.value === 'create') {
      await createGitCredential({
        label: form.label.trim(),
        kind: form.kind,
        host: form.host.trim(),
        username: form.username.trim() || undefined,
        token: form.kind === 'https_token' ? form.secret : undefined,
        password: form.kind === 'https_basic' ? form.secret : undefined,
        private_key: isSSH.value ? form.secret : undefined,
        passphrase: isSSH.value ? form.passphrase : undefined,
        project_ids: form.project_ids,
      })
      message.success(t('settings.git_credentials_saved'))
    } else if (editing.value) {
      await rotateGitCredential(editing.value.id, {
        token: form.kind === 'https_token' ? form.secret : undefined,
        password: form.kind === 'https_basic' ? form.secret : undefined,
        private_key: isSSH.value ? form.secret : undefined,
        passphrase: isSSH.value ? form.passphrase : undefined,
      })
      message.success(t('settings.git_credentials_rotated'))
    }
    modalOpen.value = false
    resetForm()
    await load()
  } catch (e) {
    message.error(serverErrorMessage(e, t('settings.git_credentials_save_failed')))
  } finally {
    saving.value = false
  }
}

function remove(c: GitCredential) {
  Modal.confirm({
    title: t('settings.git_credentials_delete'),
    content: t('settings.git_credentials_delete_confirm', { label: c.label }),
    okText: t('common.delete'),
    okType: 'danger',
    cancelText: t('common.cancel'),
    onOk: async () => {
      try {
        await deleteGitCredential(c.id)
        message.success(t('settings.git_credentials_deleted'))
        await load()
      } catch (e) {
        message.error(serverErrorMessage(e, t('settings.git_credentials_delete_failed')))
      }
    },
  })
}

onMounted(() => {
  void load()
})
</script>

<template>
  <div class="gc-panel">
    <div class="gc-head">
      <div>
        <div class="gc-title">
          {{ $t('settings.git_credentials_title') }}
        </div>
        <p class="gc-hint">
          {{ $t('settings.git_credentials_hint') }}
        </p>
      </div>
      <Button
        type="primary"
        @click="openCreate"
      >
        {{ $t('settings.git_credentials_add') }}
      </Button>
    </div>

    <Spin :spinning="loading">
      <div
        v-if="!loading && !credentials.length"
        class="gc-empty"
      >
        {{ $t('settings.git_credentials_empty') }}
      </div>
      <ul class="gc-list">
        <li
          v-for="c in credentials"
          :key="c.id"
          class="gc-row"
        >
          <div class="gc-main">
            <div class="gc-name">
              {{ c.label }}
              <Tag>{{ kindLabel(c.kind) }}</Tag>
              <Tag
                v-if="c.status !== 'active'"
                color="default"
              >
                {{ $t('settings.git_credentials_disabled') }}
              </Tag>
            </div>
            <div class="gc-meta">
              {{ c.host }}<span v-if="c.username"> · {{ c.username }}</span>
            </div>
            <div class="gc-meta">
              {{ projectsLabel(c) }}
              <span v-if="c.ssh_fingerprint"> · {{ c.ssh_fingerprint }}</span>
            </div>
          </div>
          <div class="gc-actions">
            <Button
              size="small"
              @click="openRotate(c)"
            >
              {{ $t('settings.git_credentials_rotate') }}
            </Button>
            <Button
              size="small"
              danger
              @click="remove(c)"
            >
              {{ $t('common.delete') }}
            </Button>
          </div>
        </li>
      </ul>
    </Spin>

    <Modal
      v-model:open="modalOpen"
      :title="mode === 'create' ? $t('settings.git_credentials_add') : $t('settings.git_credentials_rotate')"
      :confirm-loading="saving"
      :ok-text="$t('common.save')"
      :cancel-text="$t('common.cancel')"
      @ok="submit"
    >
      <Form layout="vertical">
        <Form.Item
          v-if="mode === 'create'"
          :label="$t('settings.git_credentials_label')"
        >
          <Input
            v-model:value="form.label"
            :placeholder="$t('settings.git_credentials_label_placeholder')"
          />
        </Form.Item>
        <Form.Item
          v-if="mode === 'create'"
          :label="$t('settings.git_credentials_kind')"
        >
          <Select
            v-model:value="form.kind"
            :options="kindOptions"
          />
        </Form.Item>
        <Form.Item
          v-if="mode === 'create'"
          :label="$t('settings.git_credentials_host')"
        >
          <Input
            v-model:value="form.host"
            placeholder="github.com"
          />
          <div class="gc-field-hint">
            {{ $t('settings.git_credentials_host_hint') }}
          </div>
        </Form.Item>
        <Form.Item
          v-if="mode === 'create'"
          :label="$t('settings.git_credentials_username')"
        >
          <Input
            v-model:value="form.username"
            :placeholder="isSSH ? 'git' : 'x-access-token'"
          />
        </Form.Item>
        <Form.Item :label="isSSH ? $t('settings.git_credentials_private_key') : (form.kind === 'https_basic' ? $t('settings.git_credentials_password') : $t('settings.git_credentials_token'))">
          <Input.Password
            v-model:value="form.secret"
            autocomplete="new-password"
          />
          <div class="gc-field-hint">
            {{ $t('settings.git_credentials_secret_hint') }}
          </div>
        </Form.Item>
        <Form.Item
          v-if="isSSH"
          :label="$t('settings.git_credentials_passphrase')"
        >
          <Input.Password
            v-model:value="form.passphrase"
            autocomplete="new-password"
          />
        </Form.Item>
        <Form.Item
          v-if="mode === 'create'"
          :label="$t('settings.git_credentials_projects')"
        >
          <Select
            v-model:value="form.project_ids"
            mode="multiple"
            :options="projectOptions"
            :placeholder="$t('settings.git_credentials_projects_hint')"
          />
        </Form.Item>
      </Form>
    </Modal>
  </div>
</template>

<style scoped>
.gc-panel { display: flex; flex-direction: column; gap: var(--space-4); }
.gc-head { display: flex; align-items: flex-start; justify-content: space-between; gap: var(--space-4); flex-wrap: wrap; }
.gc-title { font-size: var(--fs-base); font-weight: var(--fw-semibold); color: var(--text-primary); }
.gc-hint { margin: 6px 0 0; max-width: 620px; color: var(--text-secondary); font-size: var(--fs-sm); line-height: 1.6; }
.gc-empty { padding: var(--space-6) 0; text-align: center; color: var(--text-tertiary); font-size: var(--fs-sm); }
.gc-list { display: flex; flex-direction: column; gap: var(--space-2); margin: 0; padding: 0; list-style: none; }
.gc-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-4);
  padding: var(--space-3) var(--space-4);
  border: var(--hairline-width) solid var(--border-card, var(--border));
  border-radius: var(--sig-radius-card);
  background: var(--bg-card);
}
.gc-main { min-width: 0; }
.gc-name { display: flex; align-items: center; gap: var(--space-2); flex-wrap: wrap; color: var(--text-primary); font-weight: var(--fw-medium); }
.gc-meta { margin-top: 4px; color: var(--text-secondary); font-size: var(--fs-xs); overflow-wrap: anywhere; }
.gc-actions { display: flex; gap: var(--space-2); flex: none; }
.gc-field-hint { margin-top: 4px; color: var(--text-tertiary); font-size: var(--fs-xs); line-height: 1.5; }
@media (max-width: 576px) {
  .gc-row { align-items: flex-start; flex-direction: column; }
  .gc-actions { align-self: flex-end; }
}
</style>
