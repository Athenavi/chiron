import {describe, expect, it} from 'vitest'
import {capabilitiesForCollabRole, collabErrorMessage} from '../collaboration'

describe('会话协作权限投影', () => {
    it('editor 可提交并写共享项目，但不能管理成员', () => {
        expect(capabilitiesForCollabRole('editor')).toMatchObject({
            read: true,
            submit: true,
            cancel: true,
            writeProject: true,
            readProject: true,
            manage: false,
            presence: true,
        })
    })

    it('viewer 只读且不能提交或操作项目', () => {
        expect(capabilitiesForCollabRole('viewer')).toMatchObject({
            read: true,
            submit: false,
            cancel: false,
            writeProject: false,
            readProject: true,
            manage: false,
        })
    })

    it('未知角色与缺失角色 fail-closed 全关', () => {
        for (const role of ['', 'admin', 'owner-ish', 'unknown']) {
            expect(capabilitiesForCollabRole(role)).toEqual({
                read: false,
                submit: false,
                cancel: false,
                writeProject: false,
                readProject: false,
                manage: false,
                presence: false,
            })
        }
    })

    it('owner 拥有全部能力', () => {
        expect(capabilitiesForCollabRole('owner')).toEqual({
            read: true,
            submit: true,
            cancel: true,
            writeProject: true,
            readProject: true,
            manage: true,
            presence: true,
        })
    })

    it('服务端错误消息优先于网络兜底文案', () => {
        expect(collabErrorMessage({
            response: {
                status: 403,
                data: {error: 'collaboration permission denied'}
            }
        }, 'fallback'))
            .toBe('collaboration permission denied')
        expect(collabErrorMessage({response: {status: 403}}, 'fallback')).toBe('403 Forbidden')
        expect(collabErrorMessage(new Error('offline'), 'fallback')).toBe('offline')
        expect(collabErrorMessage({}, 'fallback')).toBe('fallback')
    })
})
