/**
 * 插件命令的展开规则（与 ZCode 的 `commands/*.md` 语义一致）。
 *
 * 引擎返回的是**模板**而不是展开结果，原因很具体：命令面板选中后要立刻把 prompt 放进
 * 输入框/当前回合，而多等一次 `/v1/commands/expand` 往返会让"按回车"与"文本出现"之间
 * 出现可感知的空档；模板展开是纯字符串操作，放在本地既即时又可测试。
 *
 * 规则（对齐 zcode-guide 的 diagnosing-commands）：
 * - `$ARGUMENTS` → 完整参数字符串；
 * - `$1`..`$9` → 按空白切分的位置参数，越界为空；
 * - 提供了参数但模板里**没有任何占位符**时，把参数追加到 `User arguments:` 标题下；
 * - `${ARGUMENTS}` 不是合法占位符（上游同样不识别），保持原样。
 */
export interface PluginCommandLike {
  name: string
  template: string
}

const ARGUMENTS_TOKEN = /\$ARGUMENTS/g
const POSITIONAL_TOKEN = /\$([1-9])(?!\d)/g
const HAS_PLACEHOLDER = /\$ARGUMENTS|\$[1-9](?!\d)/

function positional(args: string): string[] {
  const trimmed = args.trim()
  return trimmed ? trimmed.split(/\s+/) : []
}

/**
 * 把命令模板展开成可直接发送的 prompt。
 *
 * `args` 是用户在 `/命令 ` 后面输入的内容（不含命令名本身）。
 */
export function expandPluginCommand(template: string, args: string): string {
  const raw = String(template ?? '')
  const argumentsText = String(args ?? '').trim()
  const positionalArgs = positional(argumentsText)
  const hadPlaceholder = HAS_PLACEHOLDER.test(raw)

  const expanded = raw
    .replace(ARGUMENTS_TOKEN, argumentsText)
    .replace(POSITIONAL_TOKEN, (_match, index: string) => positionalArgs[Number(index) - 1] ?? '')

  if (!argumentsText || hadPlaceholder) return expanded.trim()
  return `${expanded.trim()}\n\nUser arguments: ${argumentsText}`
}

/** `/name` 形式的调用串。插件命令使用裸名（与 ZCode 的插件命令根一致）。 */
export function pluginCommandSlash(command: PluginCommandLike): string {
  return `/${command.name}`
}

/** 设置技能芯片时的展示名（兼容现有 `Skill <name>` 约定，见 ChatView 的 contextChips）。 */
export function pluginSkillLabel(skill: string): string {
  return `Skill ${skill}`
}
