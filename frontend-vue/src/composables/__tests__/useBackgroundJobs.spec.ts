import { beforeEach, describe, expect, it, vi } from 'vitest'

const listBackgroundJobs = vi.fn()
const killBackgroundJob = vi.fn()
const getBackgroundJob = vi.fn()

vi.mock('../../api/jobs', () => ({
  listBackgroundJobs: (...args: unknown[]) => listBackgroundJobs(...args),
  killBackgroundJob: (...args: unknown[]) => killBackgroundJob(...args),
  getBackgroundJob: (...args: unknown[]) => getBackgroundJob(...args),
  isTerminalJob: (status: string) => ['completed', 'failed', 'cancelled', 'blocked', 'discarded'].includes(status),
}))

async function freshStore() {
  vi.resetModules()
  const mod = await import('../useBackgroundJobs')
  return mod.useBackgroundJobs()
}

describe('useBackgroundJobs', () => {
  beforeEach(() => {
    listBackgroundJobs.mockReset()
    killBackgroundJob.mockReset()
    getBackgroundJob.mockReset()
  })

  it('refresh 用列表接口填充当前会话', async () => {
    listBackgroundJobs.mockResolvedValue([
      { job_id: 'job_a', command: 'npm run build', status: 'running', output: '' },
    ])
    const store = await freshStore()
    await store.refresh('s1')
    expect(store.jobsFor('s1')).toHaveLength(1)
    expect(store.runningCount('s1')).toBe(1)
    expect(store.isLoading('s1')).toBe(false)
  })

  it('job.started 先乐观入列，刷新回空时不丢未终态作业', async () => {
    listBackgroundJobs.mockResolvedValue([])
    const store = await freshStore()
    store.applyEvent('s1', { type: 'job.started', job_id: 'job_new', status: 'running' })
    expect(store.jobsFor('s1').some(j => j.job_id === 'job_new')).toBe(true)
    await store.refresh('s1')
    expect(store.jobsFor('s1').some(j => j.job_id === 'job_new')).toBe(true)
  })

  it('job.settled 更新终态', async () => {
    listBackgroundJobs.mockResolvedValue([])
    const store = await freshStore()
    store.applyEvent('s1', { type: 'job.started', job_id: 'job_x', status: 'running' })
    store.applyEvent('s1', { type: 'job.settled', job_id: 'job_x', status: 'completed' })
    expect(store.jobsFor('s1').find(j => j.job_id === 'job_x')?.status).toBe('completed')
    expect(store.runningCount('s1')).toBe(0)
  })

  it('kill 调接口并落 cancelled', async () => {
    listBackgroundJobs.mockResolvedValue([
      { job_id: 'job_k', command: 'sleep 99', status: 'running' },
    ])
    killBackgroundJob.mockResolvedValue(undefined)
    const store = await freshStore()
    await store.refresh('s1')
    await store.kill('s1', 'job_k')
    expect(killBackgroundJob).toHaveBeenCalledWith('s1', 'job_k')
    expect(store.jobsFor('s1')[0]?.status).toBe('cancelled')
  })
})
