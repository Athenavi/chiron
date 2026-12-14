<script setup lang="ts">
/**
 * 还原点时间线：列出「过去哪些时刻可以回滚回去」，并提供回滚动作。
 *
 * 四个必须说清楚的点：
 *
 * 1. **回滚是写用户磁盘的操作**，所以走二次确认，且确认框里写明会动多少个文件。
 * 2. **默认不删除**快照之后新增的文件（与后端 `allow_delete: false` 同口径）。
 *    不删的路径在结果里如实列出，并给一个**独立的**删除入口 —— 删是比改更重的
 *    动作，不该藏在第一次确认里顺手做掉。第二次请求只带 `paths: skipped_removed`，
 *    引擎的 `restore()` 因此只删这些路径、不重写任何文件。
 * 3. **`state !== 'ok'` 的点不可回滚**：那种快照本身就没写全，拿它回滚会得到
 *    半截工作区。按钮禁用并说明原因，而不是让用户点下去再看报错。
 * 4. **被跳过 / 受保护 / 不支持的路径必须显示**：`skipped_count` 非 0 意味着这个点
 *    还原出来本来就不完整；`protected_removed`（.env、密钥类命中保护名单而没删）
 *    与 `unsupported`（符号链接等）如果不说，用户会以为工作区已经完全回到那一刻。
 * 5. **先看差异，再决定回滚**：每个点都能预览（只读），预览里列出路径清单与计数。
 *    预览失败必须就地报错 —— 静默变成"没有差异"会让用户放心地点下回滚。
 * 6. **`untracked_omitted` 必须显示**：清单读不到时预览只覆盖 git 跟踪的文件，
 *    不说的话"预览没有差异"会被理解成"回滚不会动任何东西"。
 * 7. **GC 只对管理员可见，且默认只是预演**：真正的删除要再确认一次。可见性只是
 *    体验，权限由后端兜底（`POST /v1/admin/checkpoints/gc` 要求平台 owner）。
 */
import { computed, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { Modal } from 'ant-design-vue'
import {
  applyCheckpointIndex,
  downloadCheckpointIndexPatch,
  getCheckpointSettings,
  listProjectCheckpoints,
  getCheckpointHealth,
  preflightCheckpoint,
  previewCheckpointDiff,
  restoreCheckpoint,
  runCheckpointGc,
  saveCheckpointSettings,
  type CheckpointDiffPreview,
  type CheckpointGcResult,
  type CheckpointHealth,
  type CheckpointLane,
  type CheckpointSettings,
  type CheckpointStats,
  type CheckpointTransition,
  type ProjectCheckpoint,
  type RestoreResult,
} from '../../api/checkpoints'
import { getProjectVcs, initProjectVcs, type ProjectVCS } from '../../api/projectVcs'
import { formatSmart } from '../../utils/datetime'
import { describeApiError, serverErrorDetail } from '../../utils/apiError'
import { notify } from '../../utils/notify'
import {
  resolveGcPlanDigest,
  verifyGcPlan,
  type GcPlanBinding,
} from '../../utils/checkpointGcPlan'

const { t: tr } = useI18n()

const props = withDefaults(
  defineProps<{
    /** 当前会话所属项目；空串 = 没有项目，不请求 */
    projectId?: string
    /**
     * 是否显示「回收未引用缓存」入口（管理员）。
     *
     * **这只是可见性**：真正的权限由后端 `POST /v1/admin/checkpoints/gc` 兜底，
     * 前端藏按钮挡不住任何请求。之所以还要藏，是为了不让普通用户看到一个
     * 点了必然 403 的按钮。
     */
    canAdmin?: boolean
  }>(),
  { projectId: '', canAdmin: false },
)

const emit = defineEmits<{
  /**
   * 回滚成功。父级据此刷新「改动」页签与文件树 —— 工作区刚被改写，
   * 不刷新的话用户看到的是回滚前的旧清单。
   */
  (e: 'restored', result: RestoreResult): void
}>()

const loading = ref(false)
const error = ref('')
const items = ref<ProjectCheckpoint[]>([])
/** 正在回滚的检查点 id，用来禁用重复点击 */
const restoring = ref('')
/** 最近一次回滚结果，就地展开显示动了什么 */
const lastResult = ref<RestoreResult | null>(null)
/** 最近一次回滚是否带 force：后续「删除新增文件」必须沿用，否则会再撞分支不一致 */
const lastRestoreForce = ref(false)
/** `lastResult` 属于哪个检查点：结果块里的「删除新增文件」要知道发给谁 */
const lastCheckpoint = ref<ProjectCheckpoint | null>(null)
/** 正在应用的暂存区动作（stage / reset），用来禁用重复点击 */
const indexApplying = ref('')
/**
 * 改索引前导出的旧暂存补丁。用户可下载保存，反悔时
 * `git apply --cached chiron-index-backup.patch` 装回去。
 */
const lastIndexPatch = ref('')
/** 服务端留存的补丁摘要（内联内容超限时用它下载） */
const lastIndexPatchSha = ref('')
/** 项目级偏好（index_mode / trust_filters / metadata_tier / extra_blacklist）；读不到时保持 null，不显示设置块 */
const settings = ref<CheckpointSettings | null>(null)
const settingsSaving = ref(false)
/** `extra_blacklist` 的多行文本形式：每行一个 glob，保存时再拆回数组 */
const extraBlacklistText = ref('')
/** 游标分页：还有更早的节点时显示"加载更早" */
const hasMore = ref(false)
const nextCursor = ref('')
const loadingMore = ref(false)

/** 规模统计（时间线头部）。`null` = 还没读到 / 老网关没有这个字段 */
const stats = ref<CheckpointStats | null>(null)
/** 分支车道与转移边（老网关为空时退回单一分组）。 */
const lanes = ref<CheckpointLane[]>([])
const transitions = ref<CheckpointTransition[]>([])
/** 已跟踪黑名单命中：非空时禁止建点，并显示不可关闭警告。 */
const health = ref<CheckpointHealth | null>(null)
/** 正在预览的检查点 id，用来禁用重复点击 */
const previewing = ref('')
/** 当前展示的预览：属于哪个点 + 引擎算出的计划 */
const preview = ref<{ checkpoint: ProjectCheckpoint; result: CheckpointDiffPreview } | null>(null)
/** 预览失败的原因（就地显示，不弹角落提示 —— 用户正看着这块） */
const previewError = ref('')
/** 正在跑 GC（预演或执行） */
const gcLoading = ref(false)
/** 最近一次 GC 结果（dry-run 或已执行） */
const gcResult = ref<CheckpointGcResult | null>(null)

const hasProject = computed(() => !!props.projectId)

/**
 * 项目根的版本控制状态。
 *
 * `null` = 还没读到（或读失败）。读不到时**不**显示"启用"入口 ——
 * 拿不到状态就问用户"要不要在这个目录里建 .git"，是在让用户为一个
 * 我们没看清的事实做决定。
 */
const vcs = ref<ProjectVCS | null>(null)
/** 正在执行 git init（写用户磁盘），用来禁用重复点击 */
const enabling = ref(false)

/**
 * 需要提示"启用版本跟踪" = 确认不在工作树内，且机器上有 git。
 *
 * `git_missing` 排除掉：那种情况下按钮点不动，用户该去装 git —— 显示一个
 * 永远失败的按钮比不显示更糟。
 */
const needsVcs = computed(() => !!vcs.value && !vcs.value.repo && !vcs.value.git_missing)

/**
 * 请求代次。
 *
 * 与 `WorkbenchPanel` 的 `treeGeneration` 同一个理由：切项目时上一个项目的
 * 时间线请求可能还在飞，它的响应回来时 `props.projectId` 已经是新值 ——
 * 直接写进 `items` 就是"新项目里显示着旧项目的还原点"，而界面上没有任何迹象
 * 说明这是错的（用户会照着它回滚到别的项目那一刻）。
 */
let generation = 0

async function load() {
  if (!props.projectId || loading.value) return
  const gen = generation
  loading.value = true
  error.value = ''
  // 状态与时间线并行：两者互不依赖，串行会让"打开还原点页"多等一个往返。
  // vcs 的失败**不**进 error —— 读不出状态只影响"要不要显示启用入口"，
  // 不该把整个时间线变成一条红字。
  const vcsPromise = getProjectVcs(props.projectId).catch(() => null)
  const healthPromise = getCheckpointHealth(props.projectId).catch(() => null)
  const settingsPromise = getCheckpointSettings(props.projectId).catch(() => null)
  try {
    const list = await listProjectCheckpoints(props.projectId)
    if (gen !== generation) return
    items.value = list.checkpoints
    lanes.value = list.lanes || []
    transitions.value = list.transitions || []
    hasMore.value = list.has_more
    nextCursor.value = list.next_cursor
    // 统计与列表一起回来；老网关没有 `stats` 时保持 null（头部不显示）。
    stats.value = list.stats
  } catch (e) {
    if (gen !== generation) return
    // 错误留在原地：用户正看着这块，弹到角落等于没说。
    error.value = describeApiError(e)
  } finally {
    // 旧代次的 finally 不能把新一代的 loading 关掉，否则新请求还在飞时界面
    // 会闪一下"还没有还原点"。
    if (gen === generation) loading.value = false
  }
  // 偏好最先落地：它决定回滚后是否自动改索引，而 vcs 状态只是一条可选提示。
  // 串在慢的 git 探测后面会让"回滚完成"时 settings 还是 null，自动动作被静默跳过。
  const pref = await settingsPromise
  if (gen === generation) {
    settings.value = pref
    extraBlacklistText.value = pref ? pref.extra_blacklist.join('\n') : ''
  }
  const hstate = await healthPromise
  if (gen === generation) health.value = hstate
  const state = await vcsPromise
  if (gen === generation) vcs.value = state
}

/**
 * 加载更早的还原点（游标分页）。
 *
 * 追加而不是替换：用户是滚到底部才点的，替换会让已读内容跳走。按 id 去重，
 * 翻页期间若有新检查点写入，同一节点可能跨页出现（游标只保证不重不漏地覆盖
 * 快照时刻，新增节点落在游标之前）。
 */
async function loadMore() {
  if (!props.projectId || loadingMore.value || !hasMore.value || !nextCursor.value) return
  const gen = generation
  loadingMore.value = true
  try {
    const list = await listProjectCheckpoints(props.projectId, { cursor: nextCursor.value })
    if (gen !== generation) return
    const seen = new Set(items.value.map(c => c.id))
    items.value = [...items.value, ...list.checkpoints.filter(c => !seen.has(c.id))]
    // 车道/转移边是全量列表，分页返回同样完整；空数组时保留已有（老网关兼容）。
    if (list.lanes?.length) lanes.value = list.lanes
    if (list.transitions?.length) transitions.value = list.transitions
    hasMore.value = list.has_more
    nextCursor.value = list.next_cursor
  } catch (e) {
    notify.error(describeApiError(e))
  } finally {
    loadingMore.value = false
  }
}

watch(
  () => props.projectId,
  () => {
    // 代次自增 + 清空，让所有在飞的旧请求失效。
    generation += 1
    items.value = []
    lastResult.value = null
    lastCheckpoint.value = null
    lastIndexPatch.value = ''
    lastIndexPatchSha.value = ''
    // 预览与统计跟着项目走：留着上一个项目的预览，用户会以为那是当前项目的差异。
    preview.value = null
    previewError.value = ''
    previewing.value = ''
    stats.value = null
    gcResult.value = null
    hasMore.value = false
    nextCursor.value = ''
    loadingMore.value = false
    // vcs 必须一起清空：否则切到新项目的那一瞬间，界面上还挂着上一个项目的
    // 状态，用户会对着"A 目录没有版本控制"的提示去给 B 目录启用。
    vcs.value = null
    enabling.value = false
    // 偏好同样是项目级的：留着上一个项目的 trust_filters 会让人以为新项目也信任。
    settings.value = null
    extraBlacklistText.value = ''
    settingsSaving.value = false
    error.value = ''
    loading.value = false
    void load()
  },
  { immediate: true },
)

/** 网关回的是 RFC3339；按界面语言本地化，解析失败就原样返回。 */
function when(iso: string): string {
  return iso ? formatSmart(iso, iso) : ''
}

function kindLabel(kind: string): string {
  if (kind === 'pre_turn') return tr('chat.checkpoint_kind_pre')
  if (kind === 'post_turn') return tr('chat.checkpoint_kind_post')
  if (kind === 'pre_restore') return tr('chat.checkpoint_kind_pre_restore')
  return kind
}

/** 时间线第一行展示的版本身份：分支 → detached 的短 SHA → 未知。 */
function branchText(c: ProjectCheckpoint): string {
  if (c.branch_name) return c.branch_name
  if (c.backend === 'plain') return tr('chat.checkpoint_branch_plain')
  if (c.head_sha) return `@${c.head_sha.slice(0, 7)}`
  return tr('chat.checkpoint_branch_unknown')
}

function branchHint(c: ProjectCheckpoint): string {
  if (c.branch_name) return tr('chat.checkpoint_branch', { branch: c.branch_name })
  if (c.backend === 'plain') return tr('chat.checkpoint_branch_plain_hint')
  if (c.head_sha) return tr('chat.checkpoint_branch_detached', { sha: c.head_sha.slice(0, 7) })
  return tr('chat.checkpoint_branch_unknown_hint')
}

interface LaneSection {
  id: string
  name: string
  detached: boolean
  items: ProjectCheckpoint[]
  incoming?: CheckpointTransition
}

/**
 * 按分支车道分组。老网关没有 lanes 时退回单一“全部”分组，不破坏旧视图。
 */
const laneSections = computed<LaneSection[]>(() => {
  const groups = new Map<string, ProjectCheckpoint[]>()
  for (const c of items.value) {
    const key = c.lane_id || `__legacy__:${c.branch_name || ''}:${c.backend || ''}`
    const list = groups.get(key)
    if (list) list.push(c)
    else groups.set(key, [c])
  }
  const laneByID = new Map(lanes.value.map(l => [l.id, l]))
  const sections: LaneSection[] = []
  for (const [id, list] of groups) {
    const lane = laneByID.get(id)
    const first = list[0]
    const name = lane
      ? (lane.branch_name || (lane.detached_sha ? `detached @${lane.detached_sha.slice(0, 7)}` : tr('chat.checkpoint_branch_unknown')))
      : (first?.branch_name || tr('chat.checkpoint_branch_unknown'))
    const ids = new Set(list.map(c => c.id))
    const incoming = transitions.value.find(t => ids.has(t.to_node_id))
    sections.push({
      id,
      name,
      detached: !!lane?.detached_sha || (!first?.branch_name && !!first?.head_sha),
      items: list,
      incoming,
    })
  }
  // 最近有节点的 lane 在前；节点本身已按 created_at 倒序。
  sections.sort((a, b) => {
    const at = a.items[0]?.created_at || ''
    const bt = b.items[0]?.created_at || ''
    return bt.localeCompare(at)
  })
  return sections
})

/** 可回滚 = 状态 ok。其它状态（写失败/半截）一律禁用。 */
function canRestore(c: ProjectCheckpoint): boolean {
  return c.state === 'ok' && !restoring.value
}

/** 人类可读的字节数。只用于"这个点大概多大"这类估计，不追求精度。 */
function fmtBytes(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return '0 B'
  const units = ['B', 'KB', 'MB', 'GB', 'TB']
  let value = n
  let i = 0
  while (value >= 1024 && i < units.length - 1) {
    value /= 1024
    i += 1
  }
  return `${value >= 10 || i === 0 ? Math.round(value) : value.toFixed(1)} ${units[i]}`
}

/** 预览里单栏最多列出的路径数：再多也是给人看的，全量塞进 DOM 只会卡。 */
const PREVIEW_PATH_LIMIT = 200

/**
 * 元数据降级提示：当前项目的 `metadata_tier` 决定**建点时采集哪些**文件系统属性。
 *
 * - 1：只记录空目录；
 * - 2：再加 mtime；
 * - 3：再加 ACL / ADS / 硬链接。
 *
 * 这与 `metadata_failed` 是两件事：那边是"采集过、但回滚时写回失败"，这里是
 * "这一层级根本没采集"。项目设置读不到（`settings === null`）时不提示 ——
 * 猜一个层级会让用户以为某些属性"已经恢复"。
 */
const metadataDegraded = computed<{ tier: number; missing: string } | null>(() => {
  const tier = settings.value?.metadata_tier
  if (!tier || tier >= 3) return null
  if (tier <= 1) {
    return { tier, missing: tr('chat.checkpoint_metadata_missing_basic') }
  }
  return { tier, missing: tr('chat.checkpoint_metadata_missing_extended') }
})

interface PreviewSection {
  key: string
  label: string
  paths: string[]
  tone: 'info' | 'warn'
}

/**
 * 把预览拆成几栏。**顺序固定**：改动 → 新建 → 会被删 → 因保护不删 → 不支持。
 *
 * 空栏不显示 —— 但 "`removed` 为空" 这件事本身有意义（说明回滚不会删东西），
 * 所以当所有栏都空时显示一句"没有差异"，而不是一片空白。
 */
function previewSections(p: CheckpointDiffPreview): PreviewSection[] {
  const sections: PreviewSection[] = [
    { key: 'restored', label: tr('chat.checkpoint_preview_restored'), paths: p.restored, tone: 'info' },
    { key: 'added', label: tr('chat.checkpoint_preview_added'), paths: p.added, tone: 'info' },
    { key: 'removed', label: tr('chat.checkpoint_preview_removed'), paths: p.removed, tone: 'warn' },
    { key: 'protected', label: tr('chat.checkpoint_preview_protected'), paths: p.protected_removed, tone: 'warn' },
    { key: 'sparse', label: tr('chat.checkpoint_preview_sparse'), paths: p.sparse_skipped ?? [], tone: 'warn' },
    { key: 'unsupported', label: tr('chat.checkpoint_preview_unsupported'), paths: p.unsupported, tone: 'info' },
  ]
  return sections.filter(s => s.paths.length > 0)
}

/**
 * 预览差异（只读）。**不改任何文件**：引擎用临时索引/临时 CAS 取快照。
 *
 * 预览失败必须就地报错。静默当成"没有差异"是最坏的形态 —— 用户会因此放心地
 * 点下回滚，而工作区里等待他的是完全不同的结果。
 */
async function doPreview(c: ProjectCheckpoint) {
  if (!canRestore(c) || previewing.value) return
  previewing.value = c.id
  previewError.value = ''
  preview.value = null
  try {
    const result = await previewCheckpointDiff(c.id)
    preview.value = { checkpoint: c, result }
    // 预览响应里带着"当前快照大小"，顺手把头部指标刷成同一次实测的值。
    stats.value = stats.value ? { ...stats.value, ...result.stats } : result.stats
  } catch (e) {
    previewError.value = describeApiError(e)
  } finally {
    previewing.value = ''
  }
}

/**
 * 回收未跟踪 CAS（管理员）。**两步**：先 dry-run 看计划，确认后才真删。
 *
 * 为什么不在一次请求里直接删：`freed_bytes` 与要删的分片数只有算完才知道，
 * 用户需要看到"会删多少"再决定。后端也把缺省的 `dry_run` 当 true，两侧同口径。
 *
 * **预览与执行必须绑同一份不可变计划**（PRD H73）：dry-run 的结果连同目标
 * workspace、请求代次和计划摘要打包成 `GcPlanBinding`，确认框的 onOk 只认这个绑定。
 * 旧实现执行时重新读 `props.projectId` —— 确认框开着时切项目，就会对**没预览过**
 * 的项目做删除，而界面上看不到任何异常。
 */
function requestGc() {
  if (!props.canAdmin || gcLoading.value) return
  void previewGc()
}

async function previewGc() {
  if (!props.canAdmin || gcLoading.value) return
  // 预览目标固定在这里，后续不再从 props 取
  const workspaceId = props.projectId
  if (!workspaceId) return
  const gen = generation
  let binding: GcPlanBinding | null = null
  gcLoading.value = true
  gcResult.value = null
  try {
    const plan = await runCheckpointGc({ workspaceId, dryRun: true })
    // 预演期间用户切了项目：这份计划的展示对象已经不存在了，不要弹确认框。
    if (workspaceId !== props.projectId || gen !== generation) {
      notify.error(tr('chat.checkpoint_gc_target_changed'))
      return
    }
    binding = {
      workspaceId,
      generation: gen,
      digest: resolveGcPlanDigest(plan, workspaceId),
      result: plan,
    }
    gcResult.value = plan
  } catch (e) {
    notify.error(describeApiError(e))
  } finally {
    // 先收掉 loading 再弹确认框：确认框的 onOk 可能同步触发（测试替身、或极快的
    // 用户点击），而 executeGc 用 gcLoading 做重入保护 —— 顺序反了会把执行吃掉。
    gcLoading.value = false
  }
  if (!binding) return
  const plan = binding
  Modal.confirm({
    title: tr('chat.checkpoint_gc_confirm_title'),
    content: tr('chat.checkpoint_gc_confirm', {
      n: plan.result.deleted,
      size: fmtBytes(plan.result.freed_bytes),
      kept: plan.result.referenced,
    }),
    okText: tr('chat.checkpoint_gc_ok'),
    okButtonProps: { danger: true },
    cancelText: tr('common.cancel'),
    onOk: () => executeGc(plan),
  })
}

/**
 * 执行回收：只按绑定里的计划走。
 *
 * 三道闸，任一不过就**一个请求都不发**：
 *   1. 目标仍是预览时那个 workspace、代次未变（切项目会让代次自增）；
 *   2. 计划摘要与计划内容自洽（绑定对象没被换掉/改写）；
 *   3. 服务端返回 `dry_run: true` 说明它没真删 —— 不许显示"已回收"。
 *
 * `plan_digest` 一并下发，网关可据此做服务端计划/目标一致性校验。
 */
async function executeGc(plan: GcPlanBinding) {
  const check = verifyGcPlan(plan, props.projectId, generation)
  if (!check.ok) {
    notify.error(
      check.reason === 'target_changed'
        ? tr('chat.checkpoint_gc_target_changed')
        : tr('chat.checkpoint_gc_plan_mismatch'),
    )
    return
  }
  if (gcLoading.value) return
  gcLoading.value = true
  try {
    const out = await runCheckpointGc({
      workspaceId: plan.workspaceId,
      dryRun: false,
      planDigest: plan.digest,
    })
    gcResult.value = out
    if (out.dry_run) {
      // 网关没执行（仍是预演）：不能报成功，否则用户以为删干净了
      notify.error(tr('chat.checkpoint_gc_not_executed'))
      return
    }
    notify.success(tr('chat.checkpoint_gc_done', { n: out.deleted, size: fmtBytes(out.freed_bytes) }))
  } catch (e) {
    notify.error(describeApiError(e))
  } finally {
    gcLoading.value = false
  }
}

/**
 * 还原点相关请求的错误文案：**优先给后端原因**，不要把一切都压成"请求失败"。
 *
 * 网关对引擎的 4xx 会先把 `{"detail": "…"}` 包进 `error` 原文，再统一挂一个
 * `code: request_failed`；而 `describeApiError` 的优先级是「稳定 code → 状态码 →
 * 原文」，于是 `request_failed` 会把真正的原因（工作区已移走 / 快照树缺失 /
 * CAS blob 丢失）整段盖掉。用户在回滚失败时看到的就是那句没有行动价值的
 * “请求失败，请稍后重试”—— 这正是本组件要避免的。
 *
 * 因此这里反过来：先取原文，再把网关包装里的 `detail` 解出来。
 */
function checkpointErrorText(e: unknown): string {
  const raw = serverErrorDetail(e, '') || describeApiError(e)
  const match = raw.match(/\{"detail"\s*:\s*"((?:[^"\\]|\\.)*)"/)
  if (match) {
    try {
      return JSON.parse(`"${match[1]}"`) as string
    } catch {
      return match[1]
    }
  }
  return raw
}

/**
 * 在项目根启用版本跟踪（写用户磁盘）。
 *
 * 走二次确认，且文案要说清代价：只建 `.git`、不提交任何东西、不改动任何文件
 * 内容。用户同意的是"让还原点能工作"，不是"把我的项目提交一遍" ——
 * 这两件事混淆会让人以为自己的代码被推送到了哪里。
 *
 * **成功后重新拉时间线**：之前那些 `state='failed'` 的点是"目录不在版本控制下"
 * 留下的，现在目录已经纳入版本控制，但旧点本身无法补救（快照当时就没写出来）——
 * 界面必须刷新，让用户看到的是"从现在起会正常记录"，而不是继续盯着旧失败点。
 */
function requestEnableVcs() {
  if (!props.projectId || enabling.value) return
  Modal.confirm({
    title: tr('chat.checkpoint_enable_vcs_title'),
    content: tr('chat.checkpoint_enable_vcs_confirm'),
    okText: tr('chat.checkpoint_enable_vcs_ok'),
    cancelText: tr('common.cancel'),
    onOk: () => doEnableVcs(),
  })
}

async function doEnableVcs() {
  if (!props.projectId || enabling.value) return
  enabling.value = true
  try {
    const state = await initProjectVcs(props.projectId)
    vcs.value = state
    if (state.repo) {
      notify.success(tr('chat.checkpoint_enable_vcs_done'))
      // 刷新时间线：失败态的点不会消失（它们真的没写出来），但用户需要
      // 一个"现在状态如何"的当前视图，而不是停在启用之前的快照上。
      void load()
    } else {
      // init 返回成功但目录仍不在工作树内（权限等）：如实说没成。
      notify.error(tr('chat.checkpoint_enable_vcs_failed'))
    }
  } catch (e) {
    notify.error(checkpointErrorText(e))
  } finally {
    enabling.value = false
  }
}

async function requestRestore(c: ProjectCheckpoint) {
  if (!canRestore(c)) return
  let pre: Awaited<ReturnType<typeof preflightCheckpoint>> | null = null
  try {
    pre = await preflightCheckpoint(c.id)
  } catch {
    pre = null // 预检失败不阻断：回退到当前确认框，服务端仍会兜底 409
  }
  if (pre && !pre.same_lane) {
    if (pre.action_required === 'unsupported') {
      notify.error(tr('chat.checkpoint_switch_unsupported'))
      return
    }
    Modal.confirm({
      title: tr('chat.checkpoint_switch_title'),
      content: tr('chat.checkpoint_switch_body', {
        target: pre.checkpoint_branch || (pre.checkpoint_head || '').slice(0, 7) || '—',
        current: pre.current_branch || (pre.current_head || '').slice(0, 7) || '—',
        stash: pre.clean ? '' : tr('chat.checkpoint_switch_stash_note'),
      }),
      okText: tr('chat.checkpoint_switch_ok'),
      cancelText: tr('common.cancel'),
      onOk: () => doRestore(c, false, { mode: 'switch', stashDirty: true }),
    })
    return
  }
  Modal.confirm({
    title: tr('chat.checkpoint_restore_title'),
    content: tr('chat.checkpoint_restore_confirm', {
      seq: c.seq,
      kind: kindLabel(c.kind),
      files: c.file_count,
    }),
    okText: tr('chat.checkpoint_restore_ok'),
    cancelText: tr('common.cancel'),
    onOk: () => doRestore(c),
  })
}

async function doRestore(
  c: ProjectCheckpoint,
  force = false,
  options: { mode?: 'direct' | 'switch' | 'force'; stashDirty?: boolean } = {},
) {
  if (restoring.value) return
  restoring.value = c.id
  lastRestoreForce.value = force
  lastResult.value = null
  lastCheckpoint.value = null
  lastIndexPatch.value = ''
  lastIndexPatchSha.value = ''
  try {
    const result = await restoreCheckpoint(c.id, {
      ...(force ? { force: true } : {}),
      ...(options.mode ? { mode: options.mode } : {}),
      ...(options.stashDirty ? { stashDirty: true } : {}),
    })
    lastResult.value = result
    lastCheckpoint.value = c
    if (result.ok) {
      notify.success(tr('chat.checkpoint_restored', { n: result.written.length + result.added.length }))
      emit('restored', result)
      // 重新拉一次：applied_at 变了，界面上要能看出这个点被用过。
      // **不 await**：刷新只是补一个时间戳标记，把它串在回滚后面会让按钮在
      // 列表请求回来之前一直显示"正在回滚…"——请求挂住时用户连再点一次都做不到。
      void load()
      // 项目偏好设了自动动作时，回滚完成后直接改索引（服务端会先导出旧暂存补丁）。
      // 仍然不阻塞回滚提示：索引动作失败会单独弹错，工作区已经恢复成功。
      const pref = settings.value?.index_mode
      if ((pref === 'stage' || pref === 'reset') && result.index_stale?.length) {
        void doIndexAction(pref)
      }
    } else {
      // 部分失败：不弹成功提示，让用户读就地展开的失败清单。
      notify.error(tr('chat.checkpoint_restore_partial', { n: result.failed.length }))
      emit('restored', result)
    }
  } catch (e) {
    // 跨分支：网关返回 409 + 两个分支名。这里必须**再确认一次**，而不是
    // 直接把失败摊给用户 —— 它既不是网络故障，也不是快照损坏，是一个
    // 用户可能确实想做的动作（跨分支覆盖工作区）。
    const mismatch = branchMismatch(e)
    if (mismatch) {
      restoring.value = ''
      requestBranchOverride(c, mismatch)
      return
    }
    const msg = checkpointErrorText(e)
    lastResult.value = {
      ok: false,
      written: [], added: [], deleted: [], pruned_dirs: [],
      failed: [{ path: '', error: msg }],
      skipped_removed: [], protected_removed: [], unsupported: [],
    }
    notify.error(msg)
  } finally {
    restoring.value = ''
  }
}

/** 网关 `checkpoint_branch_mismatch` 的 params；其它错误返回 null。 */
function branchMismatch(e: unknown): { checkpoint: string; current: string } | null {
  const data = (e as { response?: { data?: { code?: unknown; params?: unknown } } } | null)?.response?.data
  if (!data || data.code !== 'checkpoint_branch_mismatch') return null
  const params = (data.params ?? {}) as Record<string, unknown>
  const checkpoint = typeof params.checkpoint_branch === 'string' ? params.checkpoint_branch : ''
  const current = typeof params.current_branch === 'string' ? params.current_branch : ''
  if (!checkpoint || !current) return null
  return { checkpoint, current }
}

function requestBranchOverride(c: ProjectCheckpoint, mismatch: { checkpoint: string; current: string }) {
  Modal.confirm({
    title: tr('chat.checkpoint_branch_mismatch_title'),
    content: tr('chat.checkpoint_branch_mismatch_body', {
      checkpoint: mismatch.checkpoint,
      current: mismatch.current,
    }),
    okText: tr('chat.checkpoint_branch_mismatch_force'),
    okButtonProps: { danger: true },
    cancelText: tr('common.cancel'),
    onOk: () => doRestore(c, true),
  })
}

/**
 * 删除「快照之后新增、第一次没删」的文件。
 *
 * 单独一步而不是第一次确认里的一个勾选框：这里要删的具体路径只有跑完第一次
 * 回滚才知道（网关没有 diff 预演接口），所以只能把它们摆出来让用户看着删。
 * `paths` 一并传下去，引擎就只会删这些路径，不会重写任何刚恢复的文件。
 */
function requestDeleteNew() {
  const c = lastCheckpoint.value
  const paths = lastResult.value?.skipped_removed ?? []
  if (!c || !paths.length || restoring.value) return
  const preview = paths.slice(0, 10).join('\n') + (paths.length > 10 ? '\n…' : '')
  Modal.confirm({
    title: tr('chat.checkpoint_delete_new_title'),
    content: `${tr('chat.checkpoint_delete_new_confirm', { n: paths.length })}\n\n${preview}`,
    okText: tr('chat.checkpoint_delete_new_ok'),
    okButtonProps: { danger: true },
    cancelText: tr('common.cancel'),
    onOk: () => doDeleteNew(),
  })
}

async function doDeleteNew() {
  const c = lastCheckpoint.value
  const paths = lastResult.value?.skipped_removed ?? []
  if (!c || !paths.length || restoring.value) return
  restoring.value = c.id
  try {
    const out = await restoreCheckpoint(c.id, {
      allowDelete: true,
      paths,
      // 强制跨分支回滚过之后，第二步「删除新增文件」仍是同一次回滚的延续；
      // 不带 force 会再次 409，用户看到"删不掉"却不知道原因。
      force: lastRestoreForce.value,
    })
    // 用新结果整体替换：`skipped_removed` 现在应为空，`deleted` 里是真正删掉的。
    lastResult.value = out
    if (out.ok) {
      notify.success(tr('chat.checkpoint_deleted_new', { n: out.deleted.length }))
      emit('restored', out)
      void load()
    } else {
      notify.error(tr('chat.checkpoint_restore_partial', { n: out.failed.length }))
    }
  } catch (e) {
    notify.error(checkpointErrorText(e))
  } finally {
    restoring.value = ''
  }
}
function requestIndexAction(mode: 'stage' | 'reset') {
  const c = lastCheckpoint.value
  const paths = lastResult.value?.index_stale ?? []
  if (!c || !paths.length || indexApplying.value) return
  // reset 会丢掉暂存内容（服务端已先导出补丁），确认一次；stage 只是把工作区
  // 同步进索引，风险低但同样改变用户状态，用同一套文案说明。
  Modal.confirm({
    title: tr(mode === 'stage' ? 'chat.checkpoint_index_stage_title' : 'chat.checkpoint_index_reset_title'),
    content: tr(mode === 'stage' ? 'chat.checkpoint_index_stage_body' : 'chat.checkpoint_index_reset_body', {
      n: paths.length,
    }),
    okText: tr(mode === 'stage' ? 'chat.checkpoint_index_stage_ok' : 'chat.checkpoint_index_reset_ok'),
    okButtonProps: { danger: mode === 'reset' },
    cancelText: tr('common.cancel'),
    onOk: () => doIndexAction(mode),
  })
}

async function doIndexAction(mode: 'stage' | 'reset') {
  const c = lastCheckpoint.value
  const paths = lastResult.value?.index_stale ?? []
  if (!c || !paths.length || indexApplying.value) return
  indexApplying.value = mode
  try {
    const out = await applyCheckpointIndex(c.id, mode, paths)
    if (out.patch_text) lastIndexPatch.value = out.patch_text
    if (out.patch_sha) lastIndexPatchSha.value = out.patch_sha
    if (out.ok) {
      notify.success(
        tr(mode === 'stage' ? 'chat.checkpoint_index_staged' : 'chat.checkpoint_index_reset_done', {
          n: out.done.length,
        }),
      )
      // 这批路径已经处理过：就地清掉警告，避免用户以为还需要再做一次。
      if (lastResult.value) lastResult.value = { ...lastResult.value, index_stale: [] }
    } else {
      notify.error(tr('chat.checkpoint_restore_partial', { n: out.failed.length }))
    }
  } catch (e) {
    notify.error(checkpointErrorText(e))
  } finally {
    indexApplying.value = ''
  }
}

/** 保存项目级偏好（index_mode / trust_filters / metadata_tier / extra_blacklist）。 */
function parseBlacklist(text: string): string[] {
  return text
    .split(/\r?\n/)
    .map(line => line.trim())
    .filter(Boolean)
}

async function saveSettings() {
  const current = settings.value
  const projectId = props.projectId
  if (!current || !projectId || settingsSaving.value) return
  settingsSaving.value = true
  try {
    // 用服务端返回值覆盖：PUT 可能规整/裁剪了字段，界面必须以落库结果为准。
    const next = await saveCheckpointSettings(projectId, {
      ...current,
      extra_blacklist: parseBlacklist(extraBlacklistText.value),
    })
    settings.value = next
    extraBlacklistText.value = next.extra_blacklist.join('\n')
    notify.success(tr('chat.checkpoint_settings_saved'))
  } catch (e) {
    notify.error(describeApiError(e))
  } finally {
    settingsSaving.value = false
  }
}

/** 把服务端导出的旧暂存补丁存到本地（反悔时 `git apply --cached` 装回）。 */
async function downloadIndexPatch() {
  const c = lastCheckpoint.value
  let text = lastIndexPatch.value
  if (!text && c && lastIndexPatchSha.value) {
    try {
      text = await downloadCheckpointIndexPatch(c.id, lastIndexPatchSha.value)
    } catch (e) {
      // 保留期已过或补丁已回收：如实告诉用户，而不是下载一个空文件。
      notify.error(describeApiError(e))
      return
    }
  }
  if (!text) return
  const blob = new Blob([text], { type: 'text/x-patch' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = 'chiron-index-backup.patch'
  a.click()
  URL.revokeObjectURL(url)
}
</script>

<template>
  <div
    v-if="!hasProject"
    class="cp-empty"
  >{{ tr('chat.workbench_no_project') }}</div>
  <div
    v-else-if="error"
    class="cp-error"
  >
    {{ error }}
    <button
      type="button"
      class="cp-btn"
      @click="load"
    >{{ tr('common.retry') }}</button>
  </div>
  <div
    v-else-if="loading && !items.length"
    class="cp-empty"
  >{{ tr('common.loading') }}</div>
  <template v-else>
    <!-- 主动刷新：停在还原点页签时，新回合产生的点不会自己出现 -->
    <div class="cp-toolbar">
      <button
        type="button"
        class="cp-btn"
        :disabled="loading"
        :aria-busy="loading"
        @click="load"
      >
        {{ loading ? tr('common.loading') : tr('common.refresh') }}
      </button>
    </div>
    <!-- 头部指标：近 30 天的单检查点平均规模（来自 PG 的清单），以及（预览过之后）
         当前工作区快照与未跟踪 CAS 的实测规模。用户点回滚前先知道"面对多大"。 -->
    <div
      v-if="stats"
      class="cp-stats"
    >
      <span v-if="stats.sample_count">
        {{ tr('chat.checkpoint_stats_avg', {
          files: Math.round(stats.avg_file_count),
          size: fmtBytes(stats.avg_byte_size),
          days: stats.window_days,
        }) }}
      </span>
      <span
        v-else
        class="cp-warn"
      >{{ tr('chat.checkpoint_stats_none') }}</span>
      <span
        v-if="stats.current_files"
      >{{ tr('chat.checkpoint_stats_current', {
        files: stats.current_files,
        size: fmtBytes(stats.current_bytes ?? 0),
      }) }}</span>
      <span
        v-else-if="stats.store_files"
      >{{ tr('chat.checkpoint_stats_store', {
        files: stats.store_files,
        size: fmtBytes(stats.store_bytes ?? 0),
      }) }}</span>
    </div>
    <!-- 版本控制提示：项目目录不在 git 工作树里时，还原点**永远**只能是
         `state='failed'`（引擎快照第一步就报 not a git repository）。所以这里
         必须在"还没有还原点"之前说清楚根因，并给出一次性的启用入口 ——
         只显示一句"还没有还原点"会让用户一直等一个永远不会出现的点。 -->
    <div
      v-if="needsVcs"
      class="cp-vcs"
    >
      <div class="cp-vcs-text">{{ tr('chat.checkpoint_need_vcs') }}</div>
      <button
        type="button"
        class="cp-btn cp-btn-primary"
        :disabled="enabling"
        @click="requestEnableVcs"
      >
        {{ enabling ? tr('chat.checkpoint_enable_vcs_running') : tr('chat.checkpoint_enable_vcs') }}
      </button>
    </div>
    <!-- 已跟踪黑名单：不可关闭。只有路径不再被 git ls-files 跟踪才自动消失。 -->
    <div
      v-if="health && health.count > 0"
      class="cp-blocked"
      role="alert"
    >
      <div class="cp-blocked-title">
        {{ tr('chat.checkpoint_blocked_title', { n: health.count }) }}
      </div>
      <div class="cp-blocked-body">
        {{ tr('chat.checkpoint_blocked_body') }}
      </div>
      <ul class="cp-blocked-paths">
        <li
          v-for="p in health.tracked_blacklisted.slice(0, 6)"
          :key="p"
        >{{ p }}</li>
      </ul>
      <div
        v-if="health.tracked_blacklisted.length > 6"
        class="cp-hint"
      >{{ tr('chat.checkpoint_blocked_more', { n: health.tracked_blacklisted.length - 6 }) }}</div>
    </div>
    <!-- 项目级偏好：默认折叠。改索引是用户可见状态，所以 index_mode 默认仍是
         "每次询问"，只有用户显式改成自动才会在回滚后直接执行。 -->
    <details
      v-if="settings"
      class="cp-settings"
    >
      <summary>{{ tr('chat.checkpoint_settings') }}</summary>
      <label class="cp-setting-row">
        <span>{{ tr('chat.checkpoint_settings_index') }}</span>
        <select v-model="settings.index_mode">
          <option value="ask">{{ tr('chat.checkpoint_settings_index_ask') }}</option>
          <option value="stage">{{ tr('chat.checkpoint_settings_index_stage') }}</option>
          <option value="reset">{{ tr('chat.checkpoint_settings_index_reset') }}</option>
        </select>
      </label>
      <label class="cp-setting-row cp-setting-check">
        <input
          v-model="settings.trust_filters"
          type="checkbox"
        >
        <span>{{ tr('chat.checkpoint_settings_trust') }}</span>
      </label>
      <label class="cp-setting-row">
        <span>{{ tr('chat.checkpoint_settings_tier') }}</span>
        <select v-model.number="settings.metadata_tier">
          <option :value="1">
            {{ tr('chat.checkpoint_settings_tier_1') }}
          </option>
          <option :value="2">
            {{ tr('chat.checkpoint_settings_tier_2') }}
          </option>
          <option :value="3">
            {{ tr('chat.checkpoint_settings_tier_3') }}
          </option>
        </select>
      </label>
      <label class="cp-setting-col">
        <span>{{ tr('chat.checkpoint_settings_extra_blacklist') }}</span>
        <textarea
          v-model="extraBlacklistText"
          rows="2"
          :placeholder="tr('chat.checkpoint_settings_extra_blacklist_placeholder')"
        />
      </label>
      <button
        type="button"
        class="cp-btn"
        :disabled="settingsSaving"
        @click="saveSettings"
      >{{ settingsSaving ? tr('chat.checkpoint_settings_saving') : tr('chat.checkpoint_settings_save') }}</button>
    </details>
    <div
      v-if="!items.length"
      class="cp-empty"
    >{{ tr('chat.checkpoint_empty') }}</div>
    <template
      v-for="section in laneSections"
      :key="section.id"
    >
      <div class="cp-lane">
        <div class="cp-lane-head">
          <span class="cp-lane-name">{{ section.name }}</span>
          <span class="cp-lane-count">{{ section.items.length }}</span>
          <span
            v-if="section.detached"
            class="cp-badge"
          >{{ tr('chat.checkpoint_lane_detached') }}</span>
          <span
            v-if="section.incoming"
            class="cp-lane-switch"
            :title="tr('chat.checkpoint_lane_switch_hint', {
              from: section.incoming.from_branch || tr('chat.checkpoint_branch_unknown'),
              to: section.incoming.to_branch || tr('chat.checkpoint_branch_unknown'),
            })"
          >
            {{ tr('chat.checkpoint_lane_switch', {
              from: section.incoming.from_branch || '—',
              by: section.incoming.detected_by === 'tool'
                ? tr('chat.checkpoint_lane_switch_tool')
                : tr('chat.checkpoint_lane_switch_external'),
            }) }}
          </span>
        </div>
        <div
          v-for="c in section.items"
          :key="c.id"
          class="cp-row"
          :class="{ 'cp-row-changed': c.branch_changed }"
        >
      <!-- 两列：左侧是「这是什么点」，右侧是「能对它做什么」。
           以前两者混在一列里，一行能堆到六七项，回滚按钮被挤到视线之外。 -->
      <div class="cp-row-main">
      <div class="cp-head">
        <span class="cp-seq">#{{ c.seq }}</span>
        <span class="cp-kind">{{ kindLabel(c.kind) }}</span>
        <span
          v-if="c.branch_changed"
          class="cp-badge cp-badge-warn"
          :title="tr('chat.checkpoint_branch_changed_hint')"
        >{{ tr('chat.checkpoint_branch_changed') }}</span>
        <!-- 快照属于哪个分支：回滚不切 HEAD，跨分支覆盖前必须先看见这个事实 -->
        <span
          class="cp-branch"
          :class="{ 'cp-branch-unknown': !c.branch_name }"
          :title="branchHint(c)"
        >{{ branchText(c) }}</span>
        <!-- 多会话项目里 seq 会重复；标注来源会话，避免把不同会话的点看成一串 -->
        <span
          v-if="c.session_id"
          class="cp-session"
          :title="tr('chat.checkpoint_session', { id: c.session_id })"
        >{{ c.session_id.slice(0, 8) }}</span>
        <!-- 用户/系统起过名字就显示名字，否则只有 kind -->
        <span
          v-if="c.label"
          class="cp-label"
        >{{ c.label }}</span>
        <!-- 被回滚到过：单独标出来，避免用户重复点同一个点 -->
        <span
          v-if="c.applied_at"
          class="cp-badge"
          :title="tr('chat.checkpoint_applied_at', { at: when(c.applied_at) })"
        >{{ tr('chat.checkpoint_applied') }}</span>
        <span
          v-if="c.state !== 'ok'"
          class="cp-badge cp-badge-warn"
          :title="tr('chat.checkpoint_not_ok', { state: c.state })"
        >{{ c.state }}</span>
        <span class="cp-time">{{ when(c.created_at) }}</span>
      </div>
      <div class="cp-meta">
        <span>{{ tr('chat.checkpoint_files', { n: c.file_count }) }}</span>
        <!-- 跳过数非 0 意味着这个点还原出来**不完整**，必须说出来 -->
        <span
          v-if="c.skipped_count"
          class="cp-warn"
        >{{ tr('chat.checkpoint_skipped', { n: c.skipped_count }) }}</span>
        <!-- 创建失败过：错误码是唯一能告诉用户"为什么这一刻没保护成功"的线索 -->
        <span
          v-if="c.error_code"
          class="cp-warn"
        >{{ c.error_code }}</span>
      </div>
      <!-- 失败原因：只有错误码时用户仍不知道"为什么"。单独一行，长文本可换行，
           不挤在 meta 行里把文件数等有用信息推走。 -->
      <div
        v-if="c.error_msg"
        class="cp-reason"
      >{{ tr('chat.checkpoint_error_reason', { reason: c.error_msg }) }}</div>
      </div><!-- /cp-row-main -->
      <div class="cp-actions">
        <!-- 先看差异，再决定回滚。预览是只读的，所以不弹二次确认；
             `state !== 'ok'` 的点同样禁用 —— 半截快照的"差异"没有意义。 -->
        <button
          type="button"
          class="cp-btn"
          :disabled="!canRestore(c) || !!previewing"
          :aria-busy="previewing === c.id"
          @click="doPreview(c)"
        >
          {{ previewing === c.id ? tr('chat.checkpoint_preview_running') : tr('chat.checkpoint_preview') }}
        </button>
        <button
          type="button"
          class="cp-btn cp-btn-primary"
          :disabled="!canRestore(c)"
          :aria-busy="restoring === c.id"
          :title="c.state === 'ok' ? '' : tr('chat.checkpoint_cannot_restore')"
          @click="requestRestore(c)"
        >
          {{ restoring === c.id ? tr('chat.checkpoint_restoring') : tr('chat.checkpoint_restore') }}
        </button>
      </div>
        </div>
      </div>
    </template>

    <!-- 游标分页：时间线只保留最近一页，更早的按需加载 -->
    <button
      v-if="hasMore"
      type="button"
      class="cp-btn cp-load-more"
      :disabled="loadingMore"
      @click="loadMore"
    >{{ loadingMore ? tr('common.loading') : tr('chat.checkpoint_load_more') }}</button>

    <!-- 差异预览抽屉（就地展开）。路径清单 + 每栏计数，空栏不显示。 -->
    <div
      v-if="previewError"
      class="cp-preview is-bad"
    >
      <div class="cp-preview-head">
        {{ tr('chat.checkpoint_preview_failed') }}
      </div>
      <div class="cp-result-line">
        {{ previewError }}
      </div>
    </div>
    <div
      v-else-if="preview"
      class="cp-preview"
    >
      <div class="cp-preview-head">
        <span>{{ tr('chat.checkpoint_preview_title', {
          seq: preview.checkpoint.seq,
          kind: kindLabel(preview.checkpoint.kind),
        }) }}</span>
        <button
          type="button"
          class="cp-btn"
          :title="tr('common.close')"
          @click="preview = null"
        >
          ×
        </button>
      </div>
      <div class="cp-result-line">
        {{ tr('chat.checkpoint_preview_counts', {
          restored: preview.result.restored.length,
          added: preview.result.added.length,
          removed: preview.result.removed.length,
        }) }}
      </div>
      <!-- 清单读不到：预览只覆盖 git 跟踪的文件。必须说出来，否则"没有差异"
           会被理解成"回滚不会动任何东西"。 -->
      <div
        v-if="preview.result.untracked_omitted"
        class="cp-result-line cp-result-warn"
      >{{ tr('chat.checkpoint_preview_omitted') }}</div>
      <div
        v-if="!previewSections(preview.result).length"
        class="cp-result-line"
      >{{ tr('chat.checkpoint_preview_empty') }}</div>
      <div
        v-for="section in previewSections(preview.result)"
        :key="section.key"
        class="cp-preview-section"
      >
        <div
          class="cp-preview-label"
          :class="{ 'cp-result-warn': section.tone === 'warn' }"
        >
          {{ section.label }} ({{ section.paths.length }})
        </div>
        <ul class="cp-preview-paths">
          <li
            v-for="p in section.paths.slice(0, PREVIEW_PATH_LIMIT)"
            :key="p"
          >
            {{ p }}
          </li>
        </ul>
        <div
          v-if="section.paths.length > PREVIEW_PATH_LIMIT"
          class="cp-result-line"
        >
          …
        </div>
      </div>
    </div>

    <!-- 回滚结果就地展开：动了哪些文件、哪些没删、哪些失败 -->
    <div
      v-if="lastResult"
      class="cp-result"
      :class="{ 'is-bad': !lastResult.ok }"
    >
      <div class="cp-result-head">
        {{ lastResult.ok ? tr('chat.checkpoint_result_ok') : tr('chat.checkpoint_result_partial') }}
      </div>
      <div
        v-if="lastResult.written.length"
        class="cp-result-line"
      >{{ tr('chat.checkpoint_result_written', { n: lastResult.written.length }) }}</div>
      <div
        v-if="lastResult.added.length"
        class="cp-result-line"
      >{{ tr('chat.checkpoint_result_added', { n: lastResult.added.length }) }}</div>
      <div
        v-if="lastResult.deleted.length"
        class="cp-result-line"
      >{{ tr('chat.checkpoint_result_deleted', { n: lastResult.deleted.length }) }}</div>
      <!-- 没删的路径必须列出来：否则用户以为工作区已经完全回到那一刻 -->
      <div
        v-if="lastResult.skipped_removed.length"
        class="cp-result-line cp-result-warn"
      >
        {{ tr('chat.checkpoint_result_skipped', { n: lastResult.skipped_removed.length }) }}
      </div>
      <!-- 命中保护名单（.env / 密钥）而没删：这不是失败，但用户必须知道 -->
      <div
        v-if="lastResult.protected_removed.length"
        class="cp-result-line cp-result-warn"
      >{{ tr('chat.checkpoint_result_protected', { n: lastResult.protected_removed.length }) }}</div>
      <!-- sparse cone 之外的目标文件没有被写回：它们本来就不在检出范围内 -->
      <div
        v-if="lastResult.sparse_skipped?.length"
        class="cp-result-line cp-result-warn"
      >{{ tr('chat.checkpoint_result_sparse', { n: lastResult.sparse_skipped.length }) }}</div>
      <!-- 项目未信任的自定义 filter 未执行：文件已落盘，但没跑仓库里的脚本 -->
      <div
        v-if="lastResult.filters_neutralized?.length"
        class="cp-result-line"
      >{{ tr('chat.checkpoint_result_filters_neutralized', { n: lastResult.filters_neutralized.length }) }}</div>
      <!-- LFS 对象本机没有：通过 lazy fetch 取回后才恢复成功 -->
      <div
        v-if="lastResult.lfs_fetched?.length"
        class="cp-result-line"
      >{{ tr('chat.checkpoint_result_lfs_fetched', { n: lastResult.lfs_fetched.length }) }}</div>
      <!-- 符号链接等引擎不做处理：不列出来会被误当成"已经全部恢复了" -->
      <div
        v-if="lastResult.unsupported.length"
        class="cp-result-line"
      >{{ tr('chat.checkpoint_result_unsupported', { n: lastResult.unsupported.length }) }}</div>
      <!-- 元数据（ACL / ADS / 硬链接 / mtime）写回失败：文件内容已经恢复，
           但"和那一刻完全一样"这句话不成立 —— 必须逐条列出来。 -->
      <div
        v-if="lastResult.metadata_failed?.length"
        class="cp-result-line cp-result-warn"
      >{{ tr('chat.checkpoint_result_metadata_failed', { n: lastResult.metadata_failed.length }) }}</div>
      <ul
        v-if="lastResult.metadata_failed?.length"
        class="cp-result-failed cp-result-metadata"
      >
        <li
          v-for="(f, i) in lastResult.metadata_failed"
          :key="i"
        >{{ f.path }}: {{ f.error || '-' }}</li>
      </ul>
      <!-- 采集层级不足：这些属性**没采集过**，不是写回失败。与上面那条分开说。 -->
      <div
        v-if="metadataDegraded && lastResult.ok"
        class="cp-result-line cp-result-warn"
        data-testid="cp-metadata-degraded"
      >
        {{ tr('chat.checkpoint_result_metadata_degraded', {
          tier: metadataDegraded.tier,
          missing: metadataDegraded.missing,
        }) }}
      </div>
      <!-- 回滚不更新暂存区：这些路径直接提交会提交回滚前的旧内容 -->
      <div
        v-if="lastResult.index_stale?.length"
        class="cp-result-line cp-result-warn"
      >{{ tr('chat.checkpoint_result_index_stale', { n: lastResult.index_stale.length }) }}</div>
      <!-- 暂存区三选一：不动（默认）/ 同步到快照 / 丢弃暂存。改索引前服务端
           已导出旧暂存补丁，下载按钮在下面。 -->
      <div
        v-if="lastResult.index_stale?.length"
        class="cp-result-actions"
      >
        <button
          type="button"
          class="cp-btn"
          :disabled="!!indexApplying"
          @click="requestIndexAction('stage')"
        >{{ indexApplying === 'stage' ? tr('chat.checkpoint_restoring') : tr('chat.checkpoint_index_stage') }}</button>
        <button
          type="button"
          class="cp-btn cp-btn-danger"
          :disabled="!!indexApplying"
          @click="requestIndexAction('reset')"
        >{{ indexApplying === 'reset' ? tr('chat.checkpoint_restoring') : tr('chat.checkpoint_index_reset') }}</button>
      </div>
      <button
        v-if="lastIndexPatch || lastIndexPatchSha"
        type="button"
        class="cp-btn"
        @click="downloadIndexPatch"
      >{{ tr('chat.checkpoint_index_patch_download') }}</button>
      <button
        v-if="lastResult.skipped_removed.length"
        type="button"
        class="cp-btn cp-btn-danger"
        :disabled="!!restoring"
        @click="requestDeleteNew"
      >
        {{ restoring ? tr('chat.checkpoint_restoring') : tr('chat.checkpoint_delete_new', { n: lastResult.skipped_removed.length }) }}
      </button>
      <ul
        v-if="lastResult.failed.length"
        class="cp-result-failed"
      >
        <li
          v-for="(f, i) in lastResult.failed"
          :key="i"
        >{{ f.path || '-' }}: {{ f.error }}</li>
      </ul>
    </div>

    <!-- 回收入口：仅管理员可见（真正的权限由后端兜底）。默认只是预演，
         真删要再确认一次 —— 它清的是本机所有项目共享的未跟踪缓存。 -->
    <div
      v-if="canAdmin"
      class="cp-gc"
    >
      <button
        type="button"
        class="cp-btn"
        :disabled="gcLoading"
        :aria-busy="gcLoading"
        @click="requestGc"
      >
        {{ gcLoading ? tr('chat.checkpoint_gc_running') : tr('chat.checkpoint_gc') }}
      </button>
      <div
        v-if="gcResult"
        class="cp-result-line"
      >
        {{ tr('chat.checkpoint_gc_result', {
          n: gcResult.deleted,
          size: fmtBytes(gcResult.freed_bytes),
          kept: gcResult.referenced,
        }) }}
        <span v-if="gcResult.dry_run">{{ tr('chat.checkpoint_gc_dry') }}</span>
      </div>
    </div>
  </template>
</template>

<style scoped>
.cp-empty { padding: 10px 12px; font-size: var(--fs-sm); color: var(--text-tertiary); }
/* 版本控制提示块：它是"还原点为什么记不下来"的唯一解释，视觉上不能与普通空态
   混在一起。用逻辑属性写内外边距，RTL 下同样成立。 */
.cp-vcs {
  margin-block: 8px;
  margin-inline: 12px;
  padding: 8px 10px;
  border-radius: 4px;
  background: var(--bg-card);
  font-size: var(--fs-sm);
}
.cp-vcs-text {
  color: var(--text-secondary);
  line-height: 1.5;
}
.cp-vcs .cp-btn-primary { margin-block-start: 6px; }
.cp-error { padding: 10px 12px; font-size: var(--fs-sm); color: var(--danger); }
.cp-lane { border: var(--hairline-width) solid var(--border-subtle); border-radius: var(--sig-radius-card); margin-bottom: var(--space-3); overflow: hidden; }
.cp-lane-head {
  display: flex; align-items: center; gap: var(--space-2); flex-wrap: wrap;
  padding: 6px 12px; background: var(--bg-subtle);
  border-bottom: var(--hairline-width) solid var(--border-subtle);
  font-size: var(--fs-xs);
}
.cp-lane-name { color: var(--text-primary); font-weight: var(--fw-semibold); }
.cp-lane-count { color: var(--text-tertiary); }
.cp-lane-switch { color: var(--text-secondary); }
.cp-row-changed { border-inline-start: 2px solid var(--warning); }
/* 时间线行：两列（内容 / 操作）+ 左侧时间轴。
   竖线与节点用伪元素画在 padding 里，不新增元素 —— 行数可能上百，少一层 DOM
   就少一次布局；节点色跟随状态（ok 用主色，异常用危险色）。 */
.cp-row {
  position: relative;
  display: flex;
  align-items: flex-start;
  gap: var(--space-3);
  padding-block: 8px;
  padding-inline: 22px 12px;
  border-bottom: var(--hairline-width) solid var(--border-subtle);
  font-size: var(--fs-sm);
  transition: background var(--dur-fast) ease;
}
.cp-row::before {
  content: '';
  position: absolute;
  inset-block: 0;
  inset-inline-start: 12px;
  inline-size: var(--hairline-width);
  background: var(--border-subtle);
}
.cp-row::after {
  content: '';
  position: absolute;
  inset-block-start: 14px;
  inset-inline-start: 8px;
  inline-size: 7px;
  block-size: 7px;
  border-radius: 50%;
  background: var(--accent);
  box-shadow: 0 0 0 3px var(--bg-card);
}
.cp-row:hover { background: var(--bg-subtle); }
.cp-row:last-child { border-bottom: none; }
/* 异常/失败的点：节点变色，让"这一条不能回滚"在第一眼就有视觉依据。 */
.cp-row:has(.cp-badge-warn)::after { background: var(--danger); }
.cp-row-main { flex: 1; min-inline-size: 0; display: flex; flex-direction: column; gap: 2px; }
.cp-head { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; min-inline-size: 0; }
.cp-toolbar { display: flex; justify-content: flex-end; margin-bottom: 6px; }
.cp-blocked {
  margin-bottom: var(--space-3); padding: var(--space-3);
  border: var(--hairline-width) solid var(--danger);
  border-radius: var(--sig-radius-card);
  background: color-mix(in srgb, var(--danger) 8%, transparent);
}
.cp-blocked-title { color: var(--danger); font-weight: var(--fw-semibold); font-size: var(--fs-sm); }
.cp-blocked-body { margin-top: 4px; color: var(--text-secondary); font-size: var(--fs-xs); line-height: 1.5; }
.cp-blocked-paths {
  margin: 6px 0 0; padding-inline-start: 18px;
  color: var(--text-primary); font-family: var(--font-mono, monospace); font-size: var(--fs-xs);
  overflow-wrap: anywhere;
}
.cp-hint { margin-top: 4px; color: var(--text-tertiary); font-size: var(--fs-xs); }
.cp-seq { color: var(--text-secondary); font-variant-numeric: tabular-nums; }
.cp-kind { color: var(--text-primary); }
/* 分支标签：跨分支回滚的风险提示，必须和序号/类型同在第一眼可见的位置 */
.cp-branch {
  max-width: 22ch; overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
  padding: 0 5px; border-radius: var(--radius-sm);
  background: var(--bg-subtle); color: var(--text-secondary);
  font-family: var(--font-mono, monospace); font-size: var(--fs-xs);
}
.cp-branch-unknown { color: var(--text-tertiary); font-family: inherit; }
.cp-session { color: var(--text-tertiary); font-family: var(--font-mono, monospace); font-size: var(--fs-xs); }
.cp-label { color: var(--text-secondary); }
.cp-time { margin-inline-start: auto; color: var(--text-tertiary); }
.cp-badge {
  padding: 0 4px; border-radius: 3px; font-size: var(--fs-xs);
  background: var(--bg-card); color: var(--text-secondary);
}
.cp-badge-warn { color: var(--danger); }
.cp-meta {
  display: flex; gap: 8px; margin-top: 2px; color: var(--text-tertiary);
}
.cp-warn { color: var(--warn, var(--danger)); }
/* 失败原因：可换行。只给上下留白，不写物理方向的 padding —— RTL 契约要求逻辑属性。 */
.cp-reason {
  margin-block-start: 2px;
  color: var(--warn, var(--danger));
  overflow-wrap: anywhere;
}
/* 操作列：固定在行尾、与内容顶端对齐；窄屏时折到内容下方。
   主操作（回滚）是实心强调，次操作（预览）只有边框 —— 两个都是文字按钮时
   用户要点两次才分得清哪个会写盘。 */
.cp-actions {
  flex: none;
  display: flex;
  align-items: center;
  gap: 6px;
  padding-block-start: 1px;
}
.cp-btn {
  border: var(--hairline-width) solid var(--border-subtle);
  border-radius: var(--sig-radius-button);
  background: var(--bg-card);
  cursor: pointer;
  padding: 3px 10px;
  font-size: var(--fs-xs);
  color: var(--text-secondary);
  white-space: nowrap;
  transition: color var(--dur-fast) ease, border-color var(--dur-fast) ease,
    background var(--dur-fast) ease;
}
.cp-btn:hover:not(:disabled) { color: var(--text-primary); border-color: var(--border-default); }
.cp-btn:disabled { opacity: 0.5; cursor: not-allowed; }
.cp-btn-primary {
  color: var(--text-inverse);
  background: var(--accent);
  border-color: var(--accent);
  font-weight: var(--fw-medium);
}
.cp-btn-primary:hover:not(:disabled) {
  color: var(--text-inverse);
  filter: brightness(1.06);
}
.cp-btn-danger {
  color: var(--danger);
  border-color: color-mix(in srgb, var(--danger) 40%, transparent);
  margin-top: 4px;
}
.cp-btn-danger:hover:not(:disabled) { color: var(--danger); filter: brightness(1.05); }
.cp-btn:focus-visible {
  outline: var(--focus-ring-width) solid var(--focus-ring-color);
  outline-offset: var(--focus-ring-offset);
}
@media (max-width: 640px) {
  .cp-row { flex-direction: column; gap: 6px; }
  .cp-actions { padding-inline-start: 2px; }
}
.cp-result {
  margin: 8px 12px; padding: 8px;
  border-radius: 4px; font-size: var(--fs-sm);
  background: var(--bg-card); color: var(--text-secondary);
}
.cp-result.is-bad { color: var(--danger); }
.cp-result-head { font-weight: 500; margin-bottom: 4px; }
.cp-result-line { line-height: 1.6; }
.cp-result-warn { color: var(--warn, var(--danger)); }
/* 暂存区动作按钮：与正文同栏，窄屏下换行而不是溢出 */
.cp-result-actions { display: flex; flex-wrap: wrap; gap: 6px; margin-block: 4px; }
.cp-load-more { margin: 6px 12px; }
/* 项目偏好：默认折叠，不抢时间线的注意力 */
.cp-settings {
  margin: 8px 12px; padding: 6px 8px;
  border-radius: 4px; font-size: var(--fs-sm);
  background: var(--bg-card); color: var(--text-secondary);
}
.cp-settings summary { cursor: pointer; }
.cp-setting-row {
  display: flex; align-items: center; justify-content: space-between;
  gap: 8px; margin-block-start: 6px;
}
.cp-setting-check { justify-content: flex-start; }
.cp-setting-row select { max-width: 60%; }
.cp-setting-col { display: flex; flex-direction: column; gap: 4px; margin-block-start: 6px; }
.cp-setting-col textarea {
  width: 100%; box-sizing: border-box; resize: vertical;
  padding: 4px 6px;
  border: 1px solid var(--border); border-radius: 4px;
  background: var(--bg-input, var(--bg-card)); color: var(--text-primary);
  font-family: var(--font-mono, monospace); font-size: var(--fs-xs);
}
.cp-result-failed { margin: 4px 0 0; padding-inline-start: 18px; }
/* 头部指标：一行小字，不与时间线争注意力 */
.cp-stats {
  display: flex; flex-wrap: wrap; gap: 8px;
  padding: 6px 12px;
  font-size: var(--fs-xs);
  color: var(--text-tertiary);
  border-bottom: var(--hairline-width) solid var(--border-subtle);
}
/* 预览面板：单独一块，展开时不挤动上面的行 */
.cp-preview {
  margin: 8px 12px; padding: 8px;
  border-radius: 4px; font-size: var(--fs-sm);
  background: var(--bg-card); color: var(--text-secondary);
}
.cp-preview.is-bad { color: var(--danger); }
.cp-preview-head {
  display: flex; align-items: center; justify-content: space-between;
  font-weight: 500; margin-bottom: 4px;
}
.cp-preview-section { margin-top: 6px; }
.cp-preview-label { color: var(--text-secondary); }
/* 路径清单可能很长：限高 + 滚动，避免把回滚按钮推出视野 */
.cp-preview-paths {
  margin: 2px 0 0; padding-inline-start: 18px;
  max-height: 180px; overflow-y: auto;
  overflow-wrap: anywhere;
}
.cp-gc {
  padding: 8px 12px;
  border-top: var(--hairline-width) solid var(--border-subtle);
  font-size: var(--fs-sm);
}
</style>
