/**
 * 插件 UI 入口解析。
 *
 * 包描述里的 `ui_meta` 有三种形状（`entry` / `surfaces[].entry` /
 * `surfaces[].resourceUri`）；`chiron-plugin://` 只认相对包目录的入口路径，所以必须
 * 统一收敛到「一个安全相对路径」。插件页与聊天侧栏共用这一份，避免两处各写一遍
 * 之后对同一个包给出不同的入口。
 */
import type { ZcodePluginUi } from '../../api/zcodePlugins'

/** 默认入口（ZCode 插件包的约定）。 */
export const DEFAULT_PLUGIN_ENTRY = 'index.html'

/** 可在宿主面板里打开的插件 UI（已由调用方按 loadable + ui 过滤）。 */
export interface PluginSurfaceInfo {
  name: string
  version: string
  entry: string
  title: string
}

export function pluginUiEntry(ui?: ZcodePluginUi | null): string {
  if (ui?.entry) return ui.entry
  const surface = ui?.surfaces?.[0]
  if (surface?.entry) return surface.entry
  if (surface?.resourceUri) return surface.resourceUri.split('/').pop() || DEFAULT_PLUGIN_ENTRY
  return DEFAULT_PLUGIN_ENTRY
}
