<script setup lang="ts">
/**
 * 内嵌浏览器面板（P2）。
 *
 * ## 这个组件里为什么只有一块"空" div
 *
 * 页面不是 Vue 渲染的。它由主进程的 `WebContentsView` 承载（原生层，Electron 的
 * `contentView` 子视图），**不在渲染进程的 DOM 树里**，所以这里放不下、也没法用
 * `<iframe>` 之类的替代 —— 那样 agent 的 CDP 操作就打不到这个页面上了。
 *
 * 这个 div 唯一的职责是**量出"页面应该出现在屏幕上的哪一块"**，然后把矩形报给
 * 主进程去 `setBounds`。它自己必须是透明的：上面覆盖任何东西都会让用户以为
 * 页面被遮住了（实际上是原生视图盖在最上层，DOM 里的东西根本看不见）。
 *
 * ## 什么时候必须重报矩形
 *
 * 漏一次的表现是"页面错位"，而不是报错，所以下面把触发源列全：
 *   - 容器尺寸变化（面板拖宽、工作台折叠）→ ResizeObserver
 *   - 窗口尺寸/缩放变化 → window resize
 *   - 面板滚出视口 → scroll（含捕获，任意祖先滚动）
 *   - 切页签/折叠 → watch(visible)
 *   - 窗口最小化/还原 → 主进程侧用 shouldShowView 判定，这里只管 visible
 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'

import { useI18n } from 'vue-i18n'
import {clampDockWidth, CHAT_DOCK_MAX_RATIO, CHAT_DOCK_MIN_WIDTH} from './chatLayout'

const { t } = useI18n()

const props = withDefaults(
  defineProps<{
    /** 面板是否展开。折叠时必须隐藏原生视图，否则它会浮在界面外面。 */
    visible?: boolean
    /** 底部操作条文案：最近一次 browser_* 调用的人类可读描述。 */
    actionLabel?: string
    /** 当前页面地址。地址栏只读显示，导航由 agent 的工具调用驱动。 */
    url?: string
    /** 浏览器运行时不可用时的提示（缺 Playwright / 缺浏览器二进制）。 */
    unavailableReason?: string
    /** 当前会话的联网策略。'offline' 时视图层也要拦外呼（页面自身请求不经过工具层）。 */
    networkPolicy?: string
    /** 分栏手柄贴哪条边：由父布局的 `is-swapped` 决定 */
    handleSide?: 'left' | 'right'
  }>(),
  {
    visible: false,
    actionLabel: '',
    url: '',
    unavailableReason: '',
    networkPolicy: 'inherit',
    handleSide: 'right',
  },
)

const emit = defineEmits<{
  /** 面板自己关掉时通知父级（父级不接管的话，原生视图会留在原地）。 */
  (e: 'close'): void
}>()

const hostRef = ref<HTMLElement | null>(null)
const attached = ref(false)
const lastError = ref('')

// ── 面板宽度：可拖拽 + 本地记忆（与 WorkbenchPanel 同一套约定） ──
const WIDTH_KEY = 'chiron:browser-panel-width:v1'
const DEFAULT_WIDTH = 420
const MIN_WIDTH = Math.max(300, CHAT_DOCK_MIN_WIDTH)
const MAX_RATIO = CHAT_DOCK_MAX_RATIO
const DEAD_ZONE_PX = 4

const paneRef = ref<HTMLElement | null>(null)
const paneWidth = ref<number | null>(readStoredWidth())
const resizing = ref(false)

function readStoredWidth(): number | null {
  try {
    const raw = localStorage.getItem(WIDTH_KEY)
    if (!raw) return null
    const n = Number.parseInt(raw, 10)
    return Number.isFinite(n) && n > 0 ? n : null
  } catch {
    return null
  }
}

function persistWidth(): void {
  try {
    if (paneWidth.value) localStorage.setItem(WIDTH_KEY, String(paneWidth.value))
    else localStorage.removeItem(WIDTH_KEY)
  } catch {
    // 存不下就只在本次运行内生效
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
// 拖拽期间原生 WebContentsView 会盖在面板上并吞掉鼠标事件（指针一进入页面区，
// pointermove 就断了），所以按下手柄时先把它藏起来，松开/取消后再同步矩形恢复。
let suspendView = false
let dragHandle: HTMLElement | null = null
let dragPointerId: number | undefined

function removeDragListeners(): void {
  window.removeEventListener('pointermove', onResizeMove)
  window.removeEventListener('pointerup', onResizeEnd)
  window.removeEventListener('pointercancel', onResizeEnd)
  window.removeEventListener('keydown', onResizeEscape, true)
  if (dragHandle && dragPointerId !== undefined) {
    try {
      dragHandle.releasePointerCapture?.(dragPointerId)
    } catch {
      // 指针已释放或元素已卸载时 release 会抛，忽略。
    }
    dragHandle = null
  }
  dragPointerId = undefined
}

function restoreViewAfterResize(): void {
  if (!suspendView) return
  suspendView = false
  scheduleSync()
}

function onResizeStart(e: PointerEvent): void {
  const el = paneRef.value
  if (!el || (e.pointerType === 'mouse' && e.button !== 0)) return
  pressing = true
  resizing.value = false
  startX = e.clientX
  startWidth = el.getBoundingClientRect().width || DEFAULT_WIDTH
  dragHandle = e.currentTarget as HTMLElement
  dragPointerId = e.pointerId
  try {
    dragHandle.setPointerCapture?.(e.pointerId)
  } catch {
    // 指针已失效时不阻断拖拽：window 级监听仍然有效。
  }
  suspendView = true
  const api = bridge()
  if (api && props.visible && !showHint.value) {
    void api.setVisible(false).catch(() => false)
  }
  window.addEventListener('pointermove', onResizeMove)
  window.addEventListener('pointerup', onResizeEnd)
  window.addEventListener('pointercancel', onResizeEnd)
}

function onResizeMove(e: PointerEvent): void {
  if (!pressing) return
  const dx = e.clientX - startX
  if (!resizing.value) {
    if (Math.abs(dx) < DEAD_ZONE_PX) return
    resizing.value = true
    window.addEventListener('keydown', onResizeEscape, true)
  }
  // 手柄在左（面板在右）时向右拖是变窄
  const signed = props.handleSide === 'left' ? -dx : dx
  paneWidth.value = clampWidth(startWidth + signed)
}

function onResizeEnd(): void {
  if (!pressing) return
  pressing = false
  removeDragListeners()
  const moved = resizing.value
  resizing.value = false
  if (moved) persistWidth()
  restoreViewAfterResize()
}

function onResizeEscape(e: KeyboardEvent): void {
  if (e.key !== 'Escape' || !resizing.value) return
  pressing = false
  resizing.value = false
  removeDragListeners()
  paneWidth.value = readStoredWidth()
  restoreViewAfterResize()
}

function onResizeKey(e: KeyboardEvent): void {
  if (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight') return
  e.preventDefault()
  const base = paneWidth.value ?? paneRef.value?.getBoundingClientRect().width ?? DEFAULT_WIDTH
  const step = props.handleSide === 'left' ? -16 : 16
  const next = clampWidth(base + (e.key === 'ArrowLeft' ? -step : step))
  paneWidth.value = next
  persistWidth()
}

function resetWidth(): void {
  paneWidth.value = null
  persistWidth()
}

const paneStyle = computed(() => ({
  width: `${paneWidth.value ?? DEFAULT_WIDTH}px`,
  flex: '0 0 auto',
}))

/**
 * 主进程的浏览器视图桥。
 *
 * 拿不到时必须**降级成提示**而不是静默不挂：网页端（团队模式）没有这套 IPC，
 * 用户看到一块空白面板会以为是加载失败。
 */
function bridge() {
  const api = (window as unknown as { chironDesktop?: { browserView?: Record<string, unknown> } })
    .chironDesktop
  return api?.browserView as BrowserViewBridge | undefined
}

interface BrowserTab {
  id: number
  url?: string
  title?: string
  loading?: boolean
  active?: boolean
}

interface ViewState {
  attached?: boolean
  visible?: boolean
  url?: string
  title?: string
  loading?: boolean
  canGoBack?: boolean
  canGoForward?: boolean
  activeTabId?: number
  tabs?: BrowserTab[]
}

interface BrowserViewBridge {
  attach: (rect: Rect) => Promise<{ attached: boolean; webContentsId: number }>
  setBounds: (rect: Rect) => Promise<boolean>
  setVisible: (v: boolean) => Promise<boolean>
  detach: () => Promise<boolean>
  setNetworkPolicy: (policy: string) => Promise<boolean>
  status: () => Promise<{ attached: boolean; webContentsId: number | null; url: string }>
  navigate?: (url: string) => Promise<unknown>
  back?: () => Promise<boolean>
  forward?: () => Promise<boolean>
  reload?: () => Promise<boolean>
  getState?: () => Promise<ViewState | null>
  /** 多标签：主进程维护标签集合（每个标签一个 WebContentsView）。 */
  listTabs?: () => Promise<BrowserTab[]>
  createTab?: (url?: string) => Promise<BrowserTab>
  switchTab?: (tabId: number) => Promise<BrowserTab>
  closeTab?: (tabId: number) => Promise<{ closed: number; active: number }>
  /** 订阅页面状态（URL/标题/加载/历史），返回取消订阅函数。 */
  onState?: (callback: (state: ViewState) => void) => () => void
}

interface Rect {
  x: number
  y: number
  width: number
  height: number
}

/** 视图的占位地址（about:blank 与它的 # 标记）不该出现在地址栏里。 */
function isBlankUrl(url: string): boolean {
  return !url || url === 'about:blank' || url.startsWith('about:blank#')
}

/** 用户输入的地址：只有 http/https 才算完整地址，其余补 https://（主进程还会再校验）。 */
function normalizeAddress(raw: string): string {
  const value = raw.trim()
  if (!value) return ''
  if (/^https?:\/\//i.test(value)) return value
  return `https://${value}`
}

const liveUrl = ref(props.url || '')
const pageTitle = ref('')
const loading = ref(false)
const canGoBack = ref(false)
const canGoForward = ref(false)
const tabs = ref<BrowserTab[]>([])
const activeTabId = ref(0)
const addressInput = ref(isBlankUrl(liveUrl.value) ? '' : liveUrl.value)
const addressFocused = ref(false)
const addressRef = ref<HTMLInputElement | null>(null)
let unsubscribeState: (() => void) | undefined

/** 主进程推来的状态（agent 导航、用户点链接、前进后退都会触发）。 */
function applyState(next: ViewState | null | undefined): void {
  if (!next) return
  if (typeof next.url === 'string') {
    liveUrl.value = next.url
    if (!addressFocused.value) {
      addressInput.value = isBlankUrl(next.url) ? '' : next.url
    }
  }
  if (typeof next.title === 'string') pageTitle.value = next.title
  if (typeof next.loading === 'boolean') loading.value = next.loading
  if (typeof next.canGoBack === 'boolean') canGoBack.value = next.canGoBack
  if (typeof next.canGoForward === 'boolean') canGoForward.value = next.canGoForward
  if (typeof next.activeTabId === 'number') activeTabId.value = next.activeTabId
  if (Array.isArray(next.tabs)) tabs.value = next.tabs
}

function tabLabel(tab: BrowserTab): string {
  const title = String(tab.title || '').trim()
  if (title) return title.slice(0, 24)
  const raw = String(tab.url || '').trim()
  if (!raw || isBlankUrl(raw)) return t('chat.browser_view_untitled')
  try {
    return new URL(raw).host.slice(0, 24) || raw.slice(0, 24)
  } catch {
    return raw.slice(0, 24)
  }
}

async function createTab(): Promise<void> {
  const api = bridge()
  if (!api?.createTab) return
  try {
    await api.createTab('')
    lastError.value = ''
  } catch (err) {
    lastError.value = String((err as { message?: string })?.message || err)
  }
}

async function switchTab(tabId: number): Promise<void> {
  const api = bridge()
  if (!api?.switchTab) return
  try {
    await api.switchTab(tabId)
    lastError.value = ''
  } catch (err) {
    lastError.value = String((err as { message?: string })?.message || err)
  }
}

async function closeTab(tabId: number): Promise<void> {
  const api = bridge()
  if (!api?.closeTab) return
  try {
    await api.closeTab(tabId)
    lastError.value = ''
  } catch (err) {
    lastError.value = String((err as { message?: string })?.message || err)
  }
}

async function syncLiveState(): Promise<void> {
  const api = bridge()
  if (!api) return
  try {
    if (api.getState) {
      applyState(await api.getState())
    } else if (api.status) {
      const status = await api.status()
      applyState({url: status.url})
    }
  } catch {
    // 旁路状态读不到不影响面板挂载；页面本身仍然可用。
  }
}

async function navigateTo(address: string): Promise<void> {
  const api = bridge()
  const target = normalizeAddress(address)
  if (!api?.navigate || !target) return
  lastError.value = ''
  try {
    await api.navigate(target)
    addressInput.value = target
  } catch (err) {
    // 非法地址/离线拦截都会在这里抛：显示原因，不把用户输入清掉。
    lastError.value = String((err as Error)?.message || err)
  }
}

async function submitAddress(): Promise<void> {
  await navigateTo(addressInput.value)
}

async function goBack(): Promise<void> {
  const api = bridge()
  if (!api?.back) return
  await api.back().catch(() => false)
}

async function goForward(): Promise<void> {
  const api = bridge()
  if (!api?.forward) return
  await api.forward().catch(() => false)
}

async function reload(): Promise<void> {
  const api = bridge()
  if (!api?.reload) return
  await api.reload().catch(() => false)
}

watch(() => props.url, (next) => {
  liveUrl.value = String(next || '')
  if (!addressFocused.value) {
    addressInput.value = isBlankUrl(liveUrl.value) ? '' : liveUrl.value
  }
})

/** 量当前矩形。取整到 CSS px：亚像素会让原生视图与 DOM 之间出现 1px 缝。 */
function measure(): Rect | null {
  const el = hostRef.value
  if (!el) return null
  const r = el.getBoundingClientRect()
  if (r.width <= 0 || r.height <= 0) return null
  return {
    x: Math.round(r.left),
    y: Math.round(r.top),
    width: Math.round(r.width),
    height: Math.round(r.height),
  }
}

const canEmbed = computed(() => Boolean(bridge()))
const showHint = computed(() => !canEmbed.value || Boolean(props.unavailableReason))

/** 把当前矩形推给主进程。attach 只在第一次做，之后只 setBounds。 */
async function syncBounds(): Promise<void> {
  const api = bridge()
  if (!api) return
  // 拖拽期间视图被临时隐藏：等松手后由 scheduleSync 统一同步矩形并恢复可见。
  if (suspendView) return
  if (!props.visible || showHint.value) {
    // 不该显示时明确隐藏：原生视图不会因为 DOM 里的 div 没了就自动消失。
    await api.setVisible(false).catch(() => false)
    return
  }
  if (!attached.value) {
    const rect = measure()
    if (!rect) return
    try {
      await api.attach(rect)
      attached.value = true
      lastError.value = ''
    } catch (err) {
      // 失败要说出来：静默的话用户只看到一块空白，无从判断是"页面没加载"还是"挂不上"。
      lastError.value = String((err as Error)?.message || err)
      return
    }
  } else {
    const rect = measure()
    if (rect) await api.setBounds(rect).catch(() => false)
  }
  await api.setVisible(true).catch(() => false)
}

let ro: ResizeObserver | null = null
let rafId = 0

/**
 * 把联网策略下发给主进程。
 *
 * 引擎侧已经在工具层拒绝了离线时的浏览器调用，但页面自己的请求（脚本 fetch、
 * 图片、重定向）不经过工具层 —— 只有视图层的 webRequest 拦截能挡住。
 */
async function syncNetworkPolicy(): Promise<void> {
  const api = bridge()
  if (!api?.setNetworkPolicy) return
  await api.setNetworkPolicy(props.networkPolicy || 'inherit').catch(() => false)
}

watch(() => props.networkPolicy, syncNetworkPolicy)

/**
 * 合帧：ResizeObserver 与 scroll 在拖拽时会高频触发，每次都跨进程 setBounds
 * 会造成明显卡顿。这里只保留最后一帧的矩形。
 */
function scheduleSync(): void {
  if (rafId) return
  rafId = requestAnimationFrame(() => {
    rafId = 0
    void syncBounds()
  })
}

async function teardown(): Promise<void> {
  const api = bridge()
  if (!api) return
  await api.setVisible(false).catch(() => false)
  if (attached.value) {
    await api.detach().catch(() => false)
    attached.value = false
  }
}

onMounted(async () => {
  await nextTick()
  const api = bridge()
  if (api?.onState) unsubscribeState = api.onState(applyState)
  void syncLiveState()
  if (typeof ResizeObserver !== 'undefined' && hostRef.value) {
    ro = new ResizeObserver(scheduleSync)
    ro.observe(hostRef.value)
  }
  window.addEventListener('resize', scheduleSync)
  window.addEventListener('scroll', scheduleSync, true)
  void syncBounds()
  void syncNetworkPolicy()
})

onBeforeUnmount(() => {
  removeDragListeners()
  ro?.disconnect()
  ro = null
  unsubscribeState?.()
  unsubscribeState = undefined
  window.removeEventListener('resize', scheduleSync)
  window.removeEventListener('scroll', scheduleSync, true)
  if (rafId) cancelAnimationFrame(rafId)
  // 离开时必须摘挂：不摘的话，切到别的页面后原生视图还留在屏幕上，
  // 用户会看到"一个不该出现的网页"盖住聊天界面。
  void teardown()
})

watch(
  () => props.visible,
  async (v) => {
    if (!v) {
      await teardown()
      return
    }
    await nextTick()
    await syncBounds()
  },
)
</script>

<template>
  <section
      ref="paneRef"
      :class="[`handle-${handleSide}`, { resizing }]"
      :style="paneStyle"
      class="bvp"
  >
    <div
        :aria-label="t('auth.drag_to_resize_double_click_to_reset')"
        :class="`handle-${handleSide}`"
        aria-orientation="vertical"
        class="bvp-resize"
        role="separator"
        tabindex="0"
        @dblclick="resetWidth"
        @keydown="onResizeKey"
        @pointerdown="onResizeStart"
    />
    <div
        v-if="canEmbed && !showHint && tabs.length > 0"
        class="bvp-tabs"
        role="tablist"
    >
      <button
          v-for="tab in tabs"
          :key="tab.id"
          :aria-selected="tab.id === activeTabId"
          :class="{ active: tab.id === activeTabId }"
          :title="tab.url || tabLabel(tab)"
          class="bvp-tab"
          role="tab"
          type="button"
          @click="switchTab(tab.id)"
      >
        <span class="bvp-tab-title">{{ tabLabel(tab) }}</span>
        <span
            v-if="tabs.length > 1"
            :aria-label="t('chat.browser_view_close_tab')"
            :title="t('chat.browser_view_close_tab')"
            class="bvp-tab-close"
            role="button"
            tabindex="0"
            @click.stop="closeTab(tab.id)"
            @keydown.enter.stop="closeTab(tab.id)"
        >×</span>
      </button>
      <button
          :aria-label="t('chat.browser_view_new_tab')"
          :title="t('chat.browser_view_new_tab')"
          class="bvp-tab-new"
          type="button"
          @click="createTab"
      >+
      </button>
    </div>
    <header class="bvp-bar">
      <span class="bvp-dot" :class="{ live: visible && !showHint }" aria-hidden="true" />
      <div class="bvp-nav">
        <button
            :aria-label="t('chat.browser_view_back')"
            :disabled="!canEmbed || showHint || !canGoBack"
            :title="t('chat.browser_view_back')"
            class="bvp-icon"
            type="button"
            @click="goBack"
        >‹
        </button>
        <button
            :aria-label="t('chat.browser_view_forward')"
            :disabled="!canEmbed || showHint || !canGoForward"
            :title="t('chat.browser_view_forward')"
            class="bvp-icon"
            type="button"
            @click="goForward"
        >›
        </button>
        <button
            :aria-label="t('chat.browser_view_reload')"
            :class="{ spinning: loading }"
            :disabled="!canEmbed || showHint"
            :title="t('chat.browser_view_reload')"
            class="bvp-icon"
            type="button"
            @click="reload"
        >↻
        </button>
      </div>
      <form class="bvp-address" @submit.prevent="submitAddress">
        <input
            ref="addressRef"
            v-model="addressInput"
            :aria-label="t('chat.browser_view_address_placeholder')"
            :disabled="!canEmbed || showHint"
            :placeholder="t('chat.browser_view_address_placeholder')"
            :title="liveUrl || pageTitle"
            autocomplete="off"
            class="bvp-address-input"
            inputmode="url"
            spellcheck="false"
            type="text"
            @blur="addressFocused = false"
            @focus="addressFocused = true"
        />
      </form>
      <button
        type="button"
        class="bvp-close"
        :aria-label="t('chat.browser_view_close')"
        :title="t('chat.browser_view_close')"
        @click="emit('close')"
      >×</button>
    </header>
    <div
        v-if="actionLabel"
        :title="actionLabel"
        class="bvp-action"
    >{{ actionLabel }}
    </div>

    <!--
      占位区：这块矩形就是原生视图要覆盖的位置。
      不能在里面渲染任何可见内容 —— 原生视图盖在最上层，DOM 里的东西用户看不见，
      写了反而会让人以为页面被挡住。
    -->
    <div
      ref="hostRef"
      class="bvp-host"
      :class="{ hint: showHint }"
    >
      <div
        v-if="showHint"
        class="bvp-hint"
      >
        {{ unavailableReason || t('chat.browser_view_unavailable') }}
      </div>
      <div
        v-else-if="lastError"
        class="bvp-hint"
      >{{ lastError }}</div>
    </div>
  </section>
</template>

<style scoped>
.bvp {
  position: relative; /* 分栏手柄的定位锚点 */
  z-index: var(--z-content); /* 手柄伸到面板外，需压过同级的会话区 */
  display: flex;
  flex-direction: column;
  min-width: 0;
  min-height: 0;
  height: 100%;
  background: var(--surface, #fff);
  border-inline-start: 1px solid var(--border, rgba(0, 0, 0, 0.08));
  /* 不能裁剪：手柄贴在面板外侧，否则伸出的可点击区会被切掉 */
  overflow: visible;
}

.bvp.handle-left {
  border-inline-start: 0;
  border-inline-end: 1px solid var(--border, rgba(0, 0, 0, 0.08));
}

/* 分栏手柄：平时不可见，悬停/拖动/聚焦时才显形（与 WorkbenchPanel 一致）。
   整条贴在面板**外侧**：面板内的区域被原生 WebContentsView 盖着，HTML 手柄
   在那里点不到，只有伸出面板外、落在会话区上的这部分能稳定命中。 */
.bvp-resize {
  position: absolute;
  top: 0;
  bottom: 0;
  width: 8px;
  z-index: var(--z-sticky);
  cursor: col-resize;
  background: transparent;
  transition: background-color var(--dur-fast) var(--ease-out);
  touch-action: none;
}

.bvp-resize.handle-left {
  left: -8px;
}

.bvp-resize.handle-right {
  right: -8px;
}

.bvp-resize:hover,
.bvp.resizing .bvp-resize {
  background: var(--primary-bg);
}

.bvp-resize:focus-visible {
  outline: 2px solid var(--primary);
  outline-offset: -2px;
}

.bvp.resizing {
  user-select: none;
}

.bvp-bar {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 6px 10px;
  border-bottom: 1px solid var(--border, rgba(0, 0, 0, 0.08));
  font-size: var(--fs-xs);
  min-height: 32px;
}

.bvp-dot {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: var(--text-tertiary, rgba(0, 0, 0, 0.3));
  flex: none;
}

/* 亮起表示 agent 正在操作这个页面：用户不用盯着内容也能知道它被驱动了。 */
.bvp-dot.live {
  background: var(--accent, #2f7cf6);
  box-shadow: 0 0 0 3px color-mix(in srgb, var(--accent, #2f7cf6) 22%, transparent);
}

.bvp-url {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--text-secondary, rgba(0, 0, 0, 0.65));
  /* URL 用逻辑内边距：RTL 下不能靠 padding-left 硬撑。 */
  padding-inline-start: 2px;
}

.bvp-nav {
  display: inline-flex;
  align-items: center;
  gap: 2px;
  flex: none;
}

.bvp-icon {
  flex: none;
  width: 24px;
  height: 24px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  border: 0;
  border-radius: 4px;
  background: transparent;
  color: var(--text-secondary, rgba(0, 0, 0, 0.65));
  font-size: var(--fs-md);
  line-height: 1;
  cursor: pointer;
}

.bvp-icon:hover:not(:disabled) {
  background: var(--hover, rgba(0, 0, 0, 0.06));
}

.bvp-icon:disabled {
  opacity: 0.35;
  cursor: default;
}

.bvp-icon.spinning {
  animation: bvp-spin var(--dur-spin) linear infinite;
}

@keyframes bvp-spin {
  to {
    transform: rotate(360deg);
  }
}

.bvp-address {
  flex: 1 1 auto;
  min-width: 0;
  margin: 0;
}

.bvp-address-input {
  width: 100%;
  min-width: 0;
  height: 24px;
  padding: 0 8px;
  border: 1px solid transparent;
  border-radius: 6px;
  background: var(--surface-subtle, rgba(0, 0, 0, 0.04));
  color: var(--text-primary, inherit);
  font-size: var(--fs-xs);
  font-family: inherit;
  outline: none;
}

.bvp-address-input:focus {
  border-color: var(--accent, #2f7cf6);
  background: var(--surface, #fff);
}

.bvp-address-input:disabled {
  opacity: 0.5;
}

/* 动作标签单独一行：地址栏需要完整的可点击宽度，挤在同一行会两头都看不清。 */
.bvp-action {
  display: block;
  max-width: none;
  padding: 3px 10px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: var(--fs-xs);
  color: var(--text-tertiary, rgba(0, 0, 0, 0.45));
  border-bottom: 1px solid var(--border, rgba(0, 0, 0, 0.08));
}

.bvp-close {
  flex: none;
  border: 0;
  background: transparent;
  color: var(--text-secondary, rgba(0, 0, 0, 0.65));
  font-size: var(--fs-lg);
  line-height: 1;
  cursor: pointer;
  padding: 2px 6px;
  border-radius: 4px;
}

.bvp-close:hover {
  background: var(--hover, rgba(0, 0, 0, 0.06));
}

.bvp-host {
  position: relative;
  flex: 1 1 auto;
  min-height: 0;
  /* 不设背景：原生视图覆盖其上，底色由主进程的 setBackgroundColor 决定。 */
  background: transparent;
}

/* 不可用时才需要一块可见底色与提示文字（此时没有原生视图盖着）。 */
.bvp-host.hint {
  display: flex;
  align-items: center;
  justify-content: center;
  background: var(--surface-subtle, rgba(0, 0, 0, 0.02));
  padding: 24px;
}

.bvp-hint {
  max-width: 32ch;
  text-align: center;
  font-size: var(--fs-xs);
  line-height: 1.6;
  color: var(--text-tertiary, rgba(0, 0, 0, 0.45));
}

/* ── 多标签条 ────────────────────────────────────────────── */
.bvp-tabs {
  display: flex;
  align-items: center;
  gap: 2px;
  padding: 3px 6px 0;
  overflow-x: auto;
  scrollbar-width: none;
  border-bottom: 1px solid var(--border-subtle, rgba(0, 0, 0, 0.08));
}

.bvp-tab {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  max-width: 160px;
  min-width: 0;
  padding: 3px 8px;
  border: 1px solid transparent;
  border-radius: 6px 6px 0 0;
  background: transparent;
  color: var(--text-tertiary, rgba(0, 0, 0, 0.55));
  font-size: var(--fs-xs);
  line-height: 1.5;
  cursor: pointer;
  flex: 0 1 auto;
}

.bvp-tab:hover {
  background: var(--surface-hover, rgba(0, 0, 0, 0.04));
}

.bvp-tab.active {
  background: var(--surface-elevated, #fff);
  color: var(--text-primary, rgba(0, 0, 0, 0.86));
  border-color: var(--border-subtle, rgba(0, 0, 0, 0.08));
  border-bottom-color: transparent;
}

.bvp-tab-title {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.bvp-tab-close {
  flex: none;
  font-size: var(--fs-xs);
  line-height: 1;
  opacity: 0.55;
  border-radius: 3px;
  padding: 0 2px;
}

.bvp-tab-close:hover {
  opacity: 1;
  background: var(--surface-hover, rgba(0, 0, 0, 0.08));
}

.bvp-tab-new {
  flex: none;
  border: none;
  background: transparent;
  color: var(--text-tertiary, rgba(0, 0, 0, 0.55));
  font-size: var(--fs-lg);
  line-height: 1;
  padding: 2px 7px;
  border-radius: 6px;
  cursor: pointer;
}

.bvp-tab-new:hover {
  background: var(--surface-hover, rgba(0, 0, 0, 0.05));
  color: var(--text-primary, rgba(0, 0, 0, 0.86));
}
</style>
