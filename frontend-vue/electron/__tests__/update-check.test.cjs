'use strict'
/**
 * 回归测试：检查更新在"最新版是 pre-release"时必须还能用。
 *
 * 现场：仓库里的 Release 全部是 pre-release（未签名安装包刻意不标成 latest），
 * 于是客户端读的 `releases/latest/download/latest.yml` 对所有版本都 404，
 * 界面只能报"更新清单尚未发布"。真正的判据应是发布列表 + 版本号比较。
 */

const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')

const {
  parseLatestYml,
  compareVersions,
    selectReleaseCandidates,
  pickLatestRelease,
  parseReleasesAtom,
  manifestUrlForTag,
  installerUrlForTag,
} = require('../update-check.cjs')

const MANIFEST = `version: 0.261123.2
files:
  - url: Chiron-0.261123.2-win-x64.exe
    sha512: abcDEF==
    size: 260574391
path: Chiron-0.261123.2-win-x64.exe
sha512: abcDEF==
releaseDate: '2026-11-23T00:30:00.000Z'
`

function release(overrides) {
  return {
    tag_name: 'V0.261123.02',
    html_url: 'https://github.com/o/r/releases/tag/V0.261123.02',
    draft: false,
    prerelease: true,
    assets: [{ name: 'latest.yml' }, { name: 'Chiron-0.261123.2-win-x64.exe' }],
    ...overrides,
  }
}

test('清单解析：取 x64 安装包与 sha512', () => {
  const manifest = parseLatestYml(MANIFEST)
  assert.equal(manifest.version, '0.261123.2')
  assert.equal(manifest.file.url, 'Chiron-0.261123.2-win-x64.exe')
  assert.equal(manifest.file.sha512, 'abcDEF==')
})

test('版本比较：容忍 V 前缀与 tag 里的前导零', () => {
  assert.equal(compareVersions('V0.261123.02', '0.261123.2'), 0)
  assert.equal(compareVersions('V0.261124.01', '0.261123.02'), 1)
  assert.equal(compareVersions('0.261111.01', 'V0.261123.02'), -1)
})

test('四段版本：pickLatestRelease 能在三段当前版本上选中日期更新的四段 tag', () => {
    const picked = pickLatestRelease(
        [release({tag_name: 'V1.261228.1'}), release({tag_name: 'V0.1.261229.01'})],
        {current: '1.261228.1'},
    )
    assert.equal(picked.tag, 'V0.1.261229.01')
    const none = pickLatestRelease([release({tag_name: 'V0.1.261025.01'})], {current: '1.261228.1'})
    assert.equal(none, null, '日期更早的四段 tag 不得把三段用户降级')
})

test('★ 发布选择：一个稳定版都没有时，必须接受 pre-release', () => {
  const picked = pickLatestRelease([
    release({ tag_name: 'V0.261122.02' }),
    release({ tag_name: 'V0.261123.02' }),
  ])
  assert.equal(picked.tag, 'V0.261123.02')
})

test('发布选择：按版本号最大者胜出，预发布标记不参与排序', () => {
  const picked = pickLatestRelease([
    release({ tag_name: 'V0.261123.02', prerelease: false }),
    release({ tag_name: 'V0.261130.01', prerelease: true }),
  ])
  assert.equal(picked.tag, 'V0.261130.01', '预发布只影响 /releases/latest，不影响能不能装')
})

test('发布选择：排除草稿与缺少 latest.yml 的版本', () => {
  const picked = pickLatestRelease([
    release({ tag_name: 'V0.261130.01', draft: true }),
    release({ tag_name: 'V0.261129.01', assets: [{ name: 'Chiron.exe' }] }),
    release({ tag_name: 'V0.261123.02' }),
  ])
  assert.equal(picked.tag, 'V0.261123.02')
  assert.equal(pickLatestRelease([]), null)
  assert.equal(pickLatestRelease(null), null)
})

test('地址：清单与安装包都走 tag 固定路径；无 tag 时沿用 latest', () => {
  assert.equal(
    manifestUrlForTag('o/r', 'V0.261123.02'),
    'https://github.com/o/r/releases/download/V0.261123.02/latest.yml',
  )
  assert.equal(
    installerUrlForTag('o/r', 'V0.261123.02', 'Chiron-0.261123.2-win-x64.exe'),
    'https://github.com/o/r/releases/download/V0.261123.02/Chiron-0.261123.2-win-x64.exe',
  )
  assert.equal(
    installerUrlForTag('o/r', '', 'Chiron-0.261123.2-win-x64.exe'),
    'https://github.com/o/r/releases/latest/download/Chiron-0.261123.2-win-x64.exe',
  )
})

test('main.cjs：latest.yml 404 时必须回退到发布列表，而不是直接报错', () => {
  const source = fs
    .readFileSync(path.join(__dirname, '..', 'main.cjs'), 'utf8')
    .replace(/\r\n/g, '\n')
  const start = source.indexOf('async function checkAppUpdate()')
  assert.ok(start > 0)
  const body = source.slice(start, source.indexOf('\n}\n', start))
  assert.match(body, /err\?\.status === 404/)
  assert.match(body, /checkUpdateViaReleaseList\(current\)/)
})

const ATOM_FEED = `<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xml:lang="en-US">
  <id>tag:github.com,2008:https://github.com/Athenavi/chiron/releases</id>
  <title>Release notes from chiron</title>
  <entry>
    <id>tag:github.com,2008:Repository/1496497796/V1.261216.2</id>
    <updated>2026-12-16T04:53:52Z</updated>
    <link rel="alternate" type="text/html" href="https://github.com/Athenavi/chiron/releases/tag/V1.261216.2"/>
    <title>Chiron V1.261216.2</title>
  </entry>
  <entry>
    <id>tag:github.com,2008:Repository/1496497796/V1.261215.1</id>
    <updated>2026-12-15T11:00:00Z</updated>
    <link rel="alternate" type="text/html" href="https://github.com/Athenavi/chiron/releases/tag/V1.261215.1"/>
    <title>Chiron V1.261215.1</title>
  </entry>
</feed>`

test('Atom feed 解析：取 tag 与发布页链接，忽略非 feed 内容', () => {
  const releases = parseReleasesAtom(ATOM_FEED)
  assert.equal(releases.length, 2)
  assert.equal(releases[0].tag_name, 'V1.261216.2')
  assert.equal(
      releases[0].html_url,
      'https://github.com/Athenavi/chiron/releases/tag/V1.261216.2',
  )
  assert.equal(releases[0].draft, false)
  assert.deepEqual(parseReleasesAtom('<html>rate limited</html>'), [])
})

test('Atom feed 解析结果走同一套选择规则：取最新、不降级、遵守撤回/钉版', () => {
  const releases = parseReleasesAtom(ATOM_FEED)
  assert.equal(pickLatestRelease(releases, {current: '1.261215.1'}).tag, 'V1.261216.2')
  assert.equal(pickLatestRelease(releases, {current: '1.261216.2'}), null)
  assert.equal(
      pickLatestRelease(releases, {current: '1.261215.1', withdrawn: ['V1.261216.2']}),
      null,
  )
  assert.equal(
      pickLatestRelease(releases, {current: '1.261215.1', pin: 'V1.261216.2'}).tag,
      'V1.261216.2',
  )
})

test('main.cjs：发布列表优先读 releases.atom（免 API 配额），REST API 只做兜底', () => {
  const source = fs
      .readFileSync(path.join(__dirname, '..', 'main.cjs'), 'utf8')
      .replace(/\r\n/g, '\n')
  const start = source.indexOf('async function checkUpdateViaReleaseList(current)')
  assert.ok(start > 0)
  const end = source.indexOf('\n}\n', start)
  const body = source.slice(start, end)
  const atomFetchAt = body.indexOf('httpsGetBuffer(atomUrl)')
  const apiFetchAt = body.indexOf('httpsGetBuffer(listUrl)')
  assert.ok(atomFetchAt > 0, '必须请求 releases.atom')
  assert.ok(apiFetchAt > atomFetchAt, 'releases.atom 优先于 GitHub REST API')
  assert.match(body, /parseReleasesAtom\(xml\)/)
    assert.match(body, /selectReleaseCandidates\(releases, \{/)
    assert.match(body, /for \(const release of candidates\)/)
    assert.ok(body.includes('manifestUrlForTag(UPDATE_REPO, release.tag)'))
})

test('channel=beta 等命名渠道仍接受预发布；只有 stable 才过滤', () => {
    const releases = [release({tag_name: '2.0.0'}), release({tag_name: '2.1.0-beta.1'})]
    assert.equal(
        pickLatestRelease(releases, {current: '1.0.0', channel: 'beta'}).tag,
        '2.1.0-beta.1',
        '未知渠道名不能被当成 stable',
    )
    assert.equal(
        pickLatestRelease(releases, {current: '1.0.0', channel: 'prerelease'}).tag,
        '2.1.0-beta.1',
    )
    assert.equal(
        pickLatestRelease(releases, {current: '1.0.0', channel: 'stable'}).tag,
        '2.0.0',
    )
})

test('pin 不能把已更新的客户端降级到旧 pin', () => {
    const releases = [release({tag_name: '2.0.0'}), release({tag_name: '2.3.0'})]
    assert.equal(pickLatestRelease(releases, {current: '1.0.0', pin: '2.0.0'}).tag, '2.0.0')
    assert.equal(pickLatestRelease(releases, {current: '2.0.0', pin: '2.0.0'}).tag, '2.0.0')
    assert.equal(
        pickLatestRelease(releases, {current: '3.0.0', pin: '2.0.0'}),
        null,
        '当前版本比 pin 新时不得返回旧 pin',
    )
})

test('候选列表：Atom 高版本缺清单资产不被过滤，按版本降序可回退到下一版本', () => {
    const releases = parseReleasesAtom(ATOM_FEED)
    assert.equal(releases[0].assetsKnown, false)
    const candidates = selectReleaseCandidates(releases, {current: '1.261214.1'})
    assert.deepEqual(
        candidates.map(c => c.tag),
        ['V1.261216.2', 'V1.261215.1'],
    )
    assert.equal(pickLatestRelease(releases, {current: '1.261214.1'}).tag, 'V1.261216.2')
})

test('main.cjs：validUpdateJob 接受 /releases/latest/download 的稳定版安装包地址', () => {
    const source = fs
        .readFileSync(path.join(__dirname, '..', 'main.cjs'), 'utf8')
        .replace(/\r\n/g, '\n')
    const start = source.indexOf('function validUpdateJob(job)')
    assert.ok(start > 0)
    const body = source.slice(start, source.indexOf('\n}\n', start))
    assert.ok(body.includes('releases/download/'))
    assert.ok(body.includes('releases/latest/download/'))
})

test('混合版本格式：三段/四段按 (YYMMDD, 当日序号) 排序，无日期段退回标准 semver', () => {
    assert.equal(compareVersions('V0.1.261229.01', 'V1.261228.1'), 1, '四段较新日期 > 三段较旧日期')
    assert.equal(compareVersions('1.261228.1', 'V0.1.261229.01'), -1)
    assert.equal(compareVersions('1.261229.2', '1.261229.1'), 1, '同一天按序号比较')
    assert.equal(compareVersions('0.1.261229.01', '0.1.261229.1'), 0, '前导零序号等价')
    assert.equal(compareVersions('1.261229.1', '1.261229.1'), 0)
    assert.equal(compareVersions('2.0.0', '1.261229.1'), 1, '纯 semver（无 YYMMDD 段）退回标准 semver')
})
