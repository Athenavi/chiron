<script setup lang="ts">
import { copyTextOrThrow } from '../../utils/clipboard'
import { ref, watch, nextTick, computed, onErrorCaptured, onMounted, onUpdated, onBeforeUnmount } from 'vue'
import { ArrowDownOutlined } from '@ant-design/icons-vue'
import MessageItem from './MessageItem.vue'
import FoldHeader from './FoldHeader.vue'
import type { ChatItem, TextItem } from './chat-types'
import { throttleRaf } from './chat-types'
import { createTranscriptViewport } from './transcriptViewport'
import { captureAnchor, resolveRestoreOffset, type RowRect } from './transcriptAnchor'
import { createLedger } from './transcriptMeasurementLedger'
import {
  applyMeasurements,
  buildGeometry,
  computeWindowRange,
  coversViewport,
  toSegments,
  type WindowRange,
} from './transcriptWindow'
import {
  DEFAULT_RESIDENT_TAIL_TURNS,
  itemKey,
  projectTranscript,
  type FoldKey,
  type ProjectedRow,
  type TurnProjectionCache,
} from './transcriptProjection'
import { readFolds, writeFold } from './transcriptFolds'

import { useI18n } from 'vue-i18n'

const { t, locale } = useI18n()

const props = defineProps<{
  items: ChatItem[]
  loading: boolean
  focusIndex?: number | null   // 跳转目标（用户消息索引）
  focusToken?: number          // 递增触发跳转
  hasMore?: boolean            // P 性能：是否还有更早的消息
  loadingEarlier?: boolean     // P 性能：正在加载更早消息
  /** 上一次拉取更早消息失败（可重试）。与"没有更多"是两回事，不能都静默。 */
  earlierLoadFailed?: boolean
  /** P2-E: 首次加载会话历史时的骨架屏 */
  initialLoading?: boolean
  /** 行尺寸测量（默认 offsetHeight）。注入点让窗口化逻辑可在无布局环境下被测试。 */
  measureRow?: (el: HTMLElement) => number
  /** 视口高度（默认 el.clientHeight）。同样为可测性保留注入点。 */
  viewportHeight?: number
  /** 常驻尾部**按行**兜底值：投影给出的回合对齐起点优先，此值只在无投影时使用。 */
  residentTailRows?: number
  /** 常驻尾部的回合数（含活跃回合）：折叠改变行数但不改变回合数，故按回合常驻更稳。 */
  residentTailTurns?: number
  /** 会话身份：折叠状态按会话持久化（切会话重读，避免继承上一会话的展开态）。 */
  sessionKey?: string
  /**
   * 当前会话所属项目 id；空串 = 不在项目里。
   *
   * 正文里的路径只在有项目时才标记成可点（没有"相对哪个根"的答案），
   * 所以这个值必须一路传到 `MessageItem`。
   */
  projectId?: string
  /**
   * 是否在工具结果上给「在对照栏中查看这个子 Agent」的入口。
   *
   * 只有**主对话流**能开对照栏，所以只有它传 true；参考栏与分享回放不传。
   * 这里不自己判断"有没有对照栏"：那取决于挂载它的视图，而不是列表本身。
   */
  canOpenSubagent?: boolean
  /** 行数超过该值才启用窗口化（小会话直接全量渲染，无风险）。 */
  windowingMinRows?: number
}>()

const emit = defineEmits<{
  (e: 'load-earlier'): void
  /** P1-1 用户消息编辑后重发 */
  (e: 'retry-from', itemId: string, text: string): void
  /** P1-1 助手消息重新生成 */
  (e: 'regenerate', itemId: string): void
  /** P2-F 停止后继续生成 */
  (e: 'continue', itemId: string): void
  /** P1-3 失败消息重试 */
  (e: 'retry-failed', itemId: string): void
  /** 选中文本：引用到输入框（由父组件转交给 ChatInput） */
  (e: 'quote-text', text: string): void
  /** 工具结果是某个子 Agent 的返回：请求在对照栏里定位到它 */
  (e: 'open-subagent', runId: string): void
  /** 回到这条用户消息（对话级 rewind），参数是后端消息 id */
  (e: 'rewind-to', messageId: string): void
}>()

const scrollRef = ref<HTMLDivElement | null>(null)
const stickToBottom = ref(true)
const highlightIndex = ref<number | null>(null)
const showBackToBottom = ref(false)
const unseenCount = ref(0)
/** fail-closed 降级开关：置位后停止一切窗口化与滚动编排，只做全量静态渲染。 */
const safeMode = ref(false)

const SCROLL_THRESHOLD = 120
const TOP_LOAD_THRESHOLD = 60
const DEFAULT_OVERSCAN_PX = 800
/** 无投影时的按行兜底；正常情况下由投影的回合对齐起点接管 */
const DEFAULT_RESIDENT_TAIL_ROWS = 40
/** 常驻行数上限：单个巨型回合不得把常驻预算撑爆 */
const RESIDENT_MAX_ROWS = 120
const DEFAULT_WINDOWING_MIN_ROWS = 150
/** 连续覆盖失败达到该次数即永久降级为全量渲染。 */
const COVER_FAILURE_LIMIT = 2

/**
 * 滚动单写者：本组件不再直接写 scrollTop，一律经 vp 提交意图，
 * 使"程序跟随"与"用户滚动"可归因（writer provenance），
 * 用户在阅读时自动跟随让位而不是把视口拽回底部。
 */
const vp = createTranscriptViewport({ leaseMs: 1200, bottomThreshold: SCROLL_THRESHOLD })

// ── 窗口化状态 ───────────────────────────────────────────────
const ledger = createLedger()
const measuredSizes = ref<ReadonlyMap<string, number>>(new Map())
const windowRange = ref<WindowRange>({ start: 0, end: 0, tailStart: 0, tailEnd: 0 })
/** 首次渲染先全量，挂载后测量再切窗口：避免首屏用未经测量的几何画出空白。 */
const fullRender = ref(true)
let coverFailures = 0

/* ── 新消息入场门控（CDS v1 §4.1.1）────────────────────────────
   只有"真的新到"的行才播一次入场：已见过的 id 记在 seenIds 里，所以窗口化滚出/滚回
   导致的**重新挂载**不会重播动画。
   两条额外规则：① 一次性冒出很多 id（切会话 / 载入历史）不播 —— 那是换了页面而不是来了新消息；
   ② 只看 id 不看内容，所以流式期间对同一行的内容更新不会反复触发。 */
const seenIds = new Set<string>(props.items.map(i => i.id).filter((x): x is string => !!x))
// seenIds 只用于"别重播入场动画"，不需要永久保存。长会话里无上限增长会随消息数
// 线性吃内存；超过上限时按插入顺序丢最早的（Set 保序），代价只是很久以后滚回
// 旧行可能重播一次动画。
const SEEN_IDS_LIMIT = 4000
function trimSeenIds() {
  if (seenIds.size <= SEEN_IDS_LIMIT) return
  const drop = seenIds.size - SEEN_IDS_LIMIT
  let n = 0
  for (const id of seenIds) {
    seenIds.delete(id)
    if (++n >= drop) break
  }
}
trimSeenIds()
const enteringIds = ref<Set<string>>(new Set())
let enterTimer: ReturnType<typeof setTimeout> | null = null
function noteEnteringRows() {
  const fresh: string[] = []
  for (const it of props.items) {
    if (it.id && !seenIds.has(it.id)) fresh.push(it.id)
  }
  if (fresh.length === 0) return
  for (const id of fresh) seenIds.add(id)
  trimSeenIds()
  if (fresh.length > 3) return   // 批量替换：不播
  const next = new Set(enteringIds.value)
  for (const id of fresh) next.add(id)
  enteringIds.value = next
  if (enterTimer) clearTimeout(enterTimer)
  enterTimer = setTimeout(() => { enteringIds.value = new Set() }, 420)
}
// 追加消息只改长度、换会话/重载换引用 —— 两个都要听，否则其中一路会漏
watch(() => props.items.length, noteEnteringRows)
watch(() => props.items, noteEnteringRows)
onBeforeUnmount(() => {
  if (enterTimer) clearTimeout(enterTimer)
  railObserver?.disconnect()
  railObserver = null
})

/** 用户输入早于 scroll 事件到达：提前取得租约，避免流式增长抢走阅读位置。 */
function onUserInput() {
  vp.noteUserInput()
}

/**
 * 子组件渲染异常时降级（fail-closed）：本会话不再做窗口化与滚动编排，
 * 只保留全量静态渲染 —— 避免"渲染失败 + 窗口/编排写入"叠加成空白视口。
 */
onErrorCaptured((err) => {
  if (!safeMode.value) {
    safeMode.value = true
    console.error(t('errors.messagelist_render_error_fell_back_to_full_static_render'), err)
  }
  return false   // 已处理，不再向上冒泡导致整页白屏
})

function isUserAnchor(item: ChatItem | undefined): boolean {
  return !!item && item.kind === 'text' && item.role === 'user'
}

// ── 投影层 ───────────────────────────────────────────────────
// 渲染行序列由 projection 产出（key 规则、回合与工具组结构都在那里定义）。
// grouped 模式注入折叠头并剔除被折叠的行；窗口几何只认「行序列 + key」，无需改动。
const folds = ref<Map<FoldKey, boolean>>(readFolds(props.sessionKey ?? ''))
// 已完成回合的投影缓存：流式只更新最后一轮，前面的回合不必每 token 重投影。
// 会话、折叠、语言任一变化都可能改变行结构/文案 ⇒ 整表失效。
const projectionCache: TurnProjectionCache = new Map()
watch(() => props.sessionKey, key => {
  folds.value = readFolds(key ?? '')
  projectionCache.clear()
})
watch(locale, () => projectionCache.clear())

const projection = computed(() => projectTranscript({
  items: props.items,
  mode: 'grouped',
  folds: folds.value,
  residentTailTurns: props.residentTailTurns ?? DEFAULT_RESIDENT_TAIL_TURNS,
  cache: projectionCache,
  // 生命周期信号（§4.7）：`loading` 为 false 时**没有**活跃回合 ——
  // 否则"不带 token 的 done"会让最后一轮永远显示 running。
  running: props.loading,
}))
const rows = computed(() => projection.value.rows)

/** 常驻尾部起点由投影按回合给出：折叠改变行数但不改变回合数，按行计数会漂移。 */
const residentTailStart = computed(() => {
  const list = rows.value
  for (let i = 0; i < list.length; i++) if (list[i]?.resident) return i
  // 没有回合身份的行（实时流 / 旧数据）退化为按行常驻，语义与引入投影前一致
  return Math.max(0, list.length - (props.residentTailRows ?? DEFAULT_RESIDENT_TAIL_ROWS))
})

/** 折叠/展开：几何会变，必须先按锚点定位再提交（顺序反了会先闪一下再跳回）。 */
async function toggleFold(fold: FoldKey) {
  const el = scrollRef.value
  const open = projection.value.folds.get(fold) ?? false
  const next = new Map(folds.value)
  next.set(fold, !open)
  projectionCache.clear()
  const anchor = el ? captureAnchor(collectRows(el)) : null
  folds.value = next
  writeFold(props.sessionKey ?? '', fold, !open)
  if (!el) return
  await nextTick()
  if (anchor) {
    const offset = resolveRestoreOffset(anchor, collectRows(el), el.scrollTop)
    // 折叠使总高变小时浏览器会改写 scrollTop，故走结构性写入（按真实落点登记 provenance）
    if (offset !== null) vp.afterStructuralChange(el, offset)
  }
  measureMountedRows()
  recomputeWindow()
}

// ── 窗口计算 ─────────────────────────────────────────────────
const measure = (el: HTMLElement): number =>
  props.measureRow ? props.measureRow(el) : el.offsetHeight

const viewportHeightOf = (el: HTMLElement): number =>
  props.viewportHeight ?? el.clientHeight

const rowSpecs = computed(() => rows.value.map(row => ({ key: row.key, kind: row.kind })))
const geometry = computed(() => buildGeometry(applyMeasurements(rowSpecs.value, measuredSizes.value)))

/** 小会话与降级态一律全量渲染。 */
const windowingEnabled = computed(() =>
  !safeMode.value &&
  rows.value.length > (props.windowingMinRows ?? DEFAULT_WINDOWING_MIN_ROWS))

/** 当前渲染的连续段落；全量渲染时是一段覆盖整表。 */
const renderSegments = computed(() =>
  fullRender.value
    ? [{ start: 0, end: rows.value.length }]
    : toSegments(windowRange.value))

/**
 * 渲染节点序列：行 + 段间占位。
 * 占位让未挂载部分仍占用真实高度，滚动条才不会跳；全量渲染时不含任何占位。
 */
const renderNodes = computed(() => {
  const geo = geometry.value
  const full = fullRender.value
  const nodes: Array<
    { kind: 'spacer'; height: number; key: string } |
    { kind: 'row'; row: ProjectedRow; key: string }
  > = []
  let cursor = 0
  renderSegments.value.forEach((seg, si) => {
    const gap = (geo.offsets[seg.start] ?? 0) - cursor
    if (!full && gap > 0) nodes.push({ kind: 'spacer', height: gap, key: `gap:${si}` })
    for (let i = seg.start; i < seg.end; i++) {
      const row = rows.value[i]
      if (!row) continue
      nodes.push({ kind: 'row', row, key: row.key })
    }
    cursor = geo.offsets[seg.end] ?? cursor
  })
  const tailGap = full ? 0 : Math.max(0, geo.total - cursor)
  if (tailGap > 0) nodes.push({ kind: 'spacer', height: tailGap, key: 'gap:tail' })
  return nodes
})

/**
 * 提交窗口区间。全量渲染（`fullRender`）只关心 [start, end)：此时尾部区间无意义，
 * 显式置 0 而不是让调用方补字段，避免"缺字段"的字面量绕过类型检查。
 */
function setRange(next: WindowRange | { start: number; end: number }) {
  const cur = windowRange.value
  if (cur.start === next.start && cur.end === next.end) return   // 避免无变化赋值触发重渲染循环
  const tailStart = 'tailStart' in next ? next.tailStart : 0
  const tailEnd = 'tailEnd' in next ? next.tailEnd : 0
  windowRange.value = { start: next.start, end: next.end, tailStart, tailEnd }
}

/**
 * 重算窗口。覆盖判定不通过时**退回全量渲染**（绝不提交未覆盖的窗口），
 * 连续失败达到阈值则永久降级 —— 宁可慢，也不留空白。
 */
function recomputeWindow() {
  const el = scrollRef.value
  if (!el || !windowingEnabled.value) {
    fullRender.value = true
    setRange({ start: 0, end: rows.value.length })
    return
  }
  const n = rows.value.length
  const geo = geometry.value
  const scrollTop = el.scrollTop
  const viewportHeight = viewportHeightOf(el)
  const range = computeWindowRange(geo, n, scrollTop, viewportHeight, {
    overscanPx: DEFAULT_OVERSCAN_PX,
    residentTail: props.residentTailRows ?? DEFAULT_RESIDENT_TAIL_ROWS,
    residentTailStart: residentTailStart.value,
    residentMaxRows: RESIDENT_MAX_ROWS,
  })
  if (!coversViewport(geo, range, scrollTop, viewportHeight)) {
    if (++coverFailures >= COVER_FAILURE_LIMIT) {
      safeMode.value = true
      console.warn(t('errors.messagelist_windowing_failed_repeatedly_fell_back_to_full_render'))
    }
    fullRender.value = true
    setRange({ start: 0, end: n })
    return
  }
  coverFailures = 0
  fullRender.value = false
  setRange(range)
}

/** 测量已挂载的行并原子发布几何快照。 */
function measureMountedRows() {
  const el = scrollRef.value
  if (!el || !windowingEnabled.value || fullRender.value) return
  el.querySelectorAll<HTMLElement>('[data-item-key]').forEach((node) => {
    ledger.stage(node.dataset.itemKey as string, measure(node))
  })
  const snapshot = ledger.publish()
  if (snapshot) measuredSizes.value = snapshot
}

let windowRecomputePending = false
/** 滚动过程中按帧节流重算窗口。 */
function scheduleWindowRecompute() {
  if (windowRecomputePending) return
  windowRecomputePending = true
  const run = () => {
    windowRecomputePending = false
    recomputeWindow()
  }
  if (typeof requestAnimationFrame === 'function') requestAnimationFrame(run)
  else setTimeout(run, 16)
}

onMounted(() => {
  measureMountedRows()
  recomputeWindow()
  syncActiveQuestion()
  // 锚点条的高度上限取滚动容器的实测高度：窗口缩放、侧栏折叠、输入区变高
  // 都会改变它，所以用 ResizeObserver 跟随而不是只在挂载时算一次。
  syncRailMaxHeight()
  if (typeof ResizeObserver !== 'undefined' && scrollRef.value) {
    railObserver = new ResizeObserver(() => syncRailMaxHeight())
    railObserver.observe(scrollRef.value)
  }
})

/**
 * 更新后的「测量 + 窗口重算」**按帧合并**（2026-10-09，§4.3 的后半）。
 *
 * 原先 `onUpdated` 每次都全量跑 `measureMountedRows()`（`querySelectorAll` + 逐行
 * `offsetHeight`）+ `recomputeWindow()` —— 而**流式期间每个 delta 都会触发一次 updated**
 * ⇒ 一秒内几十次全量测量。滚动路径早就有 `scheduleWindowRecompute()` 做 rAF 节流，
 * **更新路径没有**（这正是 §4.3 记的那条）。
 *
 * 这里用仓库里现成的 `throttleRaf`（此前**零调用点**）：同一帧内多次 updated 只测量/重算一次。
 * **语义不变的部分**：测量仍发生在 DOM 更新**之后**（`onUpdated` 本身就是 post-flush，
 * 只是把读取推迟到下一帧、读的是同一份 DOM）；`syncActiveQuestion()` 仍**同步**执行 ——
 * 它很轻，且"提问导航条"随内容即时更新是可见行为，不该被并帧拖慢。
 */
const scheduleUpdateWork = throttleRaf(() => {
  measureMountedRows()
  recomputeWindow()
})

onUpdated(() => {
  scheduleUpdateWork()
  syncActiveQuestion()
})

// ── 提问导航条（≥2 个提问时出现；点击跳到该提问） ──
const questions = computed(() => {
  const out: { rowIndex: number; key: string; preview: string }[] = []
  rows.value.forEach((row, rowIndex) => {
    if (!isUserAnchor(row.item)) return
    const content = (row.item as TextItem).content || ''
    out.push({
      rowIndex,
      key: row.key,
      preview: content.replace(/\s+/g, ' ').trim().slice(0, 60) || t('chat.empty_message_2'),
    })
  })
  return out
})
const questionKeys = computed(() => new Set(questions.value.map(q => q.key)))
/** 当前视口内最靠上的提问（未进入视口时为 null） */
const activeQuestionKey = ref<string | null>(null)

/**
 * 鼠标/焦点落在第几条锚点上（null = 没有）。
 *
 * 用来做「近长远短」的律动：每条锚点的长度由它到悬停点的**距离**决定。
 * 纯 CSS 的 `:hover ~` 只能影响到后面的兄弟，做不出两侧对称的波形，
 * 所以距离必须在 JS 里算 —— 这点状态是唯一的代价。
 */
const railHoverIndex = ref<number | null>(null)

/**
 * 锚点条的可用高度上限 = 消息滚动容器的**实测高度**减去上下留白。
 *
 * 为什么不能用 `vh`：真正裁剪锚点条的是 `.message-list`（`overflow-y:auto` +
 * `contain: layout style`），它上方有标题栏、下方有输入区，实际高度远小于视口。
 * 用 `72vh` 做上限时，锚点条一旦超过容器高度就会被容器裁掉两端 ——
 * 而滚动条被刻意隐藏，用户看到的就是"提问多了就少了几条"。
 */
const railMaxHeight = ref('')
/** 可用高度（px 数值）。0 = 尚未测到，此时只用 CSS 兜底 */
const railCapPx = ref(0)
let railObserver: ResizeObserver | null = null

function syncRailMaxHeight() {
  const el = scrollRef.value
  if (!el) return
  // 只接受**有效**的可视高度。此前用 Math.max(96, …) 兜底，等于把
  // clientHeight=0（隐藏态、首帧未布局、骨架屏阶段）写成固定 96px。
  // 取不到就**不写**，让 CSS 的 calc(100dvh - 140px) 兜底。
  if (el.clientHeight <= 0) {
    railMaxHeight.value = ''
    railCapPx.value = 0
    return
  }
  const cap = el.clientHeight - 24
  railCapPx.value = cap
  railMaxHeight.value = `${Math.round(cap)}px`
}

/**
 * 锚点条的自适应几何：**保证所有锚点一次看全，不出现内部滚动**。
 *
 * 之前的问题不是定位错了，而是 `max-height` 比内容矮时 `.question-rail` 会
 * `overflow-y: auto`，而滚动条被刻意隐藏（`scrollbar-width: none` +
 * `::-webkit-scrollbar { display:none }`）。结果就是"首尾都被裁、只剩中间一段"，
 * 且用户不知道还能滚 —— 鼠标滚轮能滚出来，正是内部滚动的证据。
 *
 * 所以这里按锚点数量反推尺寸：先试标准尺寸（高 3px、间距 6px），装不下就压
 * 间距，再装不下就压箭头本身的高度（下限 1.5px）。只有极端数量（>100 条）
 * 才会真的滚起来 —— 那时滚是唯一合理的取舍。
 */
const railStyle = computed<Record<string, string> | undefined>(() => {
  const style: Record<string, string> = {}
  if (railMaxHeight.value) style.maxHeight = railMaxHeight.value

  const n = questions.value.length
  const cap = railCapPx.value
  // 未测到高度：交给 CSS 兜底，锚点用标准尺寸
  if (n < 2 || cap <= 0) return Object.keys(style).length ? style : undefined

  const PAD = 16 // 上下 padding 各 8px
  const avail = Math.max(24, cap - PAD)
  const total = (h: number, gap: number): number => n * h + (n - 1) * gap

  let dotH = 3
  let gap = 6
  if (total(dotH, gap) > avail) {
    // 第一步：压缩间距到 1px
    gap = Math.max(1, (avail - n * dotH) / (n - 1))
    if (total(dotH, gap) > avail) {
      // 第二步：间距到底，再压缩锚点本身（保持可见下限 1.5px）
      gap = 1
      dotH = Math.max(1.5, (avail - (n - 1) * gap) / n)
    }
  }

  style.gap = `${gap.toFixed(2)}px`
  style['--rail-dot-h'] = `${dotH.toFixed(2)}px`
  return style
})

/**
 * 锚点长度：**近长远短**。
 *
 * 悬停某条时，它的波形以悬停点为中心向两侧衰减 —— 最近的最长、越远越短，
 * 读起来像一条被拨动的音轨。用 `1 + d * 0.6` 而不是线性 `1 + d`：
 * 线性衰减到第三条就完全看不出差别了，而 0.6 的系数让前三条仍有明显的层次。
 *
 * 没有悬停时所有非激活锚点等长；激活项（当前视口内的提问）略长，
 * 让"读到哪儿了"在不悬停时也看得见。
 */
function railWidth(index: number, active: boolean): string {
  const base = active ? 16 : 10
  const hover = railHoverIndex.value
  if (hover === null) return `${base}px`
  const peak = active ? 26 : 24
  const d = Math.abs(index - hover)
  return `${Math.round(base + (peak - base) / (1 + d * 0.6))}px`
}

function syncActiveQuestion() {
  const el = scrollRef.value
  if (!el || questions.value.length < 2) {
    activeQuestionKey.value = null
    return
  }
  const cTop = el.getBoundingClientRect().top
  let active: string | null = null
  el.querySelectorAll<HTMLElement>('[data-item-key]').forEach((node) => {
    if (active) return
    const key = node.dataset.itemKey
    if (!key || !questionKeys.value.has(key)) return
    if (node.getBoundingClientRect().bottom > cTop) active = key
  })
  activeQuestionKey.value = active
}

/**
 * 跳到某条提问。走单写者而不是 scrollIntoView：几何偏移是行序列坐标系，
 * 未挂载的行（窗口化把历史行换成了占位）同样能定位，且不绕过滚动归因。
 */
function jumpToRow(rowIndex: number) {
  const el = scrollRef.value
  if (!el) return
  const offset = geometry.value.offsets[rowIndex]
  if (offset === undefined) return
  stickToBottom.value = false
  vp.release()                     // 用户显式跳转：租约作废，写入立即生效
  vp.restore(el, Math.max(0, offset))
  recomputeWindow()
  syncActiveQuestion()
}

// ── 选中文本操作菜单 ─────────────────────────────────────────
// 菜单按内容坐标定位（含 scrollTop 补偿），滚动时关闭：跟着内容漂移的菜单没有意义。
const selectionText = ref('')
const selectionAt = ref<{ x: number; y: number; below: boolean } | null>(null)

function closeSelectionMenu() {
  if (!selectionAt.value) return
  selectionText.value = ''
  selectionAt.value = null
}

function onSelectionUp() {
  const el = scrollRef.value
  const sel = typeof window === 'undefined' ? null : window.getSelection()
  const text = sel ? sel.toString().trim() : ''
  if (!el || !sel || !text || sel.rangeCount === 0) {
    closeSelectionMenu()
    return
  }
  const range = sel.getRangeAt(0)
  // 只接管消息区内的选区：输入框、代码块内走浏览器原生行为
  if (!el.contains(range.commonAncestorContainer)) {
    closeSelectionMenu()
    return
  }
  const rect = range.getBoundingClientRect()
  const host = el.getBoundingClientRect()
  const above = rect.top - host.top > 44
  selectionText.value = text
  selectionAt.value = {
    x: rect.left + rect.width / 2 - host.left,
    y: above ? rect.top - host.top + el.scrollTop - 8 : rect.bottom - host.top + el.scrollTop + 8,
    below: !above,
  }
}

async function copySelection() {
  const text = selectionText.value
  closeSelectionMenu()
  try {
    await copyTextOrThrow(text)
  } catch { /* 剪贴板权限被拒：用户仍可用系统快捷键 */ }
}

function quoteSelection() {
  const text = selectionText.value
  closeSelectionMenu()
  if (text) emit('quote-text', text)
}

// ── 滚动与锚点 ───────────────────────────────────────────────
function onScroll() {
  const el = scrollRef.value
  if (!el) return
  vp.handleScroll(el)              // 归因：确认程序写入 / 判定用户滚动并夺取租约
  closeSelectionMenu()
  const atBottom = vp.isAtBottom(el)
  stickToBottom.value = atBottom
  if (atBottom) {
    showBackToBottom.value = false
    unseenCount.value = 0
  } else {
    showBackToBottom.value = true
  }
  // 失败后不自动重试：hasMore 保持 true 是为了让"点击重试"可用，但触顶自动重发
  // 会在网络持续不可用时空转（每次滚动都打一次请求）。重试必须由人明确触发。
  if (props.hasMore && !props.loadingEarlier && !props.earlierLoadFailed && el.scrollTop <= TOP_LOAD_THRESHOLD) {
    emit('load-earlier')
  }
  syncActiveQuestion()
  scheduleWindowRecompute()
}

/** 收集当前渲染行的几何（相对滚动容器视口顶部），供锚点计算使用。 */
function collectRows(el: HTMLElement): RowRect[] {
  const cTop = el.getBoundingClientRect().top
  const out: RowRect[] = []
  el.querySelectorAll<HTMLElement>('[data-item-key]').forEach((n) => {
    const r = n.getBoundingClientRect()
    out.push({ key: n.dataset.itemKey as string, top: r.top - cTop, bottom: r.bottom - cTop })
  })
  return out
}

/** 上一次渲染的首项 key：用于把「头部插入」与「尾部追加」区分开。 */
let lastHeadKey: string | null = null

// 列表长度变化：头部插入（历史分页）保持视口锚点；尾部追加按贴底意图跟随
watch(() => props.items.length, async (n, prev) => {
  const el = scrollRef.value
  const headKey = props.items.length ? itemKey(props.items[0], 0) : null
  const grew = typeof prev === 'number' && n > prev
  const prepended = grew && lastHeadKey !== null && headKey !== lastHeadKey
  lastHeadKey = headKey
  if (!el || safeMode.value) return

  if (prepended) {
    // prepend 前（DOM 仍为旧状态）捕获锚点，更新后按锚点行还原视口。
    // 锚点法只依赖锚点行自身位置，因此对"窗口化导致总高度变化"免疫。
    const anchor = captureAnchor(collectRows(el))
    await nextTick()
    if (anchor) {
      const offset = resolveRestoreOffset(anchor, collectRows(el), el.scrollTop)
      if (offset !== null) vp.restore(el, offset)
    }
    return
  }

  if (!stickToBottom.value) {
    if (grew) unseenCount.value += n - (prev as number)
    return
  }
  await nextTick()
  // 经单写者跟随：用户租约未过期时会被拒绝（不抢用户正在阅读的位置）
  vp.follow(el)
})

function scrollToBottom() {
  const el = scrollRef.value
  if (!el) return
  vp.release()                     // 用户显式要求回底：租约作废，跟随立即生效
  vp.follow(el)
  stickToBottom.value = true
  showBackToBottom.value = false
  unseenCount.value = 0
}

// 对外只暴露"意图"，**不暴露元素**：父组件（会话加载完成后回底）必须走单写者，
// 否则直接写 `.message-list` 的 scrollTop 会绕过输入租约与 writer provenance
// （契约见本文件顶部的 transcriptViewport 单写者说明）。
defineExpose({ scrollToBottom })

// 跳转（轨迹面板 / 提问导航条 / 会话内检索）：滚动到目标行 + 高亮闪烁
watch(() => props.focusToken, async () => {
  if (props.focusIndex == null) return
  await nextTick()
  // 匹配任意文本行（不只用户消息）：会话内检索要能跳到助手回复上。
  // 走单写者的几何偏移：窗口化把历史行换成占位后，目标行可能未挂载，DOM 查询会落空。
  const rowIndex = rows.value.findIndex(row => row.index === props.focusIndex && row.item?.kind === 'text')
  if (rowIndex >= 0) jumpToRow(rowIndex)
  highlightIndex.value = props.focusIndex
  setTimeout(() => { if (highlightIndex.value === props.focusIndex) highlightIndex.value = null }, 2000)
})

const badgeText = computed(() => (unseenCount.value > 99 ? '99+' : String(unseenCount.value)))
</script>

<template>
  <!-- 外层定位容器：**锚点必须在这里，不能放进下面那个滚动容器**。
       滚动容器里的元素（无论 sticky 还是 absolute）都会随内容一起滚走，
       这正是"向上滚动时锚点飞走"的根因。 -->
  <div class="message-list-wrap">
    <div
      ref="scrollRef"
      class="message-list scroll-fade-top"
      @scroll.passive="onScroll"
      @wheel.passive="onUserInput"
      @touchstart.passive="onUserInput"
      @mouseup="onSelectionUp"
    >
      <!-- P2-E: 首次加载骨架屏 -->
      <div
        v-if="initialLoading"
        class="skeleton-list"
      >
        <div
          v-for="n in 4"
          :key="n"
          class="skeleton-msg"
          :class="n % 2 === 0 ? 'user' : 'assistant'"
        >
          <div
            class="skeleton-avatar skeleton"
            data-motion="wave"
            :style="{ '--skel-i': 0 }"
          />
          <div class="skeleton-lines">
            <div
              class="skeleton-line skeleton"
              data-motion="wave"
              :style="{ width: 60 + (n * 7) % 30 + '%', '--skel-i': 1 }"
            />
            <div
              class="skeleton-line skeleton"
              data-motion="wave"
              :style="{ width: 80 + (n * 11) % 15 + '%', '--skel-i': 2 }"
            />
          </div>
        </div>
      </div>
      <div
        v-else-if="items.length === 0"
        class="list-empty-placeholder"
      />

      <!-- P 性能：触顶加载更早（infinite scroll）。
         失败与"没有更多"必须可区分：前者给一个可点的重试，后者整块消失。 -->
      <div
        v-if="props.hasMore || props.loadingEarlier"
        class="earlier-loader"
      >
        <template v-if="props.loadingEarlier">
          <span class="loading-dots"><span /><span /><span /></span>
        </template>
        <button
          v-else-if="props.earlierLoadFailed"
          type="button"
          class="earlier-retry"
          @click="emit('load-earlier')"
        >
          {{ $t('chat.load_earlier_failed_retry') }}
        </button>
        <span v-else>{{ $t('chat.load_earlier_messages') }}</span>
      </div>

      <!-- 消息列表：窗口化渲染（只挂载窗口内的行，其余用 spacer 占位）。
         所有 item 类型统一交给 MessageItem 按 kind 分发（text / reasoning /
         tool_call / tool_result / turn_stats / date_divider），此处只额外处理
         kb_hits（统一任务模式的专属标签，不属于 ChatItem 联合类型） -->
      <div class="message-container">
        <template
          v-for="node in renderNodes"
          :key="node.key"
        >
          <!-- 段间与首尾占位：未挂载部分仍占真实高度，滚动条不跳 -->
          <div
            v-if="node.kind === 'spacer'"
            class="window-spacer"
            :style="{ height: (node as any).height + 'px' }"
          />
          <!-- data-item-key：锚点定位用的稳定身份（不能被内容补丁改写） -->
          <div
            v-else
            class="chat-row"
            :data-item-key="node.key"
          >
            <!-- 折叠头行（回合 / 工具组）：身份来自投影的 header.fold，点击切换折叠态 -->
            <FoldHeader
              v-if="(node as any).row.header"
              :header="(node as any).row.header"
              @toggle="toggleFold((node as any).row.header.fold)"
            />
            <MessageItem
              v-else-if="(node as any).row.item.kind !== 'kb_hits'"
              :item="(node as any).row.item"
              :session-id="props.sessionKey"
              :project-id="props.projectId"
              :anchor-key="isUserAnchor((node as any).row.item) ? (node as any).row.index : undefined"
              :highlighted="highlightIndex === (node as any).row.index"
              :entering="enteringIds.has((node as any).row.item.id ?? '')"
              :can-open-subagent="props.canOpenSubagent"
              can-rewind
              @retry-from="(id: string, text: string) => emit('retry-from', id, text)"
              @regenerate="(id: string) => emit('regenerate', id)"
              @continue="(id: string) => emit('continue', id)"
              @retry-failed="(id: string) => emit('retry-failed', id)"
              @quote="(text: string) => emit('quote-text', text)"
              @open-subagent="(runId: string) => emit('open-subagent', runId)"
              @rewind-to="(messageId: string) => emit('rewind-to', messageId)"
            />
            <div
              v-else
              class="kb-hits-tag"
            >
              <span class="kb-hits-text">{{ $t('knowledge.referenced_knowledge_base_n', { n: (node as any).row.item.count || 1 }) }}</span>
              <a
                v-if="(node as any).row.item.kb_id"
                class="kb-hits-link"
                href="#"
                :title="$t('knowledge.view_referenced_knowledge_base')"
                @click.prevent
              >{{ $t('knowledge.view_knowledge_base') }}</a>
            </div>
          </div>
        </template>
      </div>

      <div
        v-if="loading"
        class="loading-indicator"
      >
        <span class="loading-dots"><span /><span /><span /></span>
      </div>

      <!-- 回到底部按钮：离开底部时显示 + 新消息未读徽标（deepseek bottom-follow 语义补充） -->
      <Transition name="back-fade">
        <button
          v-if="showBackToBottom"
          class="back-to-bottom"
          type="button"
          :title="unseenCount ? $t('chat.back_to_bottom_n_new_messages', { n: unseenCount }) : $t('common.back_to_bottom')"
          @click="scrollToBottom"
        >
          <ArrowDownOutlined />
          <span
            v-if="unseenCount"
            class="back-badge"
          >{{ badgeText }}</span>
        </button>
      </Transition>

      <!-- 选中文本操作菜单：按内容坐标定位（.message-list 的 layout containment 是定位上下文） -->
      <div
        v-if="selectionAt"
        class="selection-menu"
        :class="{ below: selectionAt.below }"
        :style="{ left: selectionAt.x + 'px', top: selectionAt.y + 'px' }"
        role="menu"
      >
        <button
          class="sel-btn"
          type="button"
          role="menuitem"
          @click="copySelection"
        >
          {{ $t('common.copy') }}
        </button>
        <button
          class="sel-btn"
          type="button"
          role="menuitem"
          @click="quoteSelection"
        >
          {{ $t('common.quote_to_input_box') }}
        </button>
      </div>
    </div><!-- /.message-list 滚动容器 -->

    <!-- 提问导航条：在**滚动容器之外**，所以固定不动。
         之前放在滚动容器内部，无论 sticky 还是 absolute 都会随内容滚走。 -->
    <div
      v-if="questions.length >= 2"
      class="question-rail-host"
    >
      <nav
        class="question-rail"
        :aria-label="$t('common.question_navigation')"
        :style="railStyle"
        @mouseleave="railHoverIndex = null"
        @focusout="railHoverIndex = null"
      >
        <button
          v-for="(q, i) in questions"
          :key="q.key"
          class="rail-dot"
          :class="{ active: q.key === activeQuestionKey }"
          type="button"
          :style="{ width: railWidth(i, q.key === activeQuestionKey) }"
          :title="q.preview"
          :aria-label="$t('common.jump_to_question_preview', { preview: q.preview })"
          @mouseenter="railHoverIndex = i"
          @focus="railHoverIndex = i"
          @click="jumpToRow(q.rowIndex)"
        />
      </nav>
    </div>
  </div><!-- /.message-list-wrap -->
</template>

<style scoped>
/* 外层定位容器：承接原 `.message-list` 的 flex 占位，同时作为锚点的定位基准。
 *
 * 为什么需要这一层：锚点必须**在滚动容器之外**才能固定不动。
 * 放在 `.message-list`（`overflow-y: auto`）内部时，无论 `sticky` 还是
 * `absolute`，都会随内容一起滚走 —— 这正是"向上滚动时锚点飞走"的根因。 */
.message-list-wrap { flex: 1; min-height: 0; position: relative; display: flex; }
.message-list { flex: 1; min-width: 0; overflow-y: auto; position: relative; contain: layout style; }
.list-empty-placeholder { height: 24px; }

/* P2-E: 首屏骨架屏 */
.skeleton-list { padding: 16px 24px; }
.skeleton-msg { display: flex; gap: 12px; margin-bottom: 24px; }
.skeleton-msg.user { flex-direction: row-reverse; }
/* 骨架形状只留几何；呼吸 + 扫光由 style.css 的 .skeleton 一族提供（统一语言） */
.skeleton-avatar { width: 28px; height: 28px; border-radius: 50%; flex-shrink: 0; }
.skeleton-lines { flex: 1; display: flex; flex-direction: column; gap: 8px; max-width: 70%; }
.skeleton-msg.user .skeleton-lines { align-items: flex-end; }
.skeleton-line { height: 14px; border-radius: var(--radius-sm); }
.skeleton-line:nth-child(2) { animation-delay: var(--dur-normal); }
@media (prefers-reduced-motion: reduce) {
  .skeleton-avatar, .skeleton-line,
  .skeleton-avatar::after, .skeleton-line::after { animation: none; }
}
/* ── 移动端：骨架屏间距/头像压缩 ── */
@media (max-width: 768px) {
  .skeleton-list { padding: 12px 16px; }
  .skeleton-msg { gap: 10px; margin-bottom: 18px; }
  .skeleton-avatar { width: 24px; height: 24px; }
  .skeleton-lines { max-width: 85%; }
}
@media (max-width: 576px) { .skeleton-list { padding: 10px 12px; } }
.earlier-loader { display: flex; align-items: center; justify-content: center; gap: 6px; height: 36px; font-size: var(--fs-xs); color: var(--text-tertiary); }
.earlier-retry { border: 0; background: none; padding: 0; font: inherit; color: var(--primary-color, inherit); cursor: pointer; }
.earlier-retry:hover { text-decoration: underline; }
/* 消息容器：正常文档流，不遮挡 */
.message-container { width: 100%; }
/* 行容器：仅承载锚点身份，不引入布局变化（无 margin/padding） */
.chat-row { width: 100%; }
/* 窗口占位：只提供高度，不参与锚点身份收集 */
.window-spacer { width: 100%; flex: none; }
.loading-indicator { display: flex; justify-content: center; gap: 6px; padding: 14px 0; }
/* 三点波浪的形状/节奏由全局 .loading-dots 提供（CDS v1 §3.2.1，见 src/style.css） */
.back-to-bottom {
 position: sticky; bottom: 16px; left: calc(50% - 22px); width: 44px; height: 44px; border-radius: 50%; border: var(--hairline-width) solid var(--border); background: var(--bg-card); color: var(--text-secondary); cursor: pointer; box-shadow: var(--sig-shadow-card); display: flex; align-items: center; justify-content: center; z-index: var(--z-sticky); 
  transition: color var(--dur-fast) ease, background-color var(--dur-fast) ease, border-color var(--dur-fast) ease;
}
.back-to-bottom:hover { color: var(--primary); border-color: var(--primary); }
.back-badge { position: absolute; top: -4px; right: -4px; min-width: 18px; height: 18px; padding: 0 4px; border-radius: 9px; background: var(--primary); color: var(--on-solid); font-size: var(--fs-xs); line-height: 18px; text-align: center; }
.back-fade-enter-active, .back-fade-leave-active { transition: opacity var(--dur-normal), transform var(--dur-normal); }
.back-fade-enter-from, .back-fade-leave-to { opacity: 0; transform: translateY(8px); }

/* 提问导航条：**绝对定位铺满滚动容器**，锚点条在其中垂直居中。
 *
 * 为什么 `inset: 0` 而不是 `sticky + height: 0`：这是实测结论，不是推测。
 * 浏览器实测（容器 420px、30 条锚点）：
 *   - 旧方案 sticky + height:0 → 锚点条被压成 **17px**，内部却有 **264px** 可滚内容；
 *   - 新方案 absolute + inset:0 → 锚点条 **281px**，内部可滚 **0**。
 * 旧方案下用户看到的正是"首尾都被截、只剩中间一段，滚轮却能滚出其他锚点"——
 * 零高度宿主把子元素压塌，多出来的部分变成**内部滚动**，而滚动条被刻意隐藏
 * （`scrollbar-width: none` + `::-webkit-scrollbar`），所以看不出还能滚。
 * 铺满容器后高度**完全由容器决定**，不依赖 vh、不依赖 JS。
 *
 * `.message-list` 已是 `position: relative`，绝对定位相对它的 padding box，
 * 尺寸等于可视区高度且不随内部滚动移动。 */
.question-rail-host {
  position: absolute; inset: 0;
  display: flex; align-items: center; justify-content: flex-end;
  pointer-events: none; z-index: var(--z-sticky);
}
.question-rail {
  pointer-events: auto;
  display: flex; flex-direction: column; align-items: center; gap: 6px;
  /* 上限相对宿主（= 容器可视高度），而不是视口：这是"装得下"的关键。
     JS 的 railStyle 会在数量过多时进一步压缩间距与锚点高度。 */
  max-height: 100%;
  overflow-y: auto;
  margin-inline-end: 8px; padding: 8px 6px;
  border: var(--hairline-width) solid var(--border-card); border-radius: var(--radius-full);
  background: color-mix(in srgb, var(--bg-card) 88%, transparent);
  box-shadow: var(--sig-shadow-card);
  scrollbar-width: none;
  /* 进出场：锚点条是浮层，出现/消失要跟上界面节奏，不能突然弹出 */
  transition: opacity var(--dur-fast) var(--ease-out);
}
.question-rail:focus-within { background: var(--bg-card); }
.question-rail::-webkit-scrollbar { display: none; }
/* 小横条：高度固定、**宽度由 JS 按到悬停点的距离算**（近长远短）。
   宽度写在行内样式里，这里只给不悬停时的兜底值与过渡。 */
.rail-dot {
  flex: none; width: 10px; height: var(--rail-dot-h, 3px); padding: 0;
  border: none; border-radius: var(--radius-full);
  background: var(--text-disabled);
  cursor: pointer;
  transition: width var(--dur-fast) var(--ease-out),
              background var(--dur-fast) var(--ease-out);
}
.rail-dot:hover { background: var(--text-secondary); }
.rail-dot.active { background: var(--primary); }
.rail-dot:focus-visible { outline: var(--focus-ring-width) solid var(--focus-ring-color); outline-offset: var(--focus-ring-offset); }
/* 减少动效偏好：律动是装饰，关掉过渡但这不改变「已读/未读」的表达 */
@media (prefers-reduced-motion: reduce) { .rail-dot { transition: none; } }
@media (max-width: 768px) { .question-rail { display: none; } }   /* 窄屏优先保证内容宽度 */

/* 选中文本操作菜单：贴在选区上方（放不下则翻到下方） */
.selection-menu {
  position: absolute; z-index: var(--z-dropdown);
  display: flex; gap: 2px; padding: 3px;
  border: var(--hairline-width) solid var(--border-card); border-radius: var(--sig-radius-button);
  background: var(--bg-card); box-shadow: var(--sig-shadow-hover);
  transform: translate(-50%, -100%);
}
.selection-menu.below { transform: translate(-50%, 0); }
.sel-btn {
  border: none; background: none; color: var(--text-secondary);
  font-size: var(--fs-xs); line-height: 18px; padding: 3px 8px;
  border-radius: var(--radius-sm); cursor: pointer; white-space: nowrap;
  transition: color var(--dur-fast) ease, background-color var(--dur-fast) ease, border-color var(--dur-fast) ease;
}
.sel-btn:hover { background: var(--bg-hover); color: var(--text-primary); }
.sel-btn:focus-visible { outline: 2px solid var(--primary); outline-offset: -2px; }
</style>
