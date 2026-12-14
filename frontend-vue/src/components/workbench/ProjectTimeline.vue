<script setup lang="ts">
/**
 * 单一时间线：把「提交」与「还原点」按时间交错成一条只读列表。
 *
 * ## 为什么两者要放进一条线
 *
 * 它们回答的是同一个问题 ——「过去的某个时刻，这块工作区是什么样」。分成两个并列
 * 页签时，用户看到的是两串互不相干的时间，得自己在脑子里做对表；而实际上
 * 还原点就落在某个提交之后（`head_sha` 能对上），提交历史里也常常正好有一次
 * "Agent 改完这里"。
 *
 * ## 为什么这一行只读
 *
 * 提交行点开是**只读 diff**；还原点行点一下切到「还原点」分段去做真正的回滚。
 * 不做行内回滚是刻意的：回滚要预检、要判分支车道、要处理暂存区、要二次确认，
 * 那是 CheckpointTimeline 的职责。把危险动作复制一份到合并视图里，两条路径很快
 * 就会在"确认文案 / force 语义 / 索引处理"上漂移。
 *
 * ## 窗口
 *
 * 网关给的是"最近 100 提交 + 100 还原点"的合并窗口。更早的历史用各自的分段翻页
 * （两边的游标语义不同，无法合成一条），所以这里明确提示窗口大小，不做假无限滚动。
 */
import { computed, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import {
  getProjectTimeline,
  type ProjectCommit,
  type ProjectTimeline,
  type ProjectTimelineEntry,
} from '../../api/projectChanges'
import { describeApiError } from '../../utils/apiError'
import { formatSmart } from '../../utils/datetime'

const props = defineProps<{ projectId: string }>()

const emit = defineEmits<{
  /** 打开某次提交的只读 diff（父级已有 openCommit）。 */
  (e: 'open-commit', commit: ProjectCommit): void
  /** 切到「还原点」分段（真正能回滚的地方）。 */
  (e: 'open-checkpoints'): void
}>()

const { t } = useI18n()

const loading = ref(false)
const error = ref('')
const data = ref<ProjectTimeline | null>(null)

/** 单次渲染上限：两侧各有 100 条，合并后 200 条已是"看历史"的合理深度。 */
const RENDER_LIMIT = 200

const entries = computed(() => (data.value?.entries ?? []).slice(0, RENDER_LIMIT))

const windowLabel = computed(() => {
  const value = data.value
  if (!value) return ''
  return t('chat.workbench_timeline_window', {
    commits: value.commit_count,
    checkpoints: value.checkpoint_count,
  })
})

/** 请求代次：切项目时上一个项目的响应必须作废（否则会显示错项目的历史）。 */
let generation = 0

async function load() {
  if (!props.projectId) {
    data.value = null
    return
  }
  const gen = generation
  loading.value = true
  error.value = ''
  try {
    const result = await getProjectTimeline(props.projectId)
    if (gen !== generation) return
    data.value = result
  } catch (err) {
    if (gen !== generation) return
    data.value = null
    error.value = describeApiError(err)
  } finally {
    if (gen === generation) loading.value = false
  }
}

watch(
  () => props.projectId,
  () => {
    generation += 1
    data.value = null
    error.value = ''
    loading.value = false
    void load()
  },
  { immediate: true },
)

defineExpose({ reload: load })

function when(iso: string): string {
  return iso ? formatSmart(iso, iso) : '—'
}

function kindLabel(kind: string): string {
  if (kind === 'pre_turn') return t('chat.checkpoint_kind_pre')
  if (kind === 'post_turn') return t('chat.checkpoint_kind_post')
  if (kind === 'pre_restore') return t('chat.checkpoint_kind_pre_restore')
  return kind
}

function openEntry(entry: ProjectTimelineEntry) {
  if (entry.kind === 'commit' && entry.commit) {
    emit('open-commit', entry.commit)
    return
  }
  emit('open-checkpoints')
}
</script>

<template>
  <div class="tl">
    <div v-if="loading && !data" class="tl-hint">{{ t('common.loading') }}</div>
    <div v-else-if="error" class="tl-error">
      {{ error }}
      <button type="button" class="tl-btn" @click="load">{{ t('common.retry') }}</button>
    </div>
    <template v-else-if="data">
      <div class="tl-head">
        <span class="tl-window">{{ windowLabel }}</span>
        <button type="button" class="tl-btn" :disabled="loading" @click="load">
          {{ loading ? t('common.loading') : t('common.refresh') }}
        </button>
      </div>
      <!-- 没有 git 与"还没有提交"是两件事：前者要用户去装/初始化，后者只是空。 -->
      <p v-if="data.git_missing" class="tl-hint tl-warn">{{ t('chat.workbench_timeline_no_git') }}</p>
      <div v-if="!entries.length" class="tl-hint">{{ t('chat.workbench_timeline_empty') }}</div>
      <ul v-else class="tl-list">
        <li v-for="(entry, i) in entries" :key="`${entry.kind}-${entry.at}-${i}`">
          <button
            type="button"
            class="tl-row"
            :class="`tl-row-${entry.kind}`"
            @click="openEntry(entry)"
          >
            <span class="tl-dot" aria-hidden />
            <span class="tl-kind">
              {{ entry.kind === 'commit'
                ? t('chat.workbench_timeline_kind_commit')
                : t('chat.workbench_timeline_kind_checkpoint') }}
            </span>
            <template v-if="entry.kind === 'commit' && entry.commit">
              <span class="tl-sha">{{ entry.commit.short }}</span>
              <span class="tl-subject">{{ entry.commit.subject }}</span>
              <span class="tl-author">{{ entry.commit.author }}</span>
            </template>
            <template v-else-if="entry.checkpoint">
              <span class="tl-seq">#{{ entry.checkpoint.seq }}</span>
              <span class="tl-subject">{{ kindLabel(entry.checkpoint.kind) }}</span>
              <span
                v-if="entry.checkpoint.file_count"
                class="tl-meta"
              >{{ t('chat.checkpoint_files', { n: entry.checkpoint.file_count }) }}</span>
            </template>
            <span class="tl-time">{{ when(entry.at) }}</span>
          </button>
        </li>
      </ul>
      <p v-if="entries.length" class="tl-foot">
        {{ t('chat.workbench_timeline_open_checkpoints') }}
      </p>
    </template>
  </div>
</template>

<style scoped>
.tl { display: flex; flex-direction: column; gap: 6px; padding: 8px 10px; min-inline-size: 0; }
.tl-head { display: flex; align-items: center; justify-content: space-between; gap: 8px; }
.tl-window { font-size: var(--fs-xs); color: var(--text-tertiary); font-variant-numeric: tabular-nums; }
.tl-hint { margin: 0; font-size: var(--fs-sm); color: var(--text-secondary); padding: 6px 0; line-height: 1.55; }
.tl-warn { color: var(--warn, var(--danger)); }
.tl-error { font-size: var(--fs-sm); color: var(--danger); padding: 6px 0; }
.tl-foot { margin: 4px 0 0; font-size: var(--fs-xs); color: var(--text-tertiary); }
.tl-list { list-style: none; margin: 0; padding: 0; }
.tl-list li + li { border-top: var(--hairline-width) solid var(--border-subtle); }
/* 每行左侧一条细线 + 节点，让"两条来源"在同一根轴上读得出来。 */
.tl-row {
  inline-size: 100%;
  display: flex; align-items: center; gap: 8px;
  border: none; background: none; cursor: pointer; color: inherit;
  padding: 7px 4px; text-align: start;
  border-radius: var(--sig-radius-button);
  position: relative;
  padding-inline-start: 18px;
}
.tl-row::before {
  content: '';
  position: absolute;
  inset-block: 0;
  inset-inline-start: 7px;
  inline-size: var(--hairline-width);
  background: var(--border-subtle);
}
.tl-dot {
  position: absolute;
  inset-inline-start: 4px;
  inline-size: 7px; block-size: 7px; border-radius: 50%;
  background: var(--text-tertiary);
}
/* 两种来源用不同节点色：提交是外部事实（中性），还原点是我们这边的状态（强调色）。 */
.tl-row-commit .tl-dot { background: var(--text-tertiary); }
.tl-row-checkpoint .tl-dot { background: var(--accent); }
.tl-row:hover { background: var(--bg-subtle); }
.tl-kind {
  flex: none;
  font-size: var(--fs-xs);
  color: var(--text-tertiary);
  border: var(--hairline-width) solid var(--border-subtle);
  border-radius: var(--radius-sm);
  padding: 0 4px;
}
.tl-sha { flex: none; font-family: var(--font-mono, monospace); font-size: var(--fs-xs); color: var(--text-secondary); }
.tl-seq { flex: none; font-size: var(--fs-xs); color: var(--text-secondary); font-variant-numeric: tabular-nums; }
.tl-subject {
  flex: 1; min-inline-size: 0;
  font-size: var(--fs-sm);
  overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
}
.tl-author { flex: none; font-size: var(--fs-xs); color: var(--text-tertiary); }
.tl-meta { flex: none; font-size: var(--fs-xs); color: var(--text-tertiary); }
.tl-time { flex: none; font-size: var(--fs-xs); color: var(--text-tertiary); font-variant-numeric: tabular-nums; }
.tl-btn {
  border: var(--hairline-width) solid var(--border-subtle);
  border-radius: var(--sig-radius-button);
  background: var(--bg-card); color: var(--text-secondary);
  padding: 2px 8px; font-size: var(--fs-xs); cursor: pointer;
}
.tl-btn:hover:not(:disabled) { color: var(--text-primary); }
.tl-btn:disabled { opacity: .5; cursor: not-allowed; }
@media (max-width: 640px) {
  .tl-author, .tl-meta { display: none; }
}
</style>
