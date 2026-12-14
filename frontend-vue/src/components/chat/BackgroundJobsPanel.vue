<script setup lang="ts">
/**
 * 后台任务面板：列出当前会话的 `run_in_background` 作业，实时更新状态，
 * 支持展开完整输出与终止。
 *
 * 数据来源有两条：
 *  - `job.started` / `job.settled` SSE 事件负责“状态变化立刻可见”；
 *  - `GET /v1/jobs?session_id=` 负责刷新后的恢复与命令/输出预览。
 * 两者都按会话隔离，面板只读当前会话。
 */
import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { Button, Empty, Modal, Spin, message } from 'ant-design-vue'
import { RefreshCw, ChevronDown, ChevronRight, Square } from '@lucide/vue'

import type { BackgroundJob } from '../../api/jobs'
import { isTerminalJob } from '../../api/jobs'
import { useBackgroundJobs } from '../../composables/useBackgroundJobs'

const props = withDefaults(defineProps<{ sessionId: string; active?: boolean }>(), {
  active: true,
})
const { t } = useI18n()
const jobsApi = useBackgroundJobs()

const jobs = computed(() => jobsApi.jobsFor(props.sessionId))
const running = computed(() => jobsApi.runningCount(props.sessionId))
const loading = computed(() => jobsApi.isLoading(props.sessionId))
const loadError = computed(() => jobsApi.errorFor(props.sessionId))
const expanded = ref<Set<string>>(new Set())
const fullOutput = reactive<Record<string, string>>({})
const outputLoading = reactive<Record<string, boolean>>({})

let pollTimer: ReturnType<typeof setInterval> | null = null

function stopPolling() {
  if (pollTimer) {
    clearInterval(pollTimer)
    pollTimer = null
  }
}

function startPolling() {
  if (pollTimer || !props.active) return
  pollTimer = setInterval(() => {
    if (props.active && running.value > 0) void jobsApi.refresh(props.sessionId)
    else stopPolling()
  }, 2500)
}

watch(
  () => props.sessionId,
  (id) => {
    if (!id) return
    void jobsApi.refresh(id)
  },
  { immediate: true },
)

watch([running, () => props.active], ([n, active]) => {
  if (n > 0 && active) startPolling()
  else stopPolling()
}, { immediate: true })

onMounted(() => {
  if (props.active && running.value > 0) startPolling()
})
onBeforeUnmount(stopPolling)

function statusKey(status: string): string {
  const map: Record<string, string> = {
    running: 'chat.jobs_running',
    completed: 'chat.jobs_completed',
    failed: 'chat.jobs_failed',
    cancelled: 'chat.jobs_cancelled',
    blocked: 'chat.jobs_blocked',
    deferred: 'chat.jobs_deferred',
    discarded: 'chat.jobs_discarded',
  }
  return map[status] || 'chat.jobs_unknown'
}

function statusClass(status: string): string {
  if (status === 'running' || status === 'deferred') return 'is-running'
  if (status === 'completed') return 'is-completed'
  if (status === 'failed') return 'is-failed'
  if (status === 'cancelled') return 'is-cancelled'
  return 'is-muted'
}

function commandOf(job: BackgroundJob): string {
  return job.command || job.job_id
}

function timeOf(job: BackgroundJob): string {
  const raw = job.updated_at || job.created_at
  if (!raw) return ''
  const n = Number(raw)
  const d = Number.isFinite(n) && n > 0 ? new Date(n * 1000) : new Date(raw)
  if (Number.isNaN(d.getTime())) return ''
  return d.toLocaleTimeString()
}

function isExpanded(id: string): boolean {
  return expanded.value.has(id)
}

async function toggleOutput(job: BackgroundJob) {
  const next = new Set(expanded.value)
  if (next.has(job.job_id)) {
    next.delete(job.job_id)
    expanded.value = next
    return
  }
  next.add(job.job_id)
  expanded.value = next
  if (fullOutput[job.job_id] !== undefined || outputLoading[job.job_id]) return
  outputLoading[job.job_id] = true
  try {
    const full = await jobsApi.loadFullOutput(props.sessionId, job.job_id)
    fullOutput[job.job_id] = full?.output || job.output || ''
  } catch {
    fullOutput[job.job_id] = job.output || ''
  } finally {
    outputLoading[job.job_id] = false
  }
}

function confirmKill(job: BackgroundJob) {
  Modal.confirm({
    title: t('chat.jobs_kill_confirm_title'),
    content: t('chat.jobs_kill_confirm_body', { command: commandOf(job) }),
    okText: t('chat.jobs_kill'),
    okType: 'danger',
    cancelText: t('common.cancel'),
    onOk: async () => {
      try {
        await jobsApi.kill(props.sessionId, job.job_id)
      } catch (e) {
        message.error(t('chat.jobs_kill_failed'))
        throw e
      }
    },
  })
}

function refresh() {
  void jobsApi.refresh(props.sessionId)
}
</script>

<template>
  <div class="jobs-panel">
    <div class="jobs-head">
      <span class="jobs-title">{{ t('chat.jobs_title') }}</span>
      <span
        v-if="running > 0"
        class="jobs-running-count"
      >{{ t('chat.jobs_running_count', { n: running }) }}</span>
      <Button
        type="text"
        size="small"
        class="jobs-refresh"
        :title="t('chat.jobs_refresh')"
        :aria-label="t('chat.jobs_refresh')"
        @click="refresh"
      >
        <template #icon>
          <RefreshCw />
        </template>
      </Button>
    </div>

    <div
      v-if="loadError"
      class="jobs-error"
      role="alert"
    >
      {{ t('chat.jobs_load_failed') }}: {{ loadError }}
    </div>

    <div class="jobs-list">
      <div
        v-if="loading && jobs.length === 0"
        class="jobs-empty"
      >
        <Spin size="small" />
      </div>
      <Empty
        v-else-if="jobs.length === 0"
        :image="Empty.PRESENTED_IMAGE_SIMPLE"
        :description="t('chat.jobs_empty')"
      />
      <template v-else>
      <div
        v-for="job in jobs"
        :key="job.job_id"
        class="job-card"
        :class="statusClass(String(job.status))"
      >
        <div class="job-main">
          <span
            class="job-dot"
            aria-hidden="true"
          />
          <div class="job-info">
            <div
              class="job-command"
              :title="commandOf(job)"
            >
              {{ commandOf(job) }}
            </div>
            <div class="job-meta">
              <span class="job-status">{{ t(statusKey(String(job.status))) }}</span>
              <span
                v-if="job.exit_code !== undefined && job.exit_code !== null && isTerminalJob(String(job.status))"
                class="job-exit"
              >{{ t('chat.jobs_exit_code', { code: job.exit_code }) }}</span>
              <span
                v-if="timeOf(job)"
                class="job-time"
              >{{ timeOf(job) }}</span>
            </div>
          </div>
          <div class="job-actions">
            <Button
              type="text"
              size="small"
              class="job-action"
              :title="isExpanded(job.job_id) ? t('chat.jobs_hide_output') : t('chat.jobs_show_output')"
              :aria-label="isExpanded(job.job_id) ? t('chat.jobs_hide_output') : t('chat.jobs_show_output')"
              @click="toggleOutput(job)"
            >
              <template #icon>
                <ChevronDown v-if="isExpanded(job.job_id)" />
                <ChevronRight v-else />
              </template>
            </Button>
            <Button
              v-if="!isTerminalJob(String(job.status))"
              type="text"
              size="small"
              class="job-action job-kill"
              :disabled="jobsApi.isKilling(job.job_id)"
              :title="t('chat.jobs_kill')"
              :aria-label="t('chat.jobs_kill')"
              @click="confirmKill(job)"
            >
              <template #icon>
                <Square />
              </template>
            </Button>
          </div>
        </div>

        <div
          v-if="isExpanded(job.job_id)"
          class="job-output"
        >
          <div
            v-if="outputLoading[job.job_id]"
            class="job-output-loading"
          >
            <Spin size="small" />
          </div>
          <pre v-else>{{ fullOutput[job.job_id] ?? job.output ?? '' }}</pre>
          <p
            v-if="!outputLoading[job.job_id] && !(fullOutput[job.job_id] ?? job.output)"
            class="job-output-empty"
          >
            {{ t('chat.jobs_no_output') }}
          </p>
        </div>
      </div>
      </template>
    </div>
  </div>
</template>

<style scoped>
.jobs-panel {
  display: flex;
  flex-direction: column;
  flex: 1 1 auto;
  min-height: 0;
  color: var(--text-primary);
}

.jobs-head {
  display: flex;
  align-items: center;
  gap: 8px;
  flex: none;
  min-height: 36px;
  padding: 4px 12px;
  border-bottom: var(--hairline-width) solid var(--border-default);
}

.jobs-title {
  font-size: var(--fs-base);
  font-weight: var(--fw-medium);
}

.jobs-running-count {
  font-size: var(--fs-xs);
  color: var(--text-tertiary);
  font-variant-numeric: tabular-nums;
}

.jobs-refresh {
  margin-inline-start: auto;
  color: var(--text-secondary);
}

.jobs-error {
  margin: 8px 12px 0;
  padding: 6px 8px;
  border-radius: var(--sig-radius-button);
  background: var(--error-bg);
  color: var(--error);
  font-size: var(--fs-xs);
}

.jobs-list {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 8px;
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.jobs-empty {
  display: flex;
  justify-content: center;
  padding: 24px 0;
}

.jobs-list :deep(.ant-empty-image) {
  height: 40px;
  margin-bottom: 4px;
}

.jobs-list :deep(.ant-empty-description) {
  font-size: var(--fs-sm);
  color: var(--text-tertiary);
}

.job-card {
  border: var(--hairline-width) solid var(--border-default);
  border-radius: var(--sig-radius-card);
  background: var(--bg-surface);
  overflow: hidden;
}

.job-main {
  display: flex;
  align-items: flex-start;
  gap: 8px;
  padding: 8px 8px 8px 10px;
}

.job-dot {
  flex: none;
  width: 6px;
  height: 6px;
  margin-top: 6px;
  border-radius: 50%;
  background: var(--text-tertiary);
}

.job-card.is-running .job-dot {
  background: var(--warning);
  animation: job-pulse var(--dur-pulse) ease-in-out infinite;
}

.job-card.is-completed .job-dot {
  background: var(--success);
}

.job-card.is-failed .job-dot {
  background: var(--error);
}

.job-card.is-cancelled .job-dot {
  background: var(--text-tertiary);
}

@keyframes job-pulse {
  0%, 100% { opacity: 1; }
  50% { opacity: 0.35; }
}

.job-info {
  flex: 1;
  min-width: 0;
}

.job-command {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-family: var(--font-mono);
  font-size: var(--fs-xs);
  color: var(--text-primary);
}

.job-meta {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  margin-top: 3px;
  font-size: var(--fs-xs);
  color: var(--text-tertiary);
}

.job-status {
  color: var(--text-secondary);
}

.job-actions {
  display: flex;
  align-items: center;
  gap: 0;
  flex: none;
}

.job-action {
  width: 24px;
  min-width: 24px;
  height: 24px;
  padding: 0;
  color: var(--text-tertiary);
}

.job-action svg {
  width: 14px;
  height: 14px;
}

.job-kill {
  color: var(--error);
}

.job-output {
  border-top: var(--hairline-width) solid var(--border-subtle);
  background: var(--bg-code);
  padding: 8px 10px;
}

.job-output pre {
  margin: 0;
  max-height: 260px;
  overflow: auto;
  white-space: pre-wrap;
  word-break: break-word;
  font-family: var(--font-mono);
  font-size: var(--fs-xs);
  line-height: 1.5;
  color: var(--text-secondary);
}

.job-output-loading {
  display: flex;
  justify-content: center;
  padding: 8px 0;
}

.job-output-empty {
  margin: 0;
  font-size: var(--fs-xs);
  color: var(--text-tertiary);
}

@media (prefers-reduced-motion: reduce) {
  .job-card.is-running .job-dot {
    animation: none;
  }
}
</style>
