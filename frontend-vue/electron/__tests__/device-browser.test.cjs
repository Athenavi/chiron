'use strict'
/**
 * 设备浏览器：非 tab 操作带 tab_id 时要先切标签；无标签管理器时明确报错；
 * 每条操作都要有设备端超时，不能让上层先断开。
 */

const test = require('node:test')
const assert = require('node:assert/strict')

const {handleBrowserOp, withTimeout, DEFAULT_TIMEOUT_MS} = require('../device-browser.cjs')

test('设备浏览器默认超时留在 Go 网关 45s 以内', () => {
    assert.equal(DEFAULT_TIMEOUT_MS, 40000)
    assert.ok(DEFAULT_TIMEOUT_MS < 45000)
})

test('非 tab 操作带 tab_id 时先切换标签再执行', async () => {
    const switched = []
    const view = {
        webContents: {
            getURL: () => 'https://example.com/',
            getTitle: () => 'Example',
            executeJavaScript: async () => ({ok: true, tag: 'BODY'}),
        },
    }
    const res = await handleBrowserOp(
        {op: 'click', params: {selector: 'body', tab_id: 7}},
        {
            getView: () => view,
            tabs: {
                switchTab: async (id) => {
                    switched.push(id)
                    return {id}
                },
            },
        },
    )
    assert.deepEqual(switched, [7])
    assert.equal(res.result.ok, true)
    assert.deepEqual(
        res.events.map((e) => e.phase),
        ['start', 'element', 'done'],
    )
})

test('非 tab 操作带 tab_id 但没有标签管理器时明确报错', async () => {
    await assert.rejects(
        () =>
            handleBrowserOp(
                {op: 'read', params: {selector: 'body', tab_id: 2}},
                {getView: () => ({webContents: {}})},
            ),
        /no tab manager is wired up/,
    )
})

test('设备端操作超时返回可读错误而不是一直挂起', async () => {
    const view = {
        webContents: {
            executeJavaScript: () => new Promise(() => {
            }),
        },
    }
    await assert.rejects(
        () =>
            handleBrowserOp(
                {op: 'click', params: {selector: '#hangs'}},
                {getView: () => view, timeoutMs: 20},
            ),
        /browser click timed out after 20ms/,
    )
})

test('withTimeout 正常完成时不误报超时', async () => {
    const value = await withTimeout(Promise.resolve('ok'), 100, 'demo')
    assert.equal(value, 'ok')
})
