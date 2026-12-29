<script setup lang="ts">
/**
 * 用户设置面板：通用 / 账户 / 数据 / 协议四个标签页，外加仅在桌面壳出现的
 * 「运行模式」设备级页签。
 *
 * 账户页只展示**系统账户**：本地模式下它就是这个应用的用户身份。云端那套
 * 「基本资料 / 三方账号绑定 / 手机号 / 设置密码」已整体移除 —— 桌面端没有
 * 云端凭据可改，留着就是一堆点了必然失败的表单。
 *
 * 页面（/profile）与头像弹窗共用本组件 —— 两套入口一套实现，避免各自漂移。
 * 组件本身不含容器（无 header、无尺寸），由调用方决定是页面还是弹窗。
 */
import { ref, onMounted } from 'vue'
import { Button, message, Tag, Slider } from 'ant-design-vue'
import EmptyState from '../common/EmptyState.vue'
import RunModePanel from './RunModePanel.vue'
import IsolationPanel from './IsolationPanel.vue'
import TwoFactorPanel from './TwoFactorPanel.vue'
import VersionPanel from './VersionPanel.vue'
import ComponentsPanel from './ComponentsPanel.vue'
import ShortcutSettingsPanel from './ShortcutSettingsPanel.vue'
import GitCredentialsPanel from './GitCredentialsPanel.vue'
import ImBotsPanel from './ImBotsPanel.vue'
import LanguageSwitcher from '../common/LanguageSwitcher.vue'
// 设置面板顶部的系统自检（P1-9）：与首页抽屉、欢迎引导共用同一组件与单例数据源
import SelfCheckPanel from '../health/SelfCheckPanel.vue'
import { useAuthStore } from '../../stores/auth'
import { useThemeStore } from '../../stores/theme'
import { useDeviceStore } from '../../stores/device'
import { api } from '../../api'
import { useSpeech } from '../../composables/useSpeech'
import { ACCENT_PRESETS, DEFAULT_ACCENT } from '../../utils/accentPresets'
import { serverErrorMessage } from '../../utils/apiError'

import { useI18n } from 'vue-i18n'
const { t } = useI18n()
const props = withDefaults(defineProps<{ initialTab?: string }>(), { initialTab: 'general' })

const authStore = useAuthStore()
const themeStore = useThemeStore()
// 运行模式只在桌面壳里可切（Web 构建是纯云模式），据此决定是否展示该标签页
const deviceStore = useDeviceStore()

const activeTab = ref(props.initialTab)

// ── 朗读音色 ──
// 走浏览器原生 speechSynthesis（见 composables/useSpeech.ts）；偏好写回后端
// users.settings.tts，以便换设备后仍是同一套设置。音色本体来自本机系统，
// 换机器后同名音色可能不存在，此时 useSpeech 会回退到系统默认。

const { supported: ttsSupported, voicesByLang, speak, stop, speaking } = useSpeech()

const speech = ref({ voiceURI: '', rate: 1, pitch: 1 })
const speechSaving = ref(false)

function loadSpeechPrefs() {
  const saved = authStore.user?.settings?.tts as
    | { voiceURI?: unknown; rate?: unknown; pitch?: unknown }
    | undefined
  if (!saved) return
  speech.value = {
    voiceURI: typeof saved.voiceURI === 'string' ? saved.voiceURI : '',
    rate: typeof saved.rate === 'number' ? saved.rate : 1,
    pitch: typeof saved.pitch === 'number' ? saved.pitch : 1,
  }
}

async function saveSpeechPrefs() {
  speechSaving.value = true
  try {
    await api.put('/v1/auth/profile', { settings: { tts: speech.value } })
    message.success(t('settings.read_aloud_settings_saved'))
    await authStore.fetchProfile()
  } catch (e) {
    message.error(serverErrorMessage(e, t('errors.save_failed')))
  } finally {
    speechSaving.value = false
  }
}

function previewSpeech() {
  if (!speak(t('common.this_is_a_text_to_speech_preview'), speech.value)) {
    message.warning(t('common.please_select_a_voice_first_or_the_current_browser_does_not_support_read_aloud'))
  }
}

// ── 生命周期 ──

onMounted(async () => {
  loadSpeechPrefs()
  // 系统账户：本地模式下它就是"应用用户"，账户页要显示（Web 端为空，整块隐藏）
  void deviceStore.ensureReady()
})
</script>

<template>
  <!-- 系统自检（P1-9）：设置的最上面一行 —— 改任何配置之前先看"现在哪些没生效"。
       非 admin 在组件内部整体隐藏（且不发请求），所以这里只做角色闸门，
       避免为一个必然 403 的面板付出挂载成本。 -->
  <SelfCheckPanel
    v-if="authStore.isPlatformOwner"
    class="settings-selfcheck"
    data-testid="settings-selfcheck"
  />

  <a-tabs v-model:active-key="activeTab">
    <!-- ── 通用设置 ── -->
    <a-tab-pane
      key="general"
      :tab="$t('settings.general_settings')"
    >
      <div class="setting-block">
        <div class="setting-title">
          {{ $t('settings.appearance_and_theme') }}
        </div>
        <div class="appearance-row">
          <div class="appearance-label">
            {{ $t('common.light_dark_mode') }}
          </div>
          <a-radio-group
            :value="themeStore.preference"
            @change="() => themeStore.toggleTheme()"
          >
            <a-radio-button :value="'dark'">
              {{ $t('common.dark') }}
            </a-radio-button>
            <a-radio-button :value="'light'">
              {{ $t('common.light') }}
            </a-radio-button>
          </a-radio-group>
        </div>
        <div class="appearance-row">
          <div class="appearance-label">
            {{ $t('common.accent_color') }}
          </div>
          <div class="accent-picker">
            <button
              v-for="c in ACCENT_PRESETS"
              :key="c"
              type="button"
              class="accent-swatch"
              :class="{ active: themeStore.accent === c }"
              :style="{ backgroundColor: c }"
              :title="c"
              @click="themeStore.setAccent(c)"
            />
            <label
              class="accent-custom"
              :style="{ backgroundColor: themeStore.accent || DEFAULT_ACCENT }"
              :title="$t('common.custom_color')"
            >
              <input
                type="color"
                :value="themeStore.accent"
                @input="(e: any) => themeStore.setAccent(e.target.value)"
              >
            </label>
          </div>
        </div>
        <div class="appearance-row">
          <div class="appearance-label">
            {{ $t('common.language') }}
          </div>
          <LanguageSwitcher />
        </div>
      </div>

      <div class="setting-block">
        <div class="setting-title">
          {{ $t('common.read_aloud') }}
          <span class="setting-hint">{{ $t('common.use_system_voice_no_network_needed') }}</span>
        </div>
        <EmptyState
          v-if="!ttsSupported"
          :description="$t('common.current_browser_does_not_support_speech_synthesis')"
        />
        <template v-else>
          <div class="appearance-row">
            <div class="appearance-label">
              {{ $t('common.voice') }}
            </div>
            <a-select
              v-model:value="speech.voiceURI"
              style="min-width: 240px; flex: 1"
              show-search
              option-filter-prop="label"
              :placeholder="$t('common.system_default')"
              allow-clear
            >
              <a-select-opt-group
                v-for="[lang, list] in voicesByLang"
                :key="lang"
                :label="lang"
              >
                <a-select-option
                  v-for="v in list"
                  :key="v.voiceURI"
                  :value="v.voiceURI"
                  :label="v.localService ? v.name : $t('common.name_online', { name: v.name })"
                >
                  {{ v.name }}<span v-if="!v.localService">{{ $t('common.online') }}</span>
                </a-select-option>
              </a-select-opt-group>
            </a-select>
          </div>
          <div class="appearance-row">
            <div class="appearance-label">
              {{ $t('common.speed') }}
            </div>
            <Slider
              v-model:value="speech.rate"
              :min="0.5"
              :max="2"
              :step="0.1"
              style="flex: 1; min-width: 200px"
            />
            <span class="setting-hint">{{ speech.rate.toFixed(1) }}x</span>
          </div>
          <div class="appearance-row">
            <div class="appearance-label">
              {{ $t('common.pitch') }}
            </div>
            <Slider
              v-model:value="speech.pitch"
              :min="0"
              :max="2"
              :step="0.1"
              style="flex: 1; min-width: 200px"
            />
            <span class="setting-hint">{{ speech.pitch.toFixed(1) }}</span>
          </div>
          <div class="appearance-row">
            <Button
              :disabled="speaking"
              @click="previewSpeech"
            >
              {{ $t('common.preview_voice') }}
            </Button>
            <Button
              v-if="speaking"
              danger
              @click="stop"
            >
              {{ $t('common.stop') }}
            </Button>
            <Button
              type="primary"
              :loading="speechSaving"
              @click="saveSpeechPrefs"
            >
              {{ $t('settings.save_settings') }}
            </Button>
          </div>
        </template>
      </div>

      <div class="setting-block">
        <div class="setting-title">
          {{ $t('common.language') }}
          <span class="setting-hint">{{ $t('common.coming_soon') }}</span>
        </div>
        <EmptyState :description="$t('common.the_multilingual_ui_is_in_development_currently_simplified_chinese_only')" />
      </div>
    </a-tab-pane>

    <!-- ── 快捷键 ── -->
    <a-tab-pane
      key="shortcuts"
      :tab="$t('settings.shortcuts_title')"
    >
      <ShortcutSettingsPanel />
    </a-tab-pane>

    <!-- ── 账户设置 ── -->
    <a-tab-pane
      key="account"
      :tab="$t('auth.account_settings')"
    >
      <div v-if="deviceStore.osAccount" class="setting-block">
        <div class="setting-title">
          {{ $t('settings.os_account') }}
        </div>
        <div class="os-account">
          <Tag color="blue">{{ deviceStore.osAccount }}</Tag>
          <p class="os-account-hint">
            {{ $t('settings.os_account_hint') }}
          </p>
        </div>
      </div>
    </a-tab-pane>

    <!-- ── 服务协议 ── -->
    <a-tab-pane
      key="legal"
      :tab="$t('common.terms_of_service')"
    >
      <div class="setting-block">
        <div class="setting-title">
          {{ $t('admin.user_agreement') }}
        </div>
        <div class="legal-body">
          <p>{{ $t('common.welcome_to_chiron_before_using_this_service_please_read_and_agree_to_the_following_terms') }}</p>
          <p><strong>{{ $t('common.1_service_scope') }}</strong>{{ $t('workflow.this_service_provides_llm_based_conversation_knowledge_base_and_workflow_orchestration_service_may_be_interrupted_for_maintenance_upgrades_or_force_majeure') }}</p>
          <p><strong>{{ $t('auth.2_account_responsibility') }}</strong>{{ $t('auth.you_must_safeguard_your_account_credentials_and_are_responsible_for_all_activity_under_your_account_unauthorized_use_must_be_reported_to_us_immediately') }}</p>
          <p><strong>{{ $t('common.3_usage_rules') }}</strong>{{ $t('admin.do_not_use_this_service_to_generate_or_spread_illegal_content_or_to_attack_scrape_or_reverse_engineer_in_ways_that_harm_the_service_or_other_users') }}</p>
          <p><strong>{{ $t('common.4_content_ownership') }}</strong>{{ $t('common.your_input_belongs_to_you_using_generated_content_must_comply_with_applicable_law_you_are_responsible_for_content_you_publish') }}</p>
          <p><strong>{{ $t('common.5_changes_termination') }}</strong>{{ $t('settings.we_may_adjust_or_terminate_some_features_major_changes_will_be_announced_in_advance') }}</p>
        </div>
      </div>
      <div class="setting-block">
        <div class="setting-title">
          {{ $t('admin.privacy_policy') }}
        </div>
        <div class="legal-body">
          <p><strong>{{ $t('common.1_data_collected') }}</strong>{{ $t('auth.we_collect_account_info_email_username_the_conversations_and_knowledge_base_content_you_submit_and_necessary_access_logs') }}</p>
          <p><strong>{{ $t('common.2_purpose') }}</strong>{{ $t('common.used_to_provide_the_service_ensure_security_and_improve_the_product_not_used_for_unrelated_purposes') }}</p>
          <p><strong>{{ $t('common.3_storage_protection') }}</strong>{{ $t('common.data_is_stored_on_your_deployed_instance_we_apply_access_control_and_transport_encryption_measures') }}</p>
          <p><strong>{{ $t('common.4_third_party_sharing') }}</strong>{{ $t('errors.except_as_required_by_law_or_explicitly_authorized_by_you_we_do_not_share_your_personal_data_with_third_parties') }}</p>
          <p><strong>{{ $t('common.5_your_rights') }}</strong>{{ $t('auth.you_can_export_or_delete_history_sessions_in_data_management_and_unbind_third_party_accounts_or_phone_numbers_in_account_settings') }}</p>
          <p><strong>{{ $t('common.6_contact') }}</strong>{{ $t('admin.if_you_have_questions_about_this_policy_contact_us_via_the_channel_provided_by_the_deployer') }}</p>
        </div>
      </div>
    </a-tab-pane>

    <!-- ── Git 凭据（N8）：用户级，不是管理员页；密钥写入即单向 ── -->
    <a-tab-pane
      key="credentials"
      :tab="$t('settings.git_credentials_title')"
    >
      <GitCredentialsPanel />
    </a-tab-pane>

    <!-- ── IM 机器人（N15）：个人连接；凭据写入即单向 ── -->
    <a-tab-pane
      key="im-bots"
      :tab="$t('settings.im_bots_title')"
    >
      <ImBotsPanel />
    </a-tab-pane>

    <!-- ── 运行模式：云端已废除，只剩本地；面板内提供「清空本机数据」 ── -->
    <a-tab-pane
      v-if="deviceStore.isDesktop"
      key="mode"
      :tab="$t('settings.run_mode')"
    >
      <RunModePanel />
    </a-tab-pane>

    <!-- ── 工作区隔离：无/影子 + 网络/凭证属性。桌面端才有本机执行环境，Web 端不显示 ── -->
    <a-tab-pane
      v-if="deviceStore.isDesktop"
      key="isolation"
      :tab="$t('settings.workspace_mode_title')"
    >
      <IsolationPanel />
    </a-tab-pane>

    <!-- ── 两步验证（可选）：解锁时的第二因素。仅桌面端 —— Web 端没有"本机解锁"这回事 ── -->
    <a-tab-pane
      v-if="deviceStore.isDesktop"
      key="two-factor"
      :tab="$t('settings.two_factor_title')"
    >
      <TwoFactorPanel />
    </a-tab-pane>

    <!-- ── 组件管理（仅管理员）：启停/安装/卸载可选组件，查看并发原因与自愈信息 ── -->
    <a-tab-pane
        v-if="authStore.isAdmin"
        key="components"
        :tab="$t('settings.components_tab')"
    >
      <ComponentsPanel/>
    </a-tab-pane>

    <!-- ── 版本：当前版本 + 在线升级（桌面端；Web 端说明不支持） ── -->
    <a-tab-pane
      key="version"
      :tab="$t('settings.version_tab')"
    >
      <VersionPanel />
    </a-tab-pane>
  </a-tabs>
</template>

<style scoped>
/* 顶部自检面板与第一个页签之间留一档间距（面板是独立卡片，不该贴住 Tabs 头部） */
.settings-selfcheck { margin-bottom: var(--space-4); }
/* 每个设置主题块之间用分隔线隔开，块内标题统一 */
.setting-block { padding: 4px 0 20px; }
.setting-block + .setting-block { border-top: var(--hairline-width) solid var(--border-card, var(--border)); padding-top: 20px; }
.os-account {
  display: flex;
  flex-direction: column;
  gap: 8px;
  align-items: flex-start;
}

.os-account-hint {
  margin: 0;
  color: var(--text-secondary);
  font-size: var(--fs-sm);
  line-height: 1.6;
}

.setting-title {
  display: flex; align-items: center; gap: 8px; flex-wrap: wrap;
  font-size: var(--fs-base); font-weight: var(--fw-semibold); margin-bottom: 12px;
}
.setting-hint { font-size: var(--fs-sm); font-weight: var(--fw-regular); color: var(--text-tertiary); }

.setting-form { max-width: 360px; }

.appearance-row { display: flex; align-items: center; gap: 16px; padding: 6px 0; flex-wrap: wrap; }
.appearance-label { font-size: var(--fs-sm); color: var(--text-secondary); min-width: 72px; }
.accent-picker { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }
.accent-swatch {
  width: 26px; height: 26px; border-radius: 50%; box-shadow: inset 0 0 0 2px transparent;
  cursor: pointer; padding: 0; transition: transform var(--dur-fast) ease, box-shadow var(--dur-fast) ease;
}
.accent-swatch:hover { transform: scale(1.12); }
.accent-swatch.active { box-shadow: inset 0 0 0 2px var(--text-primary); }
.accent-custom {
  position: relative; width: 30px; height: 30px; border-radius: 50%; overflow: hidden;
  border: 2px solid var(--border); display: inline-flex; align-items: center; justify-content: center;
}
.accent-custom input { position: absolute; inset: -6px; width: 42px; height: 42px; opacity: 0; cursor: pointer; }

.bind-section { margin-top: 16px; }
.bind-title { font-size: var(--fs-sm); color: var(--text-tertiary); margin-bottom: 8px; }
.bind-buttons { display: flex; flex-wrap: wrap; gap: 8px; }

.legal-body { font-size: var(--fs-sm); line-height: 1.7; color: var(--text-secondary); }
.legal-body p { margin: 0 0 10px; }

/* 窄屏：表单占满宽度 */
@media (max-width: 576px) {
  .setting-form { max-width: 100%; }
}

@media (prefers-reduced-motion: reduce) {
  .accent-swatch { transition: none; }
}
</style>
