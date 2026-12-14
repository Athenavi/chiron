/**
 * 项目改动文件的数据面（只读 Git 视图 + N5 索引写操作）。
 *
 * **为什么由后端跑 git**：渲染层既拿不到项目根，也不该执行外部进程 —— 详见
 * `internal/api/project_git.go` 文件头。
 *
 * **写操作只开放 stage/unstage（N5 P1）**：两者都不改工作区内容，误点可以反向撤销；
 * commit/discard/分支在后续阶段，且必须带二次确认。
 */
import { api } from './index'

/** 单字母状态：M 改 / A 新增 / D 删除 / R 重命名 / C 复制 / ? 未跟踪 / U 冲突 */
export type ProjectChangeStatus = 'M' | 'A' | 'D' | 'R' | 'C' | '?' | 'U' | string

export interface ProjectChange {
  path: string
  /** 仅重命名/复制时非空（porcelain 的 R/C 条目带原路径） */
  old_path?: string
  status: ProjectChangeStatus
  /** 索引里有这个文件的改动 */
  staged: boolean
  /** 工作区与索引不同 */
  unstaged: boolean
  /**
   * 行数统计。**缺省 ≠ 0**：二进制文件、重命名简写、未跟踪文件都没有统计，
   * 界面必须据此"什么都不打印"，而不是显示 +0 -0。
   */
  insertions?: number
  deletions?: number
}

export interface ProjectChanges {
  /** false = 这里没有版本控制（正常状态，不是错误） */
  repo: boolean
  /** true = 机器上没有装 git。与"没有改动"分开提示 */
  git_missing?: boolean
  branch?: string
  head?: string
  changes: ProjectChange[]
  /** 条目触到后端上限被截断。界面必须说出来 */
  truncated: boolean
}

function normalizeChange(raw: unknown): ProjectChange | null {
  const c = (raw ?? {}) as Partial<ProjectChange>
  if (typeof c.path !== 'string' || c.path === '') return null
  return {
    path: c.path,
    old_path: typeof c.old_path === 'string' && c.old_path ? c.old_path : undefined,
    status: typeof c.status === 'string' && c.status ? c.status : 'M',
    staged: !!c.staged,
    unstaged: !!c.unstaged,
    insertions: typeof c.insertions === 'number' ? c.insertions : undefined,
    deletions: typeof c.deletions === 'number' ? c.deletions : undefined,
  }
}

/** 读取项目内的改动文件。没有版本控制时返回 `repo: false`，不抛错。 */
export async function listProjectChanges(projectId: string): Promise<ProjectChanges> {
  const { data } = await api.get(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/changes`,
  )
  return normalizeChanges(data?.data)
}

function normalizeChanges(payload: unknown): ProjectChanges {
  const p = (payload ?? {}) as Partial<ProjectChanges>
  const list: unknown[] = Array.isArray(p.changes) ? p.changes : []
  return {
    repo: !!p.repo,
    git_missing: !!p.git_missing,
    branch: typeof p.branch === 'string' ? p.branch : undefined,
    head: typeof p.head === 'string' ? p.head : undefined,
    changes: list.map(normalizeChange).filter((c): c is ProjectChange => c !== null),
    truncated: !!p.truncated,
  }
}

/** 暂存路径（N5 P1）。`all=true` 时暂存当前全部改动。 */
export async function stageProjectPaths(
  projectId: string,
  body: { paths?: string[]; all?: boolean },
): Promise<ProjectChanges> {
  const { data } = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/git/stage`,
    body.all ? { all: true } : { paths: body.paths || [] },
  )
  return normalizeChanges(data?.data)
}

/** 取消暂存（N5 P1）。工作区内容不动。 */
export async function unstageProjectPaths(
  projectId: string,
  body: { paths?: string[]; all?: boolean },
): Promise<ProjectChanges> {
  const { data } = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/git/unstage`,
    body.all ? { all: true } : { paths: body.paths || [] },
  )
  return normalizeChanges(data?.data)
}

export interface GitCommitResult {
  /** 短 sha（7 位）。空串 = 后端没回（按失败处理前已抛错） */
  sha: string
  changes: ProjectChanges
}

/** 提交已暂存内容（N5 P2）。不传路径：只提交 index，不做隐式 add。 */
export async function commitProjectGit(
  projectId: string,
  message: string,
): Promise<GitCommitResult> {
  const { data } = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/git/commit`,
    { message },
  )
  return {
    sha: typeof data?.data?.commit_sha === 'string' ? data.data.commit_sha : '',
    changes: normalizeChanges(data?.data?.changes),
  }
}

export interface GeneratedCommitMessage {
  subject: string
  body: string
  model?: string
  files: string[]
}

/**
 * 根据**已暂存** diff 生成提交信息（只读，不自动提交）。
 *
 * 后端自己跑 `git diff --cached`，前端不传 diff —— 避免把未暂存内容混进来，
 * 也避免大请求体与密钥明文经过浏览器。
 */
export async function generateCommitMessage(
  projectId: string,
  body: { model?: string } = {},
): Promise<GeneratedCommitMessage> {
  const { data } = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/git/commit-message`,
    body,
  )
  const p = data?.data ?? {}
  return {
    subject: typeof p.subject === 'string' ? p.subject : '',
    body: typeof p.body === 'string' ? p.body : '',
    model: typeof p.model === 'string' ? p.model : undefined,
    files: Array.isArray(p.files) ? p.files.filter((x: unknown): x is string => typeof x === 'string') : [],
  }
}

/**
 * 丢弃未暂存的已跟踪改动（N5 P3）。
 *
 * 后端会先 `stash push --keep-index` 留一份可找回的副本，再回退工作区；
 * 未跟踪文件不在范围内（没有基线可回退）。
 */
export async function discardProjectPaths(
  projectId: string,
  paths: string[],
): Promise<ProjectChanges> {
  const { data } = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/git/discard`,
    { paths },
  )
  return normalizeChanges(data?.data)
}

export interface GitBranches {
  branches: string[]
  /** 空串 = detached HEAD */
  current: string
}

function normalizeBranches(payload: unknown): GitBranches {
  const p = (payload ?? {}) as Partial<GitBranches>
  const list = Array.isArray(p.branches)
    ? p.branches.filter((b): b is string => typeof b === 'string' && b !== '')
    : []
  return { branches: list, current: typeof p.current === 'string' ? p.current : '' }
}

/** 本地分支列表（N5 P3）。 */
export async function listProjectBranches(projectId: string): Promise<GitBranches> {
  const { data } = await api.get(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/git/branches`,
  )
  return normalizeBranches(data?.data)
}

/** 创建或切换分支（N5 P3）。切换要求工作区干净，否则后端返回 git_dirty。 */
export async function projectBranchAction(
  projectId: string,
  body: { action: 'create' | 'switch'; name: string; from?: string },
): Promise<GitBranches> {
  const { data } = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/git/branch`,
    body,
  )
  return normalizeBranches(data?.data)
}

/** 单个文件的统一 diff（只读）。 */
export interface ProjectDiff {
  repo: boolean
  git_missing?: boolean
  path: string
  /**
   * 未跟踪文件没有可对照的基线：后端不返回 diff，界面改为打开文件预览。
   * 不要在这里合成"+ 每一行"的假 diff —— 行号与基线都会是假的。
   */
  untracked: boolean
  binary: boolean
  truncated: boolean
  diff: string
}

/** 读取单个文件相对 HEAD 的 diff；`path` 必须是相对项目根的 POSIX 路径。 */
export async function readProjectDiff(projectId: string, path: string): Promise<ProjectDiff> {
  const { data } = await api.get(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/diff`,
    { params: { path } },
  )
  return normalizeDiff(data?.data ?? {}, path)
}

/** F5：一条提交（只读展示）。 */
export interface ProjectCommit {
  sha: string
  short: string
  subject: string
  author: string
  date: string
}

export interface ProjectLog {
  repo: boolean
  git_missing?: boolean
  branch?: string
  upstream?: string
  ahead: number
  behind: number
  commits: ProjectCommit[]
}

/**
 * 单一时间线：提交与还原点按时间交错。
 *
 * 合并在网关做（两侧时间基准不同：`%aI` 带时区偏移、checkpoint 是 timestamptz，
 * 前端直接比字符串会把跨时区顺序排错）。这里只描述结果形状。
 */
export interface TimelineCheckpointRef {
  id: string
  seq: number
  kind: string
  state: string
  label?: string
  branch_name?: string
  head_sha?: string
  session_id?: string
  file_count?: number
  error_code?: string
  error_msg?: string
  applied_at?: string
  created_at: string
}

export interface ProjectTimelineEntry {
  kind: 'commit' | 'checkpoint'
  /** UTC RFC3339；已由网关归一。 */
  at: string
  commit?: ProjectCommit
  checkpoint?: TimelineCheckpointRef
}

export interface ProjectTimeline {
  entries: ProjectTimelineEntry[]
  repo: boolean
  git_missing?: boolean
  commit_count: number
  checkpoint_count: number
}

/** 读单一时间线（只读窗口：最近 100 提交 + 100 还原点）。 */
export async function getProjectTimeline(projectId: string): Promise<ProjectTimeline> {
  const { data } = await api.get(`/v1/session-map/projects/${encodeURIComponent(projectId)}/timeline`)
  const payload = (data?.data ?? {}) as Partial<ProjectTimeline>
  const entries = Array.isArray(payload.entries) ? payload.entries : []
  return {
    entries: entries.filter(e => e && (e.kind === 'commit' || e.kind === 'checkpoint')),
    repo: !!payload.repo,
    git_missing: !!payload.git_missing,
    commit_count: Number(payload.commit_count ?? 0),
    checkpoint_count: Number(payload.checkpoint_count ?? 0),
  }
}

function normalizeDiff(payload: Record<string, unknown>, path: string): ProjectDiff {
  return {
    repo: !!payload.repo,
    git_missing: !!payload.git_missing,
    path: typeof payload.path === 'string' && payload.path ? payload.path : path,
    untracked: !!payload.untracked,
    binary: !!payload.binary,
    truncated: !!payload.truncated,
    diff: typeof payload.diff === 'string' ? payload.diff : '',
  }
}

/** 最近提交 + 分支领先/落后（只读）。 */
export async function readProjectLog(projectId: string, limit = 30): Promise<ProjectLog> {
  const { data } = await api.get(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/git-log`,
    { params: { limit } },
  )
  const payload: Record<string, unknown> = data?.data ?? {}
  const rows = Array.isArray(payload.commits) ? payload.commits : []
  return {
    repo: !!payload.repo,
    git_missing: !!payload.git_missing,
    branch: typeof payload.branch === 'string' ? payload.branch : undefined,
    upstream: typeof payload.upstream === 'string' ? payload.upstream : undefined,
    ahead: typeof payload.ahead === 'number' ? payload.ahead : 0,
    behind: typeof payload.behind === 'number' ? payload.behind : 0,
    commits: rows.map((raw) => {
      const c = (raw ?? {}) as Partial<ProjectCommit>
      return {
        sha: typeof c.sha === 'string' ? c.sha : '',
        short: typeof c.short === 'string' ? c.short : '',
        subject: typeof c.subject === 'string' ? c.subject : '',
        author: typeof c.author === 'string' ? c.author : '',
        date: typeof c.date === 'string' ? c.date : '',
      }
    }).filter(c => c.sha !== ''),
  }
}

/** 某次提交的 diff（只读）。 */
export async function readCommitDiff(projectId: string, sha: string): Promise<ProjectDiff> {
  const { data } = await api.get(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/commit`,
    { params: { sha } },
  )
  return normalizeDiff(data?.data ?? {}, sha)
}

// ── N8：远端 / push / PR ──

export interface ProjectGitRemote {
  name: string
  url: string
  host: string
  scheme: string
  /** remote URL 里带了 userinfo（可能含密码）；push 会拒绝，需先清理 git config */
  embedded_credentials: boolean
}

/** 列出项目 remote。host/scheme 由后端从 `git remote get-url --push` 解析。 */
export async function listProjectGitRemotes(projectId: string): Promise<ProjectGitRemote[]> {
  const { data } = await api.get(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/git/remotes`,
  )
  const list = data?.data?.remotes
  if (!Array.isArray(list)) return []
  return list.map((raw: unknown) => {
    const r = (raw ?? {}) as Partial<ProjectGitRemote>
    return {
      name: typeof r.name === 'string' ? r.name : '',
      url: typeof r.url === 'string' ? r.url : '',
      host: typeof r.host === 'string' ? r.host : '',
      scheme: typeof r.scheme === 'string' ? r.scheme : '',
      embedded_credentials: !!r.embedded_credentials,
    }
  }).filter(r => r.name !== '')
}

export interface PushResult {
  ok: boolean
  remote: string
  branch: string
  upstream_set: boolean
  summary: string
  credential_id: string
}

/** 受控 push：只推当前分支，无 force；凭据只传 id。 */
export async function pushProjectGit(
  projectId: string,
  body: { remote?: string; credential_id: string },
): Promise<PushResult> {
  const { data } = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/git/push`,
    body,
  )
  const p = data?.data ?? {}
  return {
    ok: !!p.ok,
    remote: typeof p.remote === 'string' ? p.remote : '',
    branch: typeof p.branch === 'string' ? p.branch : '',
    upstream_set: !!p.upstream_set,
    summary: typeof p.summary === 'string' ? p.summary : '',
    credential_id: typeof p.credential_id === 'string' ? p.credential_id : '',
  }
}

export interface PullRequestView {
  created: boolean
  provider: string
  compare_url: string
  pr_url?: string
  number?: number
  state?: string
  base: string
  head: string
  title: string
  body: string
  reason?: string
  project_id: string
  remote: string
}

function normalizePullRequest(raw: unknown): PullRequestView {
  const p = (raw ?? {}) as Record<string, unknown>
  return {
    created: !!p.created,
    provider: typeof p.provider === 'string' ? p.provider : '',
    compare_url: typeof p.compare_url === 'string' ? p.compare_url : '',
    pr_url: typeof p.pr_url === 'string' && p.pr_url ? p.pr_url : undefined,
    number: typeof p.number === 'number' ? p.number : undefined,
    state: typeof p.state === 'string' ? p.state : undefined,
    base: typeof p.base === 'string' ? p.base : '',
    head: typeof p.head === 'string' ? p.head : '',
    title: typeof p.title === 'string' ? p.title : '',
    body: typeof p.body === 'string' ? p.body : '',
    reason: typeof p.reason === 'string' && p.reason ? p.reason : undefined,
    project_id: typeof p.project_id === 'string' ? p.project_id : '',
    remote: typeof p.remote === 'string' ? p.remote : '',
  }
}

/** 读取已回填的 PR，或生成 compare URL + 草稿。 */
export async function getProjectPullRequest(
  projectId: string,
  params: { remote?: string; branch?: string; base?: string } = {},
): Promise<PullRequestView> {
  const { data } = await api.get(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/git/pr`,
    { params },
  )
  return normalizePullRequest(data?.data)
}

/** 创建 PR（HTTPS Token）或返回 compare URL（SSH / provider 不支持）。 */
export async function createProjectPullRequest(
  projectId: string,
  body: {
    remote?: string
    base?: string
    title?: string
    body?: string
    credential_id?: string
  },
): Promise<PullRequestView> {
  const { data } = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/git/pr`,
    body,
  )
  return normalizePullRequest(data?.data)
}

export interface PullRequestStatus {
  number: number
  provider: string
  state: string
  checks_state: string
  merged: boolean
  url: string
}

/** 刷新已回填 PR 的状态；凭据仍只传 id，状态由托管方 API 返回。 */
export async function refreshProjectPullRequest(
  projectId: string,
  body: { credential_id: string; remote?: string },
): Promise<PullRequestStatus> {
  const { data } = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/git/pr/status`,
    body,
  )
  const p = data?.data ?? {}
  return {
    number: typeof p.number === 'number' ? p.number : 0,
    provider: typeof p.provider === 'string' ? p.provider : '',
    state: typeof p.state === 'string' ? p.state : '',
    checks_state: typeof p.checks_state === 'string' ? p.checks_state : '',
    merged: !!p.merged,
    url: typeof p.url === 'string' ? p.url : '',
  }
}
