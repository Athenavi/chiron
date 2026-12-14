/** 内置 MCP 插件（随应用分发，无需用户安装/卸载）。 */
import { api } from './index'

export interface BuiltinPlugin {
  name: string
  command: string
  args: string[]
  description: string
  version: string
  read_only: boolean
  /** 二进制是否在 PATH/随包路径上找到；false 时展示 install_hint。 */
  available: boolean
  install_hint: string
}

export async function listBuiltinPlugins(): Promise<BuiltinPlugin[]> {
  const { data } = await api.get('/v1/plugins/builtin')
  const list = data?.data?.plugins
  if (!Array.isArray(list)) return []
  return list.map((raw: unknown) => {
    const p = (raw ?? {}) as Partial<BuiltinPlugin>
    return {
      name: typeof p.name === 'string' ? p.name : '',
      command: typeof p.command === 'string' ? p.command : '',
      args: Array.isArray(p.args) ? p.args.filter((x): x is string => typeof x === 'string') : [],
      description: typeof p.description === 'string' ? p.description : '',
      version: typeof p.version === 'string' ? p.version : '',
      read_only: !!p.read_only,
      available: !!p.available,
      install_hint: typeof p.install_hint === 'string' ? p.install_hint : '',
    }
  }).filter(p => p.name !== '')
}
