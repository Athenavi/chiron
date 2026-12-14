<script setup lang="ts">
import { ref, onMounted, onUnmounted, watch, computed, nextTick } from 'vue'
import { Input, Button, Select, Popover } from 'ant-design-vue'
import { CloseOutlined } from '@ant-design/icons-vue'
import { ArrowUp, Square, Paperclip, FolderOpen, Settings, GitBranch, Mic } from '@lucide/vue'
import api, { uploadFile, listModels } from '../../api'
import type { LlmModel } from '../../api'
import { serverErrorDetail } from '../../utils/apiError'
import type { ChatAttachment } from './chat-types'
import type { ContextChip } from './contextChips'
import type { ZcodePluginCommand } from '../../api/zcodeCommands'
import { pluginCommandSlash } from './pluginCommands'
import MediaPickerDialog from './MediaPickerDialog.vue'
import { useAuthStore } from '../../stores/auth'
import { privateKey } from '../../utils/privateStorage'
import { notify } from '../../utils/notify'
import { TOUR_ANCHORS } from '../../composables/useOnboardingTour'
import { classifyEnter } from './ime'
import { fileTypeBadge } from '../../utils/fileName'
import { desktopHost } from '../../stores/device'
import { EFFORT_DEFAULT, effortFromSelect, effortSelectOptions } from './effort'

import { useI18n } from 'vue-i18n'
const { t: tr } = useI18n()

const VISIBLE_CONTEXT_CHIPS = 3
const visibleContextChips = computed(() => (props.contextChips ?? []).slice(0, VISIBLE_CONTEXT_CHIPS))
const hiddenContextChips = computed(() => (props.contextChips ?? []).slice(VISIBLE_CONTEXT_CHIPS))
/** 思考档位选项：「关 / 低 / 高 / 最高」。顺序与标签的唯一事实源在 ./effort.ts */
const effortOptions = computed(() => effortSelectOptions(tr))
const props = defineProps<{
  loading: boolean
  /**
   * 本回合已运行秒数，由父组件按**该会话的起点时间戳**派生。
   *
   * 不能在这里自己数秒：组件本地计数器只认"这次挂载后过了多久"，切会话回来
   * 会从 0 重来，看起来像任务被重启。父组件持有会话级起点，这里只做展示。
   */
  elapsedSeconds?: number
  mode: string
  /** 对话模式选项；`desc` 是该模式**本次生效**的差异说明（工具集/上下文/压缩），
      由 ChatView 从 MODE_PRESETS 提供 —— 切换后要让用户看得到变了什么。 */
  modeOptions: { label: string; value: string; desc?: string }[]
  disabled?: boolean
  /** 当前会话 ID，用于按会话持久化草稿 */
  sessionId?: string
  /** 模型路由：当前会话 llm_config.model（空 = 后端默认路由） */
  model?: string
  /** 当前人格 id（空 = 使用后台默认人格 / 不注入）。 */
  persona?: string
  /** 可选人格（后台「人格管理」里启用的条目；由父组件加载）。 */
  personaOptions?: { label: string; value: string }[]
  /** 输出风格（default/concise/detailed/teaching/code）：差距B，用户可见的输出控制 */
  outputStyle?: string
  /** 语言偏好（auto/zh-CN/en-US/ar）：差距B */
  language?: string
  /** 思考语言（D2）：与"回复语言"分开设置 —— 有人要"用英文思考、用中文回答" */
  reasoningLanguage?: string
  /** 思考档位（空串 = 关）：与模式同属请求级参数，所以收进「对话设置」。 */
  effort?: string
  /** 已带入本次对话的上下文（知识库 / Agent / 技能 / 工作流 / 插件 / 记忆分类）。
      对齐 reasonix 的 `composer-context`：绑定是"沉默生效"的，不显式呈现就是幽灵行为。 */
  contextChips?: ContextChip[]
  /** 当前会话所属的项目（session-map project id）。
      `@` 引用文件需要它来定位搜索范围；为空时文件那一源整体缺席（而不是报错）——
      不属于任何项目的会话，本来就没有"项目文件"可言。 */
  projectId?: string
  /** 发送失败、已暂存在本地的消息条数。>0 时在操作行上方出现横幅
      （对应 CDS 2.0 §2.3 的 ChatComposerQueuedMessages）。 */
  failedQueueCount?: number
  /** 暂存队列的**可预览**条目。
      只传降维后的展示字段：输入区不需要（也不该）知道 outbox 的存储格式（failedOutbox.ts），
      但"只有一条『N 条未送达』"看不到内容也没法判断要不要重发 —— 预览与逐条取回都要它。 */
  outboxItems?: { id: string; preview: string; attachmentCount: number }[]
}>()

const emit = defineEmits<{
  (e: 'send', text: string, attachments?: ChatAttachment[]): void
  (e: 'stop'): void
  /** `@` 提及选中的资源：以「引用 chip」形式交给父组件（与 URL chips 同一条链路） */
  (e: 'mention-add', payload: { type: string; id: string; name: string }): void
  (e: 'update:mode', mode: string): void
  /** 模型路由：用户选择了模型（空字符串 = 恢复后端默认） */
  (e: 'model-change', model: string): void
  /** 人格切换（空字符串 = 跟随默认人格） */
  (e: 'persona-change', personaId: string): void
  /** 输出风格（差距B）：default/concise/detailed/teaching/code */
  (e: 'update:outputStyle', style: string): void
  /** 语言偏好（差距B）：auto/zh-CN/en-US/ar */
  (e: 'update:language', lang: string): void
  /** 思考语言（D2）：auto/zh-CN/en-US/ar */
  (e: 'update:reasoningLanguage', lang: string): void
  /** 思考档位：'' / low / high / max */
  (e: 'update:effort', level: string): void
  /** 移除一个上下文 chip（点输入区上方 chip 行的 × ） */
  (e: 'remove-context-chip', chip: ContextChip): void
  /** 重发暂存队列（横幅上的「立即重发」） */
  (e: 'retry-outbox'): void
  /** 丢弃暂存队列（横幅上的「全部丢弃」） */
  (e: 'discard-outbox'): void
  /** 把某条暂存消息**取回输入框**重新编辑/发送（预览列表里逐条操作）。
      父组件负责从队列里删掉它并把内容交回 `restoreDraft`。 */
  (e: 'retrieve-outbox', id: string): void
  /** 斜杠命令 */
  (e: 'command', cmd: string): void
  /** 插件命令（`commands/*.md`）：已选中的命令 + 用户在 `/命令 ` 后输入的参数。
      展开与发送由父组件负责（提示词模板要注入到一次真实回合里，见 ChatView）。 */
  (e: 'plugin-command', payload: { command: ZcodePluginCommand; args: string }): void
  /** 上下文快捷按钮：展开侧栏（若为抽屉模式） */
  (e: 'open-panel'): void
  /** 运行中补充指令（steer）：把文本送进**正在跑**的回合，不打断它。
      与 `send` 的区别是语义级别的：`send` 会先 `stop` 再重开一轮，`steer` 让这一轮
      接着跑、只是改方向。父组件负责真正的 HTTP 调用与错误呈现。 */
  (e: 'steer', text: string): void
}>()

const input = ref('')
const textareaRef = ref()
/** 输入框是否聚焦：提示文案只在聚焦且为空时显示，避免长期占位。 */
const composerFocused = ref(false)
const fileInputRef = ref<HTMLInputElement | null>(null)
const dragOver = ref(false)

// 附件管理
const pendingAttachments = ref<ChatAttachment[]>([])
const uploading = ref(false)

// 未送达消息的预览默认收起：横幅本身只说条数，展开才看具体内容
// （几百字的失败消息若默认展开，会把输入框挤到看不见）。
const outboxOpen = ref(false)

// 从媒体库选择：复用「媒体库」页面已有的 media_assets 资产作为附件
const showMediaPicker = ref(false)

function onMediaPicked(atts: ChatAttachment[]) {
  const existing = new Set(pendingAttachments.value.map(a => a.id))
  for (const a of atts) {
    if (!existing.has(a.id)) pendingAttachments.value.push(a)
  }
}

// 允许的文件类型（图片 + 常见文档）
const IMAGE_TYPES = ['image/png', 'image/jpeg', 'image/gif', 'image/webp', 'image/svg+xml']
const AUDIO_TYPES = ['audio/mpeg', 'audio/wav', 'audio/ogg', 'audio/flac', 'audio/webm', 'audio/mp4', 'audio/x-m4a', 'audio/aac']
// H65：这里曾经是 50MB 的**硬限制**，而 `uploadFile()` 明确支持 >50MB 走分片上传 ——
// 结果分片路径在聊天里永远走不到（用户看到"超过 50MB"，其实系统能收）。
// 现在这个常量只用于**提示**，真正的上限由上传层（分片）决定。
const MAX_FILE_SIZE = 50 * 1024 * 1024 // 50MB（超过后自动走分片）
const CHUNK_UPLOAD_LIMIT = 2 * 1024 * 1024 * 1024 // 2GB：分片路径的实际上限

// ── 语音输入（Windows 自带 SAPI，音频不出本机） ──
//
// 入口一直显示、点下去才探测：探测要起 PowerShell（几十到几百毫秒），放在挂载时
// 会把首屏拖慢，而且"按钮先出现再消失"比"点了才告诉你没有"更让人困惑。
// 走 SAPI 而不是 Web Speech API，是因为后者的识别后端是 Google 在线服务，
// Electron 官方构建不带密钥，`start()` 之后必然 `onerror`。
const voiceBusy = ref(false)
const isDesktopShell = computed(() => Boolean(desktopHost()?.isDesktop))

async function toggleVoice() {
  if (voiceBusy.value) return
  const host = desktopHost()
  if (!host?.voiceStatus || !host?.voiceListen) {
    notify.error(tr('chat.voice_input_is_unavailable_on_this_machine'))
    return
  }
  voiceBusy.value = true
  try {
    const status = await host.voiceStatus()
    if (!status?.available) {
      // 没装识别语言包与"探测失败"都归到这里：用户能做的动作是同一个
      // （装中文语音识别包 / 换台机器），分开提示只会增加噪音。
      notify.error(tr('chat.voice_input_is_unavailable_on_this_machine'))
      return
    }
    const result = await host.voiceListen({ seconds: 15 })
    if (result?.text) {
      // 追加而不是覆盖：用户可能已经手打了半句再补一句口述。
      const needsSpace = modelValue.value && !/\s$/.test(modelValue.value)
      modelValue.value = modelValue.value + (needsSpace ? ' ' : '') + result.text
      emit('model-change', modelValue.value)
    } else if (result?.error === 'silence') {
      notify.error(tr('chat.no_speech_was_detected_please_speak_closer_to_the_microphone'))
    } else {
      notify.error(tr('chat.voice_input_is_unavailable_on_this_machine'))
    }
  } catch {
    notify.error(tr('chat.voice_input_is_unavailable_on_this_machine'))
  } finally {
    voiceBusy.value = false
  }
}

// ── 模型路由选择器（GET /v1/models，仅 enabled） ──
const models = ref<LlmModel[]>([])
const modelsLoading = ref(false)
const modelValue = ref('')
const modelOptions = computed(() =>
  models.value.map(m => ({
    label: m.display_name ? `${m.provider} ${m.display_name}` : `${m.provider} ${m.name}`,
    value: m.name,
  })),
)

/** a-select 的 update:value 由组件派发，形状取决于 options；这里只做字符串归一 */
function onModelChange(v: unknown) {
  modelValue.value = String(v || '')
  emit('model-change', modelValue.value)
}

// ── 对话模式生效说明 ──
//
// 用户报过"切了模式看不出区别"。模式差异在引擎侧是真实存在的（工具集 / persona /
// 上下文注入 / 压缩），但界面上除了一个下拉值什么都没有，用户只能靠模型回答去猜。
// 这里把**当前模式到底改了什么**常驻显示在选项下方：切一下就换一行字，至少让
// "生效了"这件事可见。
const modeEffect = computed(
  () => props.modeOptions.find(o => o.value === props.mode)?.desc || '',
)

// ── 输出控制（差距B）：输出风格 + 语言偏好 ──
//
// 与「对话模式」同一处置：**请求级实时状态**，随每条消息经 llm_config 下发
// （服务端不存储，避免"前端选、Redis、runtime"三份状态漂移）。
// ⚠️ value 集合必须与 `python-engine/app/agent/output_controls.py` 的枚举逐字一致。
const OUTPUT_STYLE_META = [
  { value: 'default', label: tr('chat.style_default') },
  { value: 'concise', label: tr('chat.style_concise') },
  { value: 'detailed', label: tr('chat.style_detailed') },
  { value: 'teaching', label: tr('chat.style_teaching') },
  { value: 'code', label: tr('chat.style_code') },
] as const
const outputStyleOptions = computed(() => OUTPUT_STYLE_META.map(o => ({ value: o.value, label: o.label })))

const LANGUAGE_META = [
  { value: 'auto', label: tr('chat.lang_auto') },
  { value: 'zh-CN', label: tr('chat.lang_zh') },
  { value: 'en-US', label: tr('chat.lang_en') },
  { value: 'ar', label: tr('chat.lang_ar') },
] as const
const languageOptions = computed(() => LANGUAGE_META.map(o => ({ value: o.value, label: o.label })))

// D2：思考语言 —— 与"回复语言"分开。有人要"用英文思考、用中文回答"（便于复用英文思考链），
// 也有人要"思考和回答同语言"；合成一个旋钮就表达不出来。
const THINK_LANGUAGE_META = [
  { value: 'auto', label: tr('chat.think_lang_auto') },
  { value: 'zh-CN', label: tr('chat.think_lang_zh') },
  { value: 'en-US', label: tr('chat.think_lang_en') },
  { value: 'ar', label: tr('chat.think_lang_ar') },
] as const
const thinkLanguageOptions = computed(() => THINK_LANGUAGE_META.map(o => ({ value: o.value, label: o.label })))

// ── 输入框 placeholder 多态 ──
//
// 对齐 reasonix 的 `composerPlaceholder`：placeholder 不是一句固定文案，而是**随状态**
// 告诉用户"此刻该做什么"。原先只有 dragOver 一种，于是生成中仍写着"发送消息…"，
// 而实际上此时 Enter 是"打断并发送"——语义相反，容易误操作。
const inputPlaceholder = computed(() => {
  if (dragOver.value) return tr('media.release_to_upload_file')
  if (props.loading) return tr('common.generating_press_enter_to_interrupt_and_send')
  if (props.disabled) return tr('chat.this_session_does_not_accept_input')
  return tr('chat.send_message_for_commands_for_history')
})

// ── 运行态内联 ──
//
// 对齐 reasonix 的 `composer-intent-menu__goal-runtime-line`：让"它确实在动"可见。
// 长任务里"只有按钮变成停止"太弱 —— 用户会怀疑卡死，然后去点停止（正是子 Agent
// 被级联取消的常见触发路径）。一个走秒的计时器是最低成本的"活性"证据。
//
// **秒数由父组件给**（`elapsedSeconds`，按会话级起点时间戳派生）。这里不再自建
// `setInterval`：那会让"切会话"重置计数，而切回来时任务其实一直在跑。
const elapsed = computed(() => Math.max(0, Math.floor(props.elapsedSeconds ?? 0)))

// 会话切换/恢复时同步（父组件回传 llm_config.model；空 = 后端默认）
watch(() => props.model, (v) => { modelValue.value = v || '' }, { immediate: true })

// 挂载自动聚焦 + 加载可用模型
onMounted(async () => {
  textareaRef.value?.focus?.()
  try {
    modelsLoading.value = true
    models.value = await listModels()
    // 模型默认兜底：列表到达时若还没有选中任何模型，**自动选第一个可用模型**
    // 并把选择上报给父组件。
    // 否则新建 / 刷新会话时选择器会一直是"未选中"状态（`props.model` 初始为空，
    // 而那个 watch 只在父组件回传时才同步），提交时也不带 model →
    // 落到后端默认模型 → 一旦默认模型被上游下架，就报
    // "Upstream request failed: Model is unavailable."（见 logs/python-engine.stderr.log）。
    if (!modelValue.value && models.value.length) {
      modelValue.value = models.value[0].name
      emit('model-change', modelValue.value)
    }
  } catch {
    models.value = []
  } finally {
    modelsLoading.value = false
  }
})

// ── 本地存储（草稿 / 历史共用）：隐私模式下访问 localStorage 会抛异常，静默降级 ──
function readLocal(key: string): string | null {
  try { return localStorage.getItem(key) } catch { return null }
}
function writeLocal(key: string, value: string | null): void {
  try {
    if (value === null) localStorage.removeItem(key)
    else localStorage.setItem(key, value)
  } catch { /* 配额满 / 被禁用：放弃持久化，本次会话内的输入不受影响 */ }
}

// ── 输入历史召回（↑/↓，shell 语义；Esc 放弃召回并恢复草稿） ──
// 与会话无关：它记的是「我刚问过什么」，跨会话沿用才是符合直觉的行为。
//
// **但必须按账号隔离**：localStorage 是浏览器级的，不带账号维度时同一浏览器换账号后
// `↑` 会召回**上一个账号**发过的内容（实测越权）。键经 privateKey 加账号命名空间，
// 登出时由 clearPrivateStorage 清理（见 utils/privateStorage）。
const HISTORY_KEY_BASE = 'chiron:composer-history:v1'
const HISTORY_LIMIT = 50
const auth = useAuthStore()
const historyKey = computed(() => privateKey(HISTORY_KEY_BASE, auth.user?.id))
const history = ref<string[]>([])
/** 召回游标：null = 未在召回（显示自己写的草稿） */
const historyCursor = ref<number | null>(null)
/** 首次召回前的草稿，用于「越过最近一条」时回到自己写的内容 */
let draftBeforeRecall = ''

function readHistory(): string[] {
  const raw = readLocal(historyKey.value)
  if (!raw) return []
  try {
    const parsed: unknown = JSON.parse(raw)
    return Array.isArray(parsed) ? parsed.filter((v): v is string => typeof v === 'string') : []
  } catch {
    return []
  }
}

/** 载入当前账号的历史；账号变化（登录 / 切换）时由 watch 重新载入 */
function loadHistory() {
  history.value = readHistory()
  historyCursor.value = null
}

onMounted(loadHistory)
// 插件命令清单：失败不打扰用户（面板退化为只剩内置命令），下一次挂载会重试。
onMounted(loadPluginCommands)
watch(historyKey, loadHistory)

function pushHistory(text: string) {
  // 重复提问移到最近，而不是堆第二份
  const next = history.value.filter(v => v !== text)
  next.push(text)
  history.value = next.slice(-HISTORY_LIMIT)
  writeLocal(historyKey.value, JSON.stringify(history.value))
}

function recalledText(): string | null {
  const cursor = historyCursor.value
  return cursor === null ? null : history.value[cursor] ?? null
}

/** 返回是否消费了这次按键 */
function recallHistory(delta: 1 | -1): boolean {
  if (!history.value.length) return false
  const cursor = historyCursor.value
  if (cursor === null) {
    if (delta === 1) return false            // 还没进入召回，没有「下一条」可去
    draftBeforeRecall = input.value
    historyCursor.value = history.value.length - 1
  } else {
    const next = cursor + delta
    if (next >= history.value.length) {      // 越过最近一条 → 回到自己写的草稿
      historyCursor.value = null
      input.value = draftBeforeRecall
      return true
    }
    if (next < 0) return true                // 已到最早一条：停住，不绕回
    historyCursor.value = next
  }
  input.value = history.value[historyCursor.value!] ?? ''
  return true
}

function cancelRecall(): boolean {
  if (historyCursor.value === null) return false
  historyCursor.value = null
  input.value = draftBeforeRecall
  return true
}

/** 不在首行时 ↑/↓ 属于光标移动，不召回 */
function caretOnFirstLine(el: HTMLTextAreaElement): boolean {
  const caret = el.selectionStart ?? 0
  return !el.value.slice(0, caret).includes('\n')
}

// 草稿持久化（按会话 ID 存 localStorage）
const DRAFT_PREFIX = 'chiron:draft:'
function draftKey(sid?: string) { return sid ? DRAFT_PREFIX + sid : '' }
function loadDraft() {
  const key = draftKey(props.sessionId)
  input.value = key ? (readLocal(key) || '') : ''
  historyCursor.value = null
}
function saveDraft() {
  const key = draftKey(props.sessionId)
  if (!key) return
  writeLocal(key, input.value || null)
}
// 会话切换时加载草稿
watch(() => props.sessionId, () => loadDraft(), { immediate: true })
// 输入变化时保存草稿（防抖避免频繁写入）；手动编辑即退出历史召回
let saveTimer: ReturnType<typeof setTimeout> | null = null
watch(input, value => {
  if (value !== recalledText()) historyCursor.value = null
  if (saveTimer) clearTimeout(saveTimer)
  saveTimer = setTimeout(saveDraft, 300)
})

// ── `@` 提及：把工作台资源（知识库 / Agent / 技能 / 工作流 / 插件）直接带进对话 ──
//
// 与 `/` 命令共用同一套菜单交互（上下键 / Enter / Esc / hover）；选中的资源以
// **引用 chip** 交给父组件，与 URL chips 走同一条链路（最终进 runtime.context）。
// 此前这些资源只能在首页或手写 URL query 才能带进对话 —— 输入框里没法选。
const mentionOpen = ref(false)
const mentionQuery = ref('')
const mentionIndex = ref(0)
const mentionLoading = ref(false)
const mentionItems = ref<{ type: string; id: string; name: string }[]>([])

/**
 * 项目文件搜索结果（`@` 引用文件的第二个数据源）。
 *
 * 与 `mentionItems` 分开而不是并进一个数组：那五个资源类是**一次加载完**的静态清单，
 * 而文件必须跟着查询串重新搜索（用户敲 `@ha` 时后端就要重新匹配）。混在一起会逼迫
 * 加载函数区分"这一项什么时候该刷新"，而那正是这类面板变难改的起点。
 *
 * 另一个差异是**懒**：没有 `projectId` 时（会话不属于任何项目）这一源恒为空，
 * 面板里也就不会出现"文件"分组 —— 而不是显示一个永远搜不到东西的空分组。
 */
const fileMentionItems = ref<{ type: string; id: string; name: string }[]>([])
/** 文件搜索是否在飞行中：让面板在首次 `@`（空查询）时显示加载，而不是一片空白 */
const fileMentionLoading = ref(false)
let fileSearchTimer: ReturnType<typeof setTimeout> | null = null
/** 丢弃过期响应：快速输入时后发的请求可能先回来，晚到的旧结果会把列表打回上一轮 */
let fileSearchSeq = 0
/**
 * 上一次仍在飞行中的搜索。
 *
 * 只靠 `fileSearchSeq` 丢弃结果是不够的：服务端那侧已经把整棵项目树递归完了，
 * 白白消耗 CPU 与磁盘 —— 输入 `main.ts` 会触发 2~3 次全量遍历。取消请求才能真正
 * 让后端在做不下去时提前退出（`r.Context()` 在网关侧被取消）。
 */
let fileSearchAbort: AbortController | null = null

/** `@` 提及的类型标签；写成函数以便每次渲染取当前语言（模块级 `tr` 不具响应式）。 */
function mentionLabel(type: string): string {
  const map: Record<string, string> = {
    kb: tr('knowledge.knowledge_base'), agent: 'Agent', skill: tr('agent.skill'), workflow: tr('workflow.workflow'), plugin: tr('common.plugin'),
    file: tr('media.file'),
  }
  return map[type] || type
}

const filteredMentions = computed(() => {
  const q = mentionQuery.value.trim().toLowerCase()
  const list = q
    ? mentionItems.value.filter(m => `${m.name} ${m.id}`.toLowerCase().includes(q))
    : mentionItems.value
  // 资源类先占位、文件补在后面：用户敲 `@` 时多数是想选知识库/技能，
  // 文件是"这次要指一个具体文件"的补充。反过来会让文件把资源挤出可视区。
  const CAP = 20
  const head = list.slice(0, CAP)
  return [...head, ...fileMentionItems.value.slice(0, Math.max(0, CAP - head.length))]
})

/** 分类的固定展示顺序（不按数量抖动 —— 用户对"知识库在最上"有稳定预期） */
const MENTION_TYPE_ORDER = ['kb', 'agent', 'skill', 'workflow', 'plugin', 'file']

/**
 * 按资源类型分组。
 *
 * 平铺列表在资源一多就分辨不出"这条是知识库还是技能"；分组后每类一个标题。
 * 每个条目**带着它在扁平列表里的下标**（`flatIndex`）—— 键盘导航与 hover 仍然用
 * 同一个 `mentionIndex` 整数，不必改成二维坐标（改坐标会牵连输入法/键盘逻辑）。
 */
const groupedMentions = computed(() => {
  const flat = filteredMentions.value
  const byType = new Map<string, { item: (typeof flat)[number]; flatIndex: number }[]>()
  flat.forEach((item, flatIndex) => {
    const list = byType.get(item.type) ?? []
    list.push({ item, flatIndex })
    byType.set(item.type, list)
  })
  const ordered = [
    ...MENTION_TYPE_ORDER,
    ...[...byType.keys()].filter(t => !MENTION_TYPE_ORDER.includes(t)),
  ]
  return ordered
    .filter(type => byType.has(type))
    .map(type => ({ type, label: mentionLabel(type), entries: byType.get(type)! }))
})

/** 懒加载 + 逐类容错：任一资源类失败只让那一类为空，不拖垮整个面板 */
async function loadMentionItems() {
  if (mentionItems.value.length || mentionLoading.value) return
  mentionLoading.value = true
  try {
    const api = await import('../../api')
    const toItems = async (loading: Promise<unknown>, type: string) => {
      try {
        const list = (await loading) as Array<{ id?: string; name?: string }> | undefined
        return (list || []).map(x => ({ type, id: String(x?.id ?? ''), name: String(x?.name ?? x?.id ?? '') }))
          .filter(x => x.id)
      } catch {
        return []
      }
    }
    const groups = await Promise.all([
      toItems(api.listKnowledgeBases(), 'kb'),
      toItems(api.listAgents(), 'agent'),
      toItems(api.listSkillResources(), 'skill'),
      toItems(api.listPlugins(), 'plugin'),
    ])
    mentionItems.value = groups.flat()
  } finally {
    mentionLoading.value = false
  }
}

/** 文件搜索：跟着查询串重新匹配（后端递归 + 预算截断），带 180ms 防抖 */
function scheduleFileSearch(query: string) {
  if (fileSearchTimer) clearTimeout(fileSearchTimer)
  // 每次重新排期都先取消上一发：防抖只能省掉"还没发出去"的那些，已经发出去的
  // 请求若不取消，服务端会照样把整棵树递归完。
  fileSearchAbort?.abort()
  fileSearchAbort = null
  const pid = props.projectId
  // 空查询也搜：后端 `searchProjectFiles` 对空 query 的语义就是"列出根目录下
  // 的文件"，作为用户挑选的**起点**（见 project_files.go 的注释）。
  //
  // 早先这里主动跳过空查询，理由是"别把知识库/技能挤出可视区"。代价是：知识库与
  // Agent 都还没配好时（新装用户的常态），敲下 `@` 面板一片空白，看起来像功能坏了。
  // 现在交给后端列根目录，条数给少一些（见下面的 limit），资源类仍然排在前面。
  if (!pid) {
    fileMentionItems.value = []
    return
  }
  const seq = ++fileSearchSeq
  fileSearchTimer = setTimeout(async () => {
    const controller = new AbortController()
    fileSearchAbort = controller
    fileMentionLoading.value = true
    try {
      const { searchProjectFiles } = await import('../../api/projectFiles')
      const { files } = await searchProjectFiles(pid, query, 12, controller.signal)
      // 只认最新一次查询的结果：快速输入时旧请求可能后到，把列表打回上一轮。
      if (seq !== fileSearchSeq) return
      fileMentionItems.value = files.map(f => ({ type: 'file', id: f.path, name: f.path }))
    } catch {
      // 主动取消（用户又敲了一个字符）走这里，但结果本来就要丢弃，不必区分。
      // 项目路径失效等真实错误也在这里：不弹提示 —— 用户此刻在打字，打断他更糟。
      // 预览面板那边打开文件时会给出明确的失败原因（那里才是他会采取行动的地方）。
      if (seq === fileSearchSeq) fileMentionItems.value = []
    } finally {
      if (fileSearchAbort === controller) fileSearchAbort = null
      if (seq === fileSearchSeq) fileMentionLoading.value = false
    }
  }, 180)
}

/** 尾随标点（含 CJK 全角）。它意味着"这次提及已经写完"，不该并进查询串。 */
const TRAILING_PUNCT = /[.,;:!?'"、。，；：！？…]+$/

/** 在 input 事件里判定是否处于 `@` 查询中（词中 @ 不触发，避免邮箱之类误开面板） */
function syncMention() {
  const caret = textareaRef.value?.selectionStart ?? input.value.length
  const before = input.value.slice(0, caret)
  const at = before.lastIndexOf('@')
  if (at < 0) {
    mentionOpen.value = false
    return
  }
  // 行内代码里的 `@` 不是提及（如 `` `user@host` ``）：反引号计数为奇数即视为在代码段内。
  // 本仓不做完整词法分析（那需要逐个 token 重扫），这条启发式足以挡住绝大多数误触。
  if ((before.match(/`/g) || []).length % 2 === 1) {
    mentionOpen.value = false
    return
  }
  const prev = at > 0 ? before[at - 1] : ' '        // 行首可视作空白
  const query = before.slice(at + 1)
  // 尾随标点（含 CJK 全角）= 这次提及已经写完。若把它并进查询串，
  // `@知识库，` 会变成查询 "知识库，"，结果是 0 匹配、面板不关、还吃掉了 Enter 发送。
  //
  // 前一个字符只拦 **ASCII 词字符**（邮箱 `user@host`、标识符 `foo@bar`）：
  // 原来要求"必须是空白"，导致中文里最常见的 `看看@文件` 完全不触发 —— 中文句子
  // 词与词之间不写空格，这条规则等于把提及功能对中文用户关掉了。
  // 中文/全角字符紧邻 `@` 是正常的书写，不该当成"提及还没开始"。
  if (/[A-Za-z0-9_.+-]/.test(prev) || /\s/.test(query) || TRAILING_PUNCT.test(query)) {
    mentionOpen.value = false
    return
  }
  mentionQuery.value = query
  mentionIndex.value = 0
  mentionOpen.value = true
  void loadMentionItems()
  scheduleFileSearch(query)
}

/** 选中一项：把 `@query` 从文本里摘掉，引用交给父组件（chips 体系） */
function pickMention(item: { type: string; id: string; name: string }) {
  const caret = textareaRef.value?.selectionStart ?? input.value.length
  const before = input.value.slice(0, caret)
  const at = before.lastIndexOf('@')
  if (at >= 0) input.value = input.value.slice(0, at) + input.value.slice(caret)
  mentionOpen.value = false
  saveDraft()
  if (item.type === 'file') {
    // 文件引用**只写 `@路径` token**，内容由网关在提交时按项目根读取。
    //
    // 早期实现是"在这里把整个文件读出来、base64 成 data: URL 当附件"。那有两个
    // 硬伤：请求体体积随文件大小线性增长（`DecodeJSON` 有 1MB 上限，稍大的源码
    // 文件就会整个提交失败），以及"读文件"这件事散落在前后端两处、边界不一致。
    // 现在与 Reasonix 同口径：前端只发路径，读取与截断只发生在网关一处。
    insertFileRefToken(item.id, at)
    return
  }
  emit('mention-add', { type: item.type, id: item.id, name: item.name })
  nextTick(() => textareaRef.value?.focus?.())
}

/**
 * 转义 `@token` 里的边界字符。
 *
 * 只转义空格与制表符 —— 它们是 token 的分隔符，不转义会让 `@my file.ts` 被解析成
 * 两个 token。反斜杠本身不动：Windows 路径里的 `\` 必须原样保留，网关的解析器
 * 只在反斜杠紧跟空格/制表符时才把它当转义符。
 */
function escapeFileRefPath(path: string): string {
  return /[ \t]/.test(path) ? path.replace(/[ \t]/g, m => `\\${m}`) : path
}

/**
 * 把 `@路径` 插进输入框。
 *
 * `at` 是刚才被摘掉的 `@query` 起点：在**原位**插回引用，用户接着打的字就自然
 * 落在它后面。`at < 0`（没有 `@` 可替换）时追加到末尾，用于工作台的「加入对话」。
 */
function insertFileRefToken(relPath: string, at = -1) {
  if (!relPath) return
  const token = `@${escapeFileRefPath(relPath)} `
  if (at >= 0 && at <= input.value.length) {
    input.value = input.value.slice(0, at) + token + input.value.slice(at)
  } else {
    const sep = input.value && !/\s$/.test(input.value) ? ' ' : ''
    input.value = `${input.value}${sep}${token}`
  }
  mentionOpen.value = false
  saveDraft()
  nextTick(() => textareaRef.value?.focus?.())
}

/** 把项目文件引用交给对话（只插 token，不读内容）。 */
function attachFileReference(relPath: string, _name: string) {
  insertFileRefToken(relPath)
}

/**
 * 输入事件的**唯一入口**：`@` 提及与 `/` 命令都在这里同步。
 * （一个元素上写两个 `@input` 会产生重复属性 —— TS1117，所以必须收口成一个 handler。）
 */
function onComposerInput() {
  syncMention()
  onSlashInput()
  // 清空后解除手动高度 —— 否则用户会卡在一个空的高框里
  if (!input.value.trim()) manualHeight.value = 0
}

/**
 * 输入框的**手动高度**（0 = 未接管，交给 antd 的 autosize）。
 *
 * 为什么需要接管：antd 的 autosize 每次输入都按内容重写内联 `height`，
 * 用户拖出来的高度会在下一次按键时被冲掉。所以拖拽一旦发生就把高度固化，
 * 并用 `!important` 压过 antd 的写入（CSS 里只有它能赢内联样式）。
 * 上限仍由 `.input-field` 的 max-height 兜住，不会拖出屏幕外。
 */
const manualHeight = ref(0)

function composerTextarea(): HTMLTextAreaElement | null {
  const direct = textareaRef.value as HTMLTextAreaElement | undefined
  if (direct && typeof direct.scrollHeight === 'number') return direct
  return document.querySelector<HTMLTextAreaElement>('textarea.input-field')
}

/** 拖拽结束的判据：实际高度 > 内容所需高度。autosize 会让两者相等，
 *  所以"高出内容"只可能是人拖出来的。 */
function captureManualHeight() {
  const el = composerTextarea()
  if (!el) return
  if (el.offsetHeight > el.scrollHeight + 2) manualHeight.value = el.offsetHeight
}

onMounted(() => document.addEventListener('pointerup', captureManualHeight))
onUnmounted(() => document.removeEventListener('pointerup', captureManualHeight))

/** `compositionend` 时刻（`performance.now()`）：CJK 伴生 Enter 守卫的判据，见 `./ime.ts`。 */
const lastCompositionEndAt = ref(0)

function onCompositionEnd() {
  lastCompositionEndAt.value = performance.now()
}

function onKeydown(e: KeyboardEvent) {
  // CJK 输入法：选词确认时伴生的 Enter 幽灵键（见 `./ime.ts`）。
  // 必须在所有 Enter 分支之前判 —— 否则「只想选词」会被 mention 选择或直接发送。
  if (e.key === 'Enter' && !e.shiftKey) {
    const { ghost, nextTimestamp } = classifyEnter(lastCompositionEndAt.value, performance.now())
    if (ghost) {
      lastCompositionEndAt.value = nextTimestamp // 立即复位，杜绝误吞下一次正常击键
      e.preventDefault()
      return
    }
  }
  // `@` 提及面板导航（先判它：与斜杠菜单不会同时开，但先判更安全）
  if (mentionOpen.value) {
    if (e.key === 'ArrowDown') {
      e.preventDefault()
      mentionIndex.value = Math.min(mentionIndex.value + 1, filteredMentions.value.length - 1)
      return
    }
    if (e.key === 'ArrowUp') {
      e.preventDefault()
      mentionIndex.value = Math.max(mentionIndex.value - 1, 0)
      return
    }
    if (e.key === 'Escape') {
      mentionOpen.value = false
      return
    }
    if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) {
      const item = filteredMentions.value[mentionIndex.value]
      if (item) {
        e.preventDefault()
        pickMention(item)
        return
      }
    }
  }
  // 斜杠命令面板导航
  if (showSlashMenu.value) {
    if (e.key === 'ArrowDown') {
      e.preventDefault()
      slashIndex.value = Math.min(slashIndex.value + 1, filteredCommands.value.length - 1)
      return
    }
    if (e.key === 'ArrowUp') {
      e.preventDefault()
      slashIndex.value = Math.max(slashIndex.value - 1, 0)
      return
    }
    if (e.key === 'Escape') {
      showSlashMenu.value = false
      return
    }
  }
  // ↑/↓ 召回历史（shell 语义）：斜杠菜单打开时不抢键；不在首行时留给光标移动
  if (!showSlashMenu.value && !e.altKey && !e.ctrlKey && !e.metaKey
    && (e.key === 'ArrowUp' || e.key === 'ArrowDown')
    && caretOnFirstLine(e.target as HTMLTextAreaElement)) {
    if (recallHistory(e.key === 'ArrowUp' ? -1 : 1)) {
      e.preventDefault()
      return
    }
  }
  if (e.key === 'Escape' && cancelRecall()) return
  // Cmd/Ctrl+Enter：运行中追加指令（steer），不打断当前回合。
  // 与 Enter（打断并发送）刻意分开 —— 两者语义相反，不能共用一个无修饰键。
  if (e.key === 'Enter' && !e.shiftKey && (e.ctrlKey || e.metaKey) && props.loading) {
    e.preventDefault()
    steerSubmit()
    return
  }
  // Enter 发送（无修饰键）；Shift+Enter 换行；Cmd/Ctrl+Enter 也发送（兼容）
  if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) {
    e.preventDefault()
    // 如果在斜杠菜单上且选中了命令，执行命令而非发送
    if (showSlashMenu.value && filteredCommands.value[slashIndex.value]) {
      runSlashEntry(filteredCommands.value[slashIndex.value])
      return
    }
    submit()
  }
}

function submit() {
  // 待发的插件命令优先：用户已经选了 `/命令`，这次回车是"带参数执行"，不是普通提问。
  if (consumePendingPluginCommand()) return
  const text = input.value.trim()
  if (!text && !pendingAttachments.value.length) return
  const atts = pendingAttachments.value.length ? [...pendingAttachments.value] : undefined
  if (text) pushHistory(text)
  historyCursor.value = null
  input.value = ''
  pendingAttachments.value = []
  // 发送后清空草稿
  saveDraft()
  // 生成中提交 = **打断并发送**（ZCode 的 composer 状态机里，`running + 有草稿` 不是"只能等"）。
  // 分工：点按钮仍是"停止"（语义明确、防误触），按 Enter 才是"打断并发送"。
  // 已知限制：stop 目前只断开前端 SSE，引擎侧仍在跑（后端没有取消接口）——
  // 这与"停止"按钮的既有行为一致，这里不引入新的不一致。
  if (props.loading) emit('stop')
  emit('send', text, atts)
}

/**
 * 运行中补充指令（steer）：把草稿送进正在跑的回合，**不打断**它。
 *
 * 为什么不做成 Enter 的另一个分支：Enter 在生成中已经是"打断并发送"，两条语义相反
 * 的操作挤在同一个按键上必然误触。这里只给一个按钮（且只在生成中且有草稿时出现）。
 *
 * 发出后立即清空输入（与发送一致），但**不写历史** —— 补充指令是"这一轮的补充"，
 * 不是"我问过的问题"，写进 ↑ 召回会污染用户的提问历史。
 * 失败时由父组件通过 `setDraft` 把原文还回输入框（见 ChatView 的 onSteer）。
 */
function steerSubmit() {
  const text = input.value.trim()
  if (!text || !props.loading) return
  input.value = ''
  pendingAttachments.value = []
  saveDraft()
  emit('steer', text)
}

// 文件选择
function triggerFilePick() {
  fileInputRef.value?.click()
}

async function handleFiles(files: FileList | File[]) {
  const arr = Array.from(files)
  if (!arr.length) return
  uploading.value = true
  try {
    for (const file of arr) {
      // 只有超过**分片上限**才拒绝；50MB~2GB 之间走分片（命中上传层的 chunked 分支）。
      if (file.size > CHUNK_UPLOAD_LIMIT) {
        notify.error(tr('errors.name_exceeds_the_50mb_limit', { name: file.name }))
        continue
      }
      const result = await uploadFile(file)
      pendingAttachments.value.push({
        id: result.id,
        name: result.name,
        size: result.size,
        mimeType: result.mimeType,
        url: result.url,
        isImage: IMAGE_TYPES.includes(result.mimeType),
        isAudio: AUDIO_TYPES.includes(result.mimeType),
      })
    }
  } catch (e) {
    const detail = e instanceof Error ? e.message : ''
    notify.error(tr('errors.file_upload_failed_error', { error: detail || tr('errors.network_error_2') }))
  } finally {
    uploading.value = false
    if (fileInputRef.value) fileInputRef.value.value = ''
  }
}

function onFileChange(e: Event) {
  const target = e.target as HTMLInputElement
  if (target.files?.length) handleFiles(target.files)
}

// 拖拽上传
function onDragOver(e: DragEvent) {
  e.preventDefault()
  dragOver.value = true
}
function onDragLeave(e: DragEvent) {
  e.preventDefault()
  dragOver.value = false
}
function onDrop(e: DragEvent) {
  e.preventDefault()
  dragOver.value = false
  if (e.dataTransfer?.files?.length) handleFiles(e.dataTransfer.files)
}

// 粘贴图片
function onPaste(e: ClipboardEvent) {
  const items = e.clipboardData?.items
  if (!items) return
  const files: File[] = []
  for (const it of items) {
    if (it.kind === 'file') {
      const f = it.getAsFile()
      if (f) files.push(f)
    }
  }
  if (files.length) handleFiles(files)
  // 大文本粘贴折叠预览
  const text = e.clipboardData?.getData('text')
  if (text && text.length > 1000) {
    e.preventDefault()
    pastedLargeText.value = text
  }
}

// 大文本粘贴折叠预览
const pastedLargeText = ref('')
const PASTE_PREVIEW = 200
function acceptPastedText() {
  input.value += pastedLargeText.value
  pastedLargeText.value = ''
  nextTick(() => textareaRef.value?.focus?.())
}
function discardPastedText() {
  pastedLargeText.value = ''
}

function removeAttachment(id: string) {
  const idx = pendingAttachments.value.findIndex(a => a.id === id)
  if (idx >= 0) pendingAttachments.value.splice(idx, 1)
}

// ── 斜杠命令 ──
interface SlashEntry {
  cmd: string
  desc: string
  /** 非空表示这条来自插件命令模板（`commands/*.md`），选中后走 plugin-command 通道。 */
  plugin?: ZcodePluginCommand
}

// 用 computed 而非常量数组：desc 是用户可见文案，常量在模块加载时求值一次，
// 语言切换后会一直停在旧语言。
const SLASH_COMMANDS = computed<SlashEntry[]>(() => [
  { cmd: '/clear', desc: tr('chat.clear_current_conversation') },
  { cmd: '/export', desc: tr('chat.export_current_session_as_markdown') },
  { cmd: '/new', desc: tr('chat.new_session') },
  { cmd: '/theme', desc: tr('common.toggle_dark_light_mode') },
  { cmd: '/stop', desc: tr('common.stop_generating') },
  // 引擎侧命令（python-engine/app/commands/）：前端**不重复实现**，选中后作为消息发出，
  // 由引擎在进入推理循环前拦截执行（此前这批命令实现齐全却没有接入路径）。
  { cmd: '/undo', desc: tr('chat.undo_last_file_write') },
  { cmd: '/compact', desc: tr('chat.compress_conversation_context') },
  { cmd: '/context', desc: tr('chat.show_current_context') },
  { cmd: '/cost', desc: tr('chat.show_token_usage_and_cost') },
  { cmd: '/help', desc: tr('chat.list_available_commands') },
  // 带参命令：选中后**只填入输入框**（`setCommandDraft`），等用户补参数 —— 直接发出去
  // 等于一次缺参调用（`/model` 不知道自己该切到哪个模型）。
  { cmd: '/model', desc: tr('chat.switch_llm_model') },
  { cmd: '/temperature', desc: tr('chat.adjust_temperature') },
  { cmd: '/skill', desc: tr('chat.load_a_skill') },
  { cmd: '/memory', desc: tr('chat.search_or_list_memories') },
  // 无参命令：直接发送，引擎拦截后立即返回
  { cmd: '/think', desc: tr('chat.enter_planning_mode') },
  { cmd: '/act', desc: tr('chat.exit_planning_mode') },
  { cmd: '/retry', desc: tr('chat.retry_last_agent_response') },
])

/** 插件命令（引擎 `GET /v1/commands`）；失败时为空，面板只剩内置命令。 */
const pluginCommands = ref<ZcodePluginCommand[]>([])
/** 已选中、等待用户补参数（或直接回车）的插件命令。 */
const pendingPluginCommand = ref<ZcodePluginCommand | null>(null)

async function loadPluginCommands() {
  try {
    const mod = await import('../../api/zcodeCommands')
    pluginCommands.value = await mod.listZcodeCommands()
  } catch {
    pluginCommands.value = []
  }
}

/**
 * 插件命令面板条目。
 *
 * 与内置命令同名的一律不显示（ZCode 的 reserved-name 规则）：插件包是外部内容，
 * 不能让一个包把 `/clear` 的语义悄悄换掉。跨插件同名先到先得（引擎已按 manifest
 * 顺序去重，这里再兜一次，避免列表来自两次请求时抖动）。
 */
const pluginSlashEntries = computed<SlashEntry[]>(() => {
  const seen = new Set(SLASH_COMMANDS.value.map(c => c.cmd))
  const out: SlashEntry[] = []
  for (const command of pluginCommands.value) {
    const cmd = pluginCommandSlash(command)
    if (!command?.name || seen.has(cmd)) continue
    seen.add(cmd)
    const hint = command.argument_hint ? ` ${command.argument_hint}` : ''
    out.push({ cmd, desc: `${command.description || command.plugin}${hint}`, plugin: command })
  }
  return out
})

const showSlashMenu = ref(false)
const slashIndex = ref(0)
const filteredCommands = computed(() => {
  const q = input.value.trim().toLowerCase()
  if (!q.startsWith('/')) return []
  return [...SLASH_COMMANDS.value, ...pluginSlashEntries.value].filter(c => c.cmd.startsWith(q))
})
/** 插件命令分组标题的插入位置；没有插件条目时为 -1（不渲染标题）。 */
const pluginGroupStart = computed(() => filteredCommands.value.findIndex(c => c.plugin))
function onSlashInput() {
  showSlashMenu.value = filteredCommands.value.length > 0
  slashIndex.value = 0
}

/**
 * 选中一条斜杠命令。
 *
 * 内置命令沿用既有语义（emit 给 ChatView 处理）；插件命令先把 `/name ` 填进输入框，
 * 让用户补参数 —— 与 `/model` 同一理由：缺参调用对模型没有意义，而命令面板里的
 * `argument-hint` 只是提示，不该被当成参数。
 */
function runSlashEntry(entry: SlashEntry) {
  if (entry.plugin) {
    pendingPluginCommand.value = entry.plugin
    input.value = `${entry.cmd} `
    historyCursor.value = null
    showSlashMenu.value = false
    nextTick(() => textareaRef.value?.focus?.())
    return
  }
  input.value = ''
  pendingPluginCommand.value = null
  showSlashMenu.value = false
  emit('command', entry.cmd)
}

/**
 * 提交前处理待发插件命令；返回 true 表示这次提交已被消费（不再走普通发送）。
 *
 * 只有输入仍以 `/命令` 开头时才认它 —— 用户可能整行删掉重写，不能拿一条旧命令
 * 吞掉新内容。空输入直接丢弃（没有参数也没有正文的命令不值得发一轮）。
 */
function consumePendingPluginCommand(): boolean {
  const command = pendingPluginCommand.value
  if (!command) return false
  pendingPluginCommand.value = null
  const raw = input.value.trim()
  if (!raw) return true
  const slash = pluginCommandSlash(command)
  if (!raw.toLowerCase().startsWith(slash.toLowerCase())) return false
  const args = raw.slice(slash.length).trim()
  pushHistory(raw)
  input.value = ''
  saveDraft()
  emit('plugin-command', { command, args })
  return true
}

/**
 * 供父组件引用选中内容（消息区「引用到输入框」）：
 * 用 `>` 引用块保留原文换行，插入后把光标交回输入框。
 */
function insertText(text: string) {
  const quoted = text.split('\n').map(line => `> ${line}`).join('\n')
  input.value = input.value ? `${input.value}\n\n${quoted}\n\n` : `${quoted}\n\n`
  historyCursor.value = null
  nextTick(() => textareaRef.value?.focus?.())
}

/** 把命令名填入输入框并把光标放到末尾，等用户补参数。

 * 与 `insertText` 的区别：那个是**引用消息**（每行加 `> `），这里要的是可继续编辑的命令行 ——
 * 带参命令（`/model gpt-4`）直接发出去等于一次缺参调用，所以只填不发送。
 */
function setCommandDraft(cmd: string) {
  input.value = `${cmd} `
  historyCursor.value = null
  showSlashMenu.value = false
  nextTick(() => textareaRef.value?.focus?.())
}

/** 原样写回草稿（不加任何前缀）。

 * steer 失败时父组件用它把用户刚写的话还回去：这条通道的失败大多是**临时**的
 * （429 限流、409 那一轮刚好收尾），用户多半想重试一次。把它当成普通发送清空不还，
 * 就等于让用户重新打一遍。
 */
function setDraft(text: string) {
  input.value = text
  historyCursor.value = null
  saveDraft()
  nextTick(() => textareaRef.value?.focus?.())
}

/** 把一条**未送达**的消息取回输入框（横幅预览里的「取回到输入框」）。
 *
 * 与 `setDraft` 的区别：那个是"还回刚丢掉的东西"，语义是覆盖；这里是"从暂存队列
 * 取出来重新编辑"，用户可能已经在写别的 —— 直接覆盖会吞掉他正在写的内容。
 * 所以草稿非空时**追加**（空行分隔），并把附件一起带回，否则取回正文却丢了图片，
 * 用户还得再挑一次文件。
 */
function restoreDraft(text: string, attachments?: ChatAttachment[]) {
  const cur = input.value.trimEnd()
  input.value = cur ? `${cur}\n\n${text}` : text
  if (attachments?.length) {
    const existing = new Set(pendingAttachments.value.map(a => a.id))
    for (const a of attachments) {
      if (!existing.has(a.id)) pendingAttachments.value.push(a)
    }
  }
  historyCursor.value = null
  saveDraft()
  nextTick(() => textareaRef.value?.focus?.())
}

function focus(): void {
  nextTick(() => textareaRef.value?.focus?.())
}

defineExpose({ focus, insertText, setCommandDraft, setDraft, restoreDraft, attachProjectFile: attachFileReference })
</script>

<template>
  <div
    class="input-area"
    @dragover="onDragOver"
    @dragleave="onDragLeave"
    @drop="onDrop"
  >
    <div
      class="input-card"
      :class="{ 'drag-active': dragOver }"
    >
      <!-- 大文本粘贴折叠预览 -->
      <div
        v-if="pastedLargeText"
        class="paste-preview"
      >
        <div class="paste-preview-text">
          {{ pastedLargeText.slice(0, PASTE_PREVIEW) }}<span v-if="pastedLargeText.length > PASTE_PREVIEW">…</span>
        </div>
        <div class="paste-preview-meta">
          {{ $t('common.pasted_n_characters', { n: pastedLargeText.length }) }}
        </div>
        <div class="paste-preview-actions">
          <button
            class="paste-btn discard"
            type="button"
            @click="discardPastedText"
          >
            {{ $t('common.discard') }}
          </button>
          <button
            class="paste-btn accept"
            type="button"
            @click="acceptPastedText"
          >
            {{ $t('common.insert') }}
          </button>
        </div>
      </div>
      <!-- `@` 提及面板：与斜杠命令同一套交互与样式，数据源换成可引用资源 -->
      <div
        v-if="mentionOpen"
        id="chat-mention-listbox"
        class="slash-menu mention-menu"
        role="listbox"
        :aria-label="$t('common.reference_resource')"
      >
        <div
          v-if="mentionLoading || fileMentionLoading"
          class="slash-item"
        >
          {{ $t('common.loading') }}
        </div>
        <div
          v-else-if="!filteredMentions.length"
          class="slash-item"
        >
          {{ $t('workflow.no_matching_resources_knowledge_base_agent_skill_workflow_plugin') }}
        </div>
        <template v-else>
          <!-- 按资源类型分组：每类一个标题；条目仍用**扁平下标**驱动键盘与 hover，
               所以 input/keydown 那边的整数索引逻辑一行都不用改。 -->
          <template
            v-for="group in groupedMentions"
            :key="group.type"
          >
            <div class="slash-group">
              {{ $t(group.label) }}
            </div>
            <div
              v-for="entry in group.entries"
              :key="`${entry.item.type}:${entry.item.id}`"
              :id="`chat-mention-option-${entry.flatIndex}`"
              class="slash-item"
              :class="{ active: entry.flatIndex === mentionIndex }"
              role="option"
              :aria-selected="entry.flatIndex === mentionIndex"
              @mouseenter="mentionIndex = entry.flatIndex"
              @click="pickMention(entry.item)"
            >
              <span class="slash-desc">{{ entry.item.name }}</span>
            </div>
          </template>
        </template>
      </div>

      <!-- 斜杠命令面板 -->
      <div
        v-if="showSlashMenu"
        id="chat-slash-listbox"
        class="slash-menu"
        role="listbox"
      >
        <template
          v-for="(c, i) in filteredCommands"
          :key="c.cmd"
        >
          <!-- 插件命令单独一组：内置命令先占位，插件包是外部内容，混排会让人看不出
               这一条到底来自哪里。标题只在该组第一条前出现。 -->
          <div
            v-if="i === pluginGroupStart"
            class="slash-group"
          >
            {{ $t('common.plugin_commands') }}
          </div>
          <div
            :id="`chat-slash-option-${i}`"
            class="slash-item"
            :class="{ active: i === slashIndex }"
            role="option"
            :aria-selected="i === slashIndex"
            @mouseenter="slashIndex = i"
            @click="runSlashEntry(c)"
          >
            <span class="slash-cmd">{{ c.cmd }}</span>
            <span class="slash-desc">{{ c.desc }}</span>
          </div>
        </template>
      </div>
      <!-- 上下文 chip 行：已带入本次对话的知识库 / Agent / 技能 / 工作流 / 插件 / 记忆分类。
           对齐 reasonix 的 `composer-context` —— 绑定是"沉默生效"的，不显式呈现就是幽灵行为：
           用户选了 Agent 却发现"它没用自己的工具"，往往只是因为看不见到底带进去了什么。 -->
      <div
        v-if="contextChips?.length"
        class="context-chips"
        :aria-label="$t('chat.context_of_this_conversation')"
      >
        <span
          v-for="chip in visibleContextChips"
          :key="`${chip.type}:${chip.value}`"
          class="context-chip"
        >
          <span class="context-chip__label">{{ chip.label }}</span>
          <button
            type="button"
            class="context-chip__x"
            :title="$t('common.remove')"
            :aria-label="`${$t('common.remove')} ${chip.label}`"
            @click="emit('remove-context-chip', chip)"
          >
            <CloseOutlined />
          </button>
        </span>
        <Popover
          v-if="hiddenContextChips.length"
          trigger="click"
          placement="topLeft"
        >
          <template #content>
            <div class="context-pop">
              <div
                v-for="chip in hiddenContextChips"
                :key="`${chip.type}:${chip.value}`"
                class="context-pop__row"
              >
                <span class="context-pop__label">{{ chip.label }}</span>
                <button
                  type="button"
                  class="context-chip__x"
                  :title="$t('common.remove')"
                  :aria-label="`${$t('common.remove')} ${chip.label}`"
                  @click="emit('remove-context-chip', chip)"
                >
                  <CloseOutlined />
                </button>
              </div>
            </div>
          </template>
          <button
            type="button"
            class="context-chip context-chip--more"
            :aria-label="$t('chat.context_of_this_conversation')"
          >
            +{{ hiddenContextChips.length }}
          </button>
        </Popover>
      </div>
      <!-- 附件预览区 -->
      <div
        v-if="pendingAttachments.length"
        class="attachment-preview"
      >
        <div
          v-for="att in pendingAttachments"
          :key="att.id"
          class="att-thumb"
        >
          <img
            v-if="att.isImage"
            :src="att.url"
            :alt="att.name"
            class="att-thumb-img"
          >
          <div
            v-else
            class="att-thumb-file"
          >
            <!-- 类型徽标取代通用文件图标（CDS v1/02 §2.5.4）：TS / PY / PDF 一眼可辨 -->
            <span class="file-type-badge">{{ fileTypeBadge(att.name) }}</span>
            <span class="att-thumb-name">{{ att.name }}</span>
          </div>
          <button
            class="att-remove"
            type="button"
            :title="$t('common.remove')"
            @click="removeAttachment(att.id)"
          >
            <CloseOutlined />
          </button>
        </div>
      </div>
      <Input.TextArea
        role="combobox"
        aria-autocomplete="list"
        :aria-expanded="mentionOpen || showSlashMenu"
        :aria-controls="mentionOpen ? 'chat-mention-listbox' : showSlashMenu ? 'chat-slash-listbox' : undefined"
        :aria-activedescendant="
          mentionOpen
            ? `chat-mention-option-${mentionIndex}`
            : showSlashMenu
              ? `chat-slash-option-${slashIndex}`
              : undefined
        "
        @focus="composerFocused = true"
        @blur="composerFocused = false"
        ref="textareaRef"
        v-model:value="input"
        :data-tour="TOUR_ANCHORS.input"
        :rows="3"
        :auto-size="{ minRows: 3, maxRows: 8 }"
        :placeholder="inputPlaceholder"
        class="input-field"
        :class="{ 'is-manual-height': manualHeight > 0 }"
        :style="manualHeight ? { '--manual-h': `${manualHeight}px` } : undefined"
        :disabled="disabled"
        :aria-label="$t('chat.message_input_box')"
        @keydown="onKeydown"
        @input="onComposerInput"
        @compositionend="onCompositionEnd"
        @paste="onPaste"
      />
      <input
        ref="fileInputRef"
        type="file"
        multiple
        style="display: none"
        @change="onFileChange"
      >
      <!-- 未送达消息横幅（CDS 2.0 ChatComposerQueuedMessages）：只在有暂存时出现。
           走 --warning 色系而不是 --error —— 它描述的是"待处理"，不是"已经出错了"。
           横幅本身只说条数（一眼可见），具体是哪几条要展开才看：默认收起，
           否则几百字的失败消息会把输入区挤没。 -->
      <div
        v-if="failedQueueCount"
        class="outbox-banner"
        role="status"
      >
        <span
          class="outbox-dot"
          aria-hidden
        />
        <span class="outbox-text">{{ $t('chat.n_messages_not_delivered_staged_locally', { n: failedQueueCount }) }}</span>
        <button
          v-if="outboxItems?.length"
          type="button"
          class="outbox-action outbox-toggle"
          :aria-expanded="outboxOpen"
          @click="outboxOpen = !outboxOpen"
        >
          {{ outboxOpen ? $t('chat.outbox_hide_preview') : $t('chat.outbox_show_preview') }}
        </button>
        <button
          type="button"
          class="outbox-action outbox-retry"
          @click="emit('retry-outbox')"
        >
          {{ $t('chat.retry_now') }}
        </button>
        <button
          type="button"
          class="outbox-action"
          @click="emit('discard-outbox')"
        >
          {{ $t('chat.discard_all') }}
        </button>
      </div>
      <!-- 预览列表：每条给出**内容摘要**（不是"第 N 条"）—— 用户要判断的是"这条还值不值得重发"，
           看不到文字就没法判断。逐条「取回」把它送回输入框继续编辑，而不是盲目重试。 -->
      <ul
        v-if="failedQueueCount && outboxOpen && outboxItems?.length"
        class="outbox-list"
      >
        <li
          v-for="item in outboxItems"
          :key="item.id"
          class="outbox-item"
        >
          <div class="outbox-item-text">
            {{ item.preview }}
          </div>
          <div class="outbox-item-foot">
            <span
              v-if="item.attachmentCount"
              class="outbox-item-atts"
            >{{ $t('chat.outbox_attachment_count', { n: item.attachmentCount }) }}</span>
            <button
              type="button"
              class="outbox-action outbox-retrieve"
              @click="emit('retrieve-outbox', item.id)"
            >
              {{ $t('chat.outbox_retrieve_to_input') }}
            </button>
          </div>
        </li>
      </ul>
      <div class="input-actions">
        <div class="input-left">
          <Button
            type="text"
            size="small"
            class="attach-btn"
            :loading="uploading"
            :title="$t('media.upload_file')"
            @click="triggerFilePick"
          >
            <template #icon>
              <Paperclip />
            </template>
          </Button>
          <Button
            type="text"
            size="small"
            class="attach-btn"
            :title="$t('common.pick_from_media_library')"
            @click="showMediaPicker = true"
          >
            <template #icon>
              <FolderOpen />
            </template>
          </Button>
          <!-- 语音输入：只在桌面外壳里显示。Web 端没有 SAPI 通道，
               显示一个点了必然失败的按钮等于误导。 -->
          <Button
            v-if="isDesktopShell"
            type="text"
            size="small"
            class="attach-btn"
            :loading="voiceBusy"
            :title="$t('chat.voice_input')"
            :aria-label="$t('chat.voice_input')"
            @click="toggleVoice"
          >
            <template #icon>
              <Mic />
            </template>
          </Button>
          <!-- 对话设置收进一个 popover：模式/风格/语言/思考都是"偶发调整"的设置项，
               常驻会让底栏拥挤且与模型抢注意力；模型是高频切换项，仍留在底栏。
               工具执行已是产品默认的全自动，不再暴露授权档位。 -->
          <Popover
            trigger="click"
            placement="topLeft"
            :title="$t('chat.conversation_settings')"
          >
            <template #content>
              <div class="settings-pop">
                <label class="settings-pop__row">
                  <span class="settings-pop__label">{{ $t('common.mode') }}</span>
                  <Select
                    :value="mode"
                    :options="modeOptions"
                    size="small"
                    style="width: 150px"
                    @update:value="(v: any) => emit('update:mode', String(v))"
                  />
                </label>
                <!-- 模式生效指示：切换后这里立刻换成新模式的差异说明（工具集/上下文/压缩），
                     不再让用户靠模型回答去猜"到底切没切"。 -->
                <p
                  v-if="modeEffect"
                  class="settings-pop__effect"
                >
                  <span class="settings-pop__effect-tag">{{ $t('chat.mode_effect_now') }}</span>
                  {{ modeEffect }}
                </p>
                <!-- 差距B：输出风格 / 语言偏好 —— 与上面的模式同属"偶发调整的设置项"，
                     故同处一个弹层；都是请求级实时状态（随 llm_config 下发，服务端不存储）。 -->
                <label class="settings-pop__row">
                  <span class="settings-pop__label">{{ $t('chat.output_style') }}</span>
                  <Select
                    :value="outputStyle || 'default'"
                    :options="outputStyleOptions"
                    size="small"
                    style="width: 150px"
                    @update:value="(v: any) => emit('update:outputStyle', String(v))"
                  />
                </label>
                <label class="settings-pop__row">
                  <span class="settings-pop__label">{{ $t('chat.language_preference') }}</span>
                  <Select
                    :value="language || 'auto'"
                    :options="languageOptions"
                    size="small"
                    style="width: 150px"
                    @update:value="(v: any) => emit('update:language', String(v))"
                  />
                </label>
                <!-- D2：思考语言 —— 与回复语言分开（"用英文思考、用中文回答"是合理诉求）。 -->
                <label class="settings-pop__row">
                  <span class="settings-pop__label">{{ $t('chat.reasoning_language') }}</span>
                  <Select
                    :value="reasoningLanguage || 'auto'"
                    :options="thinkLanguageOptions"
                    size="small"
                    style="width: 150px"
                    @update:value="(v: any) => emit('update:reasoningLanguage', String(v))"
                  />
                </label>
                <!-- 思考档位：从顶部工具条的"点按循环"按钮搬进来。
                     它与模式/风格/语言一样是**请求级参数**，收在同一层才有
                     "这次怎么答"的完整视图；也避免顶栏常驻一个只有 4 档的循环按钮。 -->
                <label class="settings-pop__row">
                  <span class="settings-pop__label">{{ $t('chat.reasoning') }}</span>
                  <Select
                    :value="effort || EFFORT_DEFAULT"
                    :options="effortOptions"
                    size="small"
                    style="width: 150px"
                    @update:value="(v: any) => emit('update:effort', effortFromSelect(v))"
                  />
                </label>
                <label
                  v-if="personaOptions?.length"
                  class="settings-pop__row"
                >
                  <span class="settings-pop__label">{{ $t('chat.persona') }}</span>
                  <Select
                    :value="persona || ''"
                    :options="[{ label: $t('chat.persona_default'), value: '' }, ...personaOptions]"
                    size="small"
                    style="width: 150px"
                    :title="$t('chat.persona_title')"
                    @change="(v: any) => emit('persona-change', String(v ?? ''))"
                  />
                </label>
              </div>
            </template>
            <Button
              type="text"
              size="small"
              class="context-btn settings-btn"
              :title="$t('chat.conversation_settings')"
            >
              <template #icon>
                <Settings />
              </template>
              <span class="context-label">{{ $t('settings.settings') }}</span>
            </Button>
          </Popover>
          <span class="input-divider" />
          <span class="mode-label">{{ $t('agent.model') }}</span>
          <Select
            class="model-select"
            :data-tour="TOUR_ANCHORS.modelPicker"
            :value="modelValue"
            :options="modelOptions"
            :loading="modelsLoading"
            size="small"
            allow-clear
            :placeholder="$t('agent.default_model')"
            :title="$t('chat.input.modelTitle', { model: modelValue || $t('chat.input.modelDefault') })"
            @update:value="onModelChange"
          />
<!--          <Button-->
<!--            type="text"-->
<!--            size="small"-->
<!--            class="context-btn"-->
<!--            :title="$t('chat.open_context_panel_session_trace_context')"-->
<!--            @click="emit('open-panel')"-->
<!--          >-->
<!--            <template #icon>-->
<!--              <GitBranch />-->
<!--            </template>-->
<!--            <span class="context-label">{{ $t('common.context') }}</span>-->
<!--          </Button>-->
        </div>
        <div class="input-left">
          <span
            v-if="loading"
            class="run-hint"
          >
            <span class="run-dot" />
            {{ $t('common.generating') }}<span class="tnum-fixed">{{ elapsed }}s</span>
          </span>
          <span
            v-if="composerFocused && !input.trim()"
            class="input-hint"
          >{{ $t('common.enter_to_send_shift_enter_for_newline') }}</span>
          <!-- 运行中补充指令（steer，P0-3）：只在"正在跑 + 手上有草稿"时出现。
               此时 Enter 是"打断并发送"、停止按钮是"停"，两条路都会丢掉这一轮已跑的部分；
               这里给第三条：话带到了，回合接着跑。 -->
          <Button
            v-if="loading && input.trim()"
            class="steer-btn"
            size="small"
            :title="$t('chat.steer_tooltip')"
            @click="steerSubmit"
          >
            <template #icon>
              <GitBranch />
            </template>
          </Button>
          <Button
            class="send-btn"
            :type="loading ? 'default' : 'primary'"
            :class="{ 'send-btn--stop': loading }"
            :disabled="(!input.trim() && !pendingAttachments.length && !loading) || disabled"
            :title="loading ? $t('chat.input.stopSend') : $t('chat.input.send')"
            @click="loading ? emit('stop') : submit()"
          >
            <template #icon>
              <Square v-if="loading" />
              <ArrowUp v-else />
            </template>
          </Button>
        </div>
      </div>
    </div>
  </div>
  <MediaPickerDialog
    v-model:open="showMediaPicker"
    @select="onMediaPicked"
  />
</template>

<style scoped>
/* 浮动胶囊输入卡（deepseek InputBar floating capsule）12px 圆角 + 阴影 + 16/24 字号 */
/* ══ 对话输入区 ══
   设计要点（对齐 reasonix 的 composer）：
   ① 卡片化：更大圆角 + 多层柔和阴影，聚焦时主色描边 + 3px 光晕；
   ② 分区：输入区与操作区之间一条分隔线，视觉上不再"一堆控件挤一行"；
   ③ 控件规格统一：32px 触控目标 + 8px 圆角，不再用 size=small 的"小气"感；
   ④ 响应式：container query（卡片自身宽度）而非只靠视口断点。 */
.input-area { padding: 0 16px 12px; }
.input-card {
  container-type: inline-size;
  position: relative;
  display: flex; flex-direction: column; gap: 2px;
  width: 100%; max-width: var(--chat-content-width); margin: 0 auto;
  /* 同心圆圆角（desktop-agent-ui §6）：内层 = max(0, 外层 − padding)。
     不做这一步，内层四角的弧度会比外层更“紧”，肉眼可见地变形。
     变量在下面的媒体查询里随断点覆盖，内层元素统一消费 --input-card-inner-r。 */
  --input-card-r: 16px;
  --input-card-pad: 12px;
  --input-card-inner-r: max(0px, calc(var(--input-card-r) - var(--input-card-pad)));
  padding: 12px 14px 10px;
  /* 扔掉描边：层次由背景色阶承担；
     三态投影（常态/悬停/聚焦）由 style.css 的 --composer-shadow* 提供，
     对齐 CDS §1.4.4 的 Composer Dual-Ring。 */
  border: 0; border-radius: var(--input-card-r);
  background: var(--bg-input);
  box-shadow: var(--composer-shadow);
  font-size: var(--fs-lg); line-height: 24px;
  transition: box-shadow var(--dur-normal) var(--ease-out);
}
/* 悬停：投影加深、内环变实（三态的第一级） */
.input-card:hover { box-shadow: var(--composer-shadow-hover); }
/* 聚焦态：双环咬合，不用亮线。
   内环 inset（同色系加深，替代原来的描边）+ 外环柔光 + 投影托起。
   刻意排在 :hover 之后：两者特异性相同，靠顺序让聚焦态胜出。 */
.input-card:focus-within {
  box-shadow: var(--composer-shadow-focus);
}
.input-field { background: transparent !important; }
.input-field :deep(textarea) { color: var(--text-primary) !important; font-size: var(--fs-lg) !important; line-height: 24px !important; }
/* Composer 内的原生滚动条收敛（desktop-agent-ui components-motion §1.3）：
   只隐藏**外观**，滚轮 / 触控板手势 / 文本选中 / 键盘导航全部保留 ——
   刻意限定在输入框内，**绝不全局隐藏**系统滚动条（那会伤害其它长列表的可发现性）。 */
.input-field :deep(textarea) {
  scrollbar-width: none; /* Firefox */
}
.input-field :deep(textarea)::-webkit-scrollbar {
  display: none; /* Chromium / WebKit */
}
/* 未送达消息横幅（CDS 2.0 ChatComposerQueuedMessages）。
   走 --warning 色系而不是 --error —— 它描述的是"待处理"，不是"已经出错了"。 */
.outbox-banner {
  display: flex; align-items: center; gap: 8px;
  margin: 0 2px 8px; padding: 6px 10px;
  border-radius: var(--sig-radius-card);
  background: var(--warning-bg); color: var(--warning);
  font-size: var(--fs-xs);
}
.outbox-dot { flex: none; width: 6px; height: 6px; border-radius: 50%; background: currentColor; }
.outbox-text { flex: 1; min-width: 0; }
.outbox-action {
  flex: none; padding: 2px 6px; border: none; background: transparent;
  color: inherit; font-size: var(--fs-xs); font-weight: var(--fw-semibold);
  border-radius: var(--sig-radius-button); cursor: pointer;
  transition: color var(--dur-fast) ease, background-color var(--dur-fast) ease, border-color var(--dur-fast) ease;
}
.outbox-action:hover { background: var(--bg-hover); }
.outbox-retry { text-decoration: underline; }
/* 预览列表：与横幅同一色系，但用中性背景 —— 内容是"待处理的正文"，不是警报。 */
.outbox-list {
  list-style: none; margin: 0 2px 8px; padding: 0;
  display: flex; flex-direction: column; gap: 6px;
  max-height: 180px; overflow-y: auto;
}
.outbox-item {
  padding: 6px 10px; border-radius: var(--sig-radius-card);
  background: var(--bg-secondary); border: var(--hairline-width) solid var(--border);
}
.outbox-item-text {
  font-size: var(--fs-xs); color: var(--text-secondary); line-height: 1.5;
  /* 最多三行：预览要能认出"是哪条"，但不该把整段贴出来 */
  display: -webkit-box; -webkit-line-clamp: 3; -webkit-box-orient: vertical;
  overflow: hidden; white-space: pre-wrap; word-break: break-word;
}
.outbox-item-foot { display: flex; align-items: center; justify-content: flex-end; gap: 8px; margin-top: 4px; }
.outbox-item-atts { margin-inline-end: auto; font-size: var(--fs-xs); color: var(--text-tertiary); }
.outbox-retrieve { text-decoration: underline; }

/* 操作区：与输入区之间一条分隔线（reasonix 的分区思路），不再与文字抢同一块空间 */
.input-actions {
  display: flex; align-items: center; justify-content: space-between;
  gap: 8px; flex-wrap: wrap;
  padding-top: 8px; margin-top: 6px;
  border-top: var(--hairline-width) solid var(--border-soft, var(--border));
}
.input-actions svg,
.send-btn svg {
  width: 16px;
  height: 16px;
}
.input-left { display: flex; align-items: center; gap: 2px; }
/* 竖分隔线：把"工具按钮组"与"模型下拉"在视觉上分开，避免一堆控件糊成一片 */
.input-divider {
  flex: none; width: 1px; height: 18px; margin: 0 6px;
  background: var(--border-soft, var(--border));
}
@container (max-width: 620px) { .input-divider { display: none; } }
.input-hint { font-size: var(--fs-xs); color: var(--text-tertiary); }
/* 运行中补充指令（steer）：与"停止"并排，但**不是**危险动作 —— 它不终止回合。
   因此用主色描边而不是红/灰：视觉上要让人敢点，同时与右侧圆角方形的停止按钮区分开。 */
.steer-btn { color: var(--primary); border-color: var(--primary); }
.steer-btn:hover { color: var(--primary) !important; border-color: var(--primary) !important; background: var(--primary-bg) !important; }
/* 工具栏控件统一规格：32px 触控目标 + 8px 圆角（覆盖 antd 的 size=small 观感） */
.input-actions .ant-btn:not(.send-btn) { height: 32px; min-width: 32px; border-radius: var(--input-card-inner-r, 8px); }
.input-actions .ant-select-single .ant-select-selector { border-radius: var(--input-card-inner-r, 8px); }
/* 运行态内联：生成中的活性证据（走秒），减少"以为卡死→点停止"的误操作 */
.run-hint {
  display: inline-flex; align-items: center; gap: 6px;
  font-size: var(--fs-xs); color: var(--text-secondary);
  font-variant-numeric: tabular-nums;
}
.run-dot {
  width: 6px; height: 6px; border-radius: 50%; background: var(--primary, #1677ff);
  animation: run-pulse var(--dur-pulse) ease-in-out infinite;
}
@keyframes run-pulse { 0%, 100% { opacity: 1; } 50% { opacity: 0.25; } }
/* 模式选择器标签 */
.mode-label { flex: none; font-size: var(--fs-xs); color: var(--text-tertiary); }
/* 模型路由下拉（与模式切换器同排；窄屏收缩防溢出） */
.model-select { width: 170px; }
.model-select :deep(.ant-select-selector) { font-size: var(--fs-xs); }
.persona-select { width: 130px; }
/* 上下文快捷按钮：展开侧栏（抽屉模式） */
.context-btn { color: var(--text-tertiary); display: inline-flex; align-items: center; gap: 4px; border-radius: var(--input-card-inner-r, 8px); }
.context-btn:hover { color: var(--primary) !important; background: var(--primary-bg) !important; }
/* 对话设置 popover（模式 / 风格 / 语言 / 思考）：垂直两行，label 右对齐，与底栏解耦 */
.settings-pop { display: flex; flex-direction: column; gap: 10px; min-width: 230px; }
.settings-pop__row { display: flex; align-items: center; justify-content: space-between; gap: 12px; }
.settings-pop__label { font-size: var(--fs-xs); color: var(--text-secondary); flex: none; }
/* 模式生效说明：常驻一行，切换模式时立刻换文字 —— 让"生效了"看得见 */
.settings-pop__effect {
  margin: -4px 0 0;
  padding-inline-start: 2px;
  font-size: var(--fs-xs);
  line-height: 1.5;
  color: var(--text-tertiary);
  max-width: 230px;
}
.settings-pop__effect-tag {
  margin-inline-end: 4px;
  color: var(--text-secondary);
  font-weight: var(--fw-medium);
}
.context-label { font-size: var(--fs-xs); }
/* 发送按钮：36px 圆形，可发送时主色 + hover 微放大 */
.send-btn.ant-btn { width: 36px; height: 36px; min-width: 36px; }
.send-btn { transition: transform var(--dur-fast) ease, box-shadow var(--dur-fast) ease, opacity var(--dur-fast) ease; }
.send-btn:not(:disabled):hover { transform: scale(1.06); box-shadow: 0 4px 12px var(--primary-bg); filter: brightness(1.05); }
.send-btn:disabled { opacity: 0.45; }
/* 生成中：圆形 → 方形，让"现在能停"一眼可辨。
   antd-vue 的 ButtonShape 只有 circle/round（不含 square），故用圆角覆盖实现；
   同时取消"放大 + 加深"的 hover —— 那是"发送"的暗示，不该出现在"停止"上。 */
.send-btn--stop { border-radius: var(--input-card-inner-r, var(--radius-lg)) !important; }
.send-btn--stop:not(:disabled):hover { transform: none; box-shadow: none; filter: none; }

/* ── 响应式：以**卡片自身宽度**为准（container query），比视口断点更准确 ── */
@container (max-width: 560px) {
  .input-hint { display: none; }              /* 窄屏隐藏提示文字，占位符承担语义 */
  .model-select { width: 140px; }
}
@container (max-width: 420px) {
  .mode-label { display: none; }              /* 极窄：标签去掉，只留下拉本体 */
  .model-select { width: 118px; }
}
/* 极窄容器的**防溢出安全网**（CDS v1/06 §6.6 的第 4 档 `<320px`）：
   到这个宽度，固定 px 的宽度会把模型选择器顶出卡片边界。这里改用**容器宽度单位**
   兜底而不是再写一个更小的 px —— 分栏、嵌入侧栏等"比 320px 还窄"的场景也能
   继续按比例收缩，而不是在某个阈值以下突然溢出。 */
@container (max-width: 320px) {
  .model-select { width: min(92px, 28cqw); }
  .input-actions { gap: 4px; }
  .run-hint { display: none; }                /* "生成中 12s" 让位给必需控件 */
}
@media (max-width: 768px) {
  .input-area { padding: 0 12px calc(12px + env(safe-area-inset-bottom)); }
  .input-card { --input-card-r: 14px; --input-card-pad: 10px; border-radius: var(--input-card-r); padding: 10px 12px 8px; }
  .input-actions { gap: 6px; row-gap: 4px; }
}
/* ── 移动端：贴底 + 安全区 + 触控目标放大到 40px（拇指友好） ── */
@media (max-width: 576px) {
  .input-area { padding: 0 8px calc(10px + env(safe-area-inset-bottom)); }
  .input-card { --input-card-r: 12px; --input-card-pad: 10px; border-radius: var(--input-card-r); padding: 10px 10px 8px; }
  .context-label { display: none; }
  .input-actions .ant-btn:not(.send-btn) { height: 40px; min-width: 40px; border-radius: var(--input-card-inner-r, 10px); }
  .send-btn.ant-btn { width: 40px; height: 40px; min-width: 40px; }
  .input-left:last-child { margin-inline-start: auto; }   /* 发送组靠右，避免与左侧工具组抢行 */
  .paste-btn { min-height: 36px; }
}

/* 附件预览区 */
.attachment-preview { display: flex; flex-wrap: wrap; gap: 8px; padding: 4px 0 8px; }
/* 上下文 chip 行：把"沉默生效"的绑定显式呈现（对齐 reasonix 的 composer-context） */
.context-chip--more { cursor: pointer; }
.context-pop { display: flex; flex-direction: column; gap: 6px; max-width: 280px; }
.context-pop__row { display: flex; align-items: center; gap: 8px; }
.context-pop__label { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-size: var(--fs-xs); }
.context-chips { display: flex; flex-wrap: wrap; gap: 6px; padding: 2px 0 8px; }
.context-chip {
  display: inline-flex; align-items: center; gap: 4px; max-width: 220px;
  padding: 2px 4px 2px 8px; border: var(--hairline-width) solid var(--border); border-radius: var(--radius-full);
  background: var(--bg-hover, rgba(127, 127, 127, 0.08));
  font-size: var(--fs-xs); color: var(--text-secondary);
}
.context-chip__label { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.context-chip__x {
  display: inline-flex; align-items: center; justify-content: center;
  border: none; background: transparent; cursor: pointer; line-height: 1;
  color: var(--text-tertiary); font-size: var(--fs-xs); padding: 0 2px;
  transition: color var(--dur-fast) ease, background-color var(--dur-fast) ease, border-color var(--dur-fast) ease;
}
.context-chip__x:hover { color: var(--danger, var(--error)); }
/* 7.5rem 正方形磁贴（CDS v1/02 §2.5.1）：120px 是官方基准值。本仓取整数 120px
   而不是 `calc(7.5rem * rem-scale)` 的 112.9px —— 磁贴是图片的"预览框"，
   尺寸稳定比跟随缩放因子更要紧。移动端在下面按视口收窄。 */
.att-thumb { position: relative; width: 120px; height: 120px; border-radius: var(--sig-radius-card); border: var(--hairline-width) solid var(--border); background: var(--bg-card); overflow: hidden; }
.att-thumb-img { width: 100%; height: 100%; object-fit: cover; }
.att-thumb-file { width: 100%; height: 100%; display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 6px; padding: 8px; color: var(--text-tertiary); font-size: var(--fs-xs); }
.att-thumb-name { max-width: 100px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.att-remove { position: absolute; top: 4px; right: 4px; width: 20px; height: 20px; border-radius: 50%; border: none; background: var(--bg-overlay); color: var(--on-solid); display: flex; align-items: center; justify-content: center; cursor: pointer; font-size: var(--fs-xs); transition: background var(--dur-fast) ease, transform var(--dur-fast) var(--ease-out); }
.att-remove:hover { background: var(--error); }
/* 按压回馈（CDS 的 `active:scale-90`）：磁贴右上角的小圆钮，不缩一下几乎感觉不到点中了 */
.att-remove:active { transform: scale(0.9); }
/* 移动端磁贴收窄：120px 在 375px 宽的屏上只放得下 2 个（还要留输入卡片的边距），
   88px 能并排 3 个；≤576px 再降到 72px 留出余量。形态仍是磁贴，不是退回成 chip。 */
@media (max-width: 768px) {
  .att-thumb { width: 88px; height: 88px; }
  .att-thumb-file { gap: 4px; padding: 4px; }
  .att-thumb-name { max-width: 72px; }
}
@media (max-width: 576px) {
  .att-thumb { width: 72px; height: 72px; }
  .att-thumb-name { max-width: 58px; }
}
/* 输入框的手动高度：`resize: vertical` 让用户能拖，`.is-manual-height` 用 !important
   压过 antd autosize 写的内联 height —— 不接管的话下一次按键就会把高度冲回内容高度。
   上限交给输入框自己的 max-height（autosize 的 maxRows=8 之外再兜一层）。 */
.input-field { resize: vertical; }
.input-field.is-manual-height { height: var(--manual-h) !important; }
.attach-btn { color: var(--text-tertiary); display: inline-flex; align-items: center; justify-content: center; }
.attach-btn:hover { color: var(--primary); }
/* 拖拽态：边框主色 + 背景淡色 */
/* 拖拽态：雷厉风行 —— 进出都不做过渡（避免拖入/拖出时"慢半拍"） */
.input-card.drag-active {
  transition: none;
  background: var(--primary-bg);
  box-shadow: var(--composer-shadow-hover), 0 0 0 3px var(--ring-outer);
}

/* 斜杠命令面板 */
.slash-menu { position: absolute; bottom: 100%; left: 0; right: 0; margin-bottom: 4px; background: var(--bg-card); border: var(--hairline-width) solid var(--border); border-radius: var(--sig-radius-card); box-shadow: var(--shadow-lg); overflow: hidden; z-index: var(--z-sticky); }
/* 分组标题：**粘在列表顶部**，滚动时始终看得出"当前在哪一类"
   （比整块滚动遮罩更实用：遮罩只提示"还有内容"，粘性标题直接回答"我在哪"）。 */
.slash-group {
  position: sticky; top: 0; z-index: var(--z-content);
  padding: 4px 12px;
  background: var(--bg-card);
  color: var(--text-tertiary); font-size: var(--fs-xs); font-weight: var(--fw-semibold);
  border-bottom: var(--hairline-width) solid var(--border);
}
.slash-item { display: flex; justify-content: space-between; align-items: center; padding: 8px 12px; cursor: pointer; transition: background var(--dur-fast) ease; }
.slash-item:hover { background: var(--bg-hover); }
.slash-item.active { background: var(--bg-hover); }
.slash-cmd { font-weight: var(--fw-semibold); color: var(--primary); font-size: var(--fs-sm); }
.slash-desc { color: var(--text-tertiary); font-size: var(--fs-xs); }

/* 大文本粘贴折叠预览 */
.paste-preview {
  /* 同心圆圆角（desktop-agent-ui §6）：内层 = max(0, 外层 − padding)。
     外层用主题 token，所以内层用 calc 跟随主题，而非写死像素 ——
     否则换个主题（圆角 0~14px）同心关系就断了。 */
  --paste-preview-r: var(--sig-radius-card);
  --paste-preview-pad: 8px;
  --paste-preview-inner-r: max(0px, calc(var(--paste-preview-r) - var(--paste-preview-pad)));
  border: var(--hairline-width) solid var(--border); border-radius: var(--paste-preview-r); padding: 8px 12px; background: var(--bg-secondary); margin-bottom: 4px;
}
.paste-preview-text { font-size: var(--fs-xs); color: var(--text-secondary); line-height: 1.5; max-height: 80px; overflow: hidden; white-space: pre-wrap; word-break: break-all; }
.paste-preview-meta { font-size: var(--fs-xs); color: var(--text-tertiary); margin: 4px 0; }
.paste-preview-actions { display: flex; justify-content: flex-end; gap: 8px; }
.paste-btn {
 min-height: 36px; 
  transition: color var(--dur-fast) ease, background-color var(--dur-fast) ease, border-color var(--dur-fast) ease;
}
.paste-btn.accept { background: var(--primary); color: var(--on-solid); border-color: var(--primary); }
.paste-btn.accept:hover { opacity: 0.9; }
.paste-btn.discard:hover { color: var(--error); border-color: var(--error); }
</style>