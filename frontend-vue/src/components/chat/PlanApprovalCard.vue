<script setup lang="ts">
/**
 * 计划审批卡：用户点头之前，`executing` 阶段的写操作一律被拒。
 *
 * 与 `ApprovalCard.vue` 同一分工 —— **纯展示**：不发请求、不判断"能不能放行"，
 * 只 emit `approve` / `reject`。审批的并发语义（revision CAS、409 换稿）归调用方，
 * 放行语义归 host。卡片自己再判一次，就会长出第二份不一致的结论。
 *
 * 为什么把 diff 摆在正文上方而不是折叠起来：
 * 修订后旧批准自动失效（后端 revision+1 且 approved=false），用户此刻要回答的是
 * 「这几行改动我同不同意」。把改动藏进折叠区，等于把"批准新稿"退化成"再点一次按钮"。
 * 只在**确实有 diff**（改稿响应）时才出现；首次提交的计划没有 diff，直接看正文。
 */
import { computed, ref } from 'vue'
import type { Plan, PlanDiff } from '../../api/plan'

const props = defineProps<{
  plan: Plan
  /** 仅改稿响应带；首次提交的计划为 undefined。 */
  diff?: PlanDiff
  busy?: boolean
  error?: string
}>()

const emit = defineEmits<{
  (e: 'approve'): void
  (e: 'reject'): void
}>()

const showContent = ref(!props.diff)
const hasDiff = computed(() => !!props.diff && props.diff.lines.length > 0)

/** 行内前缀：same 不打前缀，add 用 `+`、del 用 `-`，与 diff 阅读习惯一致。 */
function prefixOf(kind: string): string {
  return kind === 'add' ? '+' : kind === 'del' ? '-' : ' '
}
</script>

<template>
  <div class="plan-card">
    <div class="plan-info">
      <span class="plan-tag">{{ $t('chat.plan_awaiting_tag') }}</span>
      <span class="plan-revision">{{ $t('chat.plan_revision', { n: plan.revision }) }}</span>
    </div>

    <div
      v-if="hasDiff"
      class="plan-diff"
      :aria-label="$t('chat.plan_diff_label')"
    >
      <div class="plan-diff-stats">
        <span class="plan-diff-added">+{{ diff!.added }}</span>
        <span class="plan-diff-removed">-{{ diff!.removed }}</span>
        <span
          v-if="diff!.truncated"
          class="plan-diff-truncated"
        >{{ $t('chat.plan_diff_truncated') }}</span>
        <button
          class="plan-link"
          type="button"
          @click="showContent = !showContent"
        >
          {{ showContent ? $t('chat.plan_hide_draft') : $t('chat.plan_show_draft') }}
        </button>
      </div>
      <pre class="plan-diff-body"><code><span
        v-for="(line, i) in diff!.lines"
        :key="i"
        :class="['plan-diff-line', `plan-diff-${line.kind}`]"
      >{{ prefixOf(line.kind) }}{{ line.text }}
</span></code></pre>
    </div>

    <pre
      v-if="showContent"
      class="plan-content"
    ><code>{{ plan.content }}</code></pre>

    <div
      v-if="plan.approved"
      class="plan-approved"
    >
      {{ $t('chat.plan_already_approved') }}
    </div>

    <div
      v-if="error"
      class="plan-error"
    >
      {{ error }}
    </div>

    <div class="plan-actions">
      <button
        class="plan-btn danger"
        type="button"
        :disabled="!!busy"
        @click="emit('reject')"
      >
        {{ $t('chat.plan_reject') }}
      </button>
      <button
        class="plan-btn allow"
        type="button"
        :disabled="!!busy || plan.approved"
        @click="emit('approve')"
      >
        {{ $t('chat.plan_approve') }}
      </button>
    </div>
  </div>
</template>

<style scoped>
.plan-card {
  padding: 10px 14px;
  border: var(--hairline-width) solid var(--border);
  border-inline-start: 3px solid var(--primary);
  border-radius: var(--sig-radius-card);
  background: var(--bg-card);
}
.plan-info { display: flex; align-items: center; gap: 8px; margin-bottom: 6px; }
.plan-tag {
  padding: 2px 8px;
  border-radius: var(--sig-radius-card);
  background: var(--primary-bg);
  color: var(--primary);
  font-size: var(--fs-xs);
}
.plan-revision { color: var(--text-muted); font-size: var(--fs-xs); }
.plan-content,
.plan-diff-body {
  margin: 0 0 8px;
  padding: 8px 10px;
  max-height: 320px;
  overflow: auto;
  border-radius: var(--radius-sm);
  background: var(--bg-subtle);
  color: var(--text-primary);
  font-family: var(--font-mono);
  font-size: var(--fs-xs);
  line-height: 1.55;
  white-space: pre-wrap;
  word-break: break-word;
}
.plan-diff-stats {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-bottom: 4px;
  font-size: var(--fs-xs);
  font-family: var(--font-mono);
}
.plan-diff-added { color: var(--success, #2e7d32); }
.plan-diff-removed { color: var(--danger); }
.plan-diff-truncated { color: var(--warning); }
.plan-diff-line { display: block; }
.plan-diff-add { background: var(--diff-add-bg, rgba(46, 125, 50, 0.12)); }
.plan-diff-del { background: var(--diff-del-bg, rgba(211, 47, 47, 0.12)); }
.plan-diff-same { color: var(--text-muted); }
.plan-approved { margin-bottom: 8px; color: var(--success, #2e7d32); font-size: var(--fs-xs); }
.plan-error { margin-bottom: 8px; color: var(--danger); font-size: var(--fs-xs); line-height: 1.5; }
.plan-actions { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
.plan-btn {
  padding: 3px 12px;
  border: var(--hairline-width) solid transparent;
  border-radius: var(--radius-sm);
  background: transparent;
  font-size: var(--fs-xs);
  cursor: pointer;
}
.plan-btn.danger { border-color: var(--danger); color: var(--danger); }
.plan-btn.allow { background: var(--primary); color: var(--on-solid); }
.plan-btn:disabled { opacity: 0.5; cursor: not-allowed; }
.plan-btn:focus-visible,
.plan-link:focus-visible {
  outline: var(--focus-ring-width) solid var(--focus-ring-color);
  outline-offset: var(--focus-ring-offset);
}
.plan-link {
  margin-inline-start: auto;
  border: 0;
  background: transparent;
  color: var(--text-secondary);
  font-size: var(--fs-xs);
  cursor: pointer;
}
.plan-link:hover { color: var(--primary); }
</style>
