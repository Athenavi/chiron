<script setup lang="ts">
/**
 * ZCode 插件 UI 的宿主容器。
 *
 * 只加载 `chiron-plugin://` 协议（Electron 主进程负责把 URL 映射到
 * `bundled/zcode-plugins/<name>/<version>/ui/` 内的文件，并校验越界/blocked 包）。
 *
 * 安全边界：
 * - iframe 不给 `allow-same-origin`：插件页面是独立 opaque origin，拿不到宿主的
 *   cookie/localStorage，也不能直接读宿主 DOM；
 * - 只接受 `event.source === iframe.contentWindow` 的 postMessage，避免别的窗口
 *   伪造“插件消息”；
 * - 插件页面的 CSP 由主进程响应头下发（`connect-src 'none'`），页面无法外连。
 *
 * 真正的业务桥（把选中内容引用回对话、截图、打开文件）在后续接入；本组件先把
 * 资源加载与消息隔离钉住。
 */
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'

const props = withDefaults(
  defineProps<{
    plugin: string
    entry?: string
    title?: string
  }>(),
  { entry: 'index.html', title: '' },
)

const emit = defineEmits<{
  (e: 'load'): void
  (e: 'message', data: unknown): void
}>()

const frame = ref<HTMLIFrameElement | null>(null)

const src = computed(() => {
  const plugin = encodeURIComponent(props.plugin)
  const entry = String(props.entry || 'index.html')
    .replace(/^[/\\]+/, '')
    .split('/')
    .filter(Boolean)
    .map(encodeURIComponent)
    .join('/')
  return `chiron-plugin://${plugin}/${entry || 'index.html'}`
})

function onMessage(event: MessageEvent) {
  if (!frame.value || event.source !== frame.value.contentWindow) return
  emit('message', event.data)
}

onMounted(() => window.addEventListener('message', onMessage))
onBeforeUnmount(() => window.removeEventListener('message', onMessage))
</script>

<template>
  <div class="plugin-surface">
    <iframe
      ref="frame"
      class="plugin-surface-frame"
      :src="src"
      :title="title || plugin"
      sandbox="allow-scripts"
      referrerpolicy="no-referrer"
      @load="emit('load')"
    />
  </div>
</template>

<style scoped>
.plugin-surface {
  width: 100%;
  height: 100%;
  min-height: 240px;
  background: var(--color-bg-container, #fff);
}
.plugin-surface-frame {
  display: block;
  width: 100%;
  height: 100%;
  border: 0;
}
</style>
