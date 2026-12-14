<script setup lang="ts">
/**
 * ZCode 式左侧栏外壳。
 *
 * 只负责「导航容器 + 底部账户」；项目树直接复用 sessionmap/ProjectSidebar，
 * 避免把项目/会话的取数逻辑再写一遍。真正的新建/切换仍由 ChatView 处理，
 * 这里只转发事件，保证 activeSessionId、项目标签与工作台状态只有一份事实源。
 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useRouter } from 'vue-router'
import { useI18n } from 'vue-i18n'
import { Button } from 'ant-design-vue'
import { PanelLeftClose, Plus, Settings } from '@lucide/vue'

import { useAuthStore } from '../../stores/auth'
import ProjectSidebar from '../../views/sessionmap/ProjectSidebar.vue'
import ThemeSwitcher from '../ThemeSwitcher.vue'

const emit = defineEmits<{
  (e: 'open-session', id: string, projectId?: string): void
  (e: 'create-session', projectId?: string): void
  (e: 'open-canvas', projectId: string): void
  (e: 'binding-changed'): void
  (e: 'close'): void
}>()

const props = withDefaults(defineProps<{ narrow?: boolean }>(), {
  narrow: false,
})

const { t } = useI18n()
const router = useRouter()
const authStore = useAuthStore()
const projectSidebar = ref<{ refresh: () => void } | null>(null)
const root = ref<HTMLElement | null>(null)

const FOCUSABLE = [
  'button:not([disabled])',
  'a[href]',
  'input:not([disabled])',
  'select:not([disabled])',
  'textarea:not([disabled])',
  '[tabindex]:not([tabindex="-1"])',
].join(',')

function focusables(): HTMLElement[] {
  const el = root.value
  if (!el) return []
  return [...el.querySelectorAll<HTMLElement>(FOCUSABLE)].filter(
    node => node.offsetParent !== null || node === document.activeElement,
  )
}

function onDocumentKeydown(e: KeyboardEvent) {
  if (!props.narrow) return
  if (e.key === 'Escape') {
    e.preventDefault()
    emit('close')
    return
  }
  if (e.key !== 'Tab') return
  const list = focusables()
  if (list.length === 0) {
    e.preventDefault()
    return
  }
  const first = list[0]
  const last = list[list.length - 1]
  const active = document.activeElement as HTMLElement | null
  if (!root.value?.contains(active)) {
    e.preventDefault()
    first.focus()
    return
  }
  if (e.shiftKey && active === first) {
    e.preventDefault()
    last.focus()
  } else if (!e.shiftKey && active === last) {
    e.preventDefault()
    first.focus()
  }
}

watch(
  () => props.narrow,
  (narrow) => {
    if (!narrow) return
    void nextTick(() => focusables()[0]?.focus())
  },
  { immediate: true },
)

onMounted(() => {
  document.addEventListener('keydown', onDocumentKeydown, true)
})
onBeforeUnmount(() => {
  document.removeEventListener('keydown', onDocumentKeydown, true)
})

const userName = computed(
  () => authStore.user?.nickname || authStore.user?.name || 'Chiron',
)
const userInitial = computed(() => userName.value.charAt(0).toUpperCase() || 'C')

function refresh() {
  void projectSidebar.value?.refresh()
}

function openSettings() {
  void router.push('/profile')
}

defineExpose({ refresh })
</script>

<template>
  <aside
    ref="root"
    class="zcode-sidebar"
    :aria-label="t('common.navigation_menu')"
  >
    <div class="zcode-sidebar__head">
      <Button
        type="text"
        block
        class="zcode-sidebar__new"
        @click="emit('create-session')"
      >
        <template #icon>
          <Plus />
        </template>
        {{ t('chat.new_conversation') }}
      </Button>
      <Button
        type="text"
        class="zcode-sidebar__collapse"
        :title="t('common.collapse_sidebar')"
        :aria-label="t('common.collapse_sidebar')"
        @click="emit('close')"
      >
        <template #icon>
          <PanelLeftClose />
        </template>
      </Button>
    </div>

    <div class="zcode-sidebar__scroll">
      <ProjectSidebar
        ref="projectSidebar"
        @open-session="(id, projectId) => emit('open-session', id, projectId)"
        @create-session="projectId => emit('create-session', projectId)"
        @open-canvas="projectId => emit('open-canvas', projectId)"
        @binding-changed="emit('binding-changed')"
      />
    </div>

    <footer class="zcode-sidebar__footer">
      <button
        type="button"
        class="zcode-sidebar__user"
        :title="userName"
        @click="openSettings"
      >
        <span class="zcode-sidebar__avatar">{{ userInitial }}</span>
        <span class="zcode-sidebar__user-name">{{ userName }}</span>
      </button>
      <div class="zcode-sidebar__footer-actions">
        <ThemeSwitcher />
        <Button
          type="text"
          size="small"
          class="zcode-sidebar__settings"
          :title="t('settings.settings')"
          :aria-label="t('settings.settings')"
          @click="openSettings"
        >
          <template #icon>
            <Settings />
          </template>
        </Button>
      </div>
    </footer>
  </aside>
</template>

<style scoped>
.zcode-sidebar {
  display: flex;
  flex-direction: column;
  flex: none;
  width: var(--zcode-sidebar-width, 264px);
  min-height: 0;
  overflow: hidden;
  background: var(--bg-sidebar);
  color: var(--text-primary);
}

.zcode-sidebar svg {
  width: 16px;
  height: 16px;
}

.zcode-sidebar__head {
  display: flex;
  align-items: center;
  gap: 4px;
  flex: none;
  height: 56px;
  padding: 12px 8px 8px;
  -webkit-app-region: drag;
}

.zcode-sidebar__head > * {
  -webkit-app-region: no-drag;
}

.zcode-sidebar__new {
  min-width: 0;
  flex: 1 1 auto;
  justify-content: flex-start;
  height: 32px;
  border-radius: 8px;
  padding-inline: 10px;
  color: var(--text-secondary);
  font-weight: var(--fw-medium);
}

.zcode-sidebar__new:hover {
  color: var(--text-primary) !important;
  background: var(--bg-surface-hover) !important;
}

.zcode-sidebar__collapse {
  flex: none;
  color: var(--text-secondary);
}

.zcode-sidebar__scroll {
  flex: 1 1 auto;
  min-height: 0;
  overflow-y: auto;
  overflow-x: hidden;
  padding: 0 0 8px;
}

.zcode-sidebar__footer {
  display: flex;
  align-items: center;
  gap: 4px;
  flex: none;
  padding: 8px 12px 12px;
  border-top: 0.5px solid var(--border-default);
}

.zcode-sidebar__user {
  display: flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
  flex: 1 1 auto;
  height: 36px;
  padding: 0 6px;
  border: 0;
  border-radius: 8px;
  background: transparent;
  color: var(--text-primary);
  cursor: pointer;
  text-align: start;
  transition: background-color var(--dur-fast) ease;
}

.zcode-sidebar__user:hover {
  background: var(--bg-surface-hover);
}

.zcode-sidebar__avatar {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex: none;
  width: 28px;
  height: 28px;
  border-radius: 999px;
  background: var(--primary);
  color: var(--text-inverse);
  font-size: var(--fs-sm);
  font-weight: var(--fw-semibold);
}

.zcode-sidebar__user-name {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: var(--fs-base);
  font-weight: var(--fw-semibold);
}

.zcode-sidebar__footer-actions {
  display: flex;
  align-items: center;
  gap: 2px;
  flex: none;
}

.zcode-sidebar__settings {
  color: var(--text-secondary);
}

@media (max-width: 1024px) {
  .zcode-sidebar {
    position: absolute;
    inset-block: 0;
    inset-inline-start: 0;
    z-index: var(--z-drawer);
    box-shadow: var(--shadow-lg);
  }
}
</style>
