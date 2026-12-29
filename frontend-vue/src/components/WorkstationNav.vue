<template>
  <div class="workstation-nav" />
</template>

<!-- 普通 script 块：导出 executeQuickCommand 供全局停靠坞（AppLayout）与首页指挥台复用同一套
     快速命令逻辑：把文本交给聊天页的「待发送文本」通道（quickAsk）→ 跳转 /chat 走常规对话链路 -->
<script lang="ts">
import router from '../router'
import { submitQuickAskText } from '../utils/quickAsk'

export interface QuickCommandRunResult {
  sessionId: string
  title: string
}

/** 快速命令统一入口（首页指挥台 / 停靠坞 / 命令面板）。
 *
 * 为什么不走 `/v1/quick-execute` + `/chat?task=uni_…`：统一任务模式已并入常规对话
 * 链路（P1-e，`ChatView.unifiedMode` 恒为 false）—— `?task=` 的 `uni_` 会话不会被
 * 恢复（onMounted 里的 `switchSession` 会把消息区切回最近的普通会话），继续发言也
 * 不会走 `sendUnified`。首页指挥台因此表现为"点了执行没结果 / 跳过去是别的会话"。
 *
 * 现在走常规链路：`submitQuickAskText()` 把文本放进聊天页的待发送通道（聊天页已挂载
 * 时由 `onQuickAskText` 立即 `sendMessage`；从首页跳过去时由 `ChatView` 的 onMounted
 * 消费），再跳 `/chat`。会话创建、模型选择、SSE 流式与工具/模式/上下文全复用聊天页一套。
 */
export async function executeQuickCommand(
  command: string,
): Promise<QuickCommandRunResult> {
  const text = String(command || '').trim()
  if (!text) throw new Error('command is required')
  submitQuickAskText(text)
  await router.push({ path: '/chat' })
  return { sessionId: '', title: text.substring(0, 50) }
}
</script>

<script setup lang="ts">
// 空的 setup 块，确保组件有默认导出
</script>
