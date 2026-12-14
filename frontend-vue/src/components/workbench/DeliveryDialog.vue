<script setup lang="ts">
/**
 * 快速推送/交付弹窗：远端 + 已有凭据 + 推送当前分支。
 *
 * 它只负责表单与忙碌态；远端/凭据的加载与推送动作仍在 WorkbenchPanel
 * （那里同时服务时间线里的完整交付区），避免两套请求逻辑漂移。
 */
import { Modal } from 'ant-design-vue'
import { useI18n } from 'vue-i18n'
import type { ProjectGitRemote } from '../../api/projectChanges'
import type { GitCredential } from '../../api/gitCredentials'

const props = defineProps<{
  remotes: ProjectGitRemote[]
  credentials: GitCredential[]
  busy: boolean
  error: string
}>()

const open = defineModel<boolean>('open', { required: true })
const remote = defineModel<string>('remote', { default: '' })
const credential = defineModel<string>('credential', { default: '' })

const emit = defineEmits<{
  remoteChange: []
  push: []
}>()

const { t } = useI18n()
</script>

<template>
  <Modal
    v-model:open="open"
    :title="t('chat.workbench_delivery_title')"
    :footer="null"
    :destroy-on-close="true"
  >
    <div class="wb-delivery">
      <div class="wb-delivery-head">
        <span>{{ t('chat.workbench_delivery_hint') }}</span>
      </div>
      <div
        v-if="!props.remotes.length"
        class="wb-empty"
      >
        {{ t('chat.workbench_delivery_no_remote') }}
      </div>
      <template v-else>
        <div class="wb-delivery-row">
          <label class="wb-delivery-field">
            <span>{{ t('chat.workbench_delivery_remote') }}</span>
            <select
              v-model="remote"
              :disabled="props.busy"
              @change="emit('remoteChange')"
            >
              <option
                v-for="r in props.remotes"
                :key="r.name"
                :value="r.name"
              >{{ r.name }} · {{ r.host }}</option>
            </select>
          </label>
          <label class="wb-delivery-field">
            <span>{{ t('chat.workbench_delivery_credential') }}</span>
            <select
              v-model="credential"
              :disabled="props.busy"
            >
              <option value="">
                {{ t('chat.workbench_delivery_no_credential') }}
              </option>
              <option
                v-for="c in props.credentials"
                :key="c.id"
                :value="c.id"
              >{{ c.label }} · {{ c.host }}</option>
            </select>
          </label>
        </div>
        <p
          v-if="!props.credentials.length"
          class="wb-delivery-hint"
        >
          {{ t('chat.workbench_delivery_no_credential') }}
        </p>
        <div
          v-if="props.error"
          class="wb-error"
        >{{ props.error }}</div>
        <div class="wb-delivery-row">
          <button
            type="button"
            class="wb-btn wb-btn-primary"
            :disabled="props.busy || !credential"
            @click="emit('push')"
          >{{ t('chat.workbench_delivery_push') }}</button>
          <button
            type="button"
            class="wb-btn"
            :disabled="props.busy"
            @click="open = false"
          >{{ t('common.close') }}</button>
        </div>
      </template>
    </div>
  </Modal>
</template>

<!-- 非 scoped：这些类名定义在 WorkbenchPanel 的 scoped 样式里，子组件拿不到。 -->
<style>
.wb-delivery { display: flex; flex-direction: column; gap: 10px; }
.wb-delivery-head { display: flex; align-items: baseline; gap: 8px; font-size: var(--fs-sm); color: var(--text-secondary); }
.wb-delivery-row { display: flex; align-items: flex-end; gap: 10px; flex-wrap: wrap; }
.wb-delivery-field { display: flex; flex-direction: column; gap: 4px; font-size: var(--fs-xs); color: var(--text-tertiary); }
.wb-delivery-field select { padding: 4px 6px; border: var(--hairline-width) solid var(--border-default); border-radius: var(--sig-radius-button); background: var(--bg-page); color: var(--text-primary); }
.wb-delivery-hint { margin: 0; font-size: var(--fs-xs); color: var(--text-tertiary); }
</style>
