/**
 * 用户 Git 凭据（N8）。
 *
 * **响应里永远没有密钥**：列表/详情的类型刻意不包含 token/password/private_key。
 * 密钥只出现在 create / rotate 的**入参**里，提交后不再回传。
 */
import { api } from './index'

export type GitCredentialKind = 'https_token' | 'https_basic' | 'ssh_key'

export interface GitCredential {
  id: string
  label: string
  kind: GitCredentialKind
  host: string
  username: string
  status: 'active' | 'disabled' | string
  project_ids: string[]
  ssh_fingerprint?: string
  created_at?: string
  updated_at?: string
  rotated_at?: string
  last_used_at?: string
}

export interface GitCredentialInput {
  label: string
  kind: GitCredentialKind
  host: string
  username?: string
  /** 三者按 kind 选一个；提交后不再回传 */
  token?: string
  password?: string
  private_key?: string
  passphrase?: string
  project_ids?: string[]
}

export interface GitCredentialRotation {
  token?: string
  password?: string
  private_key?: string
  passphrase?: string
}

function listOf(raw: unknown): GitCredential[] {
  if (!Array.isArray(raw)) return []
  return raw.map((item) => {
    const c = (item ?? {}) as Partial<GitCredential>
    return {
      id: typeof c.id === 'string' ? c.id : '',
      label: typeof c.label === 'string' ? c.label : '',
      kind: (typeof c.kind === 'string' ? c.kind : 'https_token') as GitCredentialKind,
      host: typeof c.host === 'string' ? c.host : '',
      username: typeof c.username === 'string' ? c.username : '',
      status: typeof c.status === 'string' ? c.status : 'active',
      project_ids: Array.isArray(c.project_ids)
        ? c.project_ids.filter((x): x is string => typeof x === 'string')
        : [],
      ssh_fingerprint: typeof c.ssh_fingerprint === 'string' ? c.ssh_fingerprint : undefined,
      created_at: typeof c.created_at === 'string' ? c.created_at : undefined,
      updated_at: typeof c.updated_at === 'string' ? c.updated_at : undefined,
      rotated_at: typeof c.rotated_at === 'string' ? c.rotated_at : undefined,
      last_used_at: typeof c.last_used_at === 'string' ? c.last_used_at : undefined,
    }
  }).filter(c => c.id !== '')
}

export async function listGitCredentials(): Promise<GitCredential[]> {
  const { data } = await api.get('/v1/git/credentials')
  return listOf(data?.data?.credentials)
}

export async function listAvailableGitCredentials(
  params: { project_id?: string; host?: string } = {},
): Promise<GitCredential[]> {
  const { data } = await api.get('/v1/git/credentials/available', { params })
  return listOf(data?.data?.credentials)
}

export async function createGitCredential(input: GitCredentialInput): Promise<GitCredential> {
  const { data } = await api.post('/v1/git/credentials', input)
  return listOf([data?.data])[0] ?? ({} as GitCredential)
}

export async function updateGitCredential(
  id: string,
  patch: { label?: string; project_ids?: string[] },
): Promise<GitCredential> {
  const { data } = await api.patch(`/v1/git/credentials/${encodeURIComponent(id)}`, patch)
  return listOf([data?.data])[0] ?? ({} as GitCredential)
}

export async function rotateGitCredential(
  id: string,
  rotation: GitCredentialRotation,
): Promise<{ id: string; rotated: boolean; ssh_fingerprint?: string }> {
  const { data } = await api.post(
    `/v1/git/credentials/${encodeURIComponent(id)}/rotate`,
    rotation,
  )
  return data?.data ?? { id, rotated: false }
}

export async function deleteGitCredential(id: string): Promise<void> {
  await api.delete(`/v1/git/credentials/${encodeURIComponent(id)}`)
}
