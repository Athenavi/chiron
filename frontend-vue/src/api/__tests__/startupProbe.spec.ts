import {describe, expect, it} from 'vitest'
import {parseDegradedInfo} from '../startup'

describe('parseDegradedInfo', () => {
    it('解析网关 /healthz 的 degraded 响应', () => {
        const info = parseDegradedInfo({
            status: 'degraded',
            degraded: true,
            postgres: 'down',
            redis: 'unknown',
            reasons: {postgres: 'PostgreSQL init failed'},
        })
        expect(info).not.toBeNull()
        expect(info?.status).toBe('degraded')
        expect(info?.postgres).toBe('down')
        expect(info?.redis).toBe('unknown')
        expect(info?.reasons.postgres).toBe('PostgreSQL init failed')
    })

    it('非 degraded / 非法 payload 一律返回 null', () => {
        expect(parseDegradedInfo({status: 'schema_mismatch', expected: 'a', actual: 'b'})).toBeNull()
        expect(parseDegradedInfo({status: 'ok'})).toBeNull()
        expect(parseDegradedInfo({})).toBeNull()
        expect(parseDegradedInfo(null)).toBeNull()
        expect(parseDegradedInfo('degraded')).toBeNull()
    })
})
