<script setup lang="ts">
import { computed, nextTick, ref, watch } from 'vue'
import { Button, Dropdown, Menu, MenuItem, MenuDivider, SubMenu, Modal, Input } from 'ant-design-vue'
import {
  SearchOutlined, CloseOutlined, LeftOutlined, DownOutlined,
  PlusOutlined, EllipsisOutlined, EditOutlined, PushpinOutlined,
  ShareAltOutlined, DeleteOutlined, TagOutlined,
  ApartmentOutlined, BarChartOutlined,
} from '@ant-design/icons-vue'
import type { ContextChip } from './contextChips'
import { DEFAULT_KB_WEIGHT, KB_WEIGHT_MAX, KB_WEIGHT_MIN, clampKbWeight } from './contextChips'
import { formatRelativeTime } from './chat-types'
import type { ChatItem, ChatSession } from './chat-types'
import { mergeTagOptions, normalizeTag, TAG_MAX_LEN } from './sessionTags'
import SessionStatsPanel from './SessionStatsPanel.vue'
import BackgroundJobsPanel from './BackgroundJobsPanel.vue'
import ProjectSidebar from '../../views/sessionmap/ProjectSidebar.vue'
import PluginSurface from '../plugins/PluginSurface.vue'
import { parsePluginMessage } from '../plugins/pluginBridge'
import type { PluginSurfaceInfo } from '../plugins/pluginEntry'

import { useI18n } from 'vue-i18n'
const { t: tr } = useI18n()

const props = withDefaults(defineProps<{
  items: ChatItem[]
  selectedIndex: number | null
  open: boolean
  /** 面板视图：trajectory（主）/ sessions（会话历史）/ jobs（后台任务）/ plugin（插件 UI）。 */
  view: 'trajectory' | 'sessions' | 'jobs' | 'plugin'
  sessions: ChatSession[]
  activeSessionId: string
  /** 当前会话上下文芯片（知识库/Agent/技能/工作流，可移除） */
  contextChips?: ContextChip[]
  /** 正在流式运行的会话 id 集合：在侧栏会话行上显示呼吸心跳点 */
  runningSessionIds?: Set<string>
  /** 已内置且 `loadable + ui` 的插件包；为空时插件视图不出现（入口由父级隐藏）。 */
  pluginSurfaces?: PluginSurfaceInfo[]
}>(), {
  contextChips: () => [],
  runningSessionIds: () => new Set<string>(),
  pluginSurfaces: () => [],
})

const emit = defineEmits<{
  (e: 'focus', index: number): void
  (e: 'close'): void
  (e: 'update:view', view: 'trajectory' | 'sessions' | 'jobs' | 'plugin'): void
  /** 打开会话地图（整屏大窗格；由 ChatView 渲染，不在侧栏内嵌） */
  (e: 'open-map'): void
  (e: 'create', projectId?: string): void
  (e: 'switch', id: string): void
  (e: 'delete', id: string): void
  (e: 'rename', id: string, currentTitle: string): void
  (e: 'pin', id: string, pinned: boolean): void
  (e: 'share', id: string): void
  /** P3-D: 设置会话标签 */
  (e: 'tag', id: string, tag: string): void
  /** 移除单个上下文芯片（父级同步改写路由 query；同类可能还有其它值） */
  (e: 'remove-context', type: ContextChip['type'], value: string): void
  /** 调整某个知识库的检索权重（P1-8；父级写回 chip 与 runtime.context） */
  (e: 'kb-weight', value: string, weight: number): void
  /** 清空全部上下文（父级同步清空路由 query） */
  (e: 'clear-context'): void
  /** 项目归属发生变化（侧边栏绑定 / 移出 / 移动），父级需重查当前会话的项目 */
  (e: 'binding-changed'): void
  /** 插件 iframe 请求把选中文本引用回对话（来源已由 PluginSurface 校验） */
  (e: 'plugin-reference', text: string): void
}>()

const trajectoryQuery = ref('')
const sessionQuery = ref('')
const hoveredIndex = ref<number | null>(null)
// 当前展开菜单的会话行 id：菜单打开时行保持 hover 态
const menuSessionId = ref<string | null>(null)

// ── 插件 UI 面板：多个包时用顶部标签切换 ──
// 选中项只在「列表里还有它」时保留：插件包被下架 / 许可证被挡后，旧名字不能
// 继续指着一个不存在的 iframe（表现会是永远白屏）。
const activePluginName = ref('')
watch(
  () => props.pluginSurfaces,
  (list) => {
    if (!list.length) return
    if (!list.some(s => s.name === activePluginName.value)) activePluginName.value = list[0].name
  },
  { immediate: true },
)
const activePluginSurface = computed(
  () => props.pluginSurfaces.find(s => s.name === activePluginName.value) || props.pluginSurfaces[0] || null,
)

/**
 * iframe 消息的**第二道**校验：PluginSurface 只放行 `event.source === iframe`，
 * 这里再把形状收窄成宿主认识的消息（见 components/plugins/pluginBridge.ts）。
 * 消息不认识就丢弃 —— 插件是外部内容，不能让它的对象直接进入宿主状态。
 */
function onPluginMessage(data: unknown) {
  const message = parsePluginMessage(data)
  if (!message) return
  emit('plugin-reference', message.text)
}

// ── 抽屉模式判定（≤1024px）：触摸手势仅在抽屉模式下生效，桌面常驻面板不受影响 ──
const drawerMq = window.matchMedia('(max-width: 1024px)')
const isDrawerMode = ref(drawerMq.matches)
drawerMq.addEventListener?.('change', (e: MediaQueryListEvent) => { isDrawerMode.value = e.matches })

// ── 移动端左滑关闭手势 ──
const dragX = ref(0)
const dragStartX = ref(0)
const dragging = ref(false)
const SWIPE_THRESHOLD = 80 // 拖拽超过 80px 触发关闭

function onTouchStart(e: TouchEvent) {
  if (!props.open || !isDrawerMode.value) return
  const touch = e.touches[0]
  dragStartX.value = touch.clientX
  dragging.value = true
}

function onTouchMove(e: TouchEvent) {
  if (!dragging.value) return
  const touch = e.touches[0]
  const delta = touch.clientX - dragStartX.value
  // 仅跟随向左拖拽（delta < 0），向右拖拽不超出
  dragX.value = Math.min(0, delta)
}

function onTouchEnd() {
  if (!dragging.value) return
  dragging.value = false
  if (dragX.value < -SWIPE_THRESHOLD) {
    emit('close')
  }
  dragX.value = 0
}

const panelStyle = computed(() => {
  if (isDrawerMode.value && dragX.value !== 0) {
    return { transform: `translateX(${dragX.value}px)`, transition: dragging.value ? 'none' : 'transform var(--dur-normal) ease' }
  }
  return undefined
})

const activeSession = computed(() => props.sessions.find(s => s.id === props.activeSessionId) || null)

/**
 * 同类上下文芯片的序号（1 起）。同类只有一个时返回 0 = 不显示序号。
 *
 * 顺序是有语义的：多个 Agent 取第一个为主、其余作为可委派的专家；多个工作流按
 * 顺序依次执行。所以同类多选时必须把次序显式画出来，否则用户无从知道哪个是主。
 */
function chipOrder(chip: ContextChip): number {
  const sameType = props.contextChips.filter(c => c.type === chip.type)
  if (sameType.length < 2) return 0
  return sameType.findIndex(c => c.value === chip.value) + 1
}

// ── 多库检索权重（P1-8）──
//
// 只有**选中 2 个以上知识库**时才展开：单库时权重没有意义（只影响多库结果的
// 排序合并），常驻一个滑块只会让面板更挤。
// 语义：权重只影响多库结果合并的优先级（引擎 `merge_weighted`），不做硬截断 ——
// 所以文案说"更重要"，而不是"只查这个库"。
const kbChips = computed(() => props.contextChips.filter(c => c.type === 'kb'))
const weightsExpanded = ref(false)

/** chip 的当前权重；缺省 1.0（与引入权重前逐值相同） */
function kbWeightOf(chip: ContextChip): number {
  return clampKbWeight(chip.weight ?? DEFAULT_KB_WEIGHT)
}

function onWeightInput(chip: ContextChip, event: Event) {
  const raw = (event.target as HTMLInputElement).value
  emit('kb-weight', chip.value, clampKbWeight(raw))
}

// ── 主视图：当前会话轨迹（仅用户提问作为锚点） ──
const userIndexes = computed(() =>
  props.items
    .map((it, i) => ({ it, i }))
    .filter(x => x.it.kind === 'text' && x.it.role === 'user')
    .map(x => x.i),
)

const filteredIndexes = computed(() => {
  const q = trajectoryQuery.value.trim().toLowerCase()
  if (!q) return userIndexes.value
  return userIndexes.value.filter(i => {
    const it = props.items[i]
    return it.kind === 'text' && it.content.toLowerCase().includes(q)
  })
})

function summary(index: number): string {
  const it = props.items[index]
  if (it.kind !== 'text') return ''
  const s = it.content.replace(/\s+/g, ' ').trim()
  return s.length > 40 ? s.slice(0, 40) + '…' : s
}

// ── 从视图：会话历史列表 ──
const filteredSessions = computed(() => {
  const q = sessionQuery.value.trim().toLowerCase()
  const all = props.sessions || []
  let list = all
  // P3-D: 按标签筛选
  if (activeTag.value) {
    list = list.filter(s => (s.tag || '') === activeTag.value)
  }
  if (!q) return list
  return list.filter(s => (s.title || '').toLowerCase().includes(q))
})

// P3-D: 会话标签筛选（候选 = 预设 + 已使用过的；用户可自定义，见 sessionTags.ts）
const activeTag = ref('')
// 从所有会话中提取已使用的标签
const usedTags = computed(() => {
  const set = new Set<string>()
  for (const s of props.sessions || []) {
    if (s.tag) set.add(s.tag)
  }
  return Array.from(set)
})
/**
 * 标签候选：预设 ∪ 已使用过的。
 *
 * 此前菜单里只有四个写死的标签 —— 用户既看不到自己用过的标签，也没法新建
 * （"标签是恒定的，缺少自定义标签的功能"）。现在自定义的标签会落库（会话的 tag），
 * 下次自动出现在候选里，也能被筛选 chips 用上。
 */
const tagOptions = computed(() => mergeTagOptions(usedTags.value))

/**
 * 分支徽标的悬浮说明：说清"从哪里分出来的"。
 *
 * `parent_title` 缺失有两种可能：父会话已删（后端查不到）或后端未回带该字段 ——
 * 两种情况都只显示分叉点，不编造来源名字。
 */
function branchTip(s: ChatSession): string {
  const from = s.parent_title ? tr('common.branched_from_title', { title: s.parent_title }) : tr('chat.branched_from_a_deleted_session')
  const seq = s.branch_from_seq ? tr('common.starting_from_item_n', { n: s.branch_from_seq }) : ''
  return from + seq
}

// 自定义标签弹窗：只存"给哪个会话打标签"，输入值用受控 ref
const customTagTarget = ref('')
const customTagText = ref('')
function openCustomTag(sessionId: string) {
  customTagTarget.value = sessionId
  customTagText.value = ''
}
async function applyCustomTag() {
  const sessionId = customTagTarget.value
  const tag = normalizeTag(customTagText.value)
  customTagTarget.value = ''
  if (!sessionId || !tag) return // 空输入 = 什么都不做（清除标签有专门的菜单项）
  emit('tag', sessionId, tag)
}

function toggleTag(tag: string) {
  activeTag.value = activeTag.value === tag ? '' : tag
}

// 时间分桶的**键是稳定标识**（today/…，跨语言一致，分组不会因切换语言而错乱），
// 显示用的标签才走 i18n —— 收进 computed 才能在语言切换后重新求值。
const BUCKET_LABELS = computed<Record<string, string>>(() => ({
  today: tr('common.today'), yesterday: tr('common.yesterday'), within7Days: tr('common.within_7_days'), earlier: tr('common.earlier'),
}))

// P2-B: 会话按时间分组（置顶单独一组，其余按 今日/昨天/7天/更早）
interface SessionGroup { label: string; sessions: ChatSession[] }
const groupedSessions = computed<SessionGroup[]>(() => {
  const list = filteredSessions.value
  // 置顶组始终在最前
  const pinned = list.filter(s => s.pinned)
  const rest = list.filter(s => !s.pinned)
  const now = new Date()
  const startOfToday = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime()
  const startOfYesterday = startOfToday - 86400000
  const startOf7Days = startOfToday - 7 * 86400000
  const groups: SessionGroup[] = []
  if (pinned.length) groups.push({ label: tr('common.pin_to_top'), sessions: pinned })
  const buckets: Record<string, ChatSession[]> = { today: [], yesterday: [], within7Days: [], earlier: [] }
  for (const s of rest) {
    const ts = new Date(s.updated_at || s.created_at || 0).getTime()
    if (ts >= startOfToday) buckets.today.push(s)
    else if (ts >= startOfYesterday) buckets.yesterday.push(s)
    else if (ts >= startOf7Days) buckets.within7Days.push(s)
    else buckets.earlier.push(s)
  }
  for (const key of ['today', 'yesterday', 'within7Days', 'earlier']) {
    if (buckets[key].length) groups.push({ label: BUCKET_LABELS.value[key], sessions: buckets[key] })
  }
  return groups
})

function onMenuOpenChange(open: boolean, id: string) {
  menuSessionId.value = open ? id : null
}

/**
 * 项目树实例。只在「新建会话」后手动刷新它 —— 新建的会话会进入「未归入」分组，
 * 不刷新的话用户刚建完就看不到它，会以为创建失败。
 */
const projectSidebar = ref<{ refresh: () => Promise<void> } | null>(null)

/**
 * 从项目行里「新建会话」。
 *
 * 透传 `projectId`：调用方据此把新会话归入该项目。早先这里丢弃参数，
 * 从项目里新建的会话会掉进「未归入」——用户刚在某项目下点了新建，回来却
 * 在别处找不到它，看上去就像"项目的新建按钮坏了"。
 */
function onProjectCreateSession(projectId: string) {
  emit('create', projectId)
}

// 会话数量变化即刷新项目树：新建的会话会落进「未归入」分组，删掉的会话会从项目里消失。
//
// 为什么不挂在 `emit('create')` 后面：会话由父组件异步创建（要等后端返回 id），
// 事件发出的那一刻新会话还不存在，立刻刷新只会拿到旧数据。
// 监听 `sessions.length` 则天然落在数据真正到达之后。
watch(
  () => props.sessions.length,
  () => {
    // 视图未切到项目时组件未被渲染，ref 为 null，这里静默跳过 ——
    // 切回去时 ProjectSidebar 自己的 onMounted 会拉一次最新数据。
    void projectSidebar.value?.refresh()
  },
)

// 选中会话：切到该会话轨迹（父级 switchSession 加载消息）
/** 会话列表的方向键导航：Tab 逐个走太慢，↑/↓/Home/End 在行间移动。 */
function onSessionListKeydown(e: KeyboardEvent) {
  if (!['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(e.key)) return
  const rows = Array.from(
    (e.currentTarget as HTMLElement).querySelectorAll<HTMLElement>('.session-row'),
  )
  if (!rows.length) return
  const current = rows.indexOf(document.activeElement as HTMLElement)
  let next = current
  if (e.key === 'Home') next = 0
  else if (e.key === 'End') next = rows.length - 1
  else if (e.key === 'ArrowDown') next = current < 0 ? 0 : Math.min(rows.length - 1, current + 1)
  else next = current < 0 ? 0 : Math.max(0, current - 1)
  e.preventDefault()
  rows[next]?.focus()
}

function pickSession(id: string) {
  emit('switch', id)
  emit('update:view', 'trajectory')
}

// ── 抽屉模式的焦点陷阱 ──
// 桌面常驻侧栏不抢焦点；≤1024px 打开时把焦点送进面板，Tab 在面板内循环，
// 关闭后还给触发按钮。否则键盘用户会 tab 到被遮罩的正文。
const panelRef = ref<HTMLElement | null>(null)
let focusBeforeTrap: HTMLElement | null = null

function focusableInPanel(): HTMLElement[] {
  const root = panelRef.value
  if (!root) return []
  return Array.from(
    root.querySelectorAll<HTMLElement>(
      'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])',
    ),
  ).filter(el => el.offsetParent !== null || el === document.activeElement)
}

watch(
  [() => props.open, isDrawerMode],
  ([open, drawer]) => {
    if (open && drawer) {
      focusBeforeTrap = document.activeElement as HTMLElement | null
      void nextTick(() => focusableInPanel()[0]?.focus())
    } else if (focusBeforeTrap) {
      focusBeforeTrap.focus()
      focusBeforeTrap = null
    }
  },
  { immediate: true },
)

function onPanelKeydown(e: KeyboardEvent) {
  if (e.key !== 'Tab' || !props.open || !isDrawerMode.value) return
  const items = focusableInPanel()
  if (!items.length) return
  const first = items[0]
  const last = items[items.length - 1]
  const current = document.activeElement as HTMLElement | null
  if (e.shiftKey && (current === first || !panelRef.value?.contains(current))) {
    e.preventDefault()
    last.focus()
  } else if (!e.shiftKey && current === last) {
    e.preventDefault()
    first.focus()
  }
}
</script>

<template>
  <div
    ref="panelRef"
    class="side-panel"
    :class="{ open, dragging }"
    :style="panelStyle"
    role="complementary"
    :aria-hidden="!open"
    @keydown="onPanelKeydown"
    @touchstart.passive="onTouchStart"
    @touchmove.passive="onTouchMove"
    @touchend.passive="onTouchEnd"
  >
    <!-- 顶部：会话选择器（主从钻取入口）+ 关闭 -->
    <div class="panel-toolbar">
      <!-- 会话地图入口曾在这里（仅切到「会话列表」时才出现的文字按钮）。
           现在挂在对话页工具栏上常驻 —— 地图是「整屏」维度的东西，
           不该藏在"先点会话列表、再找一个小按钮"两级之下。 -->
      <button
        v-if="view === 'trajectory'"
        type="button"
        class="session-picker"
        :title="$t('chat.switch_session_name', { name: activeSession?.title || $t('chat.new_conversation') })"
        @click="emit('update:view', 'sessions')"
      >
        <span class="session-picker-name">{{ activeSession?.title || $t('chat.new_conversation') }}</span>
        <DownOutlined class="session-picker-arrow" />
      </button>
      <button
        v-else
        type="button"
        class="session-back"
        @click="emit('update:view', 'trajectory')"
      >
        <LeftOutlined />
        <span class="session-picker-name">{{ activeSession?.title || $t('chat.new_conversation') }}</span>
      </button>
      <CloseOutlined
        class="toolbar-close"
        :title="$t('common.collapse_panel')"
        @click="emit('close')"
      />
    </div>

    <!-- 顶部：当前会话上下文（知识库/Agent/技能/工作流芯片，可移除；移除由父级清空 query 与 context） -->
    <div
      v-if="contextChips.length"
      class="panel-context"
    >
      <span class="ctx-title">{{ $t('common.current_context') }}</span>
      <div class="ctx-chips">
        <span
          v-for="c in contextChips"
          :key="c.type"
          class="ctx-chip"
          :title="$t('common.label_click_to_remove', { label: c.label })"
        >
          <span class="ctx-chip-label">
            <template v-if="chipOrder(c)">{{ chipOrder(c) }}. </template>{{ c.label }}
          </span>
          <CloseOutlined
            class="ctx-chip-remove"
            :title="$t('common.remove_label', { label: c.label })"
            @click="emit('remove-context', c.type, c.value)"
          />
        </span>
      </div>
      <!-- 多库权重（≥2 个知识库时才出现）：权重只影响多库结果的合并优先级 -->
      <div
        v-if="kbChips.length >= 2"
        class="ctx-weights"
      >
        <button
          type="button"
          class="weights-head"
          data-testid="kb-weights-toggle"
          :title="$t('knowledge.kb_weights_hint')"
          :aria-expanded="weightsExpanded"
          @click="weightsExpanded = !weightsExpanded"
        >
          <span class="weights-title">{{ $t('knowledge.kb_weights') }}</span>
          <DownOutlined
            class="weights-arrow"
            :class="{ expanded: weightsExpanded }"
          />
        </button>
        <div
          v-if="weightsExpanded"
          class="weights-body"
          data-testid="kb-weights-body"
        >
          <div
            v-for="chip in kbChips"
            :key="chip.value"
            class="weight-row"
            :data-testid="`kb-weight-row-${chip.value}`"
          >
            <span
              class="weight-name"
              :title="chip.label"
            >{{ chip.label }}</span>
            <input
              class="weight-slider"
              type="range"
              :min="KB_WEIGHT_MIN"
              :max="KB_WEIGHT_MAX"
              step="0.1"
              :value="kbWeightOf(chip)"
              :aria-label="$t('knowledge.kb_weight_for', { name: chip.label })"
              @input="onWeightInput(chip, $event)"
            >
            <span class="weight-value">{{ kbWeightOf(chip).toFixed(1) }}</span>
          </div>
        </div>
      </div>
    </div>

    <!-- 主视图：当前会话轨迹（搜索 + 时间线 + 提问锚点） -->
    <template v-if="view === 'trajectory'">
      <div class="panel-search">
        <SearchOutlined class="search-icon" />
        <input
          v-model="trajectoryQuery"
          class="search-input"
          :placeholder="$t('common.search_question')"
          :aria-label="$t('common.search_question')"
        >
        <CloseOutlined
          v-if="trajectoryQuery"
          class="search-clear"
          @click="trajectoryQuery = ''"
        />
      </div>

      <div class="timeline">
        <div class="timeline-labels">
          <span>0</span><span>50</span><span>100</span>
        </div>
        <div class="timeline-track">
          <div
            v-for="i in filteredIndexes"
            :key="i"
            class="timeline-span"
            :class="{ selected: i === selectedIndex }"
            :data-selected="i === selectedIndex ? undefined : (selectedIndex === null ? undefined : 'false')"
            :data-hovered="i === hoveredIndex"
            :data-current="i === selectedIndex"
            :style="{
              left: `calc(${((userIndexes.indexOf(i)) / Math.max(userIndexes.length, 1)) * 100}% + 4px)`,
              width: `calc(${100 / Math.max(userIndexes.length, 1)}% - 8px)`,
            }"
            :title="summary(i)"
            role="button"
            tabindex="0"
            :aria-label="summary(i)"
            @click.stop="emit('focus', i)"
            @keydown.enter.prevent="emit('focus', i)"
            @keydown.space.prevent="emit('focus', i)"
            @mouseenter="hoveredIndex = i"
            @mouseleave="hoveredIndex = null"
          />
          <div
            v-if="filteredIndexes.length === 0"
            class="timeline-empty"
          >
            {{ $t('common.no_question') }}
          </div>
        </div>
      </div>

      <div class="anchor-list scroll-fade">
        <div
          v-for="i in filteredIndexes"
          :key="i"
          class="anchor-row"
          :class="{ active: i === selectedIndex }"
          role="button"
          tabindex="0"
          :aria-label="summary(i)"
          @click="emit('focus', i)"
          @keydown.enter.prevent="emit('focus', i)"
          @keydown.space.prevent="emit('focus', i)"
        >
          <span
            class="row-dot"
            aria-hidden
          />
          <span class="row-text">{{ summary(i) }}</span>
        </div>
        <div
          v-if="filteredIndexes.length === 0"
          class="list-empty"
        >
          {{ $t('chat.no_questions_in_this_session_yet') }}
        </div>
      </div>

    </template>

    <!-- 从视图：项目（主）+ 全部会话（次） -->
    <template v-else-if="view === 'sessions'">
      <!--
        项目分组放在最上方：侧边栏的第一屏应该是"我有哪些项目"，
        而不是"最近聊过什么"。旧的扁平列表退居其下，仍保留会话级操作
        （重命名 / 置顶 / 标签 / 分享 / 删除），避免这次改造丢掉既有功能。
      -->
      <ProjectSidebar
        ref="projectSidebar"
        @open-session="pickSession"
        @create-session="onProjectCreateSession"
        @open-canvas="emit('open-map')"
        @binding-changed="emit('binding-changed')"
      />

      <div class="sessions-divider">
        <span>{{ $t('chat.all_sessions') }}</span>
      </div>

      <div class="sessions-head">
        <Button
          block
          type="primary"
          size="small"
          @click="emit('create')"
        >
          <template #icon>
            <PlusOutlined />
          </template>
          {{ $t('chat.new_conversation') }}
        </Button>
        <div class="panel-search">
          <SearchOutlined class="search-icon" />
          <input
            v-model="sessionQuery"
            class="search-input"
            :placeholder="$t('chat.search_sessions')"
            :aria-label="$t('chat.search_sessions')"
          >
          <CloseOutlined
            v-if="sessionQuery"
            class="search-clear"
            @click="sessionQuery = ''"
          />
        </div>
        <!-- P3-D: 标签筛选 chips -->
        <div
          v-if="usedTags.length"
          class="tag-filter"
        >
          <button
            v-for="tag in usedTags"
            :key="tag"
            class="tag-chip"
            :class="{ active: activeTag === tag }"
            type="button"
            @click="toggleTag(tag)"
          >
            {{ tag }}
          </button>
        </div>
      </div>

      <div
        class="session-list scroll-fade"
        @keydown="onSessionListKeydown"
      >
        <div
          v-if="filteredSessions.length === 0"
          class="list-empty"
        >
          {{ $t('chat.no_conversations_yet') }}
        </div>
        <!-- P2-B: 按时间分组渲染（置顶/今天/昨天/7天内/更早） -->
        <template
          v-for="group in groupedSessions"
          :key="group.label"
        >
          <div class="session-group-label">
            {{ group.label }}
          </div>
          <div
            v-for="s in group.sessions"
            :key="s.id"
            class="session-row"
            :class="{ active: s.id === activeSessionId, pinned: s.pinned, 'menu-open': menuSessionId === s.id }"
            role="button"
            tabindex="0"
            @click="pickSession(s.id)"
            @keydown.enter.prevent="pickSession(s.id)"
            @keydown.space.prevent="pickSession(s.id)"
          >
            <div class="session-info">
              <div class="session-title-line">
                <!-- 运行中心跳（CDS 2.0 侧栏的 isRunning 呼吸光晕环）：
                     并发跑多个会话时，一眼看得出谁还在跑、谁已经停下。 -->
                <span
                  v-if="runningSessionIds.has(s.id)"
                  class="session-run-dot"
                  role="img"
                  :aria-label="$t('common.running_2')"
                />
                <PushpinOutlined
                  v-if="s.pinned"
                  class="pin-icon"
                />
                <span class="session-title">{{ s.title || $t('chat.new_conversation') }}</span>
                <!-- P0：分支标记 —— 让"分支出来的会话"在列表里一眼可辨（第 3 条诉求）-->
                <span
                  v-if="s.parent_session_id"
                  class="session-branch"
                  :title="branchTip(s)"
                >{{ $t('common.branch') }}</span>
                <span
                  v-if="s.tag"
                  class="session-tag"
                >{{ s.tag }}</span>
              </div>
              <span class="session-time">{{ formatRelativeTime(s.updated_at || s.created_at, tr) }}</span>
            </div>
            <Dropdown
              trigger="click"
              placement="bottomRight"
              @open-change="(v: boolean) => onMenuOpenChange(v, s.id)"
            >
              <Button
                type="text"
                size="small"
                class="session-more-btn"
                :aria-label="$t('chat.session_action_name', { name: s.title || $t('chat.new_conversation') })"
                @click.stop
              >
                <template #icon>
                  <EllipsisOutlined />
                </template>
              </Button>
              <template #overlay>
                <Menu class="session-menu">
                  <MenuItem
                    key="rename"
                    @click="emit('rename', s.id, s.title || '')"
                  >
                    <EditOutlined class="menu-icon" />{{ $t('common.rename') }}
                  </MenuItem>
                  <MenuItem
                    key="pin"
                    @click="emit('pin', s.id, !s.pinned)"
                  >
                    <PushpinOutlined class="menu-icon" />{{ s.pinned ? $t('common.unpin') : $t('common.pin_to_top') }}
                  </MenuItem>
                  <!-- P3-D: 标签设置（用 MenuDivider 分组，避免 SubMenu 在 Dropdown overlay 中丢失上下文） -->
                  <MenuDivider />
                  <MenuItem
                    v-for="t in tagOptions"
                    :key="'tag-'+t"
                    @click="emit('tag', s.id, t)"
                  >
                    <TagOutlined class="menu-icon" />{{ $t('common.tag_label', { label: t }) }}
                  </MenuItem>
                  <!-- 自定义标签：此前菜单只有四个写死的标签（用户报告"标签恒定"） -->
                  <MenuItem
                    key="tag-custom"
                    @click="openCustomTag(s.id)"
                  >
                    <EditOutlined class="menu-icon" />{{ $t('common.custom_tag_2') }}
                  </MenuItem>
                  <MenuItem
                    key="tag-clear"
                    @click="emit('tag', s.id, '')"
                  >
                    <CloseOutlined class="menu-icon" />{{ $t('common.clear_tags') }}
                  </MenuItem>
                  <MenuDivider />
                  <MenuItem
                    key="share"
                    @click="emit('share', s.id)"
                  >
                    <ShareAltOutlined class="menu-icon" />{{ $t('common.share') }}
                  </MenuItem>
                  <MenuDivider />
                  <MenuItem
                    key="delete"
                    danger
                    @click="emit('delete', s.id)"
                  >
                    <DeleteOutlined class="menu-icon" />{{ $t('common.delete') }}
                  </MenuItem>
                </Menu>
              </template>
            </Dropdown>
          </div>
        </template>
      </div>


      <!-- 自定义标签：此前设置菜单里只有四个写死的标签（用户报告"标签恒定、无法自定义"）-->
      <Modal
        :open="!!customTagTarget"
        :title="tr('common.custom_tag')"
        :ok-text="tr('common.confirm')"
        :cancel-text="tr('common.cancel')"
        @ok="applyCustomTag"
        @cancel="customTagTarget = ''"
      >
        <Input
          v-model:value="customTagText"
          :maxlength="TAG_MAX_LEN"
          :placeholder="tr('common.enter_tag_name_max_64_chars')"
          @press-enter="applyCustomTag"
        />
      </Modal>
    </template>

    <template v-else-if="view === 'jobs'">
      <BackgroundJobsPanel
        :session-id="activeSessionId"
        :active="open"
      />
    </template>

    <!-- 插件 UI：只渲染已内置且 loadable+ui 的包（过滤在父级，入口也由父级控制显隐）。
         iframe 用 `chiron-plugin://` 只读协议 + sandbox=allow-scripts，插件拿不到宿主
         cookie/DOM；`plugin-reference` 是把选中文本送回对话的桥（见 pluginBridge.ts）。 -->
    <template v-else-if="view === 'plugin'">
      <div
        v-if="activePluginSurface"
        class="plugin-panel"
      >
        <div
          v-if="pluginSurfaces.length > 1"
          class="plugin-tabs"
          role="tablist"
        >
          <button
            v-for="surface in pluginSurfaces"
            :key="surface.name"
            type="button"
            class="plugin-tab"
            :class="{ active: surface.name === activePluginSurface.name }"
            role="tab"
            :aria-selected="surface.name === activePluginSurface.name"
            @click="activePluginName = surface.name"
          >
            {{ surface.name }}
          </button>
        </div>
        <PluginSurface
          :key="activePluginSurface.name"
          class="plugin-panel-frame"
          :plugin="activePluginSurface.name"
          :entry="activePluginSurface.entry"
          :title="activePluginSurface.title"
          @message="onPluginMessage"
        />
      </div>
      <div
        v-else
        class="list-empty"
      >
        {{ $t('common.empty') }}
      </div>
    </template>
  </div>
</template>

<style scoped>
/* 上下文面板：≤1024px 为自由浮动抽屉（悬浮于整页右侧，覆盖聊天区，不参与文档流；
   隐藏时 translateX 移出 + visibility 延迟隐藏，避免溢出视口产生横向滚动条）；
   ≥1025px 为文档流内常驻面板（见下方 min-width 媒体查询） */
.side-panel {
  position: absolute;
  top: 0; right: 0; bottom: 0;
  width: 320px;
  z-index: var(--z-page-panel);
  display: flex; flex-direction: column;
  background: var(--bg-card);
  border-inline-start: var(--hairline-width) solid var(--border);
  box-shadow: var(--sig-shadow-hover);
  transform: translateX(100%);
  visibility: hidden;
  transition: transform var(--dur-normal) ease, visibility var(--dur-normal);
  touch-action: pan-y; /* 允许纵向滚动，横向交给手势 */
  will-change: transform;
}
.side-panel.open { transform: translateX(0); visibility: visible; }
.side-panel.dragging { transition: none; }
@media (max-width: 768px) { .side-panel { width: 100%; } }
/* ── 上下文面板：≥1025px 常驻展开（文档流内 flex 子项，不覆盖聊天区）── */
@media (min-width: 1025px) {
  .side-panel {
    position: relative; top: auto; right: auto; bottom: auto;
    width: 300px; z-index: auto;
    flex: none;
    transform: none; visibility: visible;
    box-shadow: none;
  }
  .side-panel:not(.open) { display: none; }
}
/* ── 响应式：≤1024px 抽屉宽度自适应（平板半屏抽屉），≤576px 全屏 ── */
@media (max-width: 1024px) { .side-panel { width: min(420px, 100%); } }
@media (max-width: 768px) {
  .session-picker, .session-back { height: 36px; }
  .toolbar-close { padding: 10px; font-size: var(--fs-base); }
  .session-more-btn { width: 36px; height: 36px; }
  .anchor-row { min-height: 36px; }
  .tag-chip { min-height: 32px; }
}
@media (max-width: 576px) { .side-panel { width: 100%; } }
/* 触屏无 hover：行操作按钮常驻可点 */
@media (hover: none) { .session-more-btn { opacity: 1; } }

/* 顶部工具栏：会话选择器（主从钻取）+ 关闭 */
.panel-toolbar {
  flex: none; display: flex; align-items: center; gap: 8px;
  height: 44px; padding: 0 12px;
  border-bottom: var(--hairline-width) solid var(--border);
}
.session-picker, .session-back {
  flex: 1; min-width: 0; display: flex; align-items: center; gap: 6px;
  height: 28px; padding: 0 8px; border: none; border-radius: var(--sig-radius-button);
  background: transparent; color: var(--text-primary);
  font-size: var(--fs-sm); font-weight: var(--fw-semibold); cursor: pointer;
  transition: background var(--dur-fast) ease;
}
.session-picker:hover, .session-back:hover { background: var(--bg-hover); }
.session-picker-name { flex: 1; min-width: 0; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; text-align: start; }
.session-picker-arrow { flex: none; font-size: var(--fs-xs); color: var(--text-tertiary); }
.toolbar-close { flex: none; font-size: var(--fs-sm); color: var(--text-tertiary); cursor: pointer; padding: 4px; border-radius: var(--radius-sm); transition: color var(--dur-fast) ease, background var(--dur-fast) ease; }
.toolbar-close:hover { color: var(--text-primary); background: var(--bg-hover); }

/* ── 当前会话上下文 chips（与消息区/侧栏 tag-chip 同设计语言）── */
.panel-context { flex: none; padding: 8px 12px 0; }
.ctx-title { display: block; font-size: var(--fs-xs); color: var(--text-tertiary); margin-bottom: 6px; }
.ctx-chips { display: flex; flex-wrap: wrap; gap: 6px; }
.ctx-chip {
  display: inline-flex; align-items: center; gap: 6px;
  padding: 2px 8px; border-radius: var(--sig-radius-button);
  box-shadow: inset 0 0 0 var(--hairline-width) var(--border); background: var(--bg-card);
  color: var(--text-secondary); font-size: var(--fs-xs);
  transition: box-shadow var(--dur-fast) ease, color var(--dur-fast) ease;
}
.ctx-chip:hover { box-shadow: inset 0 0 0 var(--hairline-width) var(--primary); color: var(--primary); }
.ctx-chip-label { max-width: 160px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.ctx-chip-remove {
 font-size: var(--fs-xs); color: var(--text-tertiary); cursor: pointer;
  transition: color var(--dur-fast) ease, background-color var(--dur-fast) ease, border-color var(--dur-fast) ease;
}
.ctx-chip-remove:hover { color: var(--danger, var(--error)); }

/* ── 多库检索权重（P1-8）：≥2 个知识库时才出现 ── */
.ctx-weights { margin-top: 6px; }
.weights-head {
  display: inline-flex; align-items: center; gap: 6px;
  padding: 2px 6px; border: none; background: none; cursor: pointer;
  font-size: var(--fs-xs); color: var(--text-tertiary); border-radius: var(--sig-radius-button);
  transition: color var(--dur-fast) ease, background-color var(--dur-fast) ease;
}
.weights-head:hover { color: var(--primary); background: var(--primary-bg); }
.weights-title { white-space: nowrap; }
.weights-arrow { transition: transform var(--dur-fast) ease; }
.weights-arrow.expanded { transform: rotate(180deg); }
.weights-body { display: flex; flex-direction: column; gap: 4px; margin-top: 4px; }
.weight-row { display: flex; align-items: center; gap: 8px; font-size: var(--fs-xs); color: var(--text-secondary); }
.weight-name { flex: 0 1 40%; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.weight-slider { flex: 1 1 auto; min-width: 0; accent-color: var(--primary); }
.weight-value { flex: none; font-variant-numeric: tabular-nums; color: var(--text-tertiary); }

/* 搜索框（轨迹 / 会话通用） */
.panel-search { flex: none; display: flex; align-items: center; gap: 4px; margin: 8px 12px 0; padding: 0 8px; height: 28px; background: var(--bg-secondary); border-radius: var(--sig-radius-button); }
.search-icon { font-size: var(--fs-xs); color: var(--text-tertiary); }
.search-input { flex: 1; border: none; outline: none; background: none; font-size: var(--fs-xs); color: var(--text-primary); }
/* 输入框自己 outline: none，焦点提示改由容器承担 —— 与 Composer 的 .input-card:focus-within 同一模式。
   此前这两处搜索框是**完全没有焦点指示**的（WCAG 2.4.7）。 */
.panel-search:focus-within { box-shadow: 0 0 0 var(--focus-ring-width) var(--focus-ring-glow); }
.search-clear {
 font-size: var(--fs-xs); color: var(--text-tertiary); cursor: pointer;
  transition: color var(--dur-fast) ease, background-color var(--dur-fast) ease, border-color var(--dur-fast) ease;
}
.search-clear:hover { color: var(--primary); }

/* ── 主视图：时间线 ── */
.timeline {
  flex: none; display: grid; grid-template-columns: 44px minmax(0, 1fr);
  height: 50px; margin-top: 8px; overflow: hidden;
  border-bottom: var(--hairline-width) solid var(--border);
  background: var(--bg-secondary);
  user-select: none;
}
.timeline-labels { position: relative; border-inline-end: var(--hairline-width) solid var(--border); color: var(--text-tertiary); font-size: var(--fs-xs); line-height: 1; }
.timeline-labels span { position: absolute; right: 3px; height: 8px; display: flex; align-items: center; }
.timeline-labels span:nth-child(1) { top: 7px; }
.timeline-labels span:nth-child(2) { top: 21px; }
.timeline-labels span:nth-child(3) { top: 35px; }
.timeline-track { position: relative; overflow: hidden; cursor: crosshair; }
.timeline-span {
  position: absolute; top: 21px; height: 8px; min-width: 2px;
  border-radius: 1px;
  background: var(--primary);
  opacity: 0.78;
  transition: opacity var(--dur-fast) ease;
}
.timeline-span[data-hovered='true']:not([data-current='true']) {
  opacity: 1;
  box-shadow: 0 0 0 1px var(--bg-secondary), 0 0 0 2px color-mix(in srgb, var(--primary) 80%, transparent);
}
.timeline-span[data-selected='false'] { opacity: 0.2; }
.timeline-span[data-current='true'] { opacity: 1; }
.timeline-empty { position: absolute; top: 50%; left: 50%; transform: translate(-50%, -50%); color: var(--text-tertiary); font-size: var(--fs-xs); }

/* ── 主视图：提问锚点列表 ── */
.anchor-list { flex: 1; overflow-y: auto; padding: 6px; scrollbar-width: thin; scrollbar-color: var(--text-disabled) transparent; }
.anchor-row { display: flex; align-items: center; gap: 8px; padding: 7px 8px; border-radius: var(--sig-radius-button); cursor: pointer; transition: background var(--dur-fast) ease; }
.anchor-row:hover { background: var(--bg-hover); }
.anchor-row.active { background: var(--primary-bg); }
.row-dot { flex: none; width: 6px; height: 6px; border-radius: 50%; background: var(--primary); }
.row-text { flex: 1; min-width: 0; font-size: var(--fs-xs); color: var(--text-secondary); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
.anchor-row.active .row-text { color: var(--primary); font-weight: var(--fw-semibold); }
.list-empty { padding: 20px 8px; text-align: center; color: var(--text-muted); font-size: var(--fs-xs); }

/* ── 从视图：会话历史列表 ── */
.sessions-head { flex: none; display: flex; flex-direction: column; gap: 8px; padding: 10px 12px 0; }
/* 项目树与「全部会话」之间的分隔：两者是不同维度（组织 vs 时间），需要视觉断点 */
.sessions-divider {
  flex: none;
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 10px 12px 0;
  font-size: var(--fs-xs);
  font-weight: 600;
  color: var(--text-secondary);
  text-transform: uppercase;
  letter-spacing: 0.04em;
}
.sessions-divider::after {
  content: '';
  flex: 1;
  height: 1px;
  background: var(--border-color);
}
.session-list { flex: 1; overflow-y: auto; padding: 6px; scrollbar-width: thin; scrollbar-color: var(--text-disabled) transparent; }

/* P3-D: 标签筛选与展示 */
.tag-filter { display: flex; gap: 6px; padding: 4px 12px 8px; flex-wrap: wrap; }
.tag-chip { padding: 2px 10px; border-radius: var(--sig-radius-button); box-shadow: inset 0 0 0 var(--hairline-width) var(--border); background: var(--bg-card); color: var(--text-tertiary); font-size: var(--fs-xs); cursor: pointer; transition: box-shadow var(--dur-fast), color var(--dur-fast); }
.tag-chip:hover { box-shadow: inset 0 0 0 var(--hairline-width) var(--primary); color: var(--primary); }
/* 按下塌陷：跟手、不回头（--ease-snap，严格 0% 超调），见 style.css §5 */
.tag-chip:active { animation: cdsPillDip var(--dur-snap) var(--ease-snap); }
.tag-chip.active { background: var(--primary); color: var(--on-solid); box-shadow: inset 0 0 0 var(--hairline-width) var(--primary); }
.session-tag { display: inline-block; padding: 0 6px; border-radius: var(--sig-radius-card); background: var(--bg-hover); color: var(--text-tertiary); font-size: var(--fs-xs); line-height: 16px; margin-inline-start: 4px; flex-shrink: 0; }
/* P0：分支标记（与 tag 同族但用主色区分——"来源"比"分类"更需要一眼看见） */
.session-branch { display: inline-block; padding: 0 6px; border-radius: var(--sig-radius-card); background: var(--primary-bg); color: var(--primary); font-size: var(--fs-xs); line-height: 16px; margin-inline-start: 4px; flex-shrink: 0; }
.session-group-label { font-size: var(--fs-xs); font-weight: var(--fw-semibold); color: var(--text-tertiary); padding: 12px 8px 4px; text-transform: uppercase; letter-spacing: 0.5px; }
.session-row {
  /* 长会话列表：渲染视口外的行先跳过布局/绘制，滚动时按记忆尺寸补齐。 */
  content-visibility: auto;
  contain-intrinsic-size: auto 44px;
  display: flex; align-items: center; gap: 4px;
  padding: 0 10px; height: 40px; border-radius: var(--sig-radius-card);
  cursor: pointer; margin-bottom: 1px;
  transition: background var(--dur-fast) ease;
  position: relative;
}
.session-row:hover, .session-row.menu-open { background: var(--bg-hover); }
.session-row.active { background: var(--primary-bg); }
.session-row.active::before {
  content: ''; position: absolute; left: 0; top: 8px; bottom: 8px;
  width: 2px; border-radius: 1px; background: var(--primary);
}
.session-info { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 1px; }
.session-title-line { display: flex; align-items: center; gap: 4px; min-width: 0; }
/* 运行中心跳：壳体 + 呼吸光晕环。用 box-shadow 扩散而不是多加一层 DOM ——
   不吃布局、不吃事件；减弱动效时由全局的 prefers-reduced-motion 块统一压掉。 */
.session-run-dot {
  flex: none; width: 6px; height: 6px; border-radius: 50%;
  background: var(--primary);
  animation: sessionRunBreath var(--dur-pulse) ease-in-out infinite;
}
@keyframes sessionRunBreath {
  0%, 100% { box-shadow: 0 0 0 0 var(--ring-outer); opacity: 1; }
  50% { box-shadow: 0 0 0 3px var(--ring-outer); opacity: 0.65; }
}
.pin-icon { flex: none; font-size: var(--fs-xs); color: var(--primary); }
.session-title { font-size: var(--fs-sm); color: var(--text-primary); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; line-height: 18px; }
.session-row.active .session-title { color: var(--primary); font-weight: var(--fw-semibold); }
.session-time { font-size: var(--fs-xs); color: var(--text-muted); line-height: 14px; }
.session-more-btn { opacity: 0; flex-shrink: 0; width: 22px; height: 22px; color: var(--text-muted); }
.session-row:hover .session-more-btn, .session-row.menu-open .session-more-btn { opacity: 1; }
.session-more-btn:hover { color: var(--text-primary); }
/* 同心圆圆角（desktop-agent-ui §6）：外层用主题 token，内层用 calc 跟随主题 ——
   写死像素会让换了主题（--sig-radius-code 在 0~10px 之间）的同心关系断掉。 */
.session-menu { --session-menu-r: var(--sig-radius-code); --session-menu-pad: 4px; --session-menu-inner-r: max(0px, calc(var(--session-menu-r) - var(--session-menu-pad))); min-width: 148px; border-radius: var(--session-menu-r); padding: var(--session-menu-pad); box-shadow: var(--shadow-lg); }
.session-menu :deep(.ant-dropdown-menu-item) { display: flex; align-items: center; gap: 8px; font-size: var(--fs-sm); border-radius: var(--session-menu-inner-r, var(--sig-radius-button)); }
.menu-icon { font-size: var(--fs-base); }

/* ── 插件 UI 面板：iframe 吃掉剩余高度（面板本身是 flex 列） ── */
.plugin-panel { flex: 1; min-height: 0; display: flex; flex-direction: column; }
.plugin-tabs {
  flex: none; display: flex; gap: 4px; padding: 8px 12px 0;
  overflow-x: auto; scrollbar-width: none;
}
.plugin-tabs::-webkit-scrollbar { display: none; }
.plugin-tab {
  flex: none; padding: 2px 10px; border: none; cursor: pointer;
  border-radius: var(--sig-radius-button);
  background: transparent; color: var(--text-tertiary); font-size: var(--fs-xs);
  box-shadow: inset 0 0 0 var(--hairline-width) var(--border);
  transition: color var(--dur-fast) ease, box-shadow var(--dur-fast) ease;
}
.plugin-tab:hover { color: var(--text-primary); }
.plugin-tab.active { color: var(--primary); box-shadow: inset 0 0 0 var(--hairline-width) var(--primary); }
.plugin-panel-frame { flex: 1; min-height: 0; margin-top: 8px; }
</style>
