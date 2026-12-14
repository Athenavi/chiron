<script setup lang="ts">
/**
 * 改动页的 Git 操作栏：暂存 / 取消暂存 / 生成提交信息 / 提交 / 推送。
 *
 * 抽出来的目的不是“再包一层”，而是把**一组互斥的忙碌态**收敛到一个组件里：
 * indexBusy（暂存）、commitBusy（提交）、generateBusy（生成）三者不能同时点，
 * 分散在 3000 行的面板模板里很容易漏掉某个 disabled。这里集中判定。
 */
import { useI18n } from 'vue-i18n'

const props = defineProps<{
  repo: boolean
  stageableCount: number
  stagedCount: number
  indexBusy: boolean
  commitBusy: boolean
  generateBusy: boolean
  subjectTooLong: boolean
  subjectLength: number
  verificationWarn: string
  pushDisabled: boolean
}>()

const message = defineModel<string>({ required: true })

const emit = defineEmits<{
  stageAll: [stage: boolean]
  commit: []
  generate: []
  push: []
}>()

const { t } = useI18n()
</script>

<template>
  <div
    v-if="repo && stageableCount"
    class="wb-index-actions"
  >
    <button
      type="button"
      class="wb-btn"
      :disabled="indexBusy"
      @click="emit('stageAll', true)"
    >{{ t('chat.workbench_stage_all') }}</button>
    <button
      type="button"
      class="wb-btn"
      :disabled="indexBusy || !stagedCount"
      @click="emit('stageAll', false)"
    >{{ t('chat.workbench_unstage_all') }}</button>
    <span
      v-if="indexBusy"
      class="wb-index-busy"
    >{{ t('common.loading') }}</span>
  </div>

  <!-- 推送入口独立一行：没有可暂存改动时上一行整体不渲染，
       “已提交、待推送”恰恰是它最该出现的时刻。 -->
  <div
    v-if="repo"
    class="wb-index-actions"
  >
    <button
      type="button"
      class="wb-btn"
      :disabled="pushDisabled"
      @click="emit('push')"
    >{{ t('chat.workbench_delivery_push') }}</button>
  </div>

  <div
    v-if="repo && stagedCount"
    class="wb-commit"
  >
    <textarea
      v-model="message"
      rows="2"
      :placeholder="t('chat.workbench_commit_placeholder')"
      @keydown.ctrl.enter.prevent="emit('commit')"
      @keydown.meta.enter.prevent="emit('commit')"
    />
    <div class="wb-commit-actions">
      <span class="wb-commit-hint">{{ t('chat.workbench_commit_staged', { n: stagedCount }) }}</span>
      <span
        v-if="subjectTooLong"
        class="wb-commit-warn"
      >{{ t('chat.workbench_commit_subject_long', { n: subjectLength }) }}</span>
      <span
        v-if="verificationWarn"
        class="wb-commit-warn"
      >{{ verificationWarn }}</span>
      <button
        type="button"
        class="wb-btn"
        :disabled="generateBusy || commitBusy"
        @click="emit('generate')"
      >{{ generateBusy ? t('common.loading') : t('chat.workbench_commit_message_generate') }}</button>
      <button
        type="button"
        class="wb-btn wb-btn-primary"
        :disabled="!message.trim() || commitBusy"
        @click="emit('commit')"
      >{{ t('chat.workbench_commit_action_n', { n: stagedCount }) }}</button>
    </div>
  </div>
</template>

<!-- 非 scoped：这些类名在 WorkbenchPanel 的 scoped 样式里，子组件拿不到。
     只复制操作栏需要的规则，避免把整份面板样式带进来。 -->
<style>
.wb-index-actions { display: flex; align-items: center; gap: 6px; padding: 6px 0; }
.wb-index-busy { font-size: var(--fs-sm); color: var(--text-tertiary); }
.wb-commit {
  display: flex; flex-direction: column; gap: 6px; padding: 8px; margin: 4px 0 8px;
  border: var(--hairline-width) solid var(--border-default);
  border-radius: var(--sig-radius-button); background: var(--panel-bg);
}
.wb-commit textarea {
  width: 100%; resize: vertical; min-height: 44px; padding: 6px 8px;
  border: var(--hairline-width) solid var(--border-default);
  border-radius: var(--sig-radius-button); background: var(--bg-page); color: var(--text-primary);
}
.wb-commit-actions { display: flex; align-items: center; gap: 8px; }
.wb-commit-hint { font-size: var(--fs-sm); color: var(--text-secondary); }
.wb-commit-warn { font-size: var(--fs-sm); color: var(--warning); }
.wb-commit-actions .wb-btn-primary { margin-inline-start: auto; }
.wb-commit-actions .wb-btn:disabled { opacity: 0.5; cursor: not-allowed; }
</style>
