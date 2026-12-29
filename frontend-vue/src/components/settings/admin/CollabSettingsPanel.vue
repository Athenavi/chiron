<script lang="ts" setup>
import {reactive, ref, watch} from 'vue'
import {Alert, Form, FormItem, Switch} from 'ant-design-vue'
import {getSettings, saveSettings} from '@/api/admin'
import SettingsSection from './SettingsSection.vue'

const loading = ref(false)
const saving = ref(false)
const ready = ref(false)
const enabled = ref(false)
const baseline = ref(false)
const error = ref('')

const state = reactive({
  ready: false,
  dirty: false,
  saving: false,
})

function syncState(): void {
  state.ready = ready.value && !loading.value
  state.saving = saving.value
  state.dirty = enabled.value !== baseline.value
}

async function load(): Promise<void> {
  loading.value = true
  error.value = ''
  try {
    const cfg = await getSettings('collab')
    enabled.value = cfg.enabled === true
    baseline.value = enabled.value
    ready.value = true
    loading.value = false
    syncState()
  } catch (err) {
    error.value = err instanceof Error ? err.message : String(err)
    loading.value = false
  }
}

async function save(): Promise<void> {
  if (saving.value) return
  saving.value = true
  error.value = ''
  syncState()
  try {
    await saveSettings('collab', {enabled: enabled.value})
    baseline.value = enabled.value
  } catch (err) {
    error.value = err instanceof Error ? err.message : String(err)
  } finally {
    saving.value = false
    loading.value = false
    syncState()
  }
}

function discard(): void {
  enabled.value = baseline.value
  error.value = ''
  syncState()
}

watch(enabled, syncState)

load()
</script>

<template>
  <SettingsSection
      :state="{ ready: state.ready && !loading, dirty: state.dirty, saving: state.saving }"
      :title="$t('settings.collab_admin_title')"
      test-id="collab-settings"
      @discard="discard"
      @save="save"
  >
    <Alert
        v-if="error"
        :message="error"
        show-icon
        type="error"
    />
    <Form layout="vertical">
      <FormItem :label="$t('settings.collab_admin_enabled')">
        <Switch
            v-model:checked="enabled"
            :aria-label="$t('settings.collab_admin_enabled')"
            :disabled="!ready || saving"
        />
      </FormItem>
    </Form>
    <p class="collab-admin-hint">
      {{ $t('settings.collab_admin_hint') }}
    </p>
  </SettingsSection>
</template>

<style scoped>
.collab-admin-hint {
  margin: 0;
  color: var(--text-secondary);
  font-size: var(--fs-sm);
}
</style>
