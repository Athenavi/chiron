<script setup lang="ts">
import { computed, markRaw, onBeforeUnmount, onMounted, ref } from 'vue'
import type { Component } from 'vue'
import { useRouter } from 'vue-router'
import { Button, Drawer, Input, message } from 'ant-design-vue'
import {
  MessageOutlined, UserOutlined, HistoryOutlined, BlockOutlined,
  BookOutlined, ThunderboltOutlined, ArrowRightOutlined, SafetyCertificateOutlined,
  PlusOutlined, ApartmentOutlined, RightOutlined, LockOutlined, GlobalOutlined,
  BranchesOutlined, DatabaseOutlined,
} from '@ant-design/icons-vue'
import { api, getSystemPulse, type SystemPulse } from '../api'
import { executeQuickCommand } from '../components/WorkstationNav.vue'
import EmptyState from '../components/common/EmptyState.vue'
import LanguageSwitcher from '../components/common/LanguageSwitcher.vue'
import ThemeSwitcher from '../components/ThemeSwitcher.vue'
import SelfCheckPanel from '../components/health/SelfCheckPanel.vue'
import { useAuthStore } from '../stores/auth'
import { formatSmart } from '../utils/datetime'
import { listProjects } from './sessionmap/projectsApi'

import { useI18n } from 'vue-i18n'
const { t } = useI18n()
const router = useRouter()
const auth = useAuthStore()

/** 最近会话只取一屏（更多交给「查看全部」） */
const RECENT_LIMIT = 6

const selfCheckOpen = ref(false)

// ── 能力入口（右侧栏竖排） ──
interface Entry {
  path: string
  label: string
  icon: Component
}

const entries = computed<Entry[]>(() => [
  { path: '/chat', label: t('chat.chat'), icon: markRaw(MessageOutlined) },
  { path: '/agents', label: 'Agent', icon: markRaw(UserOutlined) },
  { path: '/memory', label: t('memory.memory_2'), icon: markRaw(HistoryOutlined) },
  { path: '/skills', label: t('agent.skill'), icon: markRaw(BlockOutlined) },
  { path: '/knowledge', label: t('knowledge.knowledge_base'), icon: markRaw(BookOutlined) },
  { path: '/plugins', label: t('common.plugin'), icon: markRaw(ThunderboltOutlined) },
])

/** 开场提示词：把"不知道能干什么"变成一次点击。 */
const samplePrompts = computed(() => [
  t('common.home_sample_plan'),
  t('common.home_sample_code'),
  t('common.home_sample_research'),
])

// ── 命令条 ──
const quickInput = ref('')
const quickRunning = ref(false)
const quickInputRef = ref<InstanceType<typeof Input> | null>(null)

/** 快捷键提示按平台给：Windows/Linux 显示 Ctrl，macOS 显示 ⌘。 */
const shortcutKey = computed(() => {
  if (typeof navigator === 'undefined') return 'Ctrl K'
  return /Mac|iPhone|iPad/i.test(navigator.platform || navigator.userAgent) ? '⌘ K' : 'Ctrl K'
})

function focusCommand() {
  const el = quickInputRef.value as unknown as { focus?: () => void } | null
  el?.focus?.()
}

function onGlobalKeydown(event: KeyboardEvent) {
  const key = event.key.toLowerCase()
  const withModifier = event.metaKey || event.ctrlKey
  if ((withModifier && key === 'k') || (!withModifier && key === '/' && !isTyping(event))) {
    // 已经在一个输入框里按 `/` 时不要抢走字符
    event.preventDefault()
    focusCommand()
  }
}

/** 事件目标是否已经是可编辑元素（避免把用户正在打的字吃掉）。 */
function isTyping(event: KeyboardEvent): boolean {
  const target = event.target as HTMLElement | null
  if (!target) return false
  const tag = target.tagName
  return tag === 'INPUT' || tag === 'TEXTAREA' || target.isContentEditable === true
}

function fillPrompt(text: string) {
  quickInput.value = text
  focusCommand()
}

async function runQuickCommand() {
  const command = quickInput.value.trim()
  if (!command || quickRunning.value) return
  if (!auth.isAuthenticated) {
    message.warning(t('errors.auth_required'))
    return
  }
  quickRunning.value = true
  try {
    await executeQuickCommand(command)
    quickInput.value = ''
  } catch (error) {
    // 引擎/网络失败必须当场给出提示：拦截器对 4xx 是静默的，
    // 只保留输入内容会让用户以为"点了没反应"。
    message.error(
      error instanceof Error && error.message
        ? error.message
        : t('errors.request_failed'),
    )
  } finally {
    quickRunning.value = false
  }
}

// ── 最近会话 ──
interface SessionRow {
  id?: string
  title?: string
  alias?: string
  pinned?: boolean
  updated_at?: string
}

const sessions = ref<SessionRow[]>([])
const sessionsLoading = ref(false)
const sessionsError = ref('')

async function loadSessions() {
  if (!auth.isAuthenticated) return
  sessionsLoading.value = true
  sessionsError.value = ''
  try {
    const { data } = await api.get('/v1/conversations', { params: { per_page: RECENT_LIMIT } })
    const payload = data?.data
    sessions.value = (Array.isArray(payload) ? payload : []).slice(0, RECENT_LIMIT)
  } catch {
    sessions.value = []
    sessionsError.value = t('errors.failed_to_load')
  } finally {
    sessionsLoading.value = false
  }
}

/** 展示名：别名优先（用户改过的名字比自动标题更可读），没有就退回标题 */
function sessionName(s: SessionRow): string {
  return (s.alias || '').trim() || (s.title || '').trim() || t('common.no_title_yet')
}

/** 「继续上次」= 列表第一条（后端已按置顶 + 最近更新排序）。
 *
 * 副列的"继续上次"与主列表的首行是**同一件事**，但两者的角色不同：副列是
 * 一步到位的动作（大卡 + 时间 + 动作语），主列表是"全部最近会话"的事实清单。
 * 桌面产品的首页普遍允许这种重复 —— 删掉任意一侧反而让另一侧变得不完整。
 */
const continueSession = computed(() => sessions.value[0] ?? null)

function openSession(id?: string) {
  if (!id) return
  router.push({ path: '/chat', query: { session: id } })
}

/** 时段问候：让首页像"你的工具"而不是一块看板。 */
const greeting = computed(() => {
  const h = new Date().getHours()
  if (h < 6) return t('common.home_greeting_night')
  if (h < 12) return t('common.home_greeting_morning')
  if (h < 18) return t('common.home_greeting_afternoon')
  return t('common.home_greeting_evening')
})

// ── 用量概览 ──
interface DailyRow {
  day: string
  tx_count: number
  credits_spent: number
}

interface UsageData {
  daily?: DailyRow[]
  total_spent?: number
  period_days?: number
}

const usage = ref<UsageData | null>(null)
const usageLoading = ref(false)
const usageError = ref('')

const usageCalls = computed(() =>
  (usage.value?.daily ?? []).reduce((sum, d) => sum + (Number(d.tx_count) || 0), 0),
)

async function loadUsage() {
  if (!auth.isAuthenticated) return
  usageLoading.value = true
  usageError.value = ''
  try {
    const { data } = await api.get('/v1/billing/usage', { params: { groupBy: 'day', range: '7d' } })
    usage.value = (data?.data as UsageData | undefined) ?? null
  } catch {
    usage.value = null
    usageError.value = t('errors.failed_to_load')
  } finally {
    usageLoading.value = false
  }
}

// ── 项目（session-map workspace）：个人 Agent 的"正在推进"视图 ──
interface ProjectCard {
  id: string
  name: string
  root_path: string
  session_count?: number
}
const projects = ref<ProjectCard[]>([])
const projectsLoading = ref(false)

async function loadProjects() {
  if (!auth.isAuthenticated) return
  projectsLoading.value = true
  try {
    const list = await listProjects()
    projects.value = list.slice(0, 5).map(p => ({
      id: p.id,
      name: p.name || p.root_path.split('/').filter(Boolean).pop() || p.id,
      root_path: p.root_path,
      session_count: p.session_count,
    }))
  } catch {
    projects.value = []
  } finally {
    projectsLoading.value = false
  }
}

// ── 本机脉搏：只读端点，普通账号也读得到；仍按"读不到就说读不到"降级 ──
const isolation = ref<SystemPulse | null>(null)
const pulseDenied = ref(false)

async function loadPulse() {
  if (!auth.isAuthenticated) return
  try {
    isolation.value = await getSystemPulse()
  } catch {
    // 连只读脉搏都读不到（引擎未起 / 网关老版本）—— 如实显示"读不到"，
    // 不用默认值假装知道这台机器的状态。
    isolation.value = null
    pulseDenied.value = true
  }
}

const pulseItems = computed(() => {
  const cfg = isolation.value
  if (!cfg) return []
  const items: { key: string; label: string; icon: Component }[] = []
  items.push({
    key: 'workspace',
    label: cfg.workspace_mode === 'shadow'
      ? t('common.home_pulse_workspace_shadow')
      : t('common.home_pulse_workspace_none'),
    icon: markRaw(DatabaseOutlined),
  })
  items.push({
    key: 'network',
    label: cfg.network_policy === 'offline'
      ? t('common.home_pulse_network_offline')
      : t('common.home_pulse_network_default'),
    icon: markRaw(cfg.network_policy === 'offline' ? LockOutlined : GlobalOutlined),
  })
  // git 网络命令是独立一项（与 network 策略解耦）：单独一行，别混进上面那条。
  items.push({
    key: 'git_network',
    label: (cfg.git_network ?? 'allow') === 'deny'
      ? t('common.home_pulse_git_deny')
      : t('common.home_pulse_git_allow'),
    icon: markRaw(BranchesOutlined),
  })
  return items
})

onMounted(() => {
  void loadSessions()
  void loadUsage()
  void loadProjects()
  void loadPulse()
  window.addEventListener('keydown', onGlobalKeydown)
})

onBeforeUnmount(() => {
  window.removeEventListener('keydown', onGlobalKeydown)
})
</script>

<template>
  <div class="home">
    <div class="home-shell">
      <!-- 顶部：问候 + 全局动作。吸顶，滚动时上下文不丢。 -->
      <header class="home-head">
        <div class="home-greeting">
          <span class="greeting-line">{{ greeting }}</span>
          <h1 class="greeting-title">{{ $t('common.home_title') }}</h1>
          <p class="greeting-sub">{{ $t('common.home_subtitle') }}</p>
        </div>
        <div class="home-head-actions">
          <LanguageSwitcher />
          <ThemeSwitcher />
          <button
            v-if="auth.isPlatformOwner"
            type="button"
            class="pill-btn"
            data-testid="home-selfcheck-entry"
            @click="selfCheckOpen = true"
          >
            <SafetyCertificateOutlined />
            <span>{{ $t('health.entry') }}</span>
          </button>
        </div>
      </header>

      <!-- 命令条：整页唯一的视觉焦点 -->
      <section class="command-bar" aria-labelledby="command-kicker">
        <div class="command-kicker" id="command-kicker">
          <span class="pulse-dot" aria-hidden />
          {{ $t('common.home_command_kicker') }}
          <span class="kbd-hint">{{ $t('common.home_shortcut_hint', { key: shortcutKey }) }}</span>
        </div>
        <div class="composer">
          <Input
            ref="quickInputRef"
            v-model:value="quickInput"
            size="large"
            class="quick-input"
            :placeholder="$t('common.quick_command_placeholder')"
            :disabled="quickRunning"
            @press-enter="runQuickCommand"
          />
          <Button
            type="primary"
            size="large"
            class="quick-run"
            :loading="quickRunning"
            @click="runQuickCommand"
          >
            {{ $t('common.execute') }}
            <ArrowRightOutlined />
          </Button>
        </div>
        <div class="composer-samples">
          <button
            v-for="(p, i) in samplePrompts"
            :key="i"
            type="button"
            class="sample-chip"
            @click="fillPrompt(p)"
          >
            {{ p }}
          </button>
          <span class="composer-hint">{{ $t('common.home_quick_hint') }}</span>
        </div>
      </section>

      <!-- 双栏工作台 -->
      <div class="home-grid">
        <!-- 主列：接着干的地方 -->
        <main class="home-main">
          <section class="panel sessions-panel">
            <div class="panel-head">
              <h2 class="panel-title">{{ $t('common.recent_sessions') }}</h2>
              <button type="button" class="panel-link" @click="router.push('/chat')">
                {{ $t('common.view_all') }}
                <RightOutlined />
              </button>
            </div>
            <div v-if="sessionsLoading" class="panel-hint">{{ $t('common.loading') }}</div>
            <EmptyState
              v-else-if="!sessions.length"
              :description="sessionsError || $t('common.no_sessions_yet')"
              size="list"
            />
            <ul v-else class="session-list">
              <li
                v-for="s in sessions"
                :key="s.id"
              >
                <button type="button" class="session-row" @click="openSession(s.id)">
                  <span class="session-dot" aria-hidden />
                  <span class="session-title">{{ sessionName(s) }}</span>
                  <span class="session-time">{{ formatSmart(s.updated_at) }}</span>
                  <RightOutlined class="session-go" />
                </button>
              </li>
            </ul>
          </section>

          <section class="panel projects-panel">
            <div class="panel-head">
              <h2 class="panel-title">{{ $t('common.home_projects') }}</h2>
              <button type="button" class="panel-link" @click="router.push('/chat')">
                {{ $t('common.view_all') }}
                <RightOutlined />
              </button>
            </div>
            <div v-if="projectsLoading" class="panel-hint">{{ $t('common.loading') }}</div>
            <div v-else-if="!projects.length" class="panel-hint">{{ $t('common.home_no_projects') }}</div>
            <ul v-else class="project-list">
              <li v-for="proj in projects" :key="proj.id">
                <button
                  type="button"
                  class="project-card"
                  :title="proj.root_path"
                  @click="router.push('/chat')"
                >
                  <span class="project-icon" aria-hidden><ApartmentOutlined /></span>
                  <span class="project-body">
                    <span class="project-name">{{ proj.name }}</span>
                    <span class="project-path">{{ proj.root_path }}</span>
                  </span>
                  <span class="project-meta">
                    {{ $t('common.home_session_count', { n: proj.session_count ?? 0 }) }}
                  </span>
                </button>
              </li>
            </ul>
          </section>
        </main>

        <!-- 副列：状态与入口 -->
        <aside class="home-aside">
          <!-- 继续上次：副列第一块，因为它是最短路径 -->
          <section class="panel resume-panel">
            <span class="aside-kicker">{{ $t('common.home_continue_kicker') }}</span>
            <button
              type="button"
              class="resume-card"
              :disabled="!continueSession"
              @click="openSession(continueSession?.id)"
            >
              <span class="resume-title">
                {{ continueSession ? sessionName(continueSession) : $t('common.no_sessions_yet') }}
              </span>
              <span class="resume-meta">
                {{ continueSession ? formatSmart(continueSession.updated_at) : '—' }}
              </span>
              <span class="resume-action">
                {{ $t('common.home_continue_action') }}
                <ArrowRightOutlined />
              </span>
            </button>
            <button type="button" class="new-chat" @click="router.push('/chat')">
              <PlusOutlined />
              <span>{{ $t('common.home_new_chat') }}</span>
            </button>
          </section>

          <!-- 本机脉搏：只报真实事实 -->
          <section v-if="pulseItems.length || pulseDenied" class="panel pulse-panel">
            <div class="panel-head">
              <h2 class="panel-title">{{ $t('common.home_pulse_title') }}</h2>
            </div>
            <ul v-if="pulseItems.length" class="pulse-list">
              <li v-for="item in pulseItems" :key="item.key" class="pulse-item">
                <component :is="item.icon" class="pulse-icon" />
                <span>{{ item.label }}</span>
              </li>
            </ul>
            <p v-else class="panel-hint">{{ $t('common.home_pulse_no_access') }}</p>
          </section>

          <!-- 用量：次要事实，紧凑呈现 -->
          <section class="panel usage-panel">
            <div class="panel-head">
              <h2 class="panel-title">{{ $t('common.usage_overview') }}</h2>
              <span class="panel-note">{{ $t('common.last_7_days') }}</span>
            </div>
            <div v-if="usageLoading" class="panel-hint">{{ $t('common.loading') }}</div>
            <p v-else-if="!usage" class="panel-hint">
              {{ usageError || $t('common.no_usage_data_yet') }}
            </p>
            <div v-else class="usage-stats">
              <span class="usage-stat">
                <span class="usage-value">{{ usageCalls }}</span>
                <span class="usage-label">{{ $t('billing.usage_col_events') }}</span>
              </span>
              <span class="usage-stat">
                <span class="usage-value">{{ usage.total_spent ?? 0 }}</span>
                <span class="usage-label">{{ $t('billing.usage_col_cost') }}</span>
              </span>
            </div>
          </section>

          <!-- 能力入口：竖排列表比六格方块更省视觉噪声 -->
          <nav class="panel dock-panel" :aria-label="$t('common.home_capabilities')">
            <div class="panel-head">
              <h2 class="panel-title">{{ $t('common.home_capabilities') }}</h2>
            </div>
            <ul class="dock-list">
              <li v-for="e in entries" :key="e.path">
                <button type="button" class="dock-item" @click="router.push(e.path)">
                  <span class="dock-icon"><component :is="e.icon" /></span>
                  <span class="dock-label">{{ e.label }}</span>
                  <RightOutlined class="dock-go" />
                </button>
              </li>
            </ul>
          </nav>
        </aside>
      </div>

      <footer class="home-footer">
        <span class="home-footer-brand">
          <span class="home-footer-logo">C</span>chiron
        </span>
        <span class="home-footer-note">
          {{ $t('common.self_hosted_open_source_your_data_stays_on_your_machine') }}
        </span>
        <button
          type="button"
          class="pill-btn"
          data-testid="home-welcome-entry"
          @click="router.push('/welcome')"
        >
          {{ $t('welcome.restart') }}
        </button>
      </footer>
    </div>

    <Drawer
      :open="selfCheckOpen"
      :title="$t('health.title')"
      placement="right"
      :width="440"
      data-testid="home-selfcheck-drawer"
      @close="selfCheckOpen = false"
    >
      <SelfCheckPanel
        v-if="selfCheckOpen"
        variant="drawer"
        :default-collapsed="false"
      />
    </Drawer>
  </div>
</template>

<style scoped>
.home {
  min-height: 100%;
  background:
    radial-gradient(900px 420px at 12% -18%, color-mix(in srgb, var(--primary) 12%, transparent), transparent 62%),
    var(--bg-page);
}
.home-shell {
  max-width: 1240px;
  margin: 0 auto;
  padding: 32px 28px 40px;
  display: flex;
  flex-direction: column;
  gap: 16px;
}

/* ── 顶栏 ── */
.home-head {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 16px;
}
.home-greeting { display: flex; flex-direction: column; gap: 4px; }
.greeting-line { font-size: var(--fs-sm); color: var(--text-secondary); letter-spacing: 0.02em; }
.greeting-title { font-size: clamp(24px, 3vw, var(--fs-4xl)); line-height: 1.18; margin: 0; font-weight: var(--fw-semibold); }
.greeting-sub { margin: 0; color: var(--text-secondary); font-size: var(--fs-sm); }
.home-head-actions { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; justify-content: flex-end; }
.pill-btn {
  display: inline-flex; align-items: center; gap: 6px;
  border: 1px solid var(--border-card, var(--border));
  background: var(--bg-elevated, var(--bg-card));
  color: var(--text-secondary); border-radius: 999px; padding: 6px 12px;
  font-size: var(--fs-sm); cursor: pointer;
  transition: color var(--dur-fast) ease, border-color var(--dur-fast) ease;
}
.pill-btn:hover { color: var(--primary); border-color: var(--primary); }

/* ── 命令条 ── */
.command-bar {
  border: 1px solid var(--border-card, var(--border));
  background: var(--bg-elevated, var(--bg-card));
  border-radius: 16px;
  padding: 16px 18px 14px;
  display: flex; flex-direction: column; gap: 12px;
  box-shadow: var(--shadow-card, var(--shadow-popover));
}
.command-kicker {
  display: inline-flex; align-items: center; gap: 8px;
  font-size: var(--fs-xs); letter-spacing: 0.12em; text-transform: uppercase;
  color: var(--primary);
}
.pulse-dot {
  width: 7px; height: 7px; border-radius: 50%;
  background: var(--primary);
  animation: pulse var(--dur-pulse) ease-in-out infinite;
}
@keyframes pulse { 0%, 100% { opacity: 1; transform: scale(1); } 50% { opacity: .35; transform: scale(.8); } }
.kbd-hint {
  margin-inline-start: auto;
  font-size: var(--fs-xs); letter-spacing: normal; text-transform: none;
  color: var(--text-tertiary);
  border: 1px solid var(--border-card, var(--border));
  border-radius: 6px; padding: 1px 6px;
}
.composer { display: flex; gap: 10px; align-items: center; }
.quick-input { flex: 1; }
.composer-samples { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
.sample-chip {
  border: 1px dashed var(--border-card, var(--border)); background: transparent;
  color: var(--text-secondary); border-radius: 999px; padding: 4px 10px;
  font-size: var(--fs-sm); cursor: pointer; max-width: 100%;
  overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
}
.sample-chip:hover { color: var(--primary); border-color: var(--primary); }
.composer-hint { margin-inline-start: auto; font-size: var(--fs-xs); color: var(--text-tertiary); }

/* ── 双栏 ── */
.home-grid {
  display: grid;
  grid-template-columns: minmax(0, 1.55fr) minmax(0, 1fr);
  gap: 16px;
  align-items: start;
}
.home-main, .home-aside { display: flex; flex-direction: column; gap: 16px; min-width: 0; }

.panel {
  background: var(--bg-elevated, var(--bg-card));
  border: 1px solid var(--border-card, var(--border));
  border-radius: 14px;
  padding: 14px 16px 16px;
  display: flex; flex-direction: column; gap: 8px;
  min-width: 0;
}
.panel-head { display: flex; align-items: baseline; justify-content: space-between; gap: 12px; }
.panel-title { margin: 0; font-size: var(--fs-sm); font-weight: var(--fw-semibold); color: var(--text-primary); }
.panel-link {
  display: inline-flex; align-items: center; gap: 4px;
  border: none; background: none; color: var(--primary);
  font-size: var(--fs-xs); cursor: pointer; padding: 0;
}
.panel-hint { margin: 0; font-size: var(--fs-sm); color: var(--text-secondary); padding: 6px 0; line-height: 1.55; }
.panel-note { margin: 0; font-size: var(--fs-xs); color: var(--text-tertiary); }

/* 会话列表 */
.session-list { list-style: none; margin: 0; padding: 0; }
.session-list li + li { border-top: 1px solid var(--border-card, var(--border)); }
.session-row {
  inline-size: 100%; display: flex; align-items: center; gap: 10px;
  border: none; background: none; text-align: start; color: inherit;
  padding: 10px 6px; cursor: pointer; border-radius: 8px;
  transition: background var(--dur-fast) ease;
}
.session-row:hover { background: color-mix(in srgb, var(--primary) 7%, transparent); }
.session-dot { flex: none; inline-size: 6px; block-size: 6px; border-radius: 50%; background: var(--primary); opacity: .55; }
.session-title { flex: 1; min-inline-size: 0; font-size: var(--fs-sm); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.session-time { font-size: var(--fs-xs); color: var(--text-tertiary); white-space: nowrap; font-variant-numeric: tabular-nums; }
.session-go { font-size: var(--fs-xs); color: var(--text-tertiary); opacity: 0; transition: opacity var(--dur-fast) ease; }
.session-row:hover .session-go, .session-row:focus-visible .session-go { opacity: 1; }

/* 项目列表 */
.project-list { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 6px; }
.project-card {
  inline-size: 100%; display: flex; align-items: center; gap: 10px;
  border: 1px solid transparent; border-radius: 10px;
  background: transparent; padding: 8px 8px; cursor: pointer; color: inherit;
  text-align: start;
}
.project-card:hover { border-color: var(--primary); background: color-mix(in srgb, var(--primary) 5%, transparent); }
.project-icon {
  flex: none; inline-size: 28px; block-size: 28px; border-radius: 8px;
  display: inline-flex; align-items: center; justify-content: center;
  background: color-mix(in srgb, var(--primary) 10%, transparent);
  color: var(--primary); font-size: var(--fs-sm);
}
.project-body { flex: 1; min-inline-size: 0; display: flex; flex-direction: column; gap: 2px; }
.project-name { font-size: var(--fs-sm); font-weight: var(--fw-medium); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.project-path { font-size: var(--fs-xs); color: var(--text-tertiary); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; direction: ltr; }
.project-meta { flex: none; font-size: var(--fs-xs); color: var(--text-tertiary); font-variant-numeric: tabular-nums; }

/* 副列：继续上次 */
.resume-panel { gap: 10px; }
.aside-kicker {
  font-size: var(--fs-xs); letter-spacing: 0.1em; text-transform: uppercase;
  color: var(--primary);
}
.resume-card {
  display: flex; flex-direction: column; gap: 4px; text-align: start;
  border: 1px solid var(--border-card, var(--border)); border-radius: 12px;
  background: color-mix(in srgb, var(--primary) 5%, transparent);
  padding: 12px; cursor: pointer; color: inherit;
}
.resume-card:hover { border-color: var(--primary); }
.resume-card:disabled { opacity: .6; cursor: default; }
.resume-title { font-size: var(--fs-base); font-weight: var(--fw-medium); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.resume-meta { font-size: var(--fs-xs); color: var(--text-tertiary); }
.resume-action {
  display: inline-flex; align-items: center; gap: 6px;
  margin-block-start: 4px; font-size: var(--fs-xs); color: var(--primary);
}
.new-chat {
  display: inline-flex; align-items: center; justify-content: center; gap: 8px;
  border: none; border-radius: 10px; padding: 10px;
  background: var(--primary); color: var(--text-inverse);
  font-weight: var(--fw-semibold); font-size: var(--fs-sm); cursor: pointer;
}
.new-chat:hover { filter: brightness(1.06); }

/* 副列：脉搏 */
.pulse-list { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 6px; }
.pulse-item {
  display: flex; align-items: center; gap: 8px;
  font-size: var(--fs-sm); color: var(--text-secondary);
}
.pulse-icon { color: var(--text-tertiary); font-size: var(--fs-sm); }

/* 副列：用量 */
.usage-stats { display: flex; gap: 24px; }
.usage-stat { display: inline-flex; align-items: baseline; gap: 6px; }
.usage-value {
  font-size: var(--fs-xl); font-weight: var(--fw-semibold);
  color: var(--text-primary); font-variant-numeric: tabular-nums;
}
.usage-label { font-size: var(--fs-xs); color: var(--text-tertiary); }

/* 副列：能力入口 */
.dock-list { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 2px; }
.dock-item {
  inline-size: 100%; display: flex; align-items: center; gap: 10px;
  border: none; background: none; color: var(--text-secondary);
  padding: 7px 6px; border-radius: 8px; cursor: pointer; text-align: start;
  font-size: var(--fs-sm);
}
.dock-item:hover { background: color-mix(in srgb, var(--primary) 7%, transparent); color: var(--primary); }
.dock-icon { flex: none; inline-size: 18px; display: inline-flex; justify-content: center; }
.dock-label { flex: 1; min-inline-size: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.dock-go { font-size: var(--fs-xs); opacity: .45; }

/* 页脚：只剩身份与出口，不再承载统计 */
.home-footer {
  display: flex; align-items: center; gap: 14px; flex-wrap: wrap;
  padding-block-start: 6px; color: var(--text-tertiary); font-size: var(--fs-xs);
}
.home-footer-brand { display: inline-flex; align-items: center; gap: 6px; color: var(--text-secondary); }
.home-footer-logo {
  inline-size: 18px; block-size: 18px; border-radius: 6px;
  display: inline-flex; align-items: center; justify-content: center;
  background: var(--primary); color: var(--text-inverse);
  font-size: var(--fs-xs); font-weight: 700;
}
.home-footer-note { flex: 1; min-inline-size: 180px; }

@media (max-width: 1040px) {
  .home-grid { grid-template-columns: minmax(0, 1fr); }
  .home-aside { order: -1; }
}
@media (max-width: 640px) {
  .home-shell { padding: 22px 14px 28px; }
  .composer { flex-direction: column; align-items: stretch; }
  .kbd-hint { display: none; }
  .composer-hint { margin-inline-start: 0; }
  .home-head { flex-direction: column; }
}
</style>
