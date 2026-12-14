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
  }>(),
  {
    visible: false,
    actionLabel: '',
    url: '',
    unavailableReason: '',
    networkPolicy: 'inherit',
  },
)

const emit = defineEmits<{
  /** 面板自己关掉时通知父级（父级不接管的话，原生视图会留在原地）。 */
  (e: 'close'): void
}>()

const hostRef = ref<HTMLElement | null>(null)
const attached = ref(false)
const lastError = ref('')

/**
 * 主进程的浏览器视图桥。
 *
 * 拿不到时必须**降级成提示**而不是静默不挂：网页端（团队模式）没有这套 IPC，
 * 用户看到一块空白面板会以为是加载失败。
 */
function bridge() {
  const api = (window as unknown as { chironDesktop?: { browserView?: Record<string, unknown> } })
    .chironDesktop
  return api?.browserView as
    | {
        attach: (rect: Rect) => Promise<{ attached: boolean; webContentsId: number }>
        setBounds: (rect: Rect) => Promise<boolean>
        setVisible: (v: boolean) => Promise<boolean>
        detach: () => Promise<boolean>
        setNetworkPolicy: (policy: string) => Promise<boolean>
        status: () => Promise<{ attached: boolean; webContentsId: number | null; url: string }>
      }
    | undefined
}

interface Rect {
  x: number
  y: number
  width: number
  height: number
}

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
  if (!api || !props.visible || showHint.value) {
    // 不该显示时明确隐藏：原生视图不会因为 DOM 里的 div 没了就自动消失。
    if (api) await api.setVisible(false).catch(() => false)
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
  ro?.disconnect()
  ro = null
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
  <section class="bvp">
    <header class="bvp-bar">
      <span class="bvp-dot" :class="{ live: visible && !showHint }" aria-hidden="true" />
      <span
        class="bvp-url"
        :title="url"
      >{{ url || t('chat.browser_view_blank') }}</span>
      <span
        v-if="actionLabel"
        class="bvp-action"
        :title="actionLabel"
      >{{ actionLabel }}</span>
      <button
        type="button"
        class="bvp-close"
        :aria-label="t('chat.browser_view_close')"
        :title="t('chat.browser_view_close')"
        @click="emit('close')"
      >×</button>
    </header>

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
  display: flex;
  flex-direction: column;
  min-height: 0;
  height: 100%;
  background: var(--surface, #fff);
  border-inline-start: 1px solid var(--border, rgba(0, 0, 0, 0.08));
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

.bvp-action {
  flex: 0 1 auto;
  max-width: 45%;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--text-tertiary, rgba(0, 0, 0, 0.45));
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
</style>
