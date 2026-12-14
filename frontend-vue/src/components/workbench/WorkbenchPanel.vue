<script setup lang="ts">
/**
 * 工作台：当前项目目录的文件树 + 只读预览。
 *
 * 三个"必须说清楚"的设计点：
 *
 * 1. **只读**。写入只由 agent 的文件工具完成（理由见 `internal/api/project_files.go`
 *    文件头：两个写入口 = 两套权限判断 + 两套并发保护，早晚有一条绕过审计）。
 *    界面上用一条常驻横幅说明，而不是让用户点进去才发现改不了 —— 那是幽灵行为。
 *
 * 2. **懒加载**。展开哪一层才请求哪一层。大仓库一次性拉整棵树是秒级开销，而用户
 *    多数时候只是想确认"那个文件在不在"。
 *
 * 3. **二进制不是错误**。图片/PDF 走 blob objectURL 预览，其它二进制文件明确说
 *    "无法预览"并给出路径，让用户能用系统程序打开，而不是转圈或报错。
 */
import { copyTextOrThrow } from '../../utils/clipboard'
import { computed, nextTick, onBeforeUnmount, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import {
  searchProjectContent,
  type ProjectContentHit,
  isImagePath,
  isPdfPath,
  listProjectFiles,
  projectFileObjectURL,
  readProjectFile,
  type ProjectFileEntry,
} from '../../api/projectFiles'
// 复用消息区那套高亮（懒加载 highlight.js + 行号 + 跨行 span 闭合）。
// 不另写一份：同一仓里两套高亮必然在语言映射与转义上漂移。
import { highlightCodeBlocks } from '../chat/codeHighlighter'
import { langOf, truncatePreview } from './previewCode'
import WorkbenchActionBar from './WorkbenchActionBar.vue'
import DeliveryDialog from './DeliveryDialog.vue'
import {
  listProjectChanges,
  commitProjectGit,
  discardProjectPaths,
  generateCommitMessage,
  listProjectBranches,
  projectBranchAction,
  readCommitDiff,
  readProjectDiff,
  readProjectLog,
  stageProjectPaths,
  unstageProjectPaths,
  listProjectGitRemotes,
  pushProjectGit,
  getProjectPullRequest,
  createProjectPullRequest,
  refreshProjectPullRequest,
  type ProjectChange,
  type ProjectChanges,
  type ProjectCommit,
  type ProjectDiff,
  type ProjectLog,
  type ProjectGitRemote,
  type PullRequestView,
} from '../../api/projectChanges'
import { listAvailableGitCredentials, type GitCredential } from '../../api/gitCredentials'
import { getShadowStatus } from '../../api'
// 还原点时间线独立成组件：回滚是写磁盘的操作，自带确认与结果展开，
// 塞进这个已经千余行的面板只会让两边都难改。
import CheckpointTimeline from './CheckpointTimeline.vue'
// 合并视图独立成组件：它只读、也不碰回滚逻辑，塞进这个面板会让两边都难改。
import ProjectTimeline from './ProjectTimeline.vue'
import ShadowPopover from './ShadowPopover.vue'
import ProjectIsolationMenu from './ProjectIsolationMenu.vue'
// 检查点设置的项目级入口：与「还原点」页签内的折叠块共用同一份 API。
import CheckpointSettingsMenu from './CheckpointSettingsMenu.vue'
import { pathKey, projectRelative } from './paths'
import { describeApiError } from '../../utils/apiError'
import { notify } from '../../utils/notify'
import { Modal } from 'ant-design-vue'
import { desktopHost } from '../../stores/device'
import { useAuthStore } from '../../stores/auth'
import { revealRequest, WORKBENCH_WIDTH_KEY } from './useWorkbench'
import { clampDockWidth, CHAT_DOCK_MIN_WIDTH, CHAT_DOCK_MAX_RATIO } from '../chat/chatLayout'
import { createKeyedGuard } from '../../utils/staleGuard'

const { t: tr } = useI18n()

// 「回收未引用缓存」入口只对管理员显示。**这只是可见性**：真正的权限在
// `POST /v1/admin/checkpoints/gc`（平台 owner 写权限），前端藏按钮挡不住请求。
const auth = useAuthStore()
const canAdmin = computed(() => auth.isAdmin)

const props = withDefaults(
  defineProps<{
    /** 当前会话所属项目；空串 = 没有项目文件可看 */
    projectId?: string
    /** 项目名（头部展示，让用户确认"我看的是哪个项目"） */
    projectName?: string
    /**
     * 反查会话归属**失败**的原因（空串 = 没失败）。
     *
     * 与 `projectId` 为空是两件事：空 id 是"这会话确实没归入项目"（正常状态），
     * 而查询失败是故障。若把后者也渲染成「未归入任何项目」，用户刚拖进项目的
     * 会话就会显示成没归入 —— 自相矛盾且没有线索。
     */
    projectError?: string
    /** 分栏手柄贴哪条边：由父布局的 `is-swapped` 决定 */
    handleSide?: 'left' | 'right'
    /**
     * 本次会话里 agent 写过的文件路径（原始写法，未归一化）。
     *
     * 用于给改动列表加一条"agent 改过"的标注：git 看不到被 .gitignore 忽略的文件，
     * 也看不到"改了又改回去"的文件，而用户仍然想知道它碰过哪里。
     */
    agentWrittenPaths?: string[]
    /** 本回合 agent 写过的路径（F4：回合级审阅） */
    turnWrittenPaths?: string[]
    /**
     * 本回合的验证结论（N6）。只用于在 diff 头部提示"改动是否验证过"，
     * 不改变任何写路径。`null`/缺省 = 未知，不显示徽标。
     */
    verification?: { status: string; command?: string; exitCode?: number | null } | null
  }>(),
  // `handleSide` 兜底 'right'：默认布局下工作台在**最左**，与主会话相邻的是它的
  // 右边缘，手柄就该贴右边。兜底反了的话，只要调用方漏传，手柄会跑到窗口外缘，
  // 用户就再也拖不动这一栏了。
  { projectId: '', projectName: '', handleSide: 'right', agentWrittenPaths: () => [], turnWrittenPaths: () => [], verification: null },
)

interface ReviewItem {
  path: string
  comment: string
  lines: string[]
}

const emit = defineEmits<{
  (e: 'close'): void
  /** 把文件交给对话（父组件转成附件）；`path` 是相对项目根的 POSIX 路径 */
  (e: 'reference', payload: { path: string; name: string }): void
  /**
   * 审阅意见（N2）：把选中的 diff 行 + 用户意见交给父组件，由它拼成一条会话消息
   * 并发给 Agent。面板**不直接发消息** —— 它拿不到 sendMessage 与当前会话。
   * 一次可带多条（跨文件攒批），顺序 = 加入托盘的顺序。
   */
  (e: 'fix-request', payload: { items: ReviewItem[] }): void
  /**
   * 重新反查会话归属。
   *
   * 归属查询失败时面板只能显示错误，**重试必须由父组件执行** —— 项目归属是
   * ChatView 的状态（`activeProject`），面板拿不到会话 id，自己重试也无处可写。
   */
  (e: 'retry-project'): void
}>()

// ── 分栏宽度（与 SessionPreviewPane 同一套交互约定） ──
const MIN_WIDTH = Math.max(300, CHAT_DOCK_MIN_WIDTH)
/** 上限由 `chatLayout` 统一约束：单栏比例 + 主区最小宽度 */
const MAX_RATIO = CHAT_DOCK_MAX_RATIO
const DEAD_ZONE_PX = 4

const paneRef = ref<HTMLElement | null>(null)
const paneWidth = ref<number | null>(readStoredWidth())
const resizing = ref(false)

function readStoredWidth(): number | null {
  try {
    const raw = localStorage.getItem(WORKBENCH_WIDTH_KEY)
    if (!raw) return null
    const n = Number.parseInt(raw, 10)
    return Number.isFinite(n) && n > 0 ? n : null
  } catch {
    return null
  }
}

function persistWidth() {
  try {
    if (paneWidth.value) localStorage.setItem(WORKBENCH_WIDTH_KEY, String(paneWidth.value))
    else localStorage.removeItem(WORKBENCH_WIDTH_KEY)
  } catch {
    /* 存不下就只在本次运行内生效 */
  }
}

function clampWidth(next: number): number {
  return clampDockWidth({
    next,
    pane: paneRef.value,
    minWidth: MIN_WIDTH,
    maxRatio: MAX_RATIO,
  })
}

let pressing = false
let startX = 0
let startWidth = 0

function onResizeStart(e: PointerEvent) {
  const el = paneRef.value
  if (!el) return
  pressing = true
  resizing.value = false
  startX = e.clientX
  startWidth = el.getBoundingClientRect().width
  ;(e.currentTarget as HTMLElement).setPointerCapture?.(e.pointerId)
}

function onResizeMove(e: PointerEvent) {
  if (!pressing) return
  const dx = e.clientX - startX
  if (!resizing.value) {
    // 死区：轻点手柄或手抖不该被当成拖拽，更不该写进本地记忆
    if (Math.abs(dx) < DEAD_ZONE_PX) return
    resizing.value = true
    window.addEventListener('keydown', onResizeEscape, true)
  }
  // 手柄在左（面板在右）时向右拖是变窄
  const signed = props.handleSide === 'left' ? -dx : dx
  paneWidth.value = clampWidth(startWidth + signed)
}

function onResizeEnd(e: PointerEvent) {
  pressing = false
  ;(e.currentTarget as HTMLElement).releasePointerCapture?.(e.pointerId)
  if (!resizing.value) return
  resizing.value = false
  window.removeEventListener('keydown', onResizeEscape, true)
  persistWidth()
}

function onResizeEscape(e: KeyboardEvent) {
  if (e.key !== 'Escape' || !resizing.value) return
  resizing.value = false
  pressing = false
  paneWidth.value = readStoredWidth()
  window.removeEventListener('keydown', onResizeEscape, true)
}

function onResizeKey(e: KeyboardEvent) {
  if (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight') return
  e.preventDefault()
  const base = paneWidth.value ?? paneRef.value?.getBoundingClientRect().width ?? MIN_WIDTH
  const step = props.handleSide === 'left' ? -16 : 16
  const next = clampWidth(base + (e.key === 'ArrowLeft' ? -step : step))
  paneWidth.value = next
  persistWidth()
}

function resetWidth() {
  paneWidth.value = null
  persistWidth()
}

const paneStyle = computed(() =>
  paneWidth.value ? { width: `${paneWidth.value}px`, flex: '0 0 auto' } : {},
)
onBeforeUnmount(() => window.removeEventListener('keydown', onResizeEscape, true))

// ── 文件树（扁平化渲染：避免递归组件，键盘遍历也更直接） ──
const rootPath = ref('')
const childrenOf = ref<Record<string, ProjectFileEntry[]>>({})
const expanded = ref<Set<string>>(new Set())
const loadingDirs = ref<Set<string>>(new Set())
const treeError = ref('')
/**
 * 树的代次：每次 `reload()` 自增。
 *
 * 为什么需要它：`loadDir` 是异步的，而 `reload()` 会把 `childrenOf` 清空后重新拉根。
 * 用户切项目时，上一个项目那几个正在飞的请求回来得晚，直接写进 `childrenOf` 就会
 * 让新项目的树里混着旧项目的文件 —— 而且树看着不为空，用户不会想到去刷新。
 * 更糟的是 `loadingDirs` 也得跟着清，否则新的 `loadDir('')` 会被
 * `loadingDirs.has('')` 直接挡掉，新项目永远停在"加载中"。
 */
let treeGeneration = 0
/**
 * 被截断的目录集合。
 *
 * 必须是**按目录**记录而不是一个布尔量：同一个仓库里，根目录可能 20 条全显示，
 * 而 `node_modules` 的某一层触到上限。用一个布尔量的话，用户在根目录也会看到
 * "条目过多"的提示 —— 那是一句与眼前内容矛盾的假话（也清不掉）。
 */
const truncatedDirs = ref<Set<string>>(new Set())
const showHidden = ref(false)
/**
 * 文件树是否读**影子**内容（B4）。
 *
 * 默认关：影子里的改动还没进真实项目，默认读影子会让用户以为项目已经被改了。
 * 开关一定要与真实项目视图**明显区分**（`shadowView` 驱动徽标），否则两套内容
 * 混在一起比"看不到影子"更糟。
 */
const showShadow = ref(false)
/** 当前这份树/预览是否真的来自影子（后端回吐，不是开关状态的拷贝）。 */
const shadowView = ref(false)
/** 影子是否可用：只有就绪的影子里才有"另一套内容"可看。 */
const shadowAvailable = ref(false)

/** 可见行 = 从根开始，按展开状态深度优先展开的结果 */
interface Row {
  entry: ProjectFileEntry
  depth: number
}
const rows = computed<Row[]>(() => {
  const out: Row[] = []
  const walk = (prefix: string, depth: number) => {
    for (const entry of childrenOf.value[prefix] ?? []) {
      out.push({ entry, depth })
      if (entry.type === 'dir' && expanded.value.has(entry.path)) walk(entry.path, depth + 1)
    }
  }
  walk('', 0)
  return out
})

/** 只有**当前真正看得到的**那一层被截断时，才把提示说出来 */
const truncatedVisible = computed(() => {
  if (truncatedDirs.value.has('')) return true
  return rows.value.some(
    r => r.entry.type === 'dir' && expanded.value.has(r.entry.path) && truncatedDirs.value.has(r.entry.path),
  )
})

/** 当前在预览区打开的文件（`null` = 只显示文件树） */
const selected = ref<ProjectFileEntry | null>(null)

// ── 改动页签（只读 Git 视图） ──
//
// 数据源是**两条**：git 给工作区的真实状态（含用户在编辑器里改的），会话记录给
// "agent 碰过哪些文件"。后者补的正是 git 的盲点 —— 被 .gitignore 忽略的写入，
// 以及"改了又改回去"（git 看是干净的，但用户仍想知道它动过这里）。
//
// 这里**没有**暂存 / 丢弃 / 提交：它们都会写用户的仓库，其中"丢弃"真的会回退
// 工作区。只读视图不提供需要撤销设计的按钮。
const activeTab = ref<'files' | 'changes' | 'artifacts' | 'timeline'>('files')
/**
 * 时间线页签内的分段：
 *   - merged：提交 + 还原点按时间交错的只读总览（默认，回答"过去发生了什么"）；
 *   - checkpoints：还原点的完整能力（预览 / 回滚 / 暂存区处理）；
 *   - history：提交列表（分支、领先落后、单提交 diff）。
 *
 * 默认落在 merged 而不是原来的"还原点"：合并视图才是这个页签的名字所承诺的东西；
 * 两个旧分段保留是因为它们各自带**独有的写操作与分页**，合并视图不复制它们。
 */
type TimelineView = 'merged' | 'checkpoints' | 'history'
const timelineView = ref<TimelineView>('merged')
/** 合并视图的句柄：回滚成功后要它重拉（applied_at 变了）。 */
const projectTimelineRef = ref<InstanceType<typeof ProjectTimeline> | null>(null)
type TabKey = 'files' | 'changes' | 'artifacts' | 'timeline'
const changesLoading = ref(false)
const changesError = ref('')
const changesData = ref<ProjectChanges | null>(null)

/** agent 写过的路径 → 相对项目根、可比较的键。落在项目外的直接丢弃。 */
const agentKeys = computed<Set<string>>(() => {
  const out = new Set<string>()
  for (const raw of props.agentWrittenPaths ?? []) {
    const { rel, inside } = projectRelative(raw, rootPath.value)
    if (inside && rel) out.add(pathKey(rel))
  }
  return out
})

/** 改动列表的一行：git 的条目，加上只在会话里出现过的那几个。 */
interface ChangeRow {
  path: string
  oldPath?: string
  status: string
  insertions?: number
  deletions?: number
  agentTouched: boolean
  /** git 没有记录，只凭 agent 的写入记录出现 */
  agentOnly: boolean
  /** 索引里有这个文件的改动（N5 P1：暂存勾选） */
  staged: boolean
  /** 工作区与索引不同 */
  unstaged: boolean
}

const changeRows = computed<ChangeRow[]>(() => {
  const agent = agentKeys.value
  const rows: ChangeRow[] = []
  const seen = new Set<string>()

  for (const c of changesData.value?.changes ?? []) {
    const key = pathKey(c.path)
    seen.add(key)
    rows.push({
      path: c.path,
      oldPath: c.old_path,
      status: c.status,
      insertions: c.insertions,
      deletions: c.deletions,
      agentTouched: agent.has(key),
      agentOnly: false,
      staged: c.staged,
      unstaged: c.unstaged,
    })
  }

  // 合并：agent 写过、但 git 一个字都没看见的路径。它们不是"零改动"，而是
  // "git 不管这块"（被忽略 / 改了又还原），所以单独标出来而不是混进状态字母里。
  for (const raw of props.agentWrittenPaths ?? []) {
    const { rel, inside } = projectRelative(raw, rootPath.value)
    if (!inside || !rel) continue
    const key = pathKey(rel)
    if (seen.has(key)) continue
    seen.add(key)
    rows.push({
      path: rel,
      status: '',
      agentTouched: true,
      agentOnly: true,
      staged: false,
      unstaged: false,
    })
  }
  return rows
})

/** 页签上的角标：只有真的读到 git 数据时才显示，避免"改动 0"这种噪音 */
const changeCount = computed(() => {
  const data = changesData.value
  if (!data?.repo) return 0
  return changeRows.value.filter(r => !r.agentOnly).length
})

/** 本回合改动的行：路径来自实时工具事件，状态尽量复用 git 列表里那一行。 */
const turnRows = computed<ChangeRow[]>(() => {
  const gitRows = new Map(changeRows.value.map(r => [pathKey(r.path), r]))
  const out: ChangeRow[] = []
  const seen = new Set<string>()
  for (const raw of props.turnWrittenPaths ?? []) {
    const { rel, inside } = projectRelative(raw, rootPath.value)
    if (!inside || !rel) continue
    const key = pathKey(rel)
    if (seen.has(key)) continue
    seen.add(key)
    const matched = gitRows.get(key)
    out.push({
      path: rel,
      status: matched?.status || '',
      insertions: matched?.insertions,
      deletions: matched?.deletions,
      agentTouched: true,
      agentOnly: matched?.agentOnly ?? false,
      staged: matched?.staged ?? false,
      unstaged: matched?.unstaged ?? false,
    })
  }
  return out
})

/**
 * 产物页签：本次会话里 agent 写过的文件（`agentWrittenPaths`），本回合的排前面。
 *
 * 与「改动」页签的分工：那一页回答"仓库现在有什么没提交"，依赖 git；这一页回答
 * "这次会话 agent 交付了哪些文件"，**不依赖 git** —— 被 .gitignore 忽略的、还没
 * 被 git 看见的产物同样要列出来。项目根未知时无法把绝对路径映射成可读相对路径，
 * 这里直接不列（不猜），由父级把用户引到项目文件。
 */
const artifactRows = computed<ChangeRow[]>(() => {
  const out: ChangeRow[] = []
  const seen = new Set<string>()
  for (const raw of [...(props.turnWrittenPaths ?? []), ...(props.agentWrittenPaths ?? [])]) {
    const { rel, inside } = projectRelative(raw, rootPath.value)
    if (!inside || !rel) continue
    const key = pathKey(rel)
    if (seen.has(key)) continue
    seen.add(key)
    out.push({
      path: rel,
      status: '',
      agentTouched: true,
      agentOnly: true,
      staged: false,
      unstaged: false,
    })
  }
  return out.sort((a, b) => a.path.localeCompare(b.path))
})

/**
 * 点产物：就地预览，**不切页签**。
 *
 * 复用文件页签那套 `revealPath` → `selectFile` 管线（读取 / 截断 / 高亮 / 二进制
 * 分流都在那里），产物页只负责"列出 agent 交付了什么"。切到文件页签会把用户从
 * 产物清单里踢走，反而多一步找回来。
 */
async function openArtifact(row: ChangeRow) {
  await revealPath(row.path)
}

// H60：改动列表与文件预览都按 (project, path) 取。切项目后旧响应回来会把
// **上一个项目**的内容显示在当前项目里 —— 复制路径、编辑保存都会落错仓库。
const changesGuard = createKeyedGuard(() => String(props.projectId || ''))
const previewGuard = createKeyedGuard(
  () => `${props.projectId || ''}\u0000${String(selected.value?.path || '')}`,
)

async function loadChanges() {
  if (!props.projectId || changesLoading.value) return
  const ticket = changesGuard.ticket(String(props.projectId || ''))
  changesLoading.value = true
  changesError.value = ''
  try {
    const fetched = await listProjectChanges(props.projectId)
    if (!changesGuard.isValid(ticket)) return
    changesData.value = fetched
  } catch (e) {
    // 错误留在页签里就地显示：用户正看着这块，弹到角落等于没说
    changesError.value = describeApiError(e)
  } finally {
    if (changesGuard.isValid(ticket)) changesLoading.value = false
  }
}

// ── N5 P1：staged / unstaged ──────────────────────────────────────────────
// 只做索引操作，不改工作区。两个按钮都不会"丢东西"：暂存可撤销，取消暂存也不会
// 动文件内容 —— 所以这里不需要二次确认（commit/discard 才需要）。
const indexBusy = ref(false)
/** 后端每次写操作都返回最新 status：直接替换，避免再发一次 GET 引起闪烁。 */
function applyChanges(next: ProjectChanges): void {
  changesData.value = next
  changesError.value = ''
}

async function toggleStage(row: ChangeRow): Promise<void> {
  if (!props.projectId || row.agentOnly || indexBusy.value) return
  indexBusy.value = true
  try {
    const next = row.staged
      ? await unstageProjectPaths(props.projectId, { paths: [row.path] })
      : await stageProjectPaths(props.projectId, { paths: [row.path] })
    applyChanges(next)
  } catch (e) {
    notify.error(describeApiError(e))
  } finally {
    indexBusy.value = false
  }
}

async function stageAllChanges(stage: boolean): Promise<void> {
  if (!props.projectId || indexBusy.value) return
  indexBusy.value = true
  try {
    const next = stage
      ? await stageProjectPaths(props.projectId, { all: true })
      : await unstageProjectPaths(props.projectId, { all: true })
    applyChanges(next)
  } catch (e) {
    notify.error(describeApiError(e))
  } finally {
    indexBusy.value = false
  }
}

/** 已暂存数量：头部按钮据此决定是否可用（没有可暂存的就不显示按钮）。 */
const stagedCount = computed(() => changeRows.value.filter(r => !r.agentOnly && r.staged).length)
const stageableCount = computed(() => changeRows.value.filter(r => !r.agentOnly).length)

// ── N5 P2：commit ────────────────────────────────────────────────────────
const commitMessage = ref('')
const commitBusy = ref(false)
const commitMessageBusy = ref(false)

/**
 * 生成提交信息草稿（只回填，不提交）。
 *
 * 输入框已有内容时先确认覆盖：用户手写的说明可能比模型生成的好，
 * 生成按钮不该无提示地覆盖它。
 */
async function generateCommitMessageDraft() {
  if (!props.projectId || commitMessageBusy.value || !stagedCount.value) return
  const run = async () => {
    commitMessageBusy.value = true
    try {
      const generated = await generateCommitMessage(props.projectId as string)
      const text = [generated.subject, generated.body].filter((x) => x && x.trim()).join('\n\n')
      if (!text) {
        notify.warning(tr('chat.workbench_commit_message_empty'))
        return
      }
      commitMessage.value = text
      notify.success(tr('chat.workbench_commit_message_generated'))
    } catch (e) {
      notify.error(describeApiError(e))
    } finally {
      commitMessageBusy.value = false
    }
  }
  if (commitMessage.value.trim()) {
    Modal.confirm({
      title: tr('chat.workbench_commit_message_overwrite_title'),
      content: tr('chat.workbench_commit_message_overwrite_body'),
      okText: tr('common.confirm'),
      cancelText: tr('common.cancel'),
      onOk: () => { void run() },
    })
    return
  }
  await run()
}

/**
 * 提交信息的首行长度（git 惯例 subject ≤ 72）。
 *
 * 只提示不拦截：超长 subject 不会让提交失效，但 `git log --oneline` 会截断，
 * 而用户在提交之后基本不会回头改 —— 所以提示必须出现在**按下提交之前**。
 */
const commitSubjectLength = computed(() => {
  const firstLine = commitMessage.value.split('\n', 1)[0] ?? ''
  return firstLine.length
})
const commitSubjectTooLong = computed(() => commitSubjectLength.value > 72)
// ── N8：交付（push / PR）──
//
// 凭据只传 id；密钥永远不会出现在渲染层。远端与分支都由后端从仓库读取。
const deliveryRemotes = ref<ProjectGitRemote[]>([])
const deliveryRemote = ref('')
const deliveryCredentials = ref<GitCredential[]>([])
const deliveryCredentialId = ref('')
const deliveryBusy = ref(false)
const deliveryError = ref('')
const deliveryPR = ref<PullRequestView | null>(null)
const deliveryPRBase = ref('')
const deliveryPRTitle = ref('')
const deliveryPRBody = ref('')
const deliveryPRStatus = ref('')
const deliveryPRChecks = ref('')

const selectedRemote = computed(() => deliveryRemotes.value.find(r => r.name === deliveryRemote.value) || null)

// 推送入口不再只藏在「时间线 → 提交」里：改动页签（用户刚 commit 的地方）也给它
// 一个按钮，点开同一个轻量弹窗。这里复用现有 delivery* 状态，不复制一套推送逻辑。
const pushModalOpen = ref(false)
async function openPushDialog() {
  if (!props.projectId) return
  pushModalOpen.value = true
  if (!deliveryRemotes.value.length) await loadDelivery()
}

async function loadDelivery() {
  if (!props.projectId) return
  deliveryError.value = ''
  try {
    const remotes = await listProjectGitRemotes(props.projectId)
    deliveryRemotes.value = remotes.filter(r => r.scheme === 'https' || r.scheme === 'ssh')
    if (!deliveryRemotes.value.some(r => r.name === deliveryRemote.value)) {
      deliveryRemote.value = deliveryRemotes.value[0]?.name || ''
    }
    await loadDeliveryCredentials()
    await loadDeliveryPR()
  } catch (e) {
    deliveryError.value = describeApiError(e)
  }
}

async function loadDeliveryCredentials() {
  if (!props.projectId) return
  const host = selectedRemote.value?.host || undefined
  deliveryCredentials.value = await listAvailableGitCredentials({ project_id: props.projectId, host })
  if (!deliveryCredentials.value.some(c => c.id === deliveryCredentialId.value)) {
    deliveryCredentialId.value = deliveryCredentials.value[0]?.id || ''
  }
}

async function loadDeliveryPR() {
  if (!props.projectId || !deliveryRemote.value) return
  try {
    const pr = await getProjectPullRequest(props.projectId, { remote: deliveryRemote.value })
    deliveryPR.value = pr
    deliveryPRBase.value = pr.base
    deliveryPRTitle.value = pr.title
    deliveryPRBody.value = pr.body
  } catch {
    // PR 草稿是增强：远端不可读时不影响 push
  }
}

async function onDeliveryRemoteChange() {
  try {
    await loadDeliveryCredentials()
    await loadDeliveryPR()
  } catch (e) {
    deliveryError.value = describeApiError(e)
  }
}

async function pushCurrentBranch() {
  if (!props.projectId || !deliveryCredentialId.value || deliveryBusy.value) return
  deliveryBusy.value = true
  deliveryError.value = ''
  try {
    const result = await pushProjectGit(props.projectId, {
      remote: deliveryRemote.value,
      credential_id: deliveryCredentialId.value,
    })
    notify.success(tr('chat.workbench_delivery_pushed', { branch: result.branch || '—' }))
    pushModalOpen.value = false
    await loadHistory()
    await loadChanges()
    await loadDeliveryPR()
  } catch (e) {
    deliveryError.value = describeApiError(e)
  } finally {
    deliveryBusy.value = false
  }
}

async function submitPullRequest() {
  if (!props.projectId || deliveryBusy.value) return
  deliveryBusy.value = true
  deliveryError.value = ''
  try {
    const pr = await createProjectPullRequest(props.projectId, {
      remote: deliveryRemote.value,
      base: deliveryPRBase.value,
      title: deliveryPRTitle.value,
      body: deliveryPRBody.value,
      credential_id: deliveryCredentialId.value || undefined,
    })
    deliveryPR.value = pr
    deliveryPRStatus.value = pr.state || ''
    deliveryPRChecks.value = ''
    if (pr.created) notify.success(tr('chat.workbench_delivery_pr_created'))
  } catch (e) {
    deliveryError.value = describeApiError(e)
  } finally {
    deliveryBusy.value = false
  }
}

async function refreshPRStatus() {
  if (!props.projectId || !deliveryCredentialId.value || deliveryBusy.value) return
  deliveryBusy.value = true
  deliveryError.value = ''
  try {
    const status = await refreshProjectPullRequest(props.projectId, {
      credential_id: deliveryCredentialId.value,
      remote: deliveryRemote.value,
    })
    deliveryPRStatus.value = status.state
    deliveryPRChecks.value = status.checks_state
    if (deliveryPR.value) {
      deliveryPR.value = { ...deliveryPR.value, state: status.state, pr_url: status.url || deliveryPR.value.pr_url }
    }
    await loadDeliveryPR()
  } catch (e) {
    deliveryError.value = describeApiError(e)
  } finally {
    deliveryBusy.value = false
  }
}

async function copyPRLink() {
  const link = deliveryPR.value?.pr_url || deliveryPR.value?.compare_url || ''
  if (!link) return
  try {
    await copyTextOrThrow(link)
    notify.success(tr('chat.workbench_delivery_copied'))
  } catch (e) {
    notify.error((e as Error)?.message || String(e))
  }
}


/**
 * 提交已暂存内容。
 *
 * 只提交 index：没勾选的文件不会进历史。失败时消息保留在输入框里 —— 用户不该
 * 因为一次 409（还有回合在跑）就重打一遍提交说明。
 */
async function commitStagedChanges(): Promise<void> {
  const message = commitMessage.value.trim()
  if (!props.projectId || commitBusy.value || !stagedCount.value) return
  if (!message) {
    notify.info(tr('chat.workbench_commit_message_required'))
    return
  }
  commitBusy.value = true
  try {
    const result = await commitProjectGit(props.projectId, message)
    applyChanges(result.changes)
    commitMessage.value = ''
    notify.success(tr('chat.workbench_commit_done', { sha: result.sha || '—' }))
    // 当前打开的文件若已被提交，diff 会变成空：重拉一次让用户看到真实结果。
    if (diffRow.value) await loadDiff(diffRow.value)
  } catch (e) {
    notify.error(describeApiError(e))
  } finally {
    commitBusy.value = false
  }
}

// ── N5 P3：discard / 分支 ────────────────────────────────────────────────
const discardBusy = ref(false)

/** 只有"未暂存的已跟踪改动"能丢弃：未跟踪文件没有基线，删掉不可恢复。 */
function canDiscardRow(row: ChangeRow | null): boolean {
  return !!row && !row.agentOnly && row.unstaged && row.status !== '?'
}

async function discardCurrentDiff(): Promise<void> {
  const row = diffRow.value
  if (!props.projectId || !row || discardBusy.value || !canDiscardRow(row)) return
  Modal.confirm({
    title: tr('chat.workbench_discard_title'),
    content: tr('chat.workbench_discard_body', { path: row.path }),
    okText: tr('chat.workbench_discard_action'),
    okType: 'danger',
    cancelText: tr('common.cancel'),
    onOk: async () => {
      discardBusy.value = true
      try {
        const next = await discardProjectPaths(props.projectId as string, [row.path])
        applyChanges(next)
        notify.success(tr('chat.workbench_discard_done'))
        // 工作区已回退：diff 可能变空，重拉一次让用户看到真实结果。
        if (diffRow.value) await loadDiff(diffRow.value)
      } catch (e) {
        notify.error(describeApiError(e))
      } finally {
        discardBusy.value = false
      }
    },
  })
}

const branchList = ref<string[]>([])
const branchCurrent = ref('')
const branchesLoading = ref(false)
const branchBusy = ref(false)
const newBranchName = ref('')

async function loadBranches(): Promise<void> {
  if (!props.projectId || branchesLoading.value) return
  branchesLoading.value = true
  try {
    const result = await listProjectBranches(props.projectId)
    branchList.value = result.branches
    branchCurrent.value = result.current
  } catch (e) {
    // 分支栏是历史页的增强信息：失败时保留已有列表，错误由 select 的 title 提示。
    notify.error(describeApiError(e))
  } finally {
    branchesLoading.value = false
  }
}

async function switchBranch(event: Event): Promise<void> {
  const select = event.target as HTMLSelectElement
  const name = select.value
  if (!props.projectId || !name || name === branchCurrent.value || branchBusy.value) return
  branchBusy.value = true
  try {
    const result = await projectBranchAction(props.projectId, { action: 'switch', name })
    branchList.value = result.branches
    branchCurrent.value = result.current
    notify.success(tr('chat.workbench_branch_switched', { name: result.current || name }))
    await loadHistory()
    await loadChanges()
  } catch (e) {
    notify.error(describeApiError(e))
    select.value = branchCurrent.value
  } finally {
    branchBusy.value = false
  }
}

async function createBranch(): Promise<void> {
  const name = newBranchName.value.trim()
  if (!props.projectId || !name || branchBusy.value) return
  branchBusy.value = true
  try {
    const result = await projectBranchAction(props.projectId, { action: 'create', name })
    branchList.value = result.branches
    newBranchName.value = ''
    notify.success(tr('chat.workbench_branch_created', { name }))
  } catch (e) {
    notify.error(describeApiError(e))
  } finally {
    branchBusy.value = false
  }
}

/**
 * 打开一条改动。
 *
 * 有 git 记录的条目直接显示 diff（删除的文件也能看：它的 diff 就是整份删除）。
 * `agentOnly` 条目 git 里根本看不到（被忽略 / 改了又还原），没有可对照的基线，
 * 在面板里说明原因并把用户引到文件预览 —— 不要伪造一份 diff。
 */
async function openChange(row: ChangeRow) {
  await loadDiff(row)
}

// ── 单文件 diff ──
const diffRow = ref<ChangeRow | null>(null)
const diffData = ref<ProjectDiff | null>(null)
const diffLoading = ref(false)
const diffError = ref('')
const diffGuard = createKeyedGuard(
  () => `${props.projectId || ''}\u0000${diffRow.value?.path || ''}`,
)

/** 按行分类：只有增/删/hunk 头/元信息四类，够用且不依赖 diff 语法库。 */
interface DiffLine {
  text: string
  cls: '' | 'add' | 'del' | 'hunk' | 'meta'
}
function toDiffLines(text: string): DiffLine[] {
  if (!text) return []
  return text.split('\n').map((line) => {
    if (line.startsWith('@@')) return { text: line, cls: 'hunk' }
    if (
      line.startsWith('diff ')
      || line.startsWith('index ')
      || line.startsWith('--- ')
      || line.startsWith('+++ ')
      || line.startsWith('\\ No newline')
      || line.startsWith('old mode ')
      || line.startsWith('new mode ')
      || line.startsWith('similarity index ')
      || line.startsWith('rename ')
    ) {
      return { text: line, cls: 'meta' }
    }
    if (line.startsWith('+')) return { text: line, cls: 'add' }
    if (line.startsWith('-')) return { text: line, cls: 'del' }
    return { text: line, cls: '' }
  })
}

const diffLines = computed<DiffLine[]>(() => toDiffLines(diffData.value?.diff ?? ''))

/**
 * 审阅意见（N2）：用户在 diff 上选中的行。
 *
 * 用行下标而不是行内容：同一段文本在 diff 里可能出现多次，内容去重会把两处选择
 * 合并成一处。提交时再按次序取出文本，顺序与 diff 一致。
 */
const selectedDiffLines = ref<Set<number>>(new Set())
const diffCommentOpen = ref(false)
const diffCommentText = ref('')
/** Shift 连选的锚点（最近一次单击的行号）。 */
let diffSelectAnchor: number | null = null
/**
 * 本次审阅托盘（N2 v2）：跨文件攒意见，最后一次性发给 Agent。
 *
 * 只存在面板内存里：它是"发送前的一次草稿"，不是需要跨会话持久化的事实。
 * 刷新后丢掉是预期行为 —— 真正发出去的意见已经是会话消息。
 */
const reviewTray = ref<ReviewItem[]>([])

/** 元信息/hunk 头不可选：它们不是"代码行"，拿它们去让 Agent 修没有意义。 */
function diffLineSelectable(line: DiffLine | undefined): boolean {
  return !!line && line.cls !== 'meta' && line.cls !== 'hunk'
}

function toggleDiffLine(index: number, event?: MouseEvent | KeyboardEvent): void {
  if (!diffLineSelectable(diffLines.value[index])) return
  const next = new Set(selectedDiffLines.value)
  if (event?.shiftKey && diffSelectAnchor !== null) {
    // Shift 连选：锚点到当前行之间的**可选中**行全部加入（不切换已有选择）。
    const from = Math.min(diffSelectAnchor, index)
    const to = Math.max(diffSelectAnchor, index)
    for (let i = from; i <= to; i++) {
      if (diffLineSelectable(diffLines.value[i])) next.add(i)
    }
  } else if (next.has(index)) {
    next.delete(index)
  } else {
    next.add(index)
  }
  diffSelectAnchor = index
  selectedDiffLines.value = next
}

function clearDiffSelection(): void {
  selectedDiffLines.value = new Set()
  diffSelectAnchor = null
  diffCommentOpen.value = false
  diffCommentText.value = ''
}

const selectedDiffCount = computed(() => selectedDiffLines.value.size)

/** 意见进入托盘；**不立即发送** —— 用户通常会先看完多个文件。 */
function addDiffCommentToTray(): void {
  const row = diffRow.value
  const comment = diffCommentText.value.trim()
  if (!row || !comment || !selectedDiffCount.value) return
  // 上限与输入框同量级：一次审阅意见不该把整份 diff 塞进提示词。
  const lines = [...selectedDiffLines.value]
    .sort((a, b) => a - b)
    .slice(0, 40)
    .map(i => diffLines.value[i]?.text ?? '')
  reviewTray.value = [...reviewTray.value, { path: row.path, comment, lines }]
  clearDiffSelection()
}

function removeReviewItem(index: number): void {
  reviewTray.value = reviewTray.value.filter((_, i) => i !== index)
}

function clearReviewTray(): void {
  reviewTray.value = []
}

function sendReviewTray(): void {
  if (!reviewTray.value.length) return
  emit('fix-request', { items: reviewTray.value.slice() })
  reviewTray.value = []
}

/** 本回合验证结论的展示文案（N6 联动）。只提示事实，不阻止审阅/发送。 */
const verificationBadge = computed(() => {
  const v = props.verification
  if (!v) return null
  const command = String(v.command || '')
  if (v.status === 'passed') {
    return { tone: 'ok', text: tr('chat.workbench_verify_passed'), title: command }
  }
  if (v.status === 'failed') {
    const code = v.exitCode === null || v.exitCode === undefined ? '' : ` (exit ${v.exitCode})`
    return { tone: 'warn', text: tr('chat.workbench_verify_failed'), title: command + code }
  }
  if (v.status === 'unverified') {
    return { tone: 'warn', text: tr('chat.workbench_verify_unverified'), title: '' }
  }
  return null
})

async function loadDiff(row: ChangeRow) {
  diffRow.value = row
  diffData.value = null
  diffError.value = ''
  // 换文件/重拉后行号会变：旧选择必须作废，否则会把意见挂到无关的行上。
  clearDiffSelection()
  if (!props.projectId || row.agentOnly) return
  diffLoading.value = true
  const ticket = diffGuard.ticket(`${props.projectId}\u0000${row.path}`)
  try {
    const fetched = await readProjectDiff(props.projectId, row.path)
    if (!diffGuard.isValid(ticket)) return
    diffData.value = fetched
  } catch (e) {
    if (diffGuard.isValid(ticket)) diffError.value = describeApiError(e)
  } finally {
    if (diffGuard.isValid(ticket)) diffLoading.value = false
  }
}

// ── F5：提交历史 ──
const historyLoading = ref(false)
const historyError = ref('')
const historyData = ref<ProjectLog | null>(null)
const historyGuard = createKeyedGuard(() => String(props.projectId || ''))
const selectedCommit = ref<ProjectCommit | null>(null)
const commitDiff = ref<ProjectDiff | null>(null)
const commitDiffLoading = ref(false)
const commitDiffError = ref('')

const commitDiffLines = computed<DiffLine[]>(() => toDiffLines(commitDiff.value?.diff ?? ''))

async function loadHistory() {
  if (!props.projectId || historyLoading.value) return
  const ticket = historyGuard.ticket(String(props.projectId || ''))
  historyLoading.value = true
  historyError.value = ''
  try {
    const fetched = await readProjectLog(props.projectId)
    if (!historyGuard.isValid(ticket)) return
    historyData.value = fetched
    // 只在确实是 git 仓库时加载推送/PR 面板：非仓库没有 remote 可谈。
    if (fetched.repo) void loadDelivery()
  } catch (e) {
    historyError.value = describeApiError(e)
  } finally {
    if (historyGuard.isValid(ticket)) historyLoading.value = false
  }
}

async function openCommit(commit: ProjectCommit) {
  if (!props.projectId) return
  selectedCommit.value = commit
  commitDiff.value = null
  commitDiffError.value = ''
  commitDiffLoading.value = true
  try {
    const fetched = await readCommitDiff(props.projectId, commit.sha)
    commitDiff.value = fetched
  } catch (e) {
    commitDiffError.value = describeApiError(e)
  } finally {
    commitDiffLoading.value = false
  }
}

// ── F6：按内容搜索 ──
const contentQuery = ref('')
const contentHits = ref<ProjectContentHit[]>([])
const contentSearching = ref(false)
const contentError = ref('')
const contentUnsupported = ref(false)
const contentTruncated = ref(false)
const contentGuard = createKeyedGuard(() => String(props.projectId || ''))

async function runContentSearch() {
  const q = contentQuery.value.trim()
  contentError.value = ''
  contentHits.value = []
  contentUnsupported.value = false
  contentTruncated.value = false
  if (!props.projectId || !q) return
  const ticket = contentGuard.ticket(String(props.projectId || ''))
  contentSearching.value = true
  try {
    const res = await searchProjectContent(props.projectId, q, 50)
    if (!contentGuard.isValid(ticket)) return
    contentHits.value = res.files
    contentUnsupported.value = res.unsupported
    contentTruncated.value = res.truncated
  } catch (e) {
    if (contentGuard.isValid(ticket)) contentError.value = describeApiError(e)
  } finally {
    if (contentGuard.isValid(ticket)) contentSearching.value = false
  }
}

async function openContentHit(hit: ProjectContentHit) {
  await revealPath(hit.path)
  await nextTick()
  // 行号定位：codeHighlighter 把每行包成 `.code-line`；只标首屏里能找到的那一行。
  const lines = previewHost.value?.querySelectorAll('.code-line')
  const el = lines?.[hit.line - 1] as HTMLElement | undefined
  if (!el) return
  el.classList.add('line-focus')
  el.scrollIntoView({ block: 'center' })
  setTimeout(() => el.classList.remove('line-focus'), 1600)
}

function clearContentSearch() {
  contentQuery.value = ''
  contentHits.value = []
  contentError.value = ''
  contentUnsupported.value = false
  contentTruncated.value = false
}

function closeCommitDiff() {
  selectedCommit.value = null
  commitDiff.value = null
  commitDiffError.value = ''
}

function closeDiff() {
  diffRow.value = null
  diffData.value = null
  diffError.value = ''
  diffLoading.value = false
  clearDiffSelection()
}

/**
 * 修复回合结束后重拉当前 diff（N2）。
 *
 * 只刷新"改动列表 + 当前文件"，不调用 `reload()` —— 那会清空文件树、关掉 diff
 * 面板，用户刚发的意见会随着视图一起消失。Agent 还没写完时调用也没关系：
 * 拉到的仍是当前 git 视图。
 */
async function refreshDiff() {
  if (!diffRow.value || diffRow.value.agentOnly) return
  if (activeTab.value === 'changes') void loadChanges()
  await loadDiff(diffRow.value)
}

/** 从 diff 面板跳到文件树里的同一个文件（新文件/二进制只有这条路能看内容）。 */
async function openDiffInTree() {
  const row = diffRow.value
  if (!row) return
  activeTab.value = 'files'
  await revealPath(row.path)
}


async function loadDir(path: string) {
  if (!props.projectId) return
  if (loadingDirs.value.has(path)) return
  // 代次 + 项目 id 都取值**再 await**：请求飞在路上时用户可能切了项目，那时
  // `props.projectId` 已经是新值，拿它去写结果就会把新项目的 id 安在旧数据上。
  const generation = treeGeneration
  const projectId = props.projectId
  loadingDirs.value = new Set(loadingDirs.value).add(path)
  try {
    const listing = await listProjectFiles(projectId, path, {
      hidden: showHidden.value,
      shadow: showShadow.value,
    })
    // 期间 reload 过（切项目 / 切隐藏开关 / 手动刷新）：这份结果属于上一棵树，
    // 写进去就是"新项目的树里混着旧项目的文件"，而且树看着不是空的，
    // 用户根本不会想到去点刷新。丢弃比落盘安全。
    if (generation !== treeGeneration) return
    rootPath.value = listing.root || rootPath.value
    // 以**后端回吐**为准：开关是意图，shadow 字段是事实（影子没就绪时会回落真实项目）。
    shadowView.value = !!listing.shadow
    childrenOf.value = { ...childrenOf.value, [path]: listing.entries }
    // 截断状态**每次刷新都重算**：之前被截断的目录这次可能没截断（文件被删了），
    // 只置位不清位的话，提示会一直挂在那里，而它描述的事实已经不成立。
    const nextTrunc = new Set(truncatedDirs.value)
    if (listing.truncated) nextTrunc.add(path)
    else nextTrunc.delete(path)
    truncatedDirs.value = nextTrunc
    treeError.value = ''
  } catch (e) {
    // 错误留在树里就地显示：用户正在看这个目录，把提示弹到别处等于没说
    treeError.value = describeApiError(e)
  } finally {
    const next = new Set(loadingDirs.value)
    next.delete(path)
    loadingDirs.value = next
  }
}

function toggleDir(entry: ProjectFileEntry) {
  const next = new Set(expanded.value)
  if (next.has(entry.path)) {
    next.delete(entry.path)
  } else {
    next.add(entry.path)
    if (!childrenOf.value[entry.path]) void loadDir(entry.path)
  }
  expanded.value = next
}

/** 重置整棵树（切项目/切隐藏开关/手动刷新） */
function reload() {
  // 代次先自增：下面 `loadDir('')` 之后每一个在飞的旧请求都会因代次不符而被丢弃。
  treeGeneration += 1
  childrenOf.value = {}
  expanded.value = new Set()
  // `loadingDirs` 必须一起清。不清的话，切项目时若上一个根目录请求还在飞，
  // 下面那句 `loadDir('')` 会被 `loadingDirs.has('')` 挡掉并直接返回 ——
  // 新项目的树永远不加载，面板停在"加载中"，而刷新按钮又走同一条死路。
  loadingDirs.value = new Set()
  truncatedDirs.value = new Set()
  treeError.value = ''
  selected.value = null
  // 改动缓存必须一起清：切了项目还留着上一个项目的改动列表，
  // 点进去会得到"文件不在项目内"—— 比空列表更让人困惑。
  changesData.value = null
  changesError.value = ''
  historyData.value = null
  historyError.value = ''
  closeCommitDiff()
  closeDiff()
  void loadDir('')
  if (activeTab.value === 'changes') void loadChanges()
}

/**
 * 切页签：改动页签首次进入时才请求（用户不开这一页就不该有这次 git 调用）
 *
 * 还原点与提交历史合并为**一个**「时间线」页签，内部用 `timelineView` 分段。
 * 为什么合并：两者回答的是同一个问题 ——「这个仓库/工作区在过去某个时刻是什么样」，
 * 拆成两个并列页签会让用户以为"回滚到还原点"和"checkout 某个提交"是两套无关机制，
 * 而它们共享同一份 git 对象库。入口合并后，两者的差异才能在同一屏里被解释。
 */
function selectTab(tab: TabKey, view?: TimelineView) {
  if (tab === 'timeline') {
    if (view) timelineView.value = view
    if (timelineView.value === 'history') {
      if (!historyData.value && !historyLoading.value) void loadHistory()
      void loadBranches()
    }
  }
  activeTab.value = tab
  if (tab === 'changes' && !changesData.value && !changesLoading.value) void loadChanges()
}

/** 切时间线的分段（不改变当前页签，除非还没在时间线上）。 */
function selectTimelineView(view: TimelineView) {
  timelineView.value = view
  if (activeTab.value !== 'timeline') {
    selectTab('timeline', view)
    return
  }
  if (view === 'history') {
    if (!historyData.value && !historyLoading.value) void loadHistory()
    void loadBranches()
  }
}

/**
 * 回滚成功后的收尾。
 *
 * 这里**必须**让改动缓存与文件树双双失效：
 *  - `changesData` 是回滚前的 git 视图，留着会让用户切过去看到已经不存在的改动；
 *  - 文件树同理 —— 回滚会覆盖、新建、也可能删除文件，`childrenOf` 里那份目录
 *    列表已经过时，而工作台是只读视图，用户没有别的地方能对照出"这里少了/多了"。
 *
 * 不立即重拉改动（用户通常还在看还原点页签），但**文件树必须立刻重拉**：
 * 其他页签共用同一棵树，等用户切过去时它已经在显示旧内容了。
 * 重拉走 `reload()`，它自增代次，会顺带丢弃所有在飞的旧目录请求。
 */
function onCheckpointRestored() {
  changesData.value = null
  changesError.value = ''
  reload()
  // 合并视图里也记着"这个点回滚过"（applied_at 变了）：不刷新的话，用户切回去
  // 会看到一个"从没被用过"的旧快照，而这正是最容易重复点回滚的场景。
  void projectTimelineRef.value?.reload()
}

watch(
  () => [props.projectId, showHidden.value, showShadow.value] as const,
  () => reload(),
  { immediate: true },
)

// 影子是否可用决定要不要显示"影子内容"开关：没有就绪的影子时切换毫无意义，
// 而一个点了没反应的开关比没有开关更让人困惑。
watch(
  () => props.projectId,
  async (id) => {
    shadowAvailable.value = false
    if (!id) return
    try {
      const status = await getShadowStatus(id)
      shadowAvailable.value = status.state === 'ready' || status.state === 'dirty'
    } catch {
      shadowAvailable.value = false
    }
  },
  { immediate: true },
)

defineExpose({ reload, refreshDiff })

// ── 预览 ──
/**
 * 预览正文按**块**存放：每翻一屏就是一个新块，旧块原样留在 DOM 里。
 *
 * 上一版是单个 `{{ previewText }}`，追加内容等于改写同一个文本节点 —— Vue 会把
 * `code` 的子节点整体重置，增强器辛苦插进去的行号结构随之消失，于是"下半截没有
 * 配色"和"行号重新从 1 开始"同时发生。为了绕开这点，原实现每次翻页都要把**整块**
 * 重新高亮：翻到第十屏就是重算两万行，越翻越卡。
 *
 * 分块之后，翻页的高亮成本只与**新块**大小有关，已渲染的行完全不受影响。
 */
const previewChunks = ref<string[]>([])
/** 每块首行的行号（1-based），让跨块的行号连续。 */
const previewChunkStarts = ref<number[]>([])
/** 每块的行数：给 `contain-intrinsic-size` 估算离屏块高度，避免滚动条跳动。 */
const previewChunkLines = ref<number[]>([])
/** 已渲染的总行数：续读起点与"还剩多少行"都按它算。 */
const previewShownLines = ref(0)
const previewBinary = ref(false)
const previewLoading = ref(false)
const previewError = ref('')
/** 当前 objectURL：切换文件必须 revoke，否则每开一张图都留一份字节在内存里。
 *  **必须是 ref**：模板要靠它决定渲染 `<img>` 还是"无法预览" —— 普通变量赋值
 *  不会触发重渲染，图片会一直显示空白。 */
const activeObjectURL = ref('')

function revokePreviewURL() {
  if (activeObjectURL.value) {
    URL.revokeObjectURL(activeObjectURL.value)
    activeObjectURL.value = ''
  }
}

function clearPreview() {
  revokePreviewURL()
  previewChunks.value = []
  previewChunkStarts.value = []
  previewChunkLines.value = []
  previewShownLines.value = 0
  previewBinary.value = false
  previewError.value = ''
  previewLang.value = ''
  previewTruncatedLines.value = 0
  previewOffset.value = 0
  previewTotalLines.value = 0
}

const previewLang = ref('')
/** 被截断时告诉用户还剩多少行没显示 —— 不告知就等于假装文件只有这么长 */
const previewTruncatedLines = ref(0)
/** 当前预览内容的起始行（0-based）。后端分屏时用它接续"继续加载"。 */
const previewOffset = ref(0)
/** 文件总行数（后端给出）；0 表示未知。 */
const previewTotalLines = ref(0)
/** 正在追加下一屏：按钮要能反映这件事，否则用户会连点。 */
const previewLoadingMore = ref(false)
const previewHost = ref<HTMLElement | null>(null)

/** 挂载后按需增强：高亮是纯增量，失败也只是少个配色，代码本身始终可读可复制。 */
async function enhancePreview() {
  await nextTick()
  const host = previewHost.value
  if (host) await highlightCodeBlocks(host)
}

/**
 * 继续加载下一屏。
 *
 * 只在后端分屏（`truncated`）时出现。追加而不是替换：用户翻页时通常正看着上面
 * 那段，整块替换会把他刚读到的位置弹走。
 *
 * 每次翻页只**新增一个块**并只增强这个块 —— 旧块的 DOM 与高亮结构全部原样保留。
 * 这正是分块渲染的目的：翻到第十屏的成本只与第十屏有关，不会重算前九屏。
 */
async function loadMorePreview() {
  const entry = selected.value
  if (!props.projectId || !entry || previewLoadingMore.value) return
  previewLoadingMore.value = true
  try {
    const ticket = previewGuard.ticket(`${props.projectId}\u0000${entry.path}`)
    const nextOffset = previewOffset.value + previewShownLines.value
    const file = await readProjectFile(props.projectId, entry.path, nextOffset, 0, { shadow: showShadow.value })
    // 换了文件/项目：这段内容不属于当前预览，直接丢弃（否则会拼到别的文件末尾）
    if (!previewGuard.isValid(ticket)) return
    if (file.binary) return
    const chunk = file.content ?? ''
    if (!chunk) {
      // 后端说还有、实际却读不到更多：以"到底了"收场，而不是留着按钮让用户
      // 一点再点。空转的按钮比没有按钮更让人困惑。
      previewTruncatedLines.value = 0
      return
    }
    const start = previewShownLines.value + 1
    previewOffset.value = file.offset ?? nextOffset
    previewTotalLines.value = file.total_lines ?? previewTotalLines.value
    const added = countLines(chunk)
    previewChunkStarts.value = [...previewChunkStarts.value, start]
    previewChunkLines.value = [...previewChunkLines.value, added]
    previewChunks.value = [...previewChunks.value, chunk]
    previewShownLines.value += added
    const total = previewTotalLines.value
    previewTruncatedLines.value = file.truncated
      ? Math.max(total - previewShownLines.value, 1)
      : 0

    // **必须先等 Vue 把新块写进 DOM**，再增强 —— 新块此刻还不存在。
    // 旧块不会被碰到：它们带 `data-highlighted`，天然被选择器跳过。
    await enhancePreview()
  } catch (e) {
    notify.error(describeApiError(e))
  } finally {
    previewLoadingMore.value = false
  }
}

/** 数一段文本的行数（末尾换行不算多出来的一行，与后端口径一致）。 */
function countLines(text: string): number {
  if (!text) return 0
  const n = text.split('\n').length
  return text.endsWith('\n') ? n - 1 : n
}

async function selectFile(entry: ProjectFileEntry) {
  selected.value = entry
  clearPreview()
  if (!props.projectId) return
  previewLoading.value = true
  try {
    if (isImagePath(entry.path) || isPdfPath(entry.path)) {
      // <img>/<iframe> 无法携带 Authorization 头，只能取 blob 再转 objectURL
      activeObjectURL.value = await projectFileObjectURL(props.projectId, entry.path)
      previewBinary.value = true
      return
    }
    const file = await readProjectFile(props.projectId, entry.path, 0, 0, { shadow: showShadow.value })
    previewBinary.value = file.binary
    previewLang.value = langOf(entry.path)
    // 大文件在**渲染前**截断：塞进 DOM 之后再想办法隐藏没有意义，
    // 卡住的是渲染本身，不是可见性（见 previewCode.ts 的 PREVIEW_LINE_LIMIT）。
    //
    // 后端对超大文本只返回一屏（`truncated` 为真），此时本地按行截断必然算出
    // dropped=0 —— 单看本地会得出"文件已经完整"的错误结论，所以把后端的
    // 分屏标记一起传进去。
    const cut = truncatePreview(file.content ?? '', {
      serverTruncated: file.truncated,
      totalLines: file.total_lines,
    })
    previewChunks.value = cut.text ? [cut.text] : []
    previewChunkStarts.value = [1]
    previewChunkLines.value = [countLines(cut.text)]
    previewShownLines.value = countLines(cut.text)
    previewTruncatedLines.value = cut.dropped
    // 记录首屏起点：后续"继续加载"要从这一屏的末尾接上，而不是从 0 重新读。
    previewOffset.value = file.offset ?? 0
    previewTotalLines.value = file.total_lines ?? 0
  } catch (e) {
    previewError.value = describeApiError(e)
  } finally {
    // **必须先关 loading 再增强**：预览正文挂在 `v-else` 分支上，而那条分支只在
    // `previewLoading === false` 时才渲染。在 try 里调 enhancePreview 拿到的是
    // 上一屏（甚至 null）的 host，高亮与行号于是被静默跳过 —— 界面照常显示纯文本，
    // 看不出任何异常，只是"高亮没生效"。这是本功能最初的真实故障。
    previewLoading.value = false
  }
  await enhancePreview()
}

/**
 * 展开到某个文件并预览它。
 *
 * 逐层 `loadDir` 而不是"一次列出全树"：树是懒加载的，中间目录没展开过就没有
 * 子项；不补这一步，跳转过来的文件在树里根本不存在，用户会以为链接坏了。
 */
async function revealPath(rawPath: string) {
  if (!props.projectId) return
  const normalized = String(rawPath || '').trim().replace(/\\/g, '/')
  if (!normalized) return

  // 绝对路径是常见输入（工具参数、正文里的路径都是绝对路径）。
  // 只有落在当前项目根内才能映射；映射不到就明确告知，而不是猜一个相对路径去读。
  let rel = normalized
  const root = rootPath.value.replace(/\\/g, '/').replace(/\/+$/, '')
  if (root && rel.toLowerCase().startsWith(`${root.toLowerCase()}/`)) {
    rel = rel.slice(root.length + 1)
  } else if (/^[a-zA-Z]:\//.test(rel) || rel.startsWith('/')) {
    // 绝对路径但不在这个项目里：先确保树加载过（rootPath 才有值）再判一次
    if (!root) {
      await loadDir('')
      const root2 = rootPath.value.replace(/\\/g, '/').replace(/\/+$/, '')
      if (root2 && rel.toLowerCase().startsWith(`${root2.toLowerCase()}/`)) {
        rel = rel.slice(root2.length + 1)
      }
    }
    if (/^[a-zA-Z]:\//.test(rel) || rel.startsWith('/')) {
      notify.info(tr('chat.workbench_path_outside_project', { path: normalized }))
      return
    }
  }

  const parts = rel.split('/').filter(Boolean)
  if (!parts.length) return

  // 展开父目录链
  let prefix = ''
  for (let i = 0; i < parts.length - 1; i++) {
    prefix = prefix ? `${prefix}/${parts[i]}` : parts[i]
    expanded.value = new Set(expanded.value).add(prefix)
    if (!childrenOf.value[prefix]) await loadDir(prefix)
  }

  const parent = parts.slice(0, -1).join('/')
  const entry = (childrenOf.value[parent] ?? []).find(e => e.path === rel)
  if (!entry) {
    // 树里没有**不等于文件不存在**：项目列表可能被条目上限截断，而 agent 产物
    // 常常是被 `.gitignore` 忽略的文件（构建输出、本地配置），它们根本不在树里。
    // 直接按路径去读：读得到就预览，读不到由 selectFile 的报错说清原因 ——
    // 比在这里先断言"找不到"准确得多。
    await selectFile({ name: parts[parts.length - 1], path: rel, type: 'file' })
    return
  }
  if (entry.type === 'dir') {
    expanded.value = new Set(expanded.value).add(entry.path)
    if (!childrenOf.value[entry.path]) await loadDir(entry.path)
    return
  }
  await selectFile(entry)
  // 树是滚动容器：把选中的行滚进视野，否则"打开了"但用户看不到高亮在哪
  await nextTick()
  paneRef.value?.querySelector('.wb-row.active')?.scrollIntoView({ block: 'nearest' })
}

/**
 * 响应外部的「打开这个文件」请求（正文里的路径、工具卡片里的路径都经此进来）。
 *
 * 首次挂载时不响应 `immediate`：请求可能是在面板关着时发出的，此时 `projectId`
 * 可能还没解析出来；等根目录加载完（`rootPath` 有值）再处理才映射得准。
 */
watch(
  () => revealRequest.value?.seq,
  async seq => {
    if (!seq) return
    const req = revealRequest.value
    if (!req) return
    await revealPath(req.path)
  },
  // **必须 immediate**：面板是 `v-if` 挂载的，请求往往在面板还关着时就发出了
  // （点正文路径会先 setWorkbenchOpen(true)）。非 immediate 的话，面板挂载时
  // seq 已经不会再变，这次点击就永久丢失 —— 表现为"第一次点没反应，再点一次才行"。
  // revealPath 内部会在根未知时先 `loadDir('')`，所以提前触发不会映射错。
  { immediate: true },
)

watch(selected, (next, prev) => {
  // 切文件时先释放旧 objectURL（selectFile 里 clearPreview 已做，这里兜住 null 的路径）
  if (!next && prev) revokePreviewURL()
})
onBeforeUnmount(revokePreviewURL)

function referenceSelected() {
  const entry = selected.value
  if (!entry) return
  emit('reference', { path: entry.path, name: entry.name })
}

/** 复制相对路径：这是用户最常要拿去粘到对话里的东西 */
async function copyPath(entry: ProjectFileEntry) {
  try {
    await copyTextOrThrow(entry.path)
  } catch {
    /* 无剪贴板权限时静默失败：路径就在界面上，用户可以自己选中复制 */
  }
}

/**
 * 相对路径 → 绝对路径。
 *
 * 分隔符跟着 `rootPath` 走：Windows 上根是 `D:\proj`，直接拼 POSIX 相对路径会得到
 * `D:\proj/src/a.ts`。Node 的 `fs` 能吃混合分隔符，但把这种串交给用户或日志里看
 * 都是错的，所以在这里一次摆正。
 */
function toAbsolute(rel: string): string {
  const root = rootPath.value.replace(/[\\/]+$/, '')
  if (!root) return rel
  const sep = root.includes('\\') ? '\\' : '/'
  return `${root}${sep}${rel.split('/').join(sep)}`
}

/**
 * 用系统默认程序打开当前文件。
 *
 * 二进制文件本来就无法预览，提示里写着"用系统程序打开" —— 那就必须真的有一个
 * 能按的地方。Web 端没有这层能力时明说，而不是点了一下什么都不发生。
 *
 * H49：把 `root` 一并交给主进程 —— 主进程要判定 canonical 路径确实落在
 * **用户批准的**项目根内，而不是信任渲染层给的任意路径。这里的 `rootPath`
 * 来自后端文件列表接口，只是"声明的根"；批准动作由主进程弹原生对话框完成，
 * 页面没有任何绕过手段。
 */
async function openWithSystem(entry: ProjectFileEntry) {
  const host = desktopHost()
  if (!host?.openPath) {
    notify.info(tr('chat.workbench_open_needs_desktop'))
    return
  }
  try {
    const res = await host.openPath({ path: toAbsolute(entry.path), root: rootPath.value })
    if (!res?.ok) {
      notify.error(tr('chat.workbench_open_failed', { message: res?.message || res?.reason || '' }))
    }
  } catch (e) {
    notify.error(tr('chat.workbench_open_failed', { message: describeApiError(e) }))
  }
}
</script>

<template>
  <aside
    ref="paneRef"
    class="workbench-panel"
    :class="[`handle-${handleSide}`, { resizing }]"
    :style="paneStyle"
  >
    <div
      class="wb-resize"
      :class="`handle-${handleSide}`"
      role="separator"
      aria-orientation="vertical"
      :aria-label="tr('auth.drag_to_resize_double_click_to_reset')"
      tabindex="0"
      @pointerdown="onResizeStart"
      @pointermove="onResizeMove"
      @pointerup="onResizeEnd"
      @pointercancel="onResizeEnd"
      @dblclick="resetWidth"
      @keydown="onResizeKey"
    />

    <header class="wb-head">
      <span
        class="wb-title"
        :title="rootPath || projectName"
      >{{ projectName || tr('chat.workbench_title') }}</span>
      <span
        v-if="shadowView"
        class="wb-shadow-badge"
        :title="tr('chat.workbench_show_shadow')"
      >{{ tr('chat.workbench_shadow_badge') }}</span>
      <ProjectIsolationMenu
        v-if="projectId"
        :project-id="projectId"
        :project-name="projectName"
      />
      <CheckpointSettingsMenu
        v-if="projectId"
        :project-id="projectId"
      />
      <label
        class="wb-toggle"
        :title="tr('chat.workbench_show_hidden')"
      >
        <input
          v-model="showHidden"
          type="checkbox"
        >
        <span>.*</span>
      </label>
      <label
        v-if="shadowAvailable"
        class="wb-toggle"
        :title="tr('chat.workbench_show_shadow')"
      >
        <input
          v-model="showShadow"
          type="checkbox"
        >
        <span>{{ tr('chat.workbench_shadow_badge') }}</span>
      </label>
      <button
        type="button"
        class="wb-btn"
        :title="tr('common.refresh')"
        @click="reload"
      >⟳</button>
      <button
        type="button"
        class="wb-btn"
        :title="tr('common.close')"
        @click="emit('close')"
      >×</button>
    </header>

    <ShadowPopover :project-id="projectId || ''" />

    <!-- 只读横幅：常驻而不是首次提示。用户随时可能忘了这件事，
         而"改了没生效"的下一步动作是怀疑软件坏了。 -->
    <div class="wb-readonly">
      {{ tr('chat.workbench_readonly_hint') }}
    </div>

    <!-- 反查归属失败（网关 404 / 401 / 网络断）与"确实没归入项目"必须分开说：
         合并的话，故障会被显示成「未归入任何项目」，而用户可能刚把会话拖进项目 ——
         一句自相矛盾的话，且把真正的原因（接口不可用）藏了起来。 -->
    <div
      v-if="projectError"
      class="wb-error"
    >
      {{ projectError }}
      <button
        type="button"
        class="wb-btn"
        @click="emit('retry-project')"
      >{{ tr('common.retry') }}</button>
    </div>

    <div
      v-else-if="!projectId"
      class="wb-empty"
    >
      {{ tr('chat.workbench_no_project') }}
    </div>

    <template v-else>
      <!-- 页签：文件树与改动列表是同一块区域的两个视图，不该同时铺开 -->
      <div
        class="wb-tabs"
        role="tablist"
      >
        <button
          type="button"
          role="tab"
          class="wb-tab"
          :class="{ active: activeTab === 'files' }"
          :aria-selected="activeTab === 'files'"
          @click="selectTab('files')"
        >{{ tr('chat.workbench_tab_files') }}</button>
        <button
          type="button"
          role="tab"
          class="wb-tab"
          :class="{ active: activeTab === 'changes' }"
          :aria-selected="activeTab === 'changes'"
          @click="selectTab('changes')"
        >
          {{ tr('chat.workbench_tab_changes') }}
          <!-- 角标只在真读到 git 数据时出现：没装 git 时显示 "0" 会是假话 -->
          <span
            v-if="changeCount"
            class="wb-tab-count"
          >{{ changeCount }}</span>
        </button>
        <!-- 产物：会话内 agent 写过哪些文件。排在改动之后 —— 改动看仓库状态，
             产物看本次交付，后者不依赖 git 是否干净。 -->
        <button
          type="button"
          role="tab"
          class="wb-tab"
          :class="{ active: activeTab === 'artifacts' }"
          :aria-selected="activeTab === 'artifacts'"
          @click="selectTab('artifacts')"
        >
          {{ tr('chat.workbench_tab_artifacts') }}
          <span
            v-if="artifactRows.length"
            class="wb-tab-count"
          >{{ artifactRows.length }}</span>
        </button>
        <!-- 还原点与提交历史合成一个「时间线」页签：它们回答同一个问题
             （过去某个时刻是什么样），并列成两个页签会让人以为这是两套无关机制。 -->
        <button
          type="button"
          role="tab"
          class="wb-tab"
          :class="{ active: activeTab === 'timeline' }"
          :aria-selected="activeTab === 'timeline'"
          @click="selectTab('timeline')"
        >{{ tr('chat.workbench_tab_timeline') }}</button>
      </div>

      <!-- 时间线内部分段：合并总览（默认） / 还原点 / 提交 -->
      <div
        v-if="activeTab === 'timeline'"
        class="wb-timeline-switch"
        role="group"
        :aria-label="tr('chat.workbench_tab_timeline')"
      >
        <button
          type="button"
          class="wb-seg"
          :class="{ active: timelineView === 'merged' }"
          :aria-pressed="timelineView === 'merged'"
          @click="selectTimelineView('merged')"
        >{{ tr('chat.workbench_timeline_all') }}</button>
        <button
          type="button"
          class="wb-seg"
          :class="{ active: timelineView === 'checkpoints' }"
          :aria-pressed="timelineView === 'checkpoints'"
          @click="selectTimelineView('checkpoints')"
        >{{ tr('chat.workbench_tab_checkpoints') }}</button>
        <button
          type="button"
          class="wb-seg"
          :class="{ active: timelineView === 'history' }"
          :aria-pressed="timelineView === 'history'"
          @click="selectTimelineView('history')"
        >{{ tr('chat.workbench_tab_history') }}</button>
      </div>

      <div
        v-if="activeTab === 'files'"
        class="wb-tree"
      >
        <!-- F6：按内容搜索（只读）。结果与文件树并存：搜索是"找"，树是"翻"。 -->
        <div class="wb-search">
          <input
            v-model="contentQuery"
            class="wb-search-input"
            type="search"
            :placeholder="tr('chat.workbench_search_content_placeholder')"
            @keydown.enter.prevent="runContentSearch"
          >
          <button
            type="button"
            class="wb-btn"
            :disabled="contentSearching || !contentQuery.trim()"
            @click="runContentSearch"
          >{{ contentSearching ? tr('common.loading') : tr('chat.workbench_search_content_action') }}</button>
          <button
            v-if="contentQuery"
            type="button"
            class="wb-btn"
            :title="tr('common.close')"
            @click="clearContentSearch"
          >×</button>
        </div>
        <div
          v-if="contentError"
          class="wb-error"
        >{{ contentError }}</div>
        <div
          v-else-if="contentUnsupported"
          class="wb-empty"
        >{{ tr('chat.workbench_search_content_unsupported') }}</div>
        <div
          v-else-if="contentQuery && !contentSearching && !contentHits.length"
          class="wb-empty"
        >{{ tr('chat.workbench_search_content_empty') }}</div>
        <template v-else-if="contentHits.length">
          <div
            v-for="hit in contentHits"
            :key="`${hit.path}:${hit.line}`"
            class="wb-row wb-hit"
            role="treeitem"
            tabindex="0"
            :title="hit.path"
            @click="openContentHit(hit)"
            @keydown.enter.prevent="openContentHit(hit)"
          >
            <span class="wb-hit-path">{{ hit.path }}:{{ hit.line }}</span>
            <span class="wb-hit-text">{{ hit.text }}</span>
          </div>
          <div
            v-if="contentTruncated"
            class="wb-empty"
          >{{ tr('chat.workbench_search_content_truncated') }}</div>
        </template>
        <div
          v-if="treeError"
          class="wb-error"
        >
          {{ treeError }}
          <button
            type="button"
            class="wb-btn"
            @click="reload"
          >{{ tr('common.retry') }}</button>
        </div>
        <div
          v-else-if="!rows.length && loadingDirs.size"
          class="wb-empty"
        >
          {{ tr('common.loading') }}
        </div>
        <div
          v-else-if="!rows.length"
          class="wb-empty"
        >
          {{ tr('chat.workbench_empty_dir') }}
        </div>
        <div
          v-for="row in rows"
          :key="row.entry.path"
          class="wb-row"
          :class="{ active: selected?.path === row.entry.path }"
          :style="{ paddingInlineStart: `${8 + row.depth * 14}px` }"
          role="treeitem"
          :aria-expanded="row.entry.type === 'dir' ? expanded.has(row.entry.path) : undefined"
          tabindex="0"
          @click="row.entry.type === 'dir' ? toggleDir(row.entry) : selectFile(row.entry)"
          @keydown.enter.prevent="row.entry.type === 'dir' ? toggleDir(row.entry) : selectFile(row.entry)"
          @keydown.space.prevent="row.entry.type === 'dir' ? toggleDir(row.entry) : selectFile(row.entry)"
        >
          <span class="wb-caret">{{ row.entry.type === 'dir' ? (expanded.has(row.entry.path) ? '▾' : '▸') : '' }}</span>
          <span class="wb-name">{{ row.entry.name }}</span>
        </div>
        <div
          v-if="truncatedVisible"
          class="wb-empty"
        >{{ tr('chat.workbench_list_truncated') }}</div>
      </div>

      <!-- 改动页签：只读。没有暂存/丢弃/提交按钮 —— 见脚本里"改动页签"那段的理由 -->
      <div
        v-else-if="activeTab === 'changes'"
        class="wb-tree"
      >
        <div
          v-if="changesError"
          class="wb-error"
        >
          {{ changesError }}
          <button
            type="button"
            class="wb-btn"
            @click="loadChanges"
          >{{ tr('common.retry') }}</button>
        </div>
        <div
          v-else-if="changesLoading"
          class="wb-empty"
        >{{ tr('common.loading') }}</div>
        <div
          v-else-if="changesData && !changesData.repo"
          class="wb-empty"
        >{{ changesData.git_missing ? tr('chat.workbench_git_missing') : tr('chat.workbench_no_vcs') }}</div>
        <template v-else>
          <!-- N2 v2：跨文件审阅托盘。意见先攒在这里，最后一次发给 Agent。 -->
          <div
            v-if="reviewTray.length"
            class="wb-review-tray"
          >
            <div class="wb-review-tray-head">
              <span>{{ tr('chat.workbench_review_tray', { n: reviewTray.length }) }}</span>
              <span class="wb-review-tray-actions">
                <button
                  type="button"
                  class="wb-btn"
                  @click="clearReviewTray"
                >{{ tr('chat.workbench_review_tray_clear') }}</button>
                <button
                  type="button"
                  class="wb-btn wb-btn-primary"
                  @click="sendReviewTray"
                >{{ tr('chat.workbench_review_tray_send') }}</button>
              </span>
            </div>
            <ul class="wb-review-tray-list">
              <li
                v-for="(item, idx) in reviewTray"
                :key="`${item.path}:${idx}`"
              >
                <span class="wb-review-tray-path">{{ item.path }}</span>
                <span class="wb-review-tray-comment">{{ item.comment }}</span>
                <button
                  type="button"
                  class="wb-btn"
                  :aria-label="tr('common.remove')"
                  @click="removeReviewItem(idx)"
                >×</button>
              </li>
            </ul>
          </div>
          <div
            v-if="changesData?.head"
            class="wb-changes-head"
          >{{ tr('chat.workbench_changes_head', { head: changesData.head }) }}</div>
          <!-- N5 P1/P2：索引、提交与推送收敛到一条操作栏。
               三个忙碌态（index/commit/generate）在组件内统一 disabled。 -->
          <WorkbenchActionBar
            v-model="commitMessage"
            :repo="!!changesData?.repo"
            :stageable-count="stageableCount"
            :staged-count="stagedCount"
            :index-busy="indexBusy"
            :commit-busy="commitBusy"
            :generate-busy="commitMessageBusy"
            :subject-too-long="commitSubjectTooLong"
            :subject-length="commitSubjectLength"
            :verification-warn="verificationBadge?.tone === 'warn' ? verificationBadge.text : ''"
            :push-disabled="deliveryBusy"
            @stage-all="stageAllChanges"
            @commit="commitStagedChanges"
            @generate="generateCommitMessageDraft"
            @push="openPushDialog"
          />
          <!-- F4：本回合改动（会话级实时数据，不依赖 git 是否记录） -->
          <div
            v-if="turnRows.length"
            class="wb-turn"
          >
            <div class="wb-turn-head">
              <span>{{ tr('chat.workbench_turn_changes', { n: turnRows.length }) }}</span>
              <button
                type="button"
                class="wb-btn"
                @click="selectTimelineView('checkpoints')"
              >{{ tr('chat.workbench_turn_changes_checkpoints') }}</button>
            </div>
            <div
              v-for="row in turnRows"
              :key="`turn-${row.path}`"
              class="wb-row wb-change"
              role="treeitem"
              tabindex="0"
              :title="row.path"
              @click="openChange(row)"
              @keydown.enter.prevent="openChange(row)"
            >
              <span
                class="wb-status"
                :class="`st-${row.status || 'x'}`"
              >{{ row.status || '•' }}</span>
              <span class="wb-name">{{ row.path }}</span>
            </div>
          </div>
          <div
            v-if="!changeRows.length"
            class="wb-empty"
          >{{ tr('chat.workbench_changes_empty') }}</div>
          <div
            v-for="row in changeRows"
            :key="row.path"
            class="wb-row wb-change"
            :class="{ 'agent-only': row.agentOnly }"
            role="treeitem"
            tabindex="0"
            :title="row.agentOnly ? tr('chat.workbench_agent_only') : row.agentTouched ? tr('chat.workbench_agent_touched') : row.path"
            @click="openChange(row)"
            @keydown.enter.prevent="openChange(row)"
            @keydown.space.prevent="openChange(row)"
          >
            <span
              v-if="!row.agentOnly"
              class="wb-stage"
              @click.stop
            >
              <input
                type="checkbox"
                :checked="row.staged"
                :disabled="indexBusy"
                :aria-label="tr('chat.workbench_stage_toggle', { path: row.path })"
                :title="row.staged && row.unstaged
                  ? tr('chat.workbench_stage_partial')
                  : tr('chat.workbench_stage_toggle', { path: row.path })"
                @change="toggleStage(row)"
              >
            </span>
            <span
              class="wb-status"
              :class="`st-${row.status || 'x'}`"
            >{{ row.agentOnly ? '•' : row.status }}</span>
            <span class="wb-name">{{ row.path }}</span>
            <!-- 缺省 ≠ 0：二进制/重命名/未跟踪文件没有统计，就什么都不打印 -->
            <span
              v-if="row.insertions !== undefined || row.deletions !== undefined"
              class="wb-stat"
            ><span class="ins">+{{ row.insertions ?? 0 }}</span><span class="del">-{{ row.deletions ?? 0 }}</span></span>
            <span
              v-if="row.agentTouched"
              class="wb-agent-dot"
              :title="tr('chat.workbench_agent_touched')"
            >◇</span>
          </div>
          <div
            v-if="changesData?.truncated"
            class="wb-empty"
          >{{ tr('chat.workbench_changes_truncated') }}</div>
        </template>
      </div>

      <!-- 产物页签：只读清单。点一行在右侧预览，用的是同一个文件读取管线。
           刻意不依赖 git：被 .gitignore 忽略的产物同样要列出来。 -->
      <div
        v-if="activeTab === 'artifacts'"
        class="wb-tree"
      >
        <div
          v-if="!artifactRows.length"
          class="wb-empty"
        >{{ tr('chat.workbench_artifacts_empty') }}</div>
        <div
          v-for="row in artifactRows"
          :key="row.path"
          class="wb-row wb-change"
          :class="{ active: selected?.path === row.path }"
          role="treeitem"
          tabindex="0"
          :title="row.path"
          @click="openArtifact(row)"
          @keydown.enter.prevent="openArtifact(row)"
          @keydown.space.prevent="openArtifact(row)"
        >
          <span class="wb-name">{{ row.path }}</span>
        </div>
      </div>

      <!-- 单文件 diff：点开改动列表的一条就在这里展开，不把用户踢到文件树再自己找。
           这里同样**只读**：diff 是 `git diff HEAD` 的输出，没有任何暂存/回退入口。 -->
      <div
        v-if="diffRow && activeTab === 'changes'"
        class="wb-preview wb-diff-panel"
      >
        <div class="wb-preview-head">
          <span
            class="wb-preview-path"
            :title="diffRow.path"
          >{{ diffRow.path }}</span>
          <span
            v-if="verificationBadge"
            class="wb-verify-badge"
            :class="verificationBadge.tone"
            :title="verificationBadge.title"
          >{{ verificationBadge.text }}</span>
          <button
            v-if="canDiscardRow(diffRow)"
            type="button"
            class="wb-btn"
            :disabled="discardBusy"
            :title="tr('chat.workbench_discard_body', { path: diffRow.path })"
            @click="discardCurrentDiff"
          >{{ tr('chat.workbench_discard_action') }}</button>
          <button
            type="button"
            class="wb-btn"
            :title="tr('chat.workbench_diff_open_file')"
            @click="openDiffInTree"
          >{{ tr('chat.workbench_diff_open_file') }}</button>
          <button
            type="button"
            class="wb-btn"
            :title="tr('common.close')"
            @click="closeDiff"
          >×</button>
        </div>
        <div class="wb-preview-body">
          <div
            v-if="diffRow.agentOnly"
            class="wb-empty"
          >{{ tr('chat.workbench_agent_only') }}</div>
          <div
            v-else-if="diffLoading"
            class="wb-empty"
          >{{ tr('common.loading') }}</div>
          <div
            v-else-if="diffError"
            class="wb-error"
          >
            {{ diffError }}
            <button
              type="button"
              class="wb-btn"
              @click="loadDiff(diffRow)"
            >{{ tr('common.retry') }}</button>
          </div>
          <div
            v-else-if="diffData?.untracked"
            class="wb-empty wb-empty-action"
          >
            <span>{{ tr('chat.workbench_diff_untracked') }}</span>
            <button
              type="button"
              class="wb-btn"
              @click="openDiffInTree"
            >{{ tr('chat.workbench_diff_open_file') }}</button>
          </div>
          <div
            v-else-if="diffData?.binary"
            class="wb-empty"
          >{{ tr('chat.workbench_diff_binary') }}</div>
          <div
            v-else-if="diffData && !diffLines.length"
            class="wb-empty"
          >{{ tr('chat.workbench_diff_empty') }}</div>
          <template v-else-if="diffData">
            <!-- N2：审阅意见条。选中任意代码行后出现；意见只会进入会话消息，
                 不会直接改盘 —— 修改仍由 Agent 的工具链完成。 -->
            <div
              v-if="selectedDiffCount"
              class="wb-review"
            >
              <div class="wb-review-head">
                <span>{{ tr('chat.workbench_review_selected', { n: selectedDiffCount }) }}</span>
                <button
                  v-if="!diffCommentOpen"
                  type="button"
                  class="wb-btn"
                  @click="diffCommentOpen = true"
                >{{ tr('chat.workbench_review_add') }}</button>
                <button
                  v-else
                  type="button"
                  class="wb-btn"
                  @click="clearDiffSelection"
                >{{ tr('common.cancel') }}</button>
              </div>
              <div
                v-if="diffCommentOpen"
                class="wb-review-box"
              >
                <textarea
                  v-model="diffCommentText"
                  rows="2"
                  :placeholder="tr('chat.workbench_review_placeholder')"
                  @keydown.ctrl.enter.prevent="addDiffCommentToTray"
                  @keydown.meta.enter.prevent="addDiffCommentToTray"
                />
                <button
                  type="button"
                  class="wb-btn wb-btn-primary"
                  :disabled="!diffCommentText.trim()"
                  @click="addDiffCommentToTray"
                >{{ tr('chat.workbench_review_add_to_tray') }}</button>
              </div>
            </div>
            <pre class="wb-diff"><code><span
              v-for="(line, i) in diffLines"
              :key="i"
              class="wb-diff-line"
              :class="[
                line.cls,
                {
                  selectable: diffLineSelectable(line),
                  selected: selectedDiffLines.has(i),
                },
              ]"
              :title="diffLineSelectable(line) ? tr('chat.workbench_review_pick') : ''"
              :role="diffLineSelectable(line) ? 'button' : undefined"
              :tabindex="diffLineSelectable(line) ? 0 : undefined"
              :aria-pressed="diffLineSelectable(line) ? selectedDiffLines.has(i) : undefined"
              @click="toggleDiffLine(i, $event)"
              @keydown.enter.prevent="toggleDiffLine(i, $event)"
              @keydown.space.prevent="toggleDiffLine(i, $event)"
            >{{ line.text || ' ' }}</span></code></pre>
            <div
              v-if="diffData.truncated"
              class="wb-empty"
            >{{ tr('chat.workbench_diff_truncated') }}</div>
          </template>
        </div>
      </div>

      <!-- 合并总览：提交 + 还原点按时间交错。只读；还原点行会引导到下面的分段
           去做真正的回滚（危险动作不复制到这条只读视图里）。 -->
      <div
        v-if="activeTab === 'timeline' && timelineView === 'merged'"
        class="wb-tree"
      >
        <ProjectTimeline
          ref="projectTimelineRef"
          :project-id="projectId"
          @open-commit="openCommit"
          @open-checkpoints="selectTimelineView('checkpoints')"
        />
      </div>

      <!-- F5：提交历史（只读）。分支/领先落后 + 最近提交 + 单条提交 diff。 -->
      <div
        v-if="activeTab === 'timeline' && timelineView === 'history'"
        class="wb-tree"
      >
        <!-- N5 P3：分支栏。只切本地分支；切换要求工作区干净（后端 git_dirty）。 -->
        <div class="wb-branch-bar">
          <span class="wb-branch-current">{{ tr('chat.workbench_branch_current', { name: branchCurrent || historyData?.branch || '—' }) }}</span>
          <select
            :value="branchCurrent || historyData?.branch || ''"
            :disabled="branchesLoading || branchBusy || !branchList.length"
            :aria-label="tr('chat.workbench_branch_switch')"
            @change="switchBranch"
          >
            <option
              v-for="name in branchList"
              :key="name"
              :value="name"
            >{{ name }}</option>
          </select>
          <input
            v-model="newBranchName"
            class="wb-branch-new"
            :placeholder="tr('chat.workbench_branch_new_placeholder')"
            @keydown.enter.prevent="createBranch"
          >
          <button
            type="button"
            class="wb-btn"
            :disabled="!newBranchName.trim() || branchBusy"
            @click="createBranch"
          >{{ tr('chat.workbench_branch_create') }}</button>
        </div>
        <div
          v-if="historyError"
          class="wb-error"
        >
          {{ historyError }}
          <button
            type="button"
            class="wb-btn"
            @click="loadHistory"
          >{{ tr('common.retry') }}</button>
        </div>
        <div
          v-else-if="historyLoading"
          class="wb-empty"
        >{{ tr('common.loading') }}</div>
        <div
          v-else-if="historyData && !historyData.repo"
          class="wb-empty"
        >{{ historyData.git_missing ? tr('chat.workbench_git_missing') : tr('chat.workbench_no_vcs') }}</div>
        <template v-else-if="historyData">
          <div class="wb-history-head">
            <span class="wb-branch">{{ historyData.branch || 'HEAD' }}</span>
            <span
              v-if="historyData.upstream"
              class="wb-sync"
            >
              <span class="ins">↑{{ historyData.ahead }}</span>
              <span class="del">↓{{ historyData.behind }}</span>
            </span>
            <span
              v-else
              class="wb-sync muted"
            >{{ tr('chat.workbench_no_upstream') }}</span>
          </div>

          <!-- N8：推送 / PR。凭据只传 id；远端/分支由后端从仓库读取。 -->
          <div class="wb-delivery">
            <div class="wb-delivery-head">
              <span>{{ tr('chat.workbench_delivery_title') }}</span>
              <span class="wb-delivery-hint">{{ tr('chat.workbench_delivery_hint') }}</span>
            </div>
            <div
              v-if="!deliveryRemotes.length"
              class="wb-empty"
            >
              {{ tr('chat.workbench_delivery_no_remote') }}
            </div>
            <template v-else>
              <!-- 远端/凭据/推送统一进 DeliveryDialog：历史页只留一个入口，
                   避免与改动页的两套表单出现文案与校验漂移。 -->
              <div class="wb-delivery-row">
                <button
                  type="button"
                  class="wb-btn wb-btn-primary"
                  :disabled="deliveryBusy"
                  @click="openPushDialog"
                >{{ tr('chat.workbench_delivery_push') }}</button>
                <span
                  v-if="selectedRemote"
                  class="wb-delivery-hint"
                >{{ selectedRemote.name }} · {{ selectedRemote.host }}</span>
              </div>
              <p
                v-if="!deliveryCredentials.length"
                class="wb-delivery-hint"
              >
                {{ tr('chat.workbench_delivery_no_credential') }}
              </p>
              <div
                v-if="deliveryError"
                class="wb-error"
              >{{ deliveryError }}</div>
              <div class="wb-pr">
                <div class="wb-delivery-row">
                  <label class="wb-delivery-field">
                    <span>{{ tr('chat.workbench_delivery_pr_base') }}</span>
                    <input
                      v-model="deliveryPRBase"
                      class="wb-branch-new"
                    >
                  </label>
                  <label class="wb-delivery-field wb-delivery-grow">
                    <span>{{ tr('chat.workbench_delivery_pr_title') }}</span>
                    <input v-model="deliveryPRTitle">
                  </label>
                </div>
                <textarea
                  v-model="deliveryPRBody"
                  rows="2"
                  :placeholder="tr('chat.workbench_delivery_pr_body')"
                />
                <div class="wb-delivery-row">
                  <button
                    type="button"
                    class="wb-btn"
                    :disabled="deliveryBusy"
                    @click="submitPullRequest"
                  >{{ tr('chat.workbench_delivery_pr') }}</button>
                  <button
                    type="button"
                    class="wb-btn"
                    :disabled="!deliveryPR"
                    @click="copyPRLink"
                  >{{ tr('chat.workbench_delivery_copy') }}</button>
                  <button
                    type="button"
                    class="wb-btn"
                    :disabled="deliveryBusy || !deliveryCredentialId || !deliveryPR?.created"
                    @click="refreshPRStatus"
                  >{{ tr('chat.workbench_delivery_pr_refresh') }}</button>
                  <a
                    v-if="deliveryPR?.pr_url"
                    class="wb-pr-link"
                    :href="deliveryPR.pr_url"
                    target="_blank"
                    rel="noopener"
                  >{{ deliveryPR.pr_url }}</a>
                  <a
                    v-else-if="deliveryPR?.compare_url"
                    class="wb-pr-link"
                    :href="deliveryPR.compare_url"
                    target="_blank"
                    rel="noopener"
                  >{{ deliveryPR.compare_url }}</a>
                </div>
                <p
                  v-if="deliveryPRStatus || deliveryPRChecks"
                  class="wb-delivery-hint"
                >
                  {{ tr('chat.workbench_delivery_pr_state', { state: deliveryPRStatus || '—' }) }}
                  <span v-if="deliveryPRChecks"> · {{ tr('chat.workbench_delivery_pr_checks', { state: deliveryPRChecks }) }}</span>
                </p>
                <p
                  v-if="deliveryPR?.reason"
                  class="wb-delivery-hint"
                >
                  {{ deliveryPR.reason }}
                </p>
              </div>
            </template>
          </div>

          <div
            v-if="!historyData.commits.length"
            class="wb-empty"
          >{{ tr('chat.workbench_history_empty') }}</div>
          <div
            v-for="commit in historyData.commits"
            :key="commit.sha"
            class="wb-row wb-commit-row"
            :class="{ active: selectedCommit?.sha === commit.sha }"
            role="treeitem"
            tabindex="0"
            :title="commit.sha"
            @click="openCommit(commit)"
            @keydown.enter.prevent="openCommit(commit)"
          >
            <span class="wb-commit-sha">{{ commit.short }}</span>
            <span class="wb-name">{{ commit.subject }}</span>
            <span class="wb-commit-author">{{ commit.author }}</span>
          </div>
        </template>
      </div>

      <!-- 提交 diff：与工作区 diff 同一套行分类，只是数据源换成 `git show`。 -->
      <div
        v-if="selectedCommit && activeTab === 'timeline' && timelineView === 'history'"
        class="wb-preview wb-diff-panel"
      >
        <div class="wb-preview-head">
          <span
            class="wb-preview-path"
            :title="`${selectedCommit.sha} ${selectedCommit.subject}`"
          >{{ selectedCommit.short }} · {{ selectedCommit.subject }}</span>
          <button
            type="button"
            class="wb-btn"
            :title="tr('common.close')"
            @click="closeCommitDiff"
          >×</button>
        </div>
        <div class="wb-preview-body">
          <div
            v-if="commitDiffLoading"
            class="wb-empty"
          >{{ tr('common.loading') }}</div>
          <div
            v-else-if="commitDiffError"
            class="wb-error"
          >{{ commitDiffError }}</div>
          <div
            v-else-if="commitDiff?.binary"
            class="wb-empty"
          >{{ tr('chat.workbench_diff_binary') }}</div>
          <div
            v-else-if="commitDiff && !commitDiffLines.length"
            class="wb-empty"
          >{{ tr('chat.workbench_diff_empty') }}</div>
          <template v-else-if="commitDiff">
            <pre class="wb-diff"><code><span
              v-for="(line, i) in commitDiffLines"
              :key="i"
              class="wb-diff-line"
              :class="line.cls"
            >{{ line.text || ' ' }}</span></code></pre>
            <div
              v-if="commitDiff.truncated"
              class="wb-empty"
            >{{ tr('chat.workbench_diff_truncated') }}</div>
          </template>
        </div>
      </div>

      <!-- 还原点页签：时间线与回滚。回滚会改写工作区，所以成功后要让"改动"
           列表失效 —— 否则用户切过去看到的是回滚前的旧清单。 -->
      <div
        v-if="activeTab === 'timeline' && timelineView === 'checkpoints'"
        class="wb-tree"
      >
        <CheckpointTimeline
          :project-id="projectId"
          :can-admin="canAdmin"
          @restored="onCheckpointRestored"
        />
      </div>

      <div
        v-if="selected && (activeTab === 'files' || activeTab === 'artifacts')"
        class="wb-preview"
      >
        <div class="wb-preview-head">
          <span
            class="wb-preview-path"
            :title="selected.path"
          >{{ selected.path }}</span>
          <button
            type="button"
            class="wb-btn"
            :title="tr('chat.workbench_copy_path')"
            @click="copyPath(selected)"
          >⧉</button>
          <button
            type="button"
            class="wb-btn"
            :title="tr('chat.workbench_open_system')"
            @click="openWithSystem(selected)"
          >↗</button>
          <button
            type="button"
            class="wb-btn wb-btn-primary"
            :title="tr('chat.workbench_reference_hint')"
            @click="referenceSelected"
          >{{ tr('chat.workbench_reference') }}</button>
        </div>
        <div class="wb-preview-body">
          <div
            v-if="previewLoading"
            class="wb-empty"
          >{{ tr('common.loading') }}</div>
          <div
            v-else-if="previewError"
            class="wb-error"
          >{{ previewError }}</div>
          <template v-else-if="activeObjectURL">
            <img
              v-if="isImagePath(selected.path)"
              class="wb-image"
              :src="activeObjectURL"
              :alt="selected.name"
            >
            <iframe
              v-else
              class="wb-frame"
              :src="activeObjectURL"
              :title="selected.name"
            />
          </template>
          <div
            v-else-if="previewBinary"
            class="wb-empty wb-empty-action"
          >
            <span>{{ tr('chat.workbench_binary_hint') }}</span>
            <!-- 提示语写着"用系统程序打开"，那就必须真的能点：
                 否则用户读到的是一句无法执行的建议。 -->
            <button
              type="button"
              class="wb-btn"
              @click="openWithSystem(selected)"
            >{{ tr('chat.workbench_open_system') }}</button>
          </div>
          <template v-else>
            <!-- 结构必须是 `pre > code[data-lang]`：codeHighlighter 按这个选择器增强，
                 语言标记走 data-lang，未识别时由它退回 highlightAuto。 -->
            <div
              ref="previewHost"
              class="wb-code"
            >
              <!-- `data-lang` 必须**总是渲染**（空串也行）：codeHighlighter 的选择器是
                   `pre code[data-lang]`，用 `|| undefined` 让 Vue 省略该属性时，
                   没有扩展名/未知扩展名的文件（`go.mod`、`Makefile`、`LICENSE`…）
                   会连行号都拿不到 —— 整块代码被当成不存在，静默跳过增强。
                   空串让高亮器退回 highlightAuto，行号照加。

                   按块渲染（`v-for`）而不是单个文本插值：每块是独立的 `pre > code`，
                   翻页只新增一块，已渲染的块连同高亮与行号 DOM 全部保持不变。
                   `:key` 用块序号 —— 块只追加、不重排，序号就是稳定身份。
                   `data-start-line` 让行号跨块连续（每块起点在渲染时就已确定）。 -->
              <pre
                v-for="(chunk, i) in previewChunks"
                :key="i"
                class="wb-code-chunk"
                :style="{ '--chunk-lines': previewChunkLines[i] || 1 }"
              ><code
                :data-lang="previewLang"
                :data-start-line="previewChunkStarts[i]"
              >{{ chunk }}</code></pre>
            </div>
            <div
              v-if="previewTruncatedLines > 0"
              class="wb-empty wb-empty-action"
            >
              <span>{{ tr('chat.workbench_preview_truncated', { n: previewTruncatedLines }) }}</span>
              <!-- 有继续加载时优先给这条：翻页留在界面内，比"去系统程序里看"省一次
                   应用切换。文字文件才有这个按钮，二进制本来就没有可追加的内容。 -->
              <button
                v-if="!previewBinary"
                type="button"
                class="wb-btn"
                :disabled="previewLoadingMore"
                @click="loadMorePreview"
              >{{ previewLoadingMore ? tr('common.loading') : tr('chat.workbench_preview_load_more') }}</button>
              <button
                type="button"
                class="wb-btn"
                @click="openWithSystem(selected)"
              >{{ tr('chat.workbench_open_system') }}</button>
            </div>
          </template>
        </div>
      </div>
    </template>

    <!-- 快速推送：改动页签的「推送」按钮打开；与时间线里的交付区共用同一份状态。 -->
    <DeliveryDialog
      v-model:open="pushModalOpen"
      v-model:remote="deliveryRemote"
      v-model:credential="deliveryCredentialId"
      :remotes="deliveryRemotes"
      :credentials="deliveryCredentials"
      :busy="deliveryBusy"
      :error="deliveryError"
      @remote-change="onDeliveryRemoteChange"
      @push="pushCurrentBranch"
    />
  </aside>
</template>

<style scoped>
.workbench-panel {
  position: relative; /* 分栏手柄的定位锚点 */
  display: flex; flex-direction: column; min-width: 0; height: 100%;
  border-inline-end: var(--hairline-width) solid var(--border-subtle);
  overflow: hidden;
}
/* 交换布局下工作台被移到主会话右侧，与主会话相邻的那条边就换成了左侧。
   不改的话分隔线会出现在窗口外缘，主会话与面板之间反而没有界线。 */
.workbench-panel.handle-left {
  border-inline-end: 0;
  border-inline-start: var(--hairline-width) solid var(--border-subtle);
}
.wb-head {
  flex: none; display: flex; align-items: center; gap: 6px; flex-wrap: wrap;
  padding: 6px 10px; border-bottom: var(--hairline-width) solid var(--border-subtle);
}
/* 历史提交行：必须保持单行（sha / subject / author）。此前复用了提交表单的
   `.wb-commit`（纵向卡片），同特异性下后者胜出，历史行被挤成竖排。 */
.wb-commit-row { gap: 8px; padding: 6px 10px; }
.wb-title {
  flex: 1; min-width: 0; font-size: var(--fs-sm); font-weight: var(--fw-semibold);
  overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
}
.wb-toggle { display: inline-flex; align-items: center; gap: 3px; font-size: var(--fs-xs); color: var(--text-tertiary); cursor: pointer; }
/* 影子视图徽标：必须一眼看出"这不是真实项目内容" */
.wb-shadow-badge {
  flex: none; padding: 0 5px; border-radius: var(--radius-sm, 4px);
  font-size: var(--fs-xs); color: var(--color-warning, #b45309);
  border: 1px solid currentColor;
}
.wb-btn {
  flex: none; border: none; background: transparent; color: var(--text-tertiary);
  cursor: pointer; font-size: var(--fs-sm); padding: 0 5px; border-radius: var(--radius-sm);
}
.wb-btn:hover { color: var(--text-primary); }
.wb-btn-primary { color: var(--accent); font-size: var(--fs-sm); }
.wb-btn:focus-visible { outline: var(--focus-ring-width) solid var(--focus-ring-color); outline-offset: var(--focus-ring-offset); }
/* 只读横幅：信息性而非警告，所以用中性底色 */
.wb-readonly {
  flex: none; padding: 4px 10px; font-size: var(--fs-xs); color: var(--text-tertiary);
  background: var(--bg-secondary); border-bottom: var(--hairline-width) solid var(--border-subtle);
}
.wb-tree { flex: 1; min-height: 0; overflow: auto; padding: 4px 0; }
.wb-row {
  display: flex; align-items: center; gap: 4px; padding: 2px 8px;
  font-size: var(--fs-sm); color: var(--text-secondary); cursor: pointer; white-space: nowrap;
}
.wb-row:hover { background: var(--bg-hover); }
.wb-row.active { background: var(--primary-bg); color: var(--text-primary); }
.wb-row:focus-visible { outline: var(--focus-ring-width) solid var(--focus-ring-color); outline-offset: -2px; }
.wb-caret { flex: none; width: 10px; color: var(--text-tertiary); font-size: var(--fs-xs); }
.wb-name { overflow: hidden; text-overflow: ellipsis; }
.wb-empty { padding: 10px 12px; font-size: var(--fs-sm); color: var(--text-tertiary); }
/* 带操作的提示（如二进制文件）：文字与按钮并排，按钮不继承提示的灰色文字 */
.wb-empty-action { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
.wb-empty-action > span { flex: 1; min-width: 0; }
.wb-error { padding: 10px 12px; font-size: var(--fs-sm); color: var(--danger); }
.wb-preview { flex: none; max-height: 55%; display: flex; flex-direction: column; border-top: var(--hairline-width) solid var(--border-subtle); }
.wb-preview-head {
  flex: none; display: flex; align-items: center; gap: 6px; padding: 4px 10px;
  border-bottom: var(--hairline-width) solid var(--border-subtle);
}
.wb-preview-path {
  flex: 1; min-width: 0; font-size: var(--fs-xs); color: var(--text-tertiary);
  overflow: hidden; text-overflow: ellipsis; white-space: nowrap; direction: ltr;
}
.wb-preview-body { flex: 1; min-height: 0; overflow: auto; padding: 6px 10px; }
.wb-text {
  margin: 0; font-family: var(--font-mono, monospace); font-size: var(--fs-sm); line-height: 1.5;
  color: var(--text-secondary); white-space: pre-wrap; word-break: break-word;
}
/* 代码预览：滚动交给**外层** `.wb-preview-body` 负责。
   这里刻意**不再设 `overflow`** —— 上一版给 `.wb-code` 也加了 `overflow: auto`，
   于是出现两个嵌套滚动容器：内层没有确定宽度就撑不出自己的滚动边界，
   配合 `white-space: pre` 的结果是整段代码被压成一行、横向无处滚动。
   `min-width: max-content` 让内容能自然撑宽，由外层统一滚动。 */
.wb-code {
  min-width: max-content;
}
.wb-code pre {
  margin: 0; font-family: var(--font-mono, monospace); font-size: var(--fs-sm); line-height: 1.5;
  color: var(--text-secondary); white-space: pre; tab-size: 4;
}
.wb-code code { font-family: inherit; }
/* 离屏块跳过布局与绘制（虚拟滚动的轻量实现）。
   `content-visibility: auto` 让块不在视口附近时连同子树一起不参与渲染，但 DOM 与
   已算好的高亮结构**原样保留** —— 这正是要的效果：翻到第十屏后的 DOM 体积依然是
   十块，可绘制成本只与视口内那几块有关。
   刻意**不用** JS 窗口化：预览靠外层 `.wb-preview-body` 统一横向滚动，按 scrollTop
   卸载块会让横向滚动条宽度随视口跳变，而且行号列会跟着重排。
   `contain-intrinsic-size` 必须给：没有它，离屏块的估算高度为 0，滚动条会随着
   块进出视口反复跳动；行高 1.5 × 12px ≈ 18px，用它乘块行数做估算。 */
.wb-code-chunk {
  content-visibility: auto;
  contain-intrinsic-size: auto calc(var(--chunk-lines, 1) * 18px);
}
/* 行号（codeHighlighter 会把每行包成 .code-line/.code-line-no/.code-line-body）。
   聊天区那份样式带 `white-space: pre-wrap; word-break: break-all` —— 那是为窄消息列
   设计的**折行**排版。工作台直接复用高亮器却拿不到那些 `:deep()` 样式，结果长代码行
   既没行号列也没换行，全挤在一起。这里补一份**横向滚动**版本：行号定宽不换行，
   代码保持原样，由外层 .wb-preview-body 统一滚动。

   必须用 `:deep()`：这些 span 是 codeHighlighter 通过 `innerHTML` 动态插入的，
   不带 Vue 的 `data-v-*` 作用域属性，普通选择器**匹配不到** —— 写上去看起来生效了，
   实际 line 仍是 inline，所有行叠在同一个 top 上（正是"挤成一行"的成因）。 */
.wb-code :deep(.code-line) { display: block; }
.wb-code :deep(.code-line-no) {
  display: inline-block; width: 3em; padding-inline-end: 12px;
  text-align: end; color: var(--text-tertiary); user-select: none;
}
.wb-code :deep(.code-line-body) { white-space: pre; }
/* 注释块折叠。
   折叠行用 `display: none` 而不是 `height: 0`：代码行是 `display: block` 的，
   留出零高度仍会占据一个行盒，滚动区里会多出一串看不见的空隙。
   头部的行号保留可见 —— 展开后紧接着的行号本来就不是连续的（中间藏着 N 行），
   把头部行号一起藏掉反而让人以为折叠处丢了内容。 */
.wb-code :deep(.code-fold-body[data-fold-state='collapsed']) { display: none; }
.wb-code :deep(.code-fold-head) { cursor: pointer; }
.wb-code :deep(.code-fold-head:hover .code-line-no) { color: var(--text-secondary); }
/* 折叠提示用 `::after` 而不是插入元素：行内容由 innerHTML 生成，插入元素要在
   addLineNumbers 里拼字符串，`,` 和转义都得自己管；伪元素只依赖属性，零成本。 */
.wb-code :deep(.code-fold-head .code-line-body)::after {
  content: ' … (' attr(data-fold-hidden) ')';
  color: var(--text-tertiary);
  font-style: italic;
  user-select: none;
}
.wb-code :deep(.code-fold-head[data-fold-open='1'] .code-line-body)::after { content: ''; }
.wb-image { max-width: 100%; height: auto; }
.wb-frame { width: 100%; height: 320px; border: none; background: var(--bg-card); }

/* ── 页签 ── */
.wb-tabs {
  flex: none; display: flex; gap: 2px; padding: 0 8px;
  border-bottom: var(--hairline-width) solid var(--border-subtle);
}
.wb-tab {
  border: none; background: transparent; cursor: pointer;
  padding: 5px 8px; font-size: var(--fs-sm); color: var(--text-tertiary);
  border-bottom: 2px solid transparent; margin-bottom: calc(-1 * var(--hairline-width));
  display: inline-flex; align-items: center; gap: 4px;
}
.wb-tab:hover { color: var(--text-primary); }
.wb-tab.active { color: var(--text-primary); border-bottom-color: var(--primary); }
.wb-tab:focus-visible { outline: var(--focus-ring-width) solid var(--focus-ring-color); outline-offset: -2px; }
.wb-tab-count {
  font-size: var(--fs-xs); padding: 0 4px; border-radius: var(--radius-sm);
  background: var(--bg-secondary); color: var(--text-tertiary);
}
/* 时间线分段器：与页签同一行的语义层级不同（页签换内容，分段换同一内容的角度），
   所以做成实心 pill 而不是下划线，视觉上明显比页签弱一级。 */
.wb-timeline-switch {
  flex: none;
  display: flex;
  gap: 2px;
  padding: 6px 10px 0;
}
.wb-seg {
  border: var(--hairline-width) solid var(--border-subtle);
  background: transparent;
  color: var(--text-tertiary);
  border-radius: var(--sig-radius-button);
  padding: 2px 10px;
  font-size: var(--fs-xs);
  cursor: pointer;
  transition: color var(--dur-fast) ease, background var(--dur-fast) ease,
    border-color var(--dur-fast) ease;
}
.wb-seg:hover { color: var(--text-primary); }
.wb-seg.active {
  color: var(--text-inverse);
  background: var(--primary);
  border-color: var(--primary);
}
.wb-seg:focus-visible {
  outline: var(--focus-ring-width) solid var(--focus-ring-color);
  outline-offset: 1px;
}

/* ── 改动列表 ── */
.wb-changes-head {
  padding: 4px 10px; font-size: var(--fs-xs); color: var(--text-tertiary);
  font-family: var(--font-mono, monospace); direction: ltr;
}
.wb-change { gap: 6px; }
/* 状态字母定宽等宽：不定宽的话 M / R / ? 宽度不同，右侧统计列会左右跳 */
.wb-status {
  flex: none; width: 12px; text-align: center;
  font-family: var(--font-mono, monospace); font-size: var(--fs-xs); color: var(--text-tertiary);
}
/* 状态色只在能区分语义的地方用：新增绿、删除红，其余中立 —— 满屏彩色反而看不出重点 */
.wb-status.st-A, .wb-status.st-\? { color: var(--success); }
.wb-status.st-D { color: var(--danger); }
.wb-status.st-U { color: var(--warning); }
.wb-stat {
  flex: none; display: inline-flex; gap: 4px; font-size: var(--fs-xs);
  font-family: var(--font-mono, monospace); margin-inline-start: auto;
}
.wb-stat .ins { color: var(--success); }
.wb-stat .del { color: var(--danger); }
.wb-agent-dot { flex: none; color: var(--accent); font-size: var(--fs-xs); }
/* 只在会话里出现、git 没记录的条目：用斜体而不是换颜色 —— 它仍然是一条改动 */
.wb-change.agent-only .wb-name { font-style: italic; }

/* ── 单文件 diff ── */
/* 与文件预览共用 .wb-preview 外壳；上限略高一点：diff 通常比单文件短，但要多看几行上下文 */
.wb-diff-panel { max-height: 60%; }
.wb-diff {
  margin: 0; font-family: var(--font-mono, monospace); font-size: var(--fs-xs);
  line-height: 1.5; color: var(--text-secondary); direction: ltr;
}
/* 每行独立成块：`white-space: pre` 保留缩进，空行用模板里的单个空格撑住高度 */
.wb-diff-line { display: block; white-space: pre; }
.wb-diff-line.meta { color: var(--text-tertiary); }
.wb-diff-line.hunk { color: var(--accent); }
.wb-diff-line.add { color: var(--success); background: var(--success-bg); }
.wb-diff-line.del { color: var(--danger); background: var(--error-bg); }
/* N2：可审阅的行。选择态用 inset 描边 + 半透明底色，避免盖掉 add/del 的语义色。 */
.wb-diff-line.selectable { cursor: pointer; }
.wb-diff-line.selected {
  box-shadow: inset 2px 0 0 var(--primary);
  background: color-mix(in srgb, var(--primary) 12%, transparent);
}
.wb-review {
  margin: 6px 0 8px;
  padding: 8px;
  border: var(--hairline-width) solid var(--border-default);
  border-radius: var(--sig-radius-button);
  background: var(--panel-bg);
}
.wb-review-head { display: flex; align-items: center; justify-content: space-between; gap: 8px; font-size: var(--fs-sm); color: var(--text-secondary); }
.wb-review-box { display: flex; flex-direction: column; gap: 6px; margin-top: 8px; }
.wb-review-box textarea {
  width: 100%;
  resize: vertical;
  min-height: 44px;
  padding: 6px 8px;
  border: var(--hairline-width) solid var(--border-default);
  border-radius: 6px;
  background: var(--bg-page);
  color: var(--text-primary);
  font: inherit;
  font-size: var(--fs-sm);
}
.wb-review-box .wb-btn { align-self: flex-end; }
.wb-review-box .wb-btn:disabled { opacity: 0.5; cursor: not-allowed; }

/* N2 v2：跨文件审阅托盘 */
.wb-review-tray {
  margin: 6px 0 8px;
  padding: 8px;
  border: var(--hairline-width) solid var(--border-default);
  border-radius: var(--sig-radius-button);
  background: var(--panel-bg);
}
.wb-review-tray-head { display: flex; align-items: center; justify-content: space-between; gap: 8px; font-size: var(--fs-sm); color: var(--text-secondary); }
.wb-review-tray-actions { display: inline-flex; gap: 6px; }
.wb-review-tray-list { list-style: none; margin: 6px 0 0; padding: 0; display: flex; flex-direction: column; gap: 4px; }
.wb-review-tray-list li { display: flex; align-items: center; gap: 6px; font-size: var(--fs-sm); }
.wb-review-tray-path { color: var(--text-primary); font-family: var(--font-mono, monospace); }
.wb-review-tray-comment { flex: 1; color: var(--text-secondary); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }

/* N6 联动：diff 头部的验证徽标 */
.wb-verify-badge {
  flex: 0 0 auto;
  padding: 1px 6px;
  border-radius: 999px;
  font-size: var(--fs-xs);
  border: var(--hairline-width) solid var(--border-default);
}
.wb-verify-badge.ok { color: var(--success); border-color: var(--success); }
.wb-verify-badge.warn { color: var(--warning); border-color: var(--warning); }

/* N5 P1：暂存勾选与批量操作 */
.wb-index-actions { display: flex; align-items: center; gap: 6px; padding: 6px 0; }
.wb-index-busy { font-size: var(--fs-sm); color: var(--text-tertiary); }
.wb-stage { display: inline-flex; align-items: center; }
.wb-stage input { cursor: pointer; }
.wb-stage input:disabled { cursor: progress; }
.wb-commit { display: flex; flex-direction: column; gap: 6px; padding: 8px; margin: 4px 0 8px; border: var(--hairline-width) solid var(--border-default); border-radius: var(--sig-radius-button); background: var(--panel-bg); }
.wb-commit textarea {
  width: 100%;
  resize: vertical;
  min-height: 44px;
  padding: 6px 8px;
  border: var(--hairline-width) solid var(--border-default);
  border-radius: 6px;
  background: var(--bg-page);
  color: var(--text-primary);
  font: inherit;
  font-size: var(--fs-sm);
}
.wb-commit-actions { display: flex; align-items: center; gap: 8px; }
.wb-commit-hint { font-size: var(--fs-sm); color: var(--text-secondary); }
.wb-commit-warn { font-size: var(--fs-sm); color: var(--warning); }
.wb-commit-actions .wb-btn-primary { margin-inline-start: auto; }
.wb-commit-actions .wb-btn:disabled { opacity: 0.5; cursor: not-allowed; }
/* N5 P3：分支栏 */
.wb-branch-bar { display: flex; align-items: center; flex-wrap: wrap; gap: 6px; padding: 6px 0; font-size: var(--fs-sm); }
.wb-branch-current { color: var(--text-secondary); }
.wb-branch-bar select,
.wb-branch-new {
  padding: 3px 6px;
  border: var(--hairline-width) solid var(--border-default);
  border-radius: 6px;
  background: var(--bg-page);
  color: var(--text-primary);
  font: inherit;
  font-size: var(--fs-sm);
}
.wb-branch-new { width: 140px; }
.wb-branch-bar .wb-btn:disabled { opacity: 0.5; cursor: not-allowed; }

/* 分栏手柄：平时不可见，悬停/拖动/聚焦时才显形（与 SessionPreviewPane 一致） */
.wb-resize {
  position: absolute; top: 0; bottom: 0; width: 6px;
  z-index: var(--z-sticky);
  cursor: col-resize; background: transparent;
  transition: background-color var(--dur-fast) var(--ease-out);
  touch-action: none;
}
.wb-resize.handle-left { left: -3px; }
.wb-resize.handle-right { right: -3px; }
.wb-resize:hover,
.workbench-panel.resizing .wb-resize { background: var(--primary-bg); }
.wb-resize:focus-visible { outline: 2px solid var(--primary); outline-offset: -2px; }
.workbench-panel.resizing { user-select: none; }
/* F5：提交历史 */
.wb-history-head {
  display: flex; align-items: center; gap: 8px; padding: 6px 10px;
  font-size: var(--fs-xs); color: var(--text-tertiary);
  border-bottom: var(--hairline-width) solid var(--border-subtle);
}
.wb-branch { font-family: var(--font-mono, monospace); color: var(--text-secondary); }
.wb-sync { display: inline-flex; gap: 6px; }
.wb-sync.muted { font-style: italic; }
.wb-commit { gap: 8px; }
.wb-commit-sha {
  flex: none; font-family: var(--font-mono, monospace);
  font-size: var(--fs-xs); color: var(--text-tertiary);
}
.wb-commit-author {
  flex: none; margin-inline-start: auto;
  font-size: var(--fs-xs); color: var(--text-tertiary);
}
/* F6：内容搜索 */
.wb-search {
  display: flex; align-items: center; gap: 4px; padding: 4px 8px;
  border-bottom: var(--hairline-width) solid var(--border-subtle);
}
.wb-search-input {
  flex: 1; min-width: 0; font-size: var(--fs-xs);
  padding: 3px 8px; border-radius: var(--radius-sm);
  border: var(--hairline-width) solid var(--border-subtle);
  background: var(--bg-card); color: var(--text-primary);
}
.wb-search-input:focus-visible { outline: var(--focus-ring-width) solid var(--focus-ring-color); outline-offset: 1px; }
.wb-hit { flex-direction: column; align-items: stretch; gap: 0; }
.wb-hit-path {
  font-family: var(--font-mono, monospace); font-size: var(--fs-xs);
  color: var(--text-tertiary); direction: ltr;
}
.wb-hit-text {
  font-size: var(--fs-xs); color: var(--text-secondary);
  overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
}
.wb-code :deep(.code-line.line-focus) { background: var(--warning-bg, var(--primary-bg)); }
/* F4：本回合改动 */
.wb-turn { border-bottom: var(--hairline-width) solid var(--border-subtle); padding-bottom: 4px; }
.wb-turn-head {
  display: flex; align-items: center; gap: 6px; padding: 4px 10px;
  font-size: var(--fs-xs); color: var(--text-tertiary);
}
.wb-turn-head > span { flex: 1; min-width: 0; }

/* ── N8：推送 / PR ── */
.wb-delivery {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  margin: var(--space-3) 0;
  padding: var(--space-3);
  border: var(--hairline-width) solid var(--border-card, var(--border));
  border-radius: var(--sig-radius-card);
  background: var(--bg-card);
}
.wb-delivery-head { display: flex; align-items: baseline; gap: var(--space-2); flex-wrap: wrap; font-weight: var(--fw-medium); color: var(--text-primary); }
.wb-delivery-hint { margin: 0; color: var(--text-tertiary); font-size: var(--fs-xs); line-height: 1.5; }
.wb-delivery-row { display: flex; align-items: flex-end; gap: var(--space-2); flex-wrap: wrap; }
.wb-delivery-field { display: flex; flex-direction: column; gap: 4px; color: var(--text-secondary); font-size: var(--fs-xs); }
.wb-delivery-field select,
.wb-delivery-field input { max-width: 220px; }
.wb-delivery-grow { flex: 1; min-width: 160px; }
.wb-delivery-grow input { max-width: none; width: 100%; }
.wb-pr { display: flex; flex-direction: column; gap: var(--space-2); padding-top: var(--space-2); border-top: var(--hairline-width) solid var(--border-card, var(--border)); }
.wb-pr textarea { width: 100%; resize: vertical; }
.wb-pr-link { color: var(--primary); font-size: var(--fs-xs); overflow-wrap: anywhere; }
</style>
