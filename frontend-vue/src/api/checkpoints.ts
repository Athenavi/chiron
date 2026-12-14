/**
 * 还原点（检查点）的数据面：时间线 + 预览 + 回滚 + 回收。
 *
 * **为什么要读 Chiron 自己的表，而不是 git log**：这些点由引擎在每次回合边界
 * 自动创建，含义是「agent 动手之前/之后的世界长什么样」。`git log` 里看不到
 * 未跟踪文件的 CAS 内容（`node_modules` 之外的临时产物、用户被 .gitignore 忽略的
 * 草稿），而回滚恰恰需要它们 —— 清单存在 `checkpoint_untracked` 里（见
 * `internal/api/project_checkpoints.go`）。
 *
 * **预览与回滚是两条端点**：预览（`POST /v1/checkpoints/{id}/diff`）**只读**，
 * 在引擎侧用临时索引/临时 CAS 算差异，工作区一个字节都不动。它回答的问题与
 * 「改动」页签不同：那边是「当前工作区 vs HEAD」，这边是「当前 vs 某个还原点」，
 * 两者口径不同，不能混着展示。
 */
import { api } from './index'

/** `pre_turn` = 回合开始前，`post_turn` = 回合正常结束后。 */
export type CheckpointKind = 'pre_turn' | 'post_turn' | string

/** `ok` = 完整写出；其它值说明这次快照本身就没写全，不能拿来回滚。 */
export type CheckpointState = 'ok' | string

/**
 * 规模统计：时间线头部显示「当前快照多大 / 近 30 天平均多大」。
 *
 * `sample_count === 0` 时平均值没有意义（会显示 0），前端据此显示"暂无数据"。
 */
export interface CheckpointStats {
  /** 统计窗口内的成功检查点数 */
  sample_count: number
  avg_file_count: number
  avg_byte_size: number
  window_days: number
  /** 当前工作区快照（仅预览响应里有） */
  current_files?: number
  current_bytes?: number
  /** 未跟踪 CAS 的规模 */
  store_files?: number
  store_bytes?: number
}

/**
 * 回滚差异预览。**全部是"会做什么"，不是"做了什么"** —— 这条端点绝不动文件。
 */
export interface CheckpointDiffPreview {
  /** 内容会被改回快照版本 */
  restored: string[]
  /** 快照里有、工作区没有，回滚会新建 */
  added: string[]
  /** 当前有、目标没有。**默认不删**（与 `allow_delete: false` 同口径） */
  removed: string[]
  /** 本会出现在 `removed`、但命中保护名单（密钥/噪声）而永不删除 */
  protected_removed: string[]
  /** 目标里是 gitlink 等无法恢复的内容 */
  unsupported: string[]
  /**
   * 目标里有、但位于 sparse-checkout cone 之外 —— 回滚会**跳过**。
   * 写进去也会被 `git sparse-checkout reapply` 删掉，所以预览如实剔除。
   */
  sparse_skipped: string[]
  /**
   * `true` = 这个点的未跟踪清单读不到，预览**只覆盖 git 跟踪的文件**。
   * 必须显示：否则"预览里没有差异"会被理解成"回滚不会动任何东西"。
   */
  untracked_omitted: boolean
  stats: CheckpointStats
}

/** 回收结果（`dry_run` 时 `deleted`/`freed_bytes` 是计划值）。 */
export interface CheckpointGcResult {
  scanned: number
  referenced: number
  deleted: number
  freed_bytes: number
  dry_run: boolean
  expired: number
  orphan: number
  kept_young: number
  store_files: number
  store_bytes: number
  refs: number
  commits: number
  tree_paths: number
  dangling_refs: string[]
  planned: string[]
  retention_days: number
  /**
   * **服务端签发**的计划摘要（H73）。
   *
   * dry-run 时由网关按计划内容算出并下发；执行阶段必须原样回传，网关会重算比对，
   * 不一致直接 409。老网关不返回该字段 ⇒ 前端回退到本地摘要，但那种情况下
   * 执行请求也会被新网关以 400（缺摘要）拒绝 —— 两侧必须同版本。
   */
  plan_digest?: string
  stats: CheckpointStats
}

/** 时间线 + 规模统计。两者一起返回，省一次往返。 */
export interface CheckpointListResult {
  checkpoints: ProjectCheckpoint[]
  lanes: CheckpointLane[]
  transitions: CheckpointTransition[]
  stats: CheckpointStats | null
  /** 是否还有更早的节点（游标分页） */
  has_more: boolean
  /** 下一页游标；`has_more` 为 false 时为空串 */
  next_cursor: string
}

/** 分支车道：一条分支线（detached 用 detached_sha 区分）。 */
export interface CheckpointLane {
  id: string
  repo_key: string
  branch_name: string
  detached_sha: string
  node_count: number
  last_node_at: string
}

/** 车道之间的转移：受控 branch_switch 或外部 detected_switch。 */
export interface CheckpointTransition {
  id: string
  from_node_id: string
  to_node_id: string
  kind: 'branch_switch' | 'detected_switch' | string
  from_branch: string
  to_branch: string
  from_head: string
  to_head: string
  detected_by: 'tool' | 'external' | string
  created_at: string
}

export interface ProjectCheckpoint {
  id: string
  /** 会话内递增序号，时间线排序依据（倒序 = 最新在前） */
  seq: number
  kind: CheckpointKind
  state: CheckpointState
  /** 用户或系统给这个点起的名字；空串表示没起 */
  label: string
  commit_sha: string
  ref_name: string
  /** 快照创建时工作区所在分支；detached / 非 git / 旧数据为空串 */
  branch_name: string
  /** 建点时的后端：git | plain（普通目录影子仓库）；旧数据为空 */
  backend?: string
  /** 建点时的 HEAD；detached HEAD 时用它代替分支名展示 */
  head_sha?: string
  /** 分支车道与段：时间线按 lane 分泳道 */
  lane_id?: string
  segment_id?: number
  trigger?: string
  parent_node_id?: string
  branch_from?: string
  head_before?: string
  head_after?: string
  branch_changed?: boolean
  exactness?: string
  session_id?: string
  file_count: number
  /** 因为体积/密钥被跳过的文件数。非 0 意味着这个点还原得**不完整** */
  skipped_count: number
  byte_size: number
  /** 非空说明这个点创建失败过，值是可读的错误码（git / io / unknown） */
  error_code?: string
  /** 失败原因的可读描述（`state != 'ok'` 时非空）。只有错误码时用户仍不知道为什么 */
  error_msg?: string
  /** 非空 = 这个点曾被回滚到过，界面据此标记 */
  applied_at?: string
  created_at: string
}

export interface RestoreResult {
  ok: boolean
  /** 内容被覆盖回快照版本的文件 */
  written: string[]
  /** 快照里有、工作区没有，因此被新建出来的文件 */
  added: string[]
  deleted: string[]
  pruned_dirs: string[]
  /** 逐个文件的失败原因。**非空时 ok 为 false**，界面必须列出来 */
  failed: Array<{ path: string; error: string }>
  /**
   * 快照之后新增、但本次**没有删**的文件。
   * `allow_delete: false` 时这就是全部「当前有、目标没有」的路径 ——
   * 必须显示，否则用户会以为工作区已经完全回到那一刻了。
   */
  skipped_removed: string[]
  /** 命中保护名单（.env / 密钥类）而没有删除的文件 */
  protected_removed: string[]
  unsupported: string[]
  /** 目标里有、但位于 sparse-checkout cone 之外而没有写回的路径 */
  sparse_skipped?: string[]
  /**
   * 元数据写回失败的路径（ACL / ADS / 硬链接 / mtime）。
   *
   * 文件**内容**已经恢复成功，但文件系统属性没能恢复 —— 例如目标卷不支持 ACL、
   * 硬链接跨卷、mtime 被权限拒绝。不逐条列出来，用户会以为"回滚完成"等于
   * "和那一刻完全一样"。老网关不返回该字段，缺省按空处理。
   */
  metadata_failed?: Array<{ path: string; error: string }>
  /** 快照里记录的空目录（git 不跟踪），回滚时已重建 */
  metadata_dirs?: string[]
  /** 项目未信任、因此未执行的自定义 filter driver */
  filters_neutralized?: string[]
  /** 本机缺失、通过 `git lfs fetch` 懒加载后恢复的路径 */
  lfs_fetched?: string[]
  /**
   * 回滚前有暂存改动、且被本次回滚覆盖的路径。
   * 回滚不更新 `.git/index`，直接提交会提交回滚前的旧内容 —— 界面必须警告。
   */
  index_stale?: string[]
  /** 整点回滚前自动创建的还原点（用于设备回写失败时撤回镜像） */
  pre_restore?: {
    session_id: string
    seq: number
    kind: string
    repo_key: string
    commit_sha: string
  } | null
}

function str(v: unknown): string {
  return typeof v === 'string' ? v : ''
}

function num(v: unknown): number {
  return typeof v === 'number' && Number.isFinite(v) ? v : 0
}

function strList(v: unknown): string[] {
  return Array.isArray(v) ? v.filter((x): x is string => typeof x === 'string') : []
}

function normalizeCheckpoint(raw: unknown): ProjectCheckpoint | null {
  const c = (raw ?? {}) as Record<string, unknown>
  const id = str(c.id)
  if (!id) return null
  return {
    id,
    seq: num(c.seq),
    kind: str(c.kind) || 'pre_turn',
    state: str(c.state) || 'ok',
    label: str(c.label),
    commit_sha: str(c.commit_sha),
    ref_name: str(c.ref_name),
    branch_name: str(c.branch_name),
    backend: str(c.backend) || undefined,
    head_sha: str(c.head_sha) || undefined,
    lane_id: str(c.lane_id) || undefined,
    segment_id: num(c.segment_id),
    trigger: str(c.trigger) || undefined,
    parent_node_id: str(c.parent_node_id) || undefined,
    branch_from: str(c.branch_from) || undefined,
    head_before: str(c.head_before) || undefined,
    head_after: str(c.head_after) || undefined,
    branch_changed: !!c.branch_changed,
    exactness: str(c.exactness) || undefined,
    session_id: str(c.session_id) || undefined,
    file_count: num(c.file_count),
    skipped_count: num(c.skipped_count),
    byte_size: num(c.byte_size),
    error_code: str(c.error_code) || undefined,
    error_msg: str(c.error_msg) || undefined,
    applied_at: str(c.applied_at) || undefined,
    created_at: str(c.created_at),
  }
}

function normalizeStats(raw: unknown): CheckpointStats | null {
  if (!raw || typeof raw !== 'object') return null
  const s = raw as Record<string, unknown>
  // 全部字段都可能缺失（老网关没有 stats）；缺了就按 0 处理，但不返回 null ——
  // 返回 null 会让界面以为"没有统计数据"，而真相只是这个字段还没上线。
  return {
    sample_count: num(s.sample_count),
    avg_file_count: num(s.avg_file_count),
    avg_byte_size: num(s.avg_byte_size),
    window_days: num(s.window_days) || 30,
    current_files: num(s.current_files),
    current_bytes: num(s.current_bytes),
    store_files: num(s.store_files),
    store_bytes: num(s.store_bytes),
  }
}

/**
 * 读项目的时间线。`sessionId` 非空时只看这一个会话的点。
 *
 * 没有还原点不是错误 —— 返回空数组。项目刚建、或者还没跑过回合，都属于正常。
 */
export async function listProjectCheckpoints(
  projectId: string,
  options: { sessionId?: string; limit?: number; cursor?: string } = {},
): Promise<CheckpointListResult> {
  // 游标分页：`cursor` 原样回传服务端上一次给的 `next_cursor`。
  const params = new URLSearchParams()
  if (options.sessionId) params.set('session_id', options.sessionId)
  if (options.limit && options.limit > 0) params.set('limit', String(options.limit))
  if (options.cursor) params.set('cursor', options.cursor)
  const query = params.toString() ? `?${params.toString()}` : ''
  const { data } = await api.get(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/checkpoints${query}`,
  )
  const payload = data?.data ?? {}
  const list: unknown[] = Array.isArray(payload.checkpoints) ? payload.checkpoints : []
  const laneList: unknown[] = Array.isArray(payload.lanes) ? payload.lanes : []
  const transitionList: unknown[] = Array.isArray(payload.transitions) ? payload.transitions : []
  return {
    checkpoints: list
      .map(normalizeCheckpoint)
      .filter((c): c is ProjectCheckpoint => c !== null),
    lanes: laneList.map((raw) => {
      const l = (raw ?? {}) as Record<string, unknown>
      return {
        id: str(l.id),
        repo_key: str(l.repo_key),
        branch_name: str(l.branch_name),
        detached_sha: str(l.detached_sha),
        node_count: num(l.node_count),
        last_node_at: str(l.last_node_at),
      }
    }).filter((l) => l.id),
    transitions: transitionList.map((raw) => {
      const t = (raw ?? {}) as Record<string, unknown>
      return {
        id: str(t.id),
        from_node_id: str(t.from_node_id),
        to_node_id: str(t.to_node_id),
        kind: str(t.kind),
        from_branch: str(t.from_branch),
        to_branch: str(t.to_branch),
        from_head: str(t.from_head),
        to_head: str(t.to_head),
        detected_by: str(t.detected_by),
        created_at: str(t.created_at),
      }
    }).filter((t) => t.id),
    stats: normalizeStats(payload.stats),
    has_more: payload.has_more === true,
    next_cursor: str(payload.next_cursor),
  }
}

/** 检查点健康状态：已跟踪文件命中内置黑名单时阻止建点。 */
export interface CheckpointHealth {
  tracked_blacklisted: string[]
  count: number
  can_checkpoint: boolean
}

export async function getCheckpointHealth(projectId: string): Promise<CheckpointHealth> {
  const { data } = await api.get(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/checkpoint-health`,
  )
  const p = data?.data ?? {}
  const list = Array.isArray(p.tracked_blacklisted)
    ? p.tracked_blacklisted.filter((x: unknown): x is string => typeof x === 'string')
    : []
  return {
    tracked_blacklisted: list,
    count: Number(p.count ?? list.length) || 0,
    can_checkpoint: p.can_checkpoint !== false,
  }
}

/**
 * 项目级检查点偏好。
 *
 * - `index_mode`：回滚后暂存区怎么办。`ask`（默认）= 每次询问；
 *   选 stage/reset 后前端会在回滚完成时自动执行。
 * - `trust_filters`：是否信任仓库自定义 filter driver。默认只信任 LFS；
 *   打开意味着回滚时会执行 `.git/config` 里的 smudge/process 命令。
 */
export interface CheckpointSettings {
  index_mode: 'ask' | 'stage' | 'reset'
  trust_filters: boolean
  extra_blacklist: string[]
  metadata_tier: number
}

function normalizeIndexMode(v: unknown): CheckpointSettings['index_mode'] {
  return v === 'stage' || v === 'reset' ? v : 'ask'
}

function normalizeSettings(raw: unknown): CheckpointSettings {
  const p = (raw ?? {}) as Record<string, unknown>
  return {
    index_mode: normalizeIndexMode(p.index_mode),
    trust_filters: p.trust_filters === true,
    extra_blacklist: strList(p.extra_blacklist),
    metadata_tier: num(p.metadata_tier) || 1,
  }
}

export async function getCheckpointSettings(projectId: string): Promise<CheckpointSettings> {
  const { data } = await api.get(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/checkpoint-settings`,
  )
  return normalizeSettings(data?.data)
}

export async function saveCheckpointSettings(
  projectId: string,
  settings: CheckpointSettings,
): Promise<CheckpointSettings> {
  const { data } = await api.put(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/checkpoint-settings`,
    {
      index_mode: settings.index_mode,
      trust_filters: settings.trust_filters,
      extra_blacklist: settings.extra_blacklist,
      metadata_tier: settings.metadata_tier,
    },
  )
  return normalizeSettings(data?.data)
}

/**
 * 预览"回到这个还原点"会动哪些文件。**只读**：引擎用临时索引/临时 CAS 取快照。
 *
 * 失败（点不存在 / 不是你的 / 工作区已移走）会抛错，由调用方就地显示 ——
 * 预览失败不该静默变成"没有差异"。
 */
export async function previewCheckpointDiff(
  checkpointId: string,
): Promise<CheckpointDiffPreview> {
  const { data } = await api.post(
    `/v1/checkpoints/${encodeURIComponent(checkpointId)}/diff`,
    {},
    // 大仓库的当前快照可能超过全局 30s；预览是只读的，放宽不会掩盖写入问题。
    { timeout: 5 * 60 * 1000 },
  )
  const p = data?.data ?? {}
  return {
    restored: strList(p.restored),
    added: strList(p.added),
    removed: strList(p.removed),
    protected_removed: strList(p.protected_removed),
    unsupported: strList(p.unsupported),
    sparse_skipped: strList(p.sparse_skipped),
    // 缺省按 true 处理：看不到这个字段时**不能**声称"未跟踪部分也预览到了"。
    untracked_omitted: p.untracked_omitted === undefined ? true : !!p.untracked_omitted,
    stats: normalizeStats(p.stats) ?? {
      sample_count: 0, avg_file_count: 0, avg_byte_size: 0, window_days: 30,
    },
  }
}

/**
 * 回收未跟踪 CAS 里"没人引用且已过保留期"的分片（平台 owner）。
 *
 * `dryRun` 默认 **true**：先看计划再决定。网关侧同样把缺省的 `dry_run` 当 true。
 */
export async function runCheckpointGc(options: {
  retentionDays?: number
  dryRun?: boolean
  workspaceId?: string
  /**
   * 预览（dry-run）时算出的计划摘要，执行阶段原样回传。
   *
   * 网关据此校验「要执行的计划」与「用户看过的计划/目标」一致（PRD H73）：
   * 破坏性操作不能按当前 UI 状态重新选目标。老网关会忽略这个字段。
   */
  planDigest?: string
} = {}): Promise<CheckpointGcResult> {
  const body: Record<string, unknown> = {}
  if (options.retentionDays !== undefined) body.retention_days = options.retentionDays
  if (options.dryRun !== undefined) body.dry_run = options.dryRun
  if (options.workspaceId) body.workspace_id = options.workspaceId
  if (options.planDigest) body.plan_digest = options.planDigest
  const { data } = await api.post('/v1/admin/checkpoints/gc', body)
  const p = data?.data ?? {}
  return {
    scanned: num(p.scanned),
    referenced: num(p.referenced),
    deleted: num(p.deleted),
    freed_bytes: num(p.freed_bytes),
    dry_run: p.dry_run === undefined ? true : !!p.dry_run,
    expired: num(p.expired),
    orphan: num(p.orphan),
    kept_young: num(p.kept_young),
    store_files: num(p.store_files),
    store_bytes: num(p.store_bytes),
    refs: num(p.refs),
    commits: num(p.commits),
    tree_paths: num(p.tree_paths),
    dangling_refs: strList(p.dangling_refs),
    planned: strList(p.planned),
    retention_days: num(p.retention_days) || 30,
    plan_digest: typeof p.plan_digest === 'string' ? p.plan_digest : undefined,
    stats: normalizeStats(p.stats) ?? {
      sample_count: 0, avg_file_count: 0, avg_byte_size: 0, window_days: 30,
    },
  }
}

/**
 * 把一个还原点重新应用到项目工作区。
 *
 * `allowDelete` 默认 **false**，与后端一致：「回滚」在用户心里的默认含义是
 * 「把改过的文件改回去」，不是「删掉我之后新建的文件」。不删的路径会在
 * `skipped_removed` 里如实返回，让用户带着知情再决定要不要开这个开关。
 */
export interface CheckpointPreflight {
  checkpoint_id: string
  checkpoint_branch: string
  checkpoint_head: string
  current_branch: string
  current_head: string
  clean: boolean
  same_lane: boolean
  branch_exists: boolean
  action_required: 'none' | 'switch' | 'stash' | 'unsupported' | string
}

/** 跨分支回滚前置检查：目标/当前分支、工作区是否干净、是否需要 stash/switch。 */
export async function preflightCheckpoint(checkpointId: string): Promise<CheckpointPreflight> {
  const { data } = await api.post(
    `/v1/checkpoints/${encodeURIComponent(checkpointId)}/preflight`,
    {},
  )
  const p = data?.data ?? {}
  return {
    checkpoint_id: str(p.checkpoint_id),
    checkpoint_branch: str(p.checkpoint_branch),
    checkpoint_head: str(p.checkpoint_head),
    current_branch: str(p.current_branch),
    current_head: str(p.current_head),
    clean: p.clean !== false,
    same_lane: !!p.same_lane,
    branch_exists: !!p.branch_exists,
    action_required: str(p.action_required) || 'none',
  }
}

export async function restoreCheckpoint(
  checkpointId: string,
  options: {
    allowDelete?: boolean
    paths?: string[]
    force?: boolean
    mode?: 'direct' | 'switch' | 'force'
    stashDirty?: boolean
  } = {},
): Promise<RestoreResult> {
  const body: Record<string, unknown> = {}
  if (options.allowDelete !== undefined) body.allow_delete = options.allowDelete
  if (options.paths !== undefined) body.paths = options.paths
  // 跨分支回滚需要显式 force（网关默认 409 checkpoint_branch_mismatch）：
  // 这是二次确认之后才传的字段，不是页面的默认行为。
  if (options.force === true) body.force = true
  if (options.mode) body.mode = options.mode
  if (options.stashDirty === true) body.stash_dirty = true
  const { data } = await api.post(
    `/v1/checkpoints/${encodeURIComponent(checkpointId)}/restore`,
    body,
    // 全局 30s 会把"正在写大工作区"的回滚判成失败，而网关/引擎还在继续写。
    // 与网关的 30 分钟上限对齐。
    { timeout: 30 * 60 * 1000 },
  )
  const p = data?.data ?? {}
  const rawFailed: unknown[] = Array.isArray(p.failed) ? p.failed : []
  const rawMetaFailed: unknown[] = Array.isArray(p.metadata_failed) ? p.metadata_failed : []
  return {
    ok: !!p.ok,
    written: strList(p.written),
    added: strList(p.added),
    deleted: strList(p.deleted),
    pruned_dirs: strList(p.pruned_dirs),
    failed: rawFailed
      .map((f: unknown) => {
        const o = (f ?? {}) as Record<string, unknown>
        const path = str(o.path)
        return path ? { path, error: str(o.error) } : null
      })
      .filter((f): f is { path: string; error: string } => f !== null),
    skipped_removed: strList(p.skipped_removed),
    protected_removed: strList(p.protected_removed),
    unsupported: strList(p.unsupported),
    sparse_skipped: strList(p.sparse_skipped),
    metadata_failed: rawMetaFailed
      .map((f: unknown) => {
        const o = (f ?? {}) as Record<string, unknown>
        const path = str(o.path)
        return path ? { path, error: str(o.error) } : null
      })
      .filter((f): f is { path: string; error: string } => f !== null),
    metadata_dirs: strList(p.metadata_dirs),
    filters_neutralized: strList(p.filters_neutralized),
    lfs_fetched: strList(p.lfs_fetched),
    index_stale: strList(p.index_stale),
    pre_restore: (p.pre_restore ?? null) as RestoreResult['pre_restore'],
  }
}

/**
 * 回滚后的暂存区修正结果。
 *
 * `patch_text` 是**改动前**的旧暂存补丁（可 `git apply --cached` 装回）；
 * 超过服务端上限时 `patch_truncated=true` 且不下发内容。
 */
export interface CheckpointIndexResult {
  ok: boolean
  mode: 'stage' | 'reset'
  done: string[]
  failed: Array<{ path: string; error: string }>
  patch_bytes: number
  patch_truncated: boolean
  patch_text: string
  /** 服务端留存的补丁摘要；内联内容超限时用它下载 */
  patch_sha: string
}

/**
 * 把回滚后"过期"的暂存区同步到工作区（`stage`）或退回 HEAD（`reset`）。
 *
 * `paths` 通常是 `RestoreResult.index_stale`：只有这些路径的暂存内容与工作区
 * 不一致。改索引前服务端会先导出旧暂存补丁。
 */
export async function applyCheckpointIndex(
  checkpointId: string,
  mode: 'stage' | 'reset',
  paths: string[],
): Promise<CheckpointIndexResult> {
  const { data } = await api.post(
    `/v1/checkpoints/${encodeURIComponent(checkpointId)}/index`,
    { mode, paths },
    { timeout: 5 * 60 * 1000 },
  )
  const p = data?.data ?? {}
  const rawFailed: unknown[] = Array.isArray(p.failed) ? p.failed : []
  return {
    ok: !!p.ok,
    mode: p.mode === 'reset' ? 'reset' : 'stage',
    done: strList(p.done),
    failed: rawFailed
      .map((f: unknown) => {
        const o = (f ?? {}) as Record<string, unknown>
        const path = str(o.path)
        return path ? { path, error: str(o.error) } : null
      })
      .filter((f): f is { path: string; error: string } => f !== null),
    patch_bytes: num(p.patch_bytes),
    patch_truncated: !!p.patch_truncated,
    patch_text: str(p.patch_text),
    patch_sha: str(p.patch_sha),
  }
}

/**
 * 取回改索引前导出的暂存补丁（服务端留存，按保留期回收）。
 *
 * 内联内容超过 2 MB 时接口只返回 `patch_sha`，前端必须走这条路径下载。
 */
export async function downloadCheckpointIndexPatch(
  checkpointId: string,
  sha: string,
): Promise<string> {
  const { data } = await api.get(
    `/v1/checkpoints/${encodeURIComponent(checkpointId)}/index-patch/${encodeURIComponent(sha)}`,
  )
  return str(data?.data?.text)
}
