<script setup lang="ts">
/**
 * 空会话首屏：问候 + 每日一言。
 *
 * 曾经这里是四张「代码生成 / 创意写作 / 数据分析 / 项目计划」建议卡。它们的问题是
 * **每次打开都一模一样**：不认人、不认时间，也不回答"我现在该做什么"。现在换成
 * 三件更轻、但更属于"此刻"的信息：
 *
 *   1. 按**设备当前时间**分段的问候（凌晨 / 早上 / 上午 / 中午 / 下午 / 傍晚 / 晚上），
 *      带上用户的展示名；
 *   2. 换行、缩小字号的「每日一言」——按本地日期取模，同一天稳定、第二天自动换；
 *   3. 两者各有独立的视觉处理：问候是渐变墨色的主标题，每日一言是带引号的玻璃胶囊。
 *
 * 问候只依赖本地时间，不发任何网络请求；每日一言是本地文案（三语言各一份），
 * 不引外部服务，离线可用。
 */
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { useAuthStore } from '../../stores/auth'
import { pickDailyQuote } from '../../utils/dailyQuote'

const { t } = useI18n()
const auth = useAuthStore()

/** 当前时间：每 5 分钟刷新一次。跨过整点/分段边界时问候语要跟着换。 */
const now = ref(new Date())
let timer: ReturnType<typeof setInterval> | undefined
onMounted(() => {
  timer = setInterval(() => {
    now.value = new Date()
  }, 5 * 60_000)
})
onUnmounted(() => {
  if (timer) clearInterval(timer)
})

/** 展示名：昵称 → 姓名 → 邮箱前缀。取不到就只显示问候语，不编一个"用户"。 */
const displayName = computed(() => {
  const user = auth.user
  return (
    (user?.nickname || '').trim() ||
    (user?.name || '').trim() ||
    (user?.email || '').split('@')[0] ||
    ''
  )
})

/**
 * 时段 → 问候 key。分段刻意按**生活感**而不是整点平均切：
 * 5 点前是"夜深了"（不是"凌晨好"），5–9 是早上，20 点后归晚上。
 */
function greetingKey(hour: number): string {
  if (hour < 5) return 'chat.greeting_late'
  if (hour < 9) return 'chat.greeting_early'
  if (hour < 12) return 'chat.greeting_morning'
  if (hour < 14) return 'chat.greeting_noon'
  if (hour < 18) return 'chat.greeting_afternoon'
  if (hour < 20) return 'chat.greeting_evening'
  return 'chat.greeting_night'
}

const greeting = computed(() => t(greetingKey(now.value.getHours())))
const greetingLine = computed(() => {
  const name = displayName.value
  return name
    ? t('chat.greeting_with_name', { greeting: greeting.value, name })
    : greeting.value
})

/**
 * 每日一言：文案按换行分隔存在 locale 里（一行即可维护，不必为每句建一个 key）。
 * 取模用**本地日期**序号 —— 同一台机器同一天稳定，跨天自动换；不依赖时区偏移。
 */
// 用换行分隔，不用 `|`：vue-i18n 把 `|` 当复数分隔符，`t()` 不带 n 时只会返回
// 其中一条 —— 于是"每日一言"永远显示同一句。换行不是 i18n 语法字符。
const quotes = computed(() =>
  t('chat.daily_quotes')
    .split('\n')
    .map(item => item.trim())
    .filter(Boolean),
)
const quote = computed(() => pickDailyQuote(quotes.value, now.value))
</script>

<template>
  <div class="hero">
    <div
      class="hero-aurora"
      aria-hidden
    />
    <div class="hero-content">
      <h1 class="hero-greeting">
        <span class="hero-greeting-text">{{ greetingLine }}</span>
      </h1>
      <p
        v-if="quote"
        class="hero-quote"
      >
        <span
          class="hero-quote-mark"
          aria-hidden
        >“</span>
        <span class="hero-quote-text">{{ quote }}</span>
        <span
          class="hero-quote-mark hero-quote-mark--end"
          aria-hidden
        >”</span>
      </p>
    </div>
  </div>
</template>

<style scoped>
.hero {
  position: relative;
  flex: 1;
  display: flex;
  align-items: center;
  justify-content: center;
  overflow: hidden;
}
/* 背景光晕：品牌色的极淡椭圆，给渐变标题一个"浮在光里"的底。静态，不做循环动画
   （动效 token 的循环档只有脉冲/旋转，长周期漂浮会被棘轮判为硬编码时长）。 */
.hero-aurora {
  position: absolute;
  inset: -30% -10% auto -10%;
  height: 80%;
  background:
    radial-gradient(ellipse 45% 55% at 50% 0%, var(--primary-bg), transparent 70%),
    radial-gradient(ellipse 35% 45% at 72% 18%, var(--accent-bg, var(--primary-bg)), transparent 72%);
  pointer-events: none;
}
.hero-content {
  position: relative;
  z-index: var(--z-content);
  width: 640px;
  max-width: calc(100vw - 48px);
  text-align: center;
  animation: hero-rise var(--dur-slow) var(--ease-out) both;
}

/* ── 问候：衬线主标题 + 渐变墨色 ──
   渐变从正文色过渡到品牌色/强调色，不靠字号堆砌存在感；悬停时整段微微提亮。 */
.hero-greeting {
  margin: 0;
  font-family: var(--font-serif);
  font-size: var(--fs-display);
  font-weight: var(--fw-light);
  line-height: 1.25;
  letter-spacing: -0.015em;
}
.hero-greeting-text {
  display: inline-block;
  background-image: linear-gradient(
    115deg,
    var(--text-primary) 0%,
    var(--text-primary) 38%,
    var(--primary) 62%,
    var(--accent) 100%
  );
  background-size: 160% 100%;
  background-position: 0% 50%;
  -webkit-background-clip: text;
  background-clip: text;
  color: transparent;
  transition: background-position var(--dur-slow) var(--ease-out);
}
.hero-greeting:hover .hero-greeting-text {
  background-position: 100% 50%;
}

/* ── 每日一言：换行 + 小字号 + 玻璃胶囊 ──
   引号用强调色、正文用次级文字色；边框是一层极淡的品牌色渐变，与上面的光晕呼应。 */
.hero-quote {
  display: inline-flex;
  align-items: baseline;
  gap: 2px;
  margin: 22px 0 0;
  padding: 8px 16px 9px;
  border-radius: 999px;
  color: var(--text-secondary);
  font-family: var(--font-serif);
  font-size: var(--fs-sm);
  line-height: 1.6;
  letter-spacing: 0.01em;
  background:
    linear-gradient(var(--bg-card), var(--bg-card)) padding-box,
    linear-gradient(120deg, var(--primary-bg), var(--border-card) 45%, var(--accent-bg, var(--primary-bg))) border-box;
  border: var(--hairline-width) solid transparent;
  box-shadow: var(--sig-shadow-card);
  transition: transform var(--dur-normal) var(--ease-out),
    box-shadow var(--dur-normal) var(--ease-out),
    color var(--dur-normal) var(--ease-out);
}
.hero-quote:hover {
  transform: translateY(-1px);
  color: var(--text-primary);
  box-shadow: var(--sig-shadow-hover);
}
.hero-quote-mark {
  flex: none;
  color: var(--primary);
  font-size: 1.1em;
  line-height: 1;
  opacity: 0.85;
}
.hero-quote-mark--end {
  align-self: flex-end;
}
.hero-quote-text {
  padding-inline: 4px;
}

@keyframes hero-rise {
  from {
    opacity: 0;
    transform: translateY(8px);
  }
  to {
    opacity: 1;
    transform: translateY(0);
  }
}

@media (prefers-reduced-motion: reduce) {
  .hero-content,
  .hero-greeting-text,
  .hero-quote {
    animation: none;
    transition: none;
  }
}

@media (max-width: 576px) {
  .hero-content {
    padding: 0 16px;
  }
  .hero-greeting {
    font-size: var(--fs-3xl);
  }
  .hero-quote {
    margin-top: 16px;
    font-size: var(--fs-xs);
    white-space: normal;
  }
}
</style>
