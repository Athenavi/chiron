<script lang="ts" setup>
/**
 * 启动中心 / 降级模式页（`/startup`）。
 *
 * 网关在核心依赖（PostgreSQL）不可用但仍在监听时（最小降级服务，见
 * `internal/api/degraded_handler.go`），业务接口全部 503；本页是用户唯一能打开的操作面：
 *   - 依赖状态与失败原因（`GET /healthz`）；
 *   - 「重试启动」（桌面端调用 `desktop:restart-local-backend`）与「重新检测」；
 *   - 组件管理（降级期间 `/v1/admin/components*` 仅对 loopback 开放，无需登录态）。
 *
 * 恢复后（`/healthz` 不再是 degraded）自动回到首页。
 */
import {computed, onBeforeUnmount, onMounted, ref} from 'vue'
import {useRouter} from 'vue-router'
import {useI18n} from 'vue-i18n'
import {Button, Tag} from 'ant-design-vue'
import {probeDegradedInfo, type DegradedInfo} from '../api/startup'
import {useDeviceStore} from '../stores/device'
import ComponentsPanel from '../components/settings/ComponentsPanel.vue'

const {t} = useI18n()
const router = useRouter()
const device = useDeviceStore()

const info = ref<DegradedInfo | null>(null)
const checking = ref(false)
const retrying = ref(false)
const retryError = ref('')
const recovered = ref(false)
let pollTimer: ReturnType<typeof setInterval> | null = null
let homeTimer: ReturnType<typeof setTimeout> | null = null

const canRetry = computed(() => Boolean(device.isDesktop && typeof device.restartLocalBackend === 'function'))
const postgresState = computed(() => info.value?.postgres || 'unknown')
const redisState = computed(() => info.value?.redis || 'unknown')
const postgresReason = computed(() => info.value?.reasons?.postgres || '')
const redisReason = computed(() => info.value?.reasons?.redis || '')

function stateLabel(state?: string): string {
  switch (state) {
    case 'up':
      return t('settings.startup_state_up')
    case 'down':
      return t('settings.startup_state_down')
    default:
      return t('settings.startup_state_unknown')
  }
}

function stateColor(state?: string): string {
  if (state === 'down') return 'red'
  if (state === 'up') return 'green'
  return 'default'
}

async function refresh(silent = false): Promise<void> {
  if (!silent) checking.value = true
  try {
    const probed = await probeDegradedInfo()
    if (!probed) {
      recovered.value = true
      info.value = null
      if (homeTimer) clearTimeout(homeTimer)
      homeTimer = setTimeout(() => {
        void router.replace('/')
      }, 800)
      return
    }
    recovered.value = false
    info.value = probed
  } finally {
    if (!silent) checking.value = false
  }
}

async function retryStartup(): Promise<void> {
  if (retrying.value || !canRetry.value) return
  retrying.value = true
  retryError.value = ''
  try {
    const result = await device.restartLocalBackend?.()
    if (!result || !result.ok) {
      retryError.value = t('settings.startup_retry_failed', {
        message: result?.message || result?.reason || 'unknown',
      })
      return
    }
    await refresh(true)
  } catch (err) {
    retryError.value = t('settings.startup_retry_failed', {
      message: (err as Error)?.message || String(err),
    })
  } finally {
    retrying.value = false
  }
}

onMounted(() => {
  void refresh()
  pollTimer = setInterval(() => {
    if (document.visibilityState === 'visible' && !checking.value) void refresh(true)
  }, 10000)
})

onBeforeUnmount(() => {
  if (pollTimer) {
    clearInterval(pollTimer)
    pollTimer = null
  }
  if (homeTimer) {
    clearTimeout(homeTimer)
    homeTimer = null
  }
})
</script>

<template>
  <div class="startup-page" data-testid="startup-center">
    <section class="startup-card">
      <div class="startup-head">
        <h1 class="startup-title">{{ $t('settings.startup_title') }}</h1>
        <Tag v-if="!recovered" color="orange">{{ $t('settings.startup_status_degraded') }}</Tag>
      </div>
      <p class="startup-hint">{{ $t('settings.startup_subtitle') }}</p>
      <p v-if="recovered" class="startup-hint">{{ $t('settings.startup_recovered') }}</p>
      <div v-else class="startup-deps">
        <div class="startup-dep">
          <span class="startup-dep-name">{{ $t('settings.startup_dependency_postgres') }}</span>
          <Tag :color="stateColor(postgresState)">{{ stateLabel(postgresState) }}</Tag>
          <span v-if="postgresReason" class="startup-dep-reason">{{ postgresReason }}</span>
        </div>
        <div class="startup-dep">
          <span class="startup-dep-name">{{ $t('settings.startup_dependency_redis') }}</span>
          <Tag :color="stateColor(redisState)">{{ stateLabel(redisState) }}</Tag>
          <span v-if="redisReason" class="startup-dep-reason">{{ redisReason }}</span>
        </div>
      </div>
      <div class="startup-actions">
        <Button v-if="canRetry" :loading="retrying" type="primary" @click="retryStartup">
          {{ $t('settings.startup_retry') }}
        </Button>
        <Button :loading="checking" @click="refresh()">{{ $t('settings.startup_recheck') }}</Button>
      </div>
      <p v-if="retryError" class="startup-error">{{ retryError }}</p>
      <p v-if="!canRetry" class="startup-hint">{{ $t('settings.startup_web_hint') }}</p>
    </section>

    <section class="startup-components">
      <h2 class="startup-section-title">{{ $t('settings.startup_components') }}</h2>
      <ComponentsPanel force-manage/>
    </section>
  </div>
</template>

<style scoped>
.startup-page {
  max-width: 960px;
  margin-inline: auto;
  padding: var(--space-4);
  display: flex;
  flex-direction: column;
  gap: var(--space-4);
  color: var(--text-primary);
}

.startup-card {
  display: flex;
  flex-direction: column;
  gap: var(--space-3);
  padding: var(--space-4);
  border: var(--hairline-width) solid var(--border-card, var(--border));
  border-radius: 12px;
}

.startup-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-2);
  flex-wrap: wrap;
}

.startup-title {
  margin: 0;
  font-size: var(--fs-base);
  font-weight: var(--fw-semibold);
  color: var(--text-primary);
}

.startup-hint {
  margin: 0;
  font-size: var(--fs-sm);
  color: var(--text-secondary);
  line-height: 1.6;
}

.startup-deps {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}

.startup-dep {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-wrap: wrap;
}

.startup-dep-name {
  min-width: 160px;
  font-size: var(--fs-sm);
  color: var(--text-secondary);
}

.startup-dep-reason {
  font-size: var(--fs-sm);
  color: var(--text-tertiary);
  word-break: break-word;
}

.startup-actions {
  display: flex;
  gap: var(--space-2);
  flex-wrap: wrap;
}

.startup-error {
  margin: 0;
  font-size: var(--fs-sm);
  color: var(--text-primary);
  word-break: break-word;
}

.startup-components {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}

.startup-section-title {
  margin: 0;
  font-size: var(--fs-base);
  font-weight: var(--fw-semibold);
  color: var(--text-primary);
}
</style>
