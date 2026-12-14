import { defineStore } from 'pinia'
import { ref, watch, computed } from 'vue'

import { t } from '../i18n'
export type ThemeId = 'notion' | 'paper' | 'terminal' | 'aurora' | 'zcode'
export type ThemeMode = 'light' | 'dark'
export type ThemePreference = ThemeMode | 'system'

export interface ThemePreset {
  id: ThemeId
  name: string
  description: string
  lightTokens: Record<string, string | number>
  darkTokens: Record<string, string | number>
}

const FONT_SANS = "'Inter', -apple-system, BlinkMacSystemFont, 'Segoe UI', 'PingFang SC', 'Hiragino Sans GB', 'Microsoft YaHei', 'Helvetica Neue', Helvetica, Arial, sans-serif"

/** ZCode 的 UI 字体栈：不加载 Inter/Geist，直接吃系统 UI 字体。 */
const FONT_SANS_ZCODE = "ui-sans-serif, system-ui, sans-serif, 'Apple Color Emoji', 'Segoe UI Emoji', 'Segoe UI Symbol', 'Noto Color Emoji'"

/**
 * 四套主题与 src/style.css 的 [data-theme='<id>-(light|dark)'] 一一对应。
 *
 * 这里的 antd token 只覆盖 antd 组件库自己的取值；自研组件读 style.css 里的 CSS 变量。
 * 两处必须同源：改主题色板时**同时**改 style.css 的对应块，否则会出现
 * 「antd 组件一个颜色、自研组件另一个颜色」的混搭。
 *
 * 关于 aurora：CSS 侧的面板是半透明（玻璃感），这里给 antd 的是**不透明近似色** ——
 * antd 的衍生色（hover/active/border 派生）基于输入值做颜色混合，喂 rgba 会得到不可预期的
 * 结果；因此让 antd 组件不透明、自研组件半透明，色相一致、观感协调。
 */
const THEME_REGISTRY: Record<ThemeId, ThemePreset> = {
  zcode: {
    id: 'zcode',
    name: t('common.zcode_style'),
    description: t('common.zcode_style_desc'),
    lightTokens: {
      colorPrimary: '#000000',
      colorInfo: '#0b7fff',
      borderRadius: 6,
      colorBgLayout: '#f8f8f8',
      colorBgContainer: '#ffffff',
      colorBgElevated: '#ffffff',
      colorBorder: '#0d0d0d1a',
      colorBorderSecondary: '#0d0d0d0d',
      colorText: '#171717',
      colorTextSecondary: '#171717b3',
      colorTextTertiary: '#17171766',
      controlOutline: 'rgba(0, 0, 0, 0.08)',
      fontFamily: FONT_SANS_ZCODE,
    },
    darkTokens: {
      colorPrimary: '#ffffff',
      colorInfo: '#4099ff',
      borderRadius: 6,
      colorBgLayout: '#161616',
      colorBgContainer: '#202020',
      colorBgElevated: '#2b2b2b',
      colorBorder: '#ffffff1a',
      colorBorderSecondary: '#ffffff0d',
      colorText: '#f5f5f5',
      colorTextSecondary: '#d4d4d499',
      colorTextTertiary: '#d4d4d44d',
      controlOutline: 'rgba(255, 255, 255, 0.12)',
      fontFamily: FONT_SANS_ZCODE,
    },
  },
  notion: {
    id: 'notion',
    name: t('common.minimal'),
    description: t('errors.notion_style_high_information_density_clear_layout'),
    lightTokens: {
      colorPrimary: '#0f172a',
      colorInfo: '#0f172a',
      borderRadius: 4,
      colorBgLayout: '#ffffff',
      colorBgContainer: '#ffffff',
      colorBgElevated: '#ffffff',
      colorBorder: '#e2e8f0',
      colorBorderSecondary: '#f1f5f9',
      colorText: '#0f172a',
      colorTextSecondary: '#475569',
      colorTextTertiary: '#64748b',
      controlOutline: 'rgba(15, 23, 42, 0.08)',
      fontFamily: FONT_SANS,
    },
    darkTokens: {
      colorPrimary: '#f1f5f9',
      colorInfo: '#f1f5f9',
      borderRadius: 4,
      colorBgLayout: '#0f172a',
      colorBgContainer: '#1e293b',
      colorBgElevated: '#1e293b',
      colorBorder: '#334155',
      colorBorderSecondary: '#1e293b',
      colorText: '#f8fafc',
      colorTextSecondary: '#cbd5e1',
      colorTextTertiary: '#94a3b8',
      controlOutline: 'rgba(241, 245, 249, 0.1)',
      fontFamily: FONT_SANS,
    },
  },
  paper: {
    id: 'paper',
    name: t('common.warm_paper_reading'),
    description: t('common.warm_paper_background_amber_accents_soft_rounded_corners_easy_on_the_eyes_for_long_reads'),
    lightTokens: {
      colorPrimary: '#c6613f',
      colorInfo: '#c6613f',
      borderRadius: 6,
      colorBgLayout: '#fcfcfb',
      colorBgContainer: '#ffffff',
      colorBgElevated: '#ffffff',
      colorBorder: '#e3e3e3',
      colorBorderSecondary: '#efefef',
      colorText: '#151515',
      colorTextSecondary: '#525252',
      colorTextTertiary: '#8a8a8a',
      controlOutline: 'rgba(198, 97, 63, 0.18)',
      fontFamily: FONT_SANS,
    },
    darkTokens: {
      colorPrimary: '#d97757',
      colorInfo: '#d97757',
      borderRadius: 6,
      colorBgLayout: '#151515',
      colorBgContainer: '#1a1a19',
      colorBgElevated: '#20201f',
      colorBorder: '#313130',
      colorBorderSecondary: '#282827',
      colorText: '#f5f5f5',
      colorTextSecondary: '#a3a3a3',
      colorTextTertiary: '#8a8a8a',
      controlOutline: 'rgba(217, 119, 87, 0.24)',
      fontFamily: FONT_SANS,
    },
  },
  terminal: {
    id: 'terminal',
    name: t('common.terminal_hardcore'),
    description: t('common.right_angle_grid_neon_green_terminal_look'),
    lightTokens: {
      colorPrimary: '#0b1512',
      colorInfo: '#0b1512',
      borderRadius: 0,
      colorBgLayout: '#f1f3f2',
      colorBgContainer: '#ffffff',
      colorBgElevated: '#ffffff',
      colorBorder: '#d3dad6',
      colorBorderSecondary: '#e6eae8',
      colorText: '#0b1512',
      colorTextSecondary: '#3a4a44',
      colorTextTertiary: '#5c6f68',
      controlOutline: 'rgba(11, 21, 18, 0.14)',
      fontFamily: FONT_SANS,
    },
    darkTokens: {
      colorPrimary: '#34d399',
      colorInfo: '#34d399',
      borderRadius: 0,
      colorBgLayout: '#060a09',
      colorBgContainer: '#0d1412',
      colorBgElevated: '#0d1412',
      colorBorder: '#223330',
      colorBorderSecondary: '#16211e',
      colorText: '#d9f2ea',
      colorTextSecondary: '#a3c9bd',
      colorTextTertiary: '#7d9c93',
      controlOutline: 'rgba(52, 211, 153, 0.2)',
      fontFamily: FONT_SANS,
    },
  },
  aurora: {
    id: 'aurora',
    name: t('common.glass_soft_glow'),
    description: t('common.translucent_panel_soft_glow_light_and_airy'),
    lightTokens: {
      colorPrimary: '#6366f1',
      colorInfo: '#6366f1',
      borderRadius: 12,
      colorBgLayout: '#f7f8ff',
      colorBgContainer: '#ffffff',
      colorBgElevated: '#ffffff',
      colorBorder: 'rgba(99, 102, 241, 0.16)',
      colorBorderSecondary: 'rgba(99, 102, 241, 0.08)',
      colorText: '#1e1b4b',
      colorTextSecondary: '#4c4a6a',
      colorTextTertiary: '#6b6885',
      controlOutline: 'rgba(99, 102, 241, 0.2)',
      fontFamily: FONT_SANS,
    },
    darkTokens: {
      colorPrimary: '#a5b4fc',
      colorInfo: '#a5b4fc',
      borderRadius: 12,
      colorBgLayout: '#0b0a14',
      colorBgContainer: '#1a1830',
      colorBgElevated: '#1a1830',
      colorBorder: 'rgba(139, 92, 246, 0.2)',
      colorBorderSecondary: 'rgba(139, 92, 246, 0.1)',
      colorText: '#f5f3ff',
      colorTextSecondary: '#c7c4e0',
      colorTextTertiary: '#9c98b8',
      controlOutline: 'rgba(165, 180, 252, 0.22)',
      fontFamily: FONT_SANS,
    },
  },
}

export const useThemeStore = defineStore('theme', () => {
  const activeThemeId = ref<ThemeId>('zcode')
  const preference = ref<ThemePreference>('dark')

  const accent = ref<string | null>(null)

  const systemDarkMql = window.matchMedia('(prefers-color-scheme: dark)')

  const resolvedMode = computed<ThemeMode>(() => {
    if (preference.value === 'system') {
      return systemDarkMql.matches ? 'dark' : 'light'
    }
    return preference.value
  })

  const preset = computed<ThemePreset>(() => THEME_REGISTRY[activeThemeId.value])

  const isDark = computed<boolean>(() => resolvedMode.value === 'dark')

  const antdTokens = computed(() => {
    const tokens = isDark.value ? preset.value.darkTokens : preset.value.lightTokens
    return {
      ...tokens,
      colorPrimary: String(accent.value ?? (isDark.value ? preset.value.darkTokens.colorPrimary : preset.value.lightTokens.colorPrimary)),
      colorInfo: String(accent.value ?? (isDark.value ? preset.value.darkTokens.colorInfo : preset.value.lightTokens.colorInfo)),
    }
  })

  const cssThemeId = computed<string>(() => `${activeThemeId.value}-${resolvedMode.value}`)

  function applyTheme() {
    const root = document.documentElement
    root.setAttribute('data-theme', cssThemeId.value)
    if (isDark.value) {
      root.classList.add('dark')
    } else {
      root.classList.remove('dark')
    }
  }

  function setTheme(themeId: ThemeId) {
    activeThemeId.value = themeId
    localStorage.setItem('chiron-theme', themeId)
    applyTheme()
  }

  function setMode(newMode: ThemePreference) {
    preference.value = newMode
    localStorage.setItem('chiron-theme-pref', newMode)
    applyTheme()
  }

  function toggleMode() {
    setMode(isDark.value ? 'light' : 'dark')
  }

  // toggleTheme 是 toggleMode 的别名，供外部使用
  const toggleTheme = toggleMode

  function setAccent(color: string | null) {
    if (color && /^#[0-9a-fA-F]{6}$/.test(color)) {
      accent.value = color
      localStorage.setItem('chiron-accent', color)
    } else if (color === null) {
      accent.value = null
      localStorage.removeItem('chiron-accent')
    }
  }

  function getAvailableThemes(): ThemePreset[] {
    return Object.values(THEME_REGISTRY)
  }

  // Initialization
  function init() {
    const savedTheme = localStorage.getItem('chiron-theme')
    if (savedTheme && savedTheme in THEME_REGISTRY) {
      activeThemeId.value = savedTheme as ThemeId
    } else if (savedTheme) {
      // 旧版本写过已下线的主题 id（linear / supabase / futuristic）——
      // 回退到默认主题，并清掉脏值，免得每次启动都走一遍这条分支
      localStorage.removeItem('chiron-theme')
    }

    const savedPref = localStorage.getItem('chiron-theme-pref') as ThemePreference | null
    if (savedPref) {
      preference.value = savedPref
    }

    const savedAccent = localStorage.getItem('chiron-accent')
    if (savedAccent && /^#[0-9a-fA-F]{6}$/.test(savedAccent)) {
      accent.value = savedAccent
    }

    applyTheme()
  }

  // Watchers
  watch([activeThemeId, preference, accent], () => {
    applyTheme()
  })

  systemDarkMql.addEventListener('change', () => {
    if (preference.value === 'system') {
      applyTheme()
    }
  })

  return {
    activeThemeId,
    preference,
    preset,
    isDark,
    antdTokens,
    cssThemeId,
    accent,
    resolvedMode,
    setTheme,
    setMode,
    toggleMode,
    toggleTheme,
    setAccent,
    getAvailableThemes,
    init,
  }
})
