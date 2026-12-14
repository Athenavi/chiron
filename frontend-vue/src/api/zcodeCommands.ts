/**
 * 内置 ZCode 插件命令清单（`GET /v1/commands`）。
 *
 * 真相在引擎的 `app/plugins/zcode_commands.py`：只有 `license_status=ok` 且哈希校验
 * 通过的包才贡献命令。`template` 是**未展开**的正文（`$ARGUMENTS` / `$1..$9`），
 * 展开在客户端完成（见 `components/chat/pluginCommands.ts`）—— 选中命令后提示词要立刻
 * 进输入框，不能再等一次往返。
 */
import { api } from './index'

export interface ZcodePluginCommand {
  /** 命令名（相对路径，子目录用 `:` 连接，例如 `nested:status`）。 */
  name: string
  /** 提供命令的插件包名。 */
  plugin: string
  version: string
  description: string
  /** frontmatter 的 `argument-hint`，用于在命令面板里提示参数形状。 */
  argument_hint: string
  /** 调用时应当一并激活的技能（frontmatter `skills`）。 */
  skills: string[]
  /** 未展开的正文：`$ARGUMENTS` / `$1` 在调用时替换。 */
  template: string
  /** 命令文件在 `commands/` 下的相对路径（诊断用）。 */
  source: string
}

export async function listZcodeCommands(): Promise<ZcodePluginCommand[]> {
  const resp = await api.get('/v1/commands')
  const commands = resp.data?.data?.commands
  return Array.isArray(commands) ? (commands as ZcodePluginCommand[]) : []
}
