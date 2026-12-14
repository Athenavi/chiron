import { describe, expect, it } from 'vitest'
import { expandPluginCommand, pluginCommandSlash, pluginSkillLabel } from '../pluginCommands'

describe('pluginCommands · 模板展开', () => {
  it('$ARGUMENTS 替换为完整参数串（保留内部空格）', () => {
    const out = expandPluginCommand('Deploy $ARGUMENTS now.', 'site 42 --force')
    expect(out).toBe('Deploy site 42 --force now.')
  })

  it('$1/$2 按空白切分，越界为空', () => {
    expect(expandPluginCommand('first=$1 second=$2', 'alpha beta')).toBe('first=alpha second=beta')
    expect(expandPluginCommand('first=$1 second=$2', 'alpha')).toBe('first=alpha second=')
  })

  it('$10 不被当成 $1 的匹配（只识别 $1..$9）', () => {
    expect(expandPluginCommand('keep $10 intact', 'x')).toBe('keep $10 intact\n\nUser arguments: x')
  })

  it('没有占位符但有参数时追加 User arguments 段', () => {
    const out = expandPluginCommand('Show status.', 'since yesterday')
    expect(out).toBe('Show status.\n\nUser arguments: since yesterday')
  })

  it('没有参数时清空占位符且不追加段落', () => {
    // 占位符替换为空串，模板里原有的空格**不做归一化**（改空白会改坏 markdown 排版）。
    expect(expandPluginCommand('Hello $1 / $ARGUMENTS', '')).toBe('Hello  /')
    expect(expandPluginCommand('Hello $1 / $ARGUMENTS', '')).not.toContain('User arguments')
  })

  it('未识别的 ${ARGUMENTS} 保持原样', () => {
    expect(expandPluginCommand('Use ${ARGUMENTS}', 'x')).toBe('Use ${ARGUMENTS}\n\nUser arguments: x')
  })
})

describe('pluginCommands · 命名', () => {
  it('调用串用裸名', () => {
    expect(pluginCommandSlash({ name: 'site-deploy', template: '' })).toBe('/site-deploy')
  })

  it('技能芯片展示名与 ChatView 的 Skill <name> 约定一致', () => {
    expect(pluginSkillLabel('design')).toBe('Skill design')
  })
})
