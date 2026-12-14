<script setup lang="ts">
/**
 * 影子状态 chip + 弹层。
 *
 * 完整 ShadowBar 常驻会把工作台顶部推低，而多数时候用户只需要知道“影子是否脏/
 * 是否漂移”。这里保留一个 chip；点击才展开完整操作（sync/apply/discard/materialize）。
 * 状态仍由 ShadowBar 自己轮询并通过 `@status` 回传，不复制第二套轮询。
 */
import { computed, ref } from 'vue'
import { Popover } from 'ant-design-vue'
import { useI18n } from 'vue-i18n'
import ShadowBar from './ShadowBar.vue'
import type { ShadowStatus } from '../../api'

const props = defineProps<{ projectId: string }>()
const { t } = useI18n()
const status = ref<ShadowStatus | null>(null)

const label = computed(() => {
  const value = status.value
  if (!value) return t('settings.shadow_title')
  if (value.state === 'creating') return t('settings.shadow_creating_plain')
  if (value.state === 'missing') return t('settings.shadow_missing')
  if (value.state === 'dirty') {
    const n = (value.changes.added + value.changes.modified + value.changes.deleted)
    return t('settings.shadow_dirty', { n })
  }
  return t('settings.shadow_ready')
})

const tone = computed(() => {
  const value = status.value
  if (!value) return 'unknown'
  if (value.repo_drift && Object.keys(value.repo_drift).length) return 'drift'
  if (value.state === 'dirty') return 'dirty'
  if (value.state === 'missing') return 'missing'
  return 'ready'
})
</script>

<template>
  <Popover
    trigger="click"
    placement="bottomLeft"
    :overlay-style="{ width: '440px', maxWidth: '92vw' }"
  >
    <template #content>
      <ShadowBar
        :project-id="props.projectId"
        @status="status = $event"
      />
    </template>
    <button
      type="button"
      class="shadow-chip"
      :class="`is-${tone}`"
      :title="t('settings.shadow_title')"
    >
      <span class="shadow-chip-dot" aria-hidden />
      {{ label }}
    </button>
  </Popover>
</template>

<style scoped>
.shadow-chip {
  display: inline-flex; align-items: center; gap: 6px;
  border: var(--hairline-width) solid var(--border-default);
  background: var(--bg-elevated, var(--panel-bg));
  color: var(--text-secondary);
  border-radius: 999px; padding: 2px 10px;
  font-size: var(--fs-xs); cursor: pointer;
}
.shadow-chip:hover { color: var(--text-primary); border-color: var(--border-strong, var(--border-default)); }
.shadow-chip-dot { width: 6px; height: 6px; border-radius: 50%; background: var(--text-tertiary); }
.shadow-chip.is-dirty .shadow-chip-dot { background: var(--warning); }
.shadow-chip.is-drift { color: var(--warning); border-color: var(--warning-border, var(--warning)); }
.shadow-chip.is-drift .shadow-chip-dot { background: var(--warning); }
.shadow-chip.is-missing { color: var(--danger); }
.shadow-chip.is-missing .shadow-chip-dot { background: var(--danger); }
.shadow-chip.is-ready .shadow-chip-dot { background: var(--success, var(--accent)); }
</style>
