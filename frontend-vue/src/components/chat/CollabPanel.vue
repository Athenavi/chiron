<script lang="ts" setup>
import {computed, reactive, ref, watch} from 'vue'
import {useI18n} from 'vue-i18n'
import {Alert, Button, Input, Modal, Select, Spin, Switch, Tag} from 'ant-design-vue'
import {Users} from '@lucide/vue'
import {
  addSessionMember,
  collabErrorMessage,
  leaveSessionCollaboration,
  removeSessionMember,
  updateSessionCollaboration,
  updateSessionMemberRole,
  type CollabCapabilities,
  type CollabConfig,
  type CollabMember,
  type CollabPresenceEntry,
  type CollabState,
} from '@/api/collaboration'

const props = defineProps<{
  sessionId: string
  state: CollabState | null
  config: CollabConfig
  caps: CollabCapabilities
  presence?: CollabPresenceEntry[]
  loading: boolean
  error: string
}>()

const emit = defineEmits<{
  changed: []
}>()

const {t} = useI18n()
const open = ref(false)
const busy = ref(false)
const actionError = ref('')
const invite = reactive<{ identifier: string; role: 'editor' | 'viewer' }>({
  identifier: '',
  role: 'editor',
})

const roleOptions = computed(() => [
  {value: 'editor', label: t('settings.collab_role_editor')},
  {value: 'viewer', label: t('settings.collab_role_viewer')},
])
const inviteRoleOptions = roleOptions

const canManage = computed(() => Boolean(props.caps.manage && props.state?.role === 'owner'))
const members = computed<CollabMember[]>(() => props.state?.members ?? [])
const presenceByUser = computed<Record<string, CollabPresenceEntry>>(() => {
  const out: Record<string, CollabPresenceEntry> = {}
  for (const entry of props.presence ?? []) out[entry.user_id] = entry
  return out
})

function presenceState(userId: string): string {
  return presenceByUser.value[userId]?.state ?? ''
}

watch(open, (value) => {
  if (value) {
    actionError.value = ''
    emit('changed')
  }
})

function fail(err: unknown, fallback: string): void {
  actionError.value = collabErrorMessage(err, fallback)
}

async function toggleSession(enabled: boolean): Promise<void> {
  if (!props.sessionId || busy.value) return
  busy.value = true
  actionError.value = ''
  try {
    await updateSessionCollaboration(props.sessionId, enabled)
    emit('changed')
  } catch (err) {
    fail(err, t('settings.collab_failed'))
  } finally {
    busy.value = false
  }
}

async function submitInvite(): Promise<void> {
  const identifier = invite.identifier.trim()
  if (!identifier || busy.value) return
  busy.value = true
  actionError.value = ''
  try {
    const payload = identifier.includes('@')
        ? {email: identifier, role: invite.role}
        : {user_id: identifier, role: invite.role}
    await addSessionMember(props.sessionId, payload)
    invite.identifier = ''
    emit('changed')
  } catch (err) {
    fail(err, t('settings.collab_failed'))
  } finally {
    busy.value = false
  }
}

async function changeRole(member: CollabMember, role: string): Promise<void> {
  if ((role !== 'editor' && role !== 'viewer') || busy.value) return
  busy.value = true
  actionError.value = ''
  try {
    await updateSessionMemberRole(props.sessionId, member.user_id, role)
    emit('changed')
  } catch (err) {
    fail(err, t('settings.collab_failed'))
  } finally {
    busy.value = false
  }
}

async function removeMember(member: CollabMember): Promise<void> {
  if (busy.value) return
  busy.value = true
  actionError.value = ''
  try {
    await removeSessionMember(props.sessionId, member.user_id)
    emit('changed')
  } catch (err) {
    fail(err, t('settings.collab_failed'))
  } finally {
    busy.value = false
  }
}

async function leave(): Promise<void> {
  if (busy.value) return
  busy.value = true
  actionError.value = ''
  try {
    await leaveSessionCollaboration(props.sessionId)
    open.value = false
    emit('changed')
  } catch (err) {
    fail(err, t('settings.collab_failed'))
  } finally {
    busy.value = false
  }
}

function memberLabel(member: CollabMember): string {
  return member.name || member.email || member.user_id
}

function shortId(id: string): string {
  return id.length > 10 ? `${id.slice(0, 8)}…` : id
}
</script>

<template>
  <Button
      :aria-label="$t('settings.collab_title')"
      :disabled="!sessionId"
      :title="$t('settings.collab_title')"
      class="toolbar-btn collab-entry"
      size="small"
      type="text"
      @click="open = true"
  >
    <template #icon>
      <Users/>
    </template>
  </Button>
  <Modal
      v-model:open="open"
      :footer="null"
      :title="$t('settings.collab_title')"
      :width="560"
      destroy-on-close
  >
    <div class="collab-panel">
      <Alert
          v-if="!config.enabled"
          :message="$t('settings.collab_global_off')"
          show-icon
          type="warning"
      />
      <Alert
          v-if="error || actionError"
          :message="actionError || error"
          show-icon
          type="error"
      />
      <Alert
          v-if="state && !caps.submit"
          :message="$t('settings.collab_readonly')"
          show-icon
          type="info"
      />
      <div class="collab-note">
        {{ $t('settings.collab_shared_project_note') }}
      </div>
      <Spin :spinning="loading || busy">
        <template v-if="state">
          <div class="collab-row">
            <span class="collab-label">{{ $t('settings.collab_role') }}</span>
            <Tag :color="state.role === 'owner' ? 'gold' : state.role === 'editor' ? 'blue' : 'default'">
              {{ $t(`settings.collab_role_${state.role}`) }}
            </Tag>
            <span
                v-if="state.owner_id"
                class="collab-owner"
            >
              {{ $t('settings.collab_owner_hint', {id: shortId(state.owner_id)}) }}
            </span>
          </div>
          <div
              v-if="canManage"
              class="collab-row"
          >
            <span class="collab-label">{{ $t('settings.collab_enable') }}</span>
            <Switch
                :checked="state.enabled"
                :disabled="!config.enabled"
                :loading="busy"
                @change="(checked) => toggleSession(Boolean(checked))"
            />
            <span class="collab-hint">{{ $t('settings.collab_enable_hint', {max: config.max_members}) }}</span>
          </div>
          <ul class="collab-members">
            <li
                v-for="member in members"
                :key="member.user_id"
                class="collab-member"
            >
              <span class="collab-member-name">{{ memberLabel(member) }}</span>
              <Tag
                  v-if="presenceState(member.user_id) === 'active'"
                  class="collab-presence-tag"
                  color="green"
              >
                {{ $t('settings.collab_presence_active') }}
              </Tag>
              <Tag
                  v-else-if="presenceState(member.user_id) === 'idle'"
                  class="collab-presence-tag"
              >
                {{ $t('settings.collab_presence_idle') }}
              </Tag>
              <span
                  v-if="member.email && member.name"
                  class="collab-member-email"
              >{{ member.email }}</span>
              <Select
                  v-if="canManage && member.role !== 'owner'"
                  :options="roleOptions"
                  :value="member.role"
                  class="collab-role-select"
                  size="small"
                  @change="(value) => changeRole(member, String(value))"
              />
              <Tag v-else>
                {{ $t(`settings.collab_role_${member.role}`) }}
              </Tag>
              <Button
                  v-if="canManage && member.role !== 'owner'"
                  danger
                  size="small"
                  type="text"
                  @click="removeMember(member)"
              >
                {{ $t('settings.collab_remove') }}
              </Button>
            </li>
          </ul>
          <div
              v-if="canManage"
              class="collab-invite"
          >
            <Input
                v-model:value="invite.identifier"
                :disabled="!state.enabled || !config.enabled"
                :placeholder="$t('settings.collab_invite_placeholder')"
                @press-enter="submitInvite"
            />
            <Select
                v-model:value="invite.role"
                :disabled="!state.enabled || !config.enabled"
                :options="inviteRoleOptions"
                class="collab-invite-role"
            />
            <Button
                :disabled="!invite.identifier.trim() || !state.enabled || !config.enabled"
                :loading="busy"
                type="primary"
                @click="submitInvite"
            >
              {{ $t('settings.collab_invite') }}
            </Button>
          </div>
          <Button
              v-if="state.role !== 'owner'"
              :loading="busy"
              class="collab-leave"
              danger
              size="small"
              type="text"
              @click="leave"
          >
            {{ $t('settings.collab_leave') }}
          </Button>
        </template>
        <div
            v-else
            class="collab-empty"
        >
          {{ $t('settings.collab_empty') }}
        </div>
      </Spin>
    </div>
  </Modal>
</template>

<style scoped>
.collab-panel {
  display: flex;
  flex-direction: column;
  gap: 12px;
}

.collab-note,
.collab-hint,
.collab-owner,
.collab-empty {
  color: var(--text-secondary);
  font-size: var(--fs-sm);
}

.collab-row {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.collab-label {
  color: var(--text-primary);
  font-weight: var(--fw-medium);
}

.collab-members {
  list-style: none;
  margin: 0;
  padding: 0;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.collab-member {
  display: flex;
  align-items: center;
  gap: 8px;
  min-height: 32px;
}

.collab-member-name {
  flex: 1 1 auto;
  min-width: 100px;
  color: var(--text-primary);
}

.collab-member-email {
  color: var(--text-secondary);
  font-size: var(--fs-sm);
}

.collab-role-select {
  width: 96px;
}

.collab-invite {
  display: flex;
  gap: 8px;
  align-items: center;
}

.collab-invite-role {
  width: 96px;
  flex: 0 0 96px;
}

.collab-leave {
  align-self: flex-start;
}
</style>
