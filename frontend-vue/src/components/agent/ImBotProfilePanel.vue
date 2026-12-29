<script setup lang="ts">
/**
 * Agents 页的机器人 Tab：一条 IM 连接的行为配置。
 *
 * 连接/凭据在设置页维护；这里只编辑 Profile（模型、工具、技能、插件、知识库、
 * 人格、模式/风格/语言/思考）。保存后下一回合生效，不会重启连接。
 */
import { computed, onMounted, reactive, ref } from 'vue'
import { Button, Input, InputNumber, Select, Spin, Switch, message } from 'ant-design-vue'
import { useI18n } from 'vue-i18n'
import ToolPicker from './ToolPicker.vue'
import { getIMBotProfile, listIMConnections, updateIMBotProfile, type IMConnection, type IMBotProfile } from '../../api/imBots'
import { listKnowledgeBases, listModels, listPlugins, listSkillResources } from '../../api'
import { listPersonas } from '../../api/personas'
import { serverErrorMessage } from '../../utils/apiError'

const props = defineProps<{ connection: IMConnection }>()
const emit = defineEmits<{ (e: 'saved', connection: IMConnection): void }>()
const { t } = useI18n()

const loading = ref(true)
const saving = ref(false)
const profile = ref<IMBotProfile | null>(null)
const toolsText = ref('[]')
const projectName = ref('')
const baseline = ref('')
const form = reactive({
  name: '', description: '', system_prompt: '', model_ref: '', provider: '',
  mode: 'normal', output_style: 'default', language: 'auto', reasoning_language: 'auto',
  effort: '', tools_mode: 'yolo', temperature: 0.6, max_turns: 40, timeout_seconds: 900,
  persona_id: '', kb_ids: [] as string[], skills: [] as string[], plugins: [] as string[],
  tools_locked: false, skills_locked: false, plugins_locked: false,
})
const modelOptions = ref<{ value: string; label: string }[]>([])
const kbOptions = ref<{ value: string; label: string }[]>([])
const skillOptions = ref<{ value: string; label: string }[]>([])
const pluginOptions = ref<{ value: string; label: string }[]>([])
const personaOptions = ref<{ value: string; label: string }[]>([])

const modeOptions = computed(() => [
  { value: 'normal', label: t('common.normal') },
  { value: 'code', label: t('common.code_mode') },
])
const styleOptions = computed(() => [
  { value: 'default', label: t('chat.style_default') },
  { value: 'concise', label: t('chat.style_concise') },
  { value: 'detailed', label: t('chat.style_detailed') },
  { value: 'teaching', label: t('chat.style_teaching') },
  { value: 'code', label: t('chat.style_code') },
])
const languageOptions = computed(() => [
  { value: 'auto', label: t('chat.lang_auto') },
  { value: 'zh-CN', label: t('chat.lang_zh') },
  { value: 'en-US', label: t('chat.lang_en') },
  { value: 'ar', label: t('chat.lang_ar') },
])
const thinkLanguageOptions = computed(() => [
  { value: 'auto', label: t('chat.think_lang_auto') },
  { value: 'zh-CN', label: t('chat.think_lang_zh') },
  { value: 'en-US', label: t('chat.think_lang_en') },
  { value: 'ar', label: t('chat.think_lang_ar') },
])
const effortOptions = computed(() => [
  { value: '', label: t('common.off') },
  { value: 'low', label: t('common.low') },
  { value: 'high', label: t('common.high') },
  { value: 'max', label: t('common.highest') },
])
const toolsModeOptions = computed(() => [
  { value: 'ask', label: t('agent.im_profile_tools_ask') },
  { value: 'auto', label: t('agent.im_profile_tools_auto') },
  { value: 'yolo', label: t('agent.im_profile_tools_yolo') },
])

const snapshot = computed(() => JSON.stringify({ ...form, toolsText: toolsText.value }))
const isDirty = computed(() => baseline.value !== '' && snapshot.value !== baseline.value)

function fill(p: IMBotProfile) {
  profile.value = p
  Object.assign(form, {
    name: p.name, description: p.description, system_prompt: p.system_prompt,
    model_ref: p.provider && p.model ? `${p.provider}/${p.model}` : p.model,
    provider: p.provider, mode: p.mode, output_style: p.output_style,
    language: p.language, reasoning_language: p.reasoning_language,
    effort: p.effort, tools_mode: p.tools_mode, temperature: p.temperature || 0.6,
    max_turns: p.max_turns || 40, timeout_seconds: p.timeout_seconds || 900,
    persona_id: p.persona_id, kb_ids: [...p.kb_ids], skills: [...p.skills], plugins: [...p.plugins],
    tools_locked: p.tools_locked, skills_locked: p.skills_locked, plugins_locked: p.plugins_locked,
  })
  toolsText.value = JSON.stringify(p.tools ?? [], null, 2)
  baseline.value = snapshot.value
}

async function load() {
  loading.value = true
  try {
    const [res, models, kbs, skills, plugins, personas, conns] = await Promise.all([
      getIMBotProfile(props.connection.id),
      listModels(), listKnowledgeBases(), listSkillResources(), listPlugins(), listPersonas(),
      listIMConnections(),
    ])
    fill(res.profile)
    modelOptions.value = models.map(m => ({ value: `${m.provider}/${m.name}`, label: m.display_name || m.name }))
    kbOptions.value = kbs.map(b => ({ value: b.id, label: b.name }))
    skillOptions.value = skills.map(s => ({ value: s.name, label: s.name }))
    pluginOptions.value = plugins.map(p => ({ value: p.name, label: p.name }))
    personaOptions.value = personas.map(p => ({ value: p.id, label: p.name }))
    projectName.value = conns.find(c => c.id === props.connection.id)?.config.project_id || ''
  } catch (e) {
    message.error(serverErrorMessage(e, t('agent.im_profile_load_failed')))
  } finally {
    loading.value = false
  }
}

async function save() {
  if (saving.value || !profile.value) return
  let tools: unknown[] = []
  try {
    const parsed = JSON.parse(toolsText.value || '[]')
    if (!Array.isArray(parsed)) throw new Error('not array')
    tools = parsed
  } catch {
    message.warning(t('agent.im_profile_tools_invalid'))
    return
  }
  if (form.tools_locked && tools.length === 0) {
    message.warning(t('agent.im_profile_locked_empty'))
    return
  }
  const [provider, model] = form.model_ref ? form.model_ref.split('/', 2) : ['', '']
  saving.value = true
  try {
    const res = await updateIMBotProfile(props.connection.id, {
      ...profile.value,
      name: form.name.trim(), description: form.description, system_prompt: form.system_prompt,
      tools, skills: form.skills, plugins: form.plugins, kb_ids: form.kb_ids,
      model, provider, temperature: form.temperature, mode: form.mode,
      output_style: form.output_style, language: form.language,
      reasoning_language: form.reasoning_language, effort: form.effort,
      tools_mode: form.tools_mode, persona_id: form.persona_id,
      max_turns: form.max_turns, timeout_seconds: form.timeout_seconds,
      tools_locked: form.tools_locked, skills_locked: form.skills_locked,
      plugins_locked: form.plugins_locked,
    })
    fill(res.profile)
    emit('saved', res.connection)
    message.success(t('agent.im_profile_saved'))
  } catch (e) {
    message.error(serverErrorMessage(e, t('agent.im_profile_save_failed')))
  } finally {
    saving.value = false
  }
}

function reset() {
  if (profile.value) fill(profile.value)
}

onMounted(() => { void load() })
</script>

<template>
  <Spin :spinning="loading">
    <div class="bp">
      <div class="bp-head">
        <div>
          <div class="bp-title">{{ connection.label }}</div>
          <div class="bp-sub">
            {{ connection.owner_bound ? $t('agent.im_profile_bound_owner') : $t('agent.im_profile_unbound') }}
            <span v-if="projectName"> · {{ projectName }}</span>
          </div>
        </div>
        <div class="bp-actions">
          <span class="bp-dirty" :class="{ on: isDirty }">{{ isDirty ? $t('common.unsaved') : $t('agent.all_changes_saved') }}</span>
          <Button :disabled="!isDirty" @click="reset">{{ $t('common.cancel') }}</Button>
          <Button type="primary" :loading="saving" :disabled="!isDirty" @click="save">{{ $t('common.save') }}</Button>
        </div>
      </div>

      <section class="bp-section">
        <h3>{{ $t('agent.im_profile_basic') }}</h3>
        <div class="bp-grid">
          <label class="bp-field"><span>{{ $t('settings.im_bots_label') }}</span><Input v-model:value="form.name" /></label>
          <label class="bp-field"><span>{{ $t('common.description') }}</span><Input v-model:value="form.description" /></label>
        </div>
        <label class="bp-field"><span>{{ $t('agent.im_profile_system_prompt') }}</span><Input.TextArea v-model:value="form.system_prompt" :rows="4" /></label>
        <label class="bp-field"><span>{{ $t('agent.im_profile_persona') }}</span>
          <Select v-model:value="form.persona_id" allow-clear :options="personaOptions" :placeholder="$t('agent.im_profile_persona_default')" />
        </label>
      </section>

      <section class="bp-section">
        <h3>{{ $t('agent.im_profile_chat') }}</h3>
        <div class="bp-grid">
          <label class="bp-field"><span>{{ $t('settings.im_bots_model') }}</span>
            <Select v-model:value="form.model_ref" allow-clear show-search :options="modelOptions" />
          </label>
          <label class="bp-field"><span>{{ $t('agent.im_profile_mode') }}</span><Select v-model:value="form.mode" :options="modeOptions" /></label>
          <label class="bp-field"><span>{{ $t('chat.output_style') }}</span><Select v-model:value="form.output_style" :options="styleOptions" /></label>
          <label class="bp-field"><span>{{ $t('chat.language_preference') }}</span><Select v-model:value="form.language" :options="languageOptions" /></label>
          <label class="bp-field"><span>{{ $t('chat.reasoning_language') }}</span><Select v-model:value="form.reasoning_language" :options="thinkLanguageOptions" /></label>
          <label class="bp-field"><span>{{ $t('agent.im_profile_effort') }}</span><Select v-model:value="form.effort" :options="effortOptions" /></label>
          <label class="bp-field"><span>{{ $t('agent.im_profile_temperature') }}</span><InputNumber v-model:value="form.temperature" :min="0" :max="2" :step="0.1" /></label>
          <label class="bp-field"><span>{{ $t('agent.im_profile_max_turns') }}</span><InputNumber v-model:value="form.max_turns" :min="1" :max="200" /></label>
          <label class="bp-field"><span>{{ $t('agent.im_profile_timeout') }}</span><InputNumber v-model:value="form.timeout_seconds" :min="10" :max="3600" /></label>
          <label class="bp-field"><span>{{ $t('agent.im_profile_tools_mode') }}</span><Select v-model:value="form.tools_mode" :options="toolsModeOptions" /></label>
        </div>
        <p class="bp-hint">{{ $t('agent.im_profile_tools_mode_hint') }}</p>
      </section>

      <section class="bp-section">
        <h3>{{ $t('agent.im_profile_capabilities') }}</h3>
        <div class="bp-cap">
          <div class="bp-cap-head"><span>{{ $t('agent.im_profile_tools') }}</span>
            <Switch v-model:checked="form.tools_locked" :checked-children="$t('agent.im_profile_only_selected')"
                    :un-checked-children="$t('agent.im_profile_tools_all')"/>
          </div>
          <ToolPicker v-model="toolsText" />
          <p class="bp-hint">{{ $t('agent.im_profile_tools_scope_hint') }}</p>
        </div>
        <div class="bp-cap">
          <div class="bp-cap-head"><span>{{ $t('agent.skill') }}</span>
            <Switch v-model:checked="form.skills_locked" :checked-children="$t('agent.im_profile_only_selected')" :un-checked-children="$t('agent.im_profile_all')" />
          </div>
          <Select v-model:value="form.skills" mode="multiple" :options="skillOptions" :disabled="!form.skills_locked" allow-clear show-search />
        </div>
        <div class="bp-cap">
          <div class="bp-cap-head"><span>{{ $t('common.plugin') }}</span>
            <Switch v-model:checked="form.plugins_locked" :checked-children="$t('agent.im_profile_only_selected')" :un-checked-children="$t('agent.im_profile_all')" />
          </div>
          <Select v-model:value="form.plugins" mode="multiple" :options="pluginOptions" :disabled="!form.plugins_locked" allow-clear show-search />
        </div>
        <label class="bp-field"><span>{{ $t('agent.im_profile_kbs') }}</span>
          <Select v-model:value="form.kb_ids" mode="multiple" :options="kbOptions" allow-clear show-search option-filter-prop="label" />
        </label>
      </section>
    </div>
  </Spin>
</template>

<style scoped>
.bp { display: flex; flex-direction: column; gap: var(--space-4); padding: var(--space-4); }
.bp-head { display: flex; justify-content: space-between; align-items: flex-start; gap: var(--space-4); flex-wrap: wrap; }
.bp-title { font-size: var(--fs-lg); font-weight: var(--fw-semibold); color: var(--text-primary); }
.bp-sub { margin-top: 4px; font-size: var(--fs-xs); color: var(--text-secondary); }
.bp-actions { display: flex; align-items: center; gap: var(--space-2); }
.bp-dirty { font-size: var(--fs-xs); color: var(--text-tertiary); }
.bp-dirty.on { color: var(--warning); }
.bp-section { padding: var(--space-4); border: var(--hairline-width) solid var(--border-card, var(--border)); border-radius: var(--sig-radius-card); background: var(--bg-card); }
.bp-section h3 { margin: 0 0 var(--space-3); font-size: var(--fs-sm); font-weight: var(--fw-semibold); color: var(--text-primary); }
.bp-grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(240px, 1fr)); gap: var(--space-3); }
.bp-field { display: flex; flex-direction: column; gap: 6px; margin-bottom: var(--space-3); font-size: var(--fs-xs); color: var(--text-secondary); }
.bp-cap { display: flex; flex-direction: column; gap: var(--space-2); margin-bottom: var(--space-4); }
.bp-cap-head { display: flex; align-items: center; justify-content: space-between; gap: var(--space-2); font-size: var(--fs-sm); color: var(--text-primary); }
.bp-hint { margin: var(--space-2) 0 0; font-size: var(--fs-xs); color: var(--text-tertiary); line-height: 1.6; }
</style>
