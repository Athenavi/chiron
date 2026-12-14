/**
 * 内置 ZCode 插件包清单（`GET /v1/zcode-plugins`）。
 *
 * 数据面是引擎的 `manifest.json` + 许可证门禁；前端只读展示。
 * `license_status=blocked` 的条目也要显示 —— 用户需要知道“为什么没启用”，
 * 而不是在列表里凭空消失。
 */
import { api } from './index'

export interface ZcodePluginUiSurface {
  id?: string
  title?: { 'zh-CN'?: string; 'en-US'?: string } | string
  entry?: string
  resourceUri?: string
}

export interface ZcodePluginUi {
  root?: string
  entry?: string
  surfaces?: ZcodePluginUiSurface[]
}

export interface ZcodePluginPackage {
  name: string
  version: string
  license: string
  license_status: 'ok' | 'blocked' | string
  tier: string
  skills: string | null
  commands: string | null
  mcp: boolean
  ui: boolean
  sha256: string | null
  loadable: boolean
  blocked_reason: string
  load_error: string
  /** 仅用于前端拼 `chiron-plugin://`；后端描述里不带本地路径。 */
  ui_meta?: ZcodePluginUi | null
}

export async function listZcodePlugins(): Promise<ZcodePluginPackage[]> {
  const resp = await api.get('/v1/zcode-plugins')
  const packages = resp.data?.data?.packages
  return Array.isArray(packages) ? (packages as ZcodePluginPackage[]) : []
}
