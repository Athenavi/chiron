/**
 * 在线升级的纯逻辑：清单解析、版本比较、公开版本选择。
 *
 * 放在 main.cjs 之外的原因与 shared.cjs 相同 —— main.cjs 一 require 就会起 Electron，
 * 单测没法覆盖；而"选哪个版本"的判据错了，用户要么永远收不到更新，要么被降级到旧包。
 *
 * ## 为什么不能只认 `releases/latest`
 *
 * 本仓的发布流程把安装包标成 **pre-release**（未签名，公开但不算"latest"）。
 * GitHub 的 `/releases/latest/download/latest.yml` 只看非预发布版本，于是必然 404 ——
 * 这不是"还没发布"，重试也不会变好。客户端必须能从公开的发布列表里自己挑最新版，
 * 否则每次检查更新都只能得到一条误导性的错误。
 *
 * ## 为什么发布列表优先走 Atom feed
 *
 * `api.github.com` 的匿名配额只有 60 次/小时/IP，共享出口或频繁检查很容易用光并
 * 返回 HTTP 403（rate limit exceeded）。`releases.atom` 是页面级资源、不消耗 API
 * 配额，包含公开的（含 pre-release）发布 tag；调用方以它为首选，REST API 只做兜底。
 */

/** 极简 latest.yml 解析：只取 version / files[].url / files[].sha512 / path。 */
function parseLatestYml(text) {
  const lines = String(text || '').split(/\r?\n/)
  let version = ''
  let path = ''
  const files = []
  let current = null
  for (const raw of lines) {
    const line = raw.trimEnd()
    const top = line.match(/^([A-Za-z0-9_]+):\s*(.*)$/)
    if (top) {
      const key = top[1]
      const value = top[2].trim().replace(/^['"]|['"]$/g, '')
      if (key === 'version') version = value
      if (key === 'path') path = value
      if (key === 'files') current = null
      continue
    }
    const item = line.match(/^\s*-\s*url:\s*(.*)$/)
    if (item) {
      current = { url: item[1].trim().replace(/^['"]|['"]$/g, '') }
      files.push(current)
      continue
    }
    const field = line.match(/^\s+(sha512|size):\s*(.*)$/)
    if (field && current) {
      current[field[1]] = field[2].trim().replace(/^['"]|['"]$/g, '')
    }
  }
  const installers = files.filter(f => f.url && /\.(exe|msi)$/i.test(f.url))
  const chosen = installers.find(f => /x64/i.test(f.url)) || installers[0] || null
  if (!chosen && path) {
    return { version, file: { url: path, sha512: '' } }
  }
  return { version, file: chosen }
}

/** 语义化版本比较（够用即可：只处理数字段与预发布后缀）。 */
/**
 * 解析 semver（H57）：`MAJOR.MINOR.PATCH[-prerelease][+build]`。
 *
 * 非法输入返回 `ok:false`，由调用方按"不可比较"处理 —— 绝不能把垃圾 tag 当成 0.0.0
 * 参与比较（旧实现就是这么做的：`parseInt('beta') || 0` 让 `2.0.0-beta` 与 `2.0.0`
 * 完全相等，于是**预发布版本永远拿不到更新**，而这是本仓的发版常态）。
 */
function parseSemver(input) {
  const text = String(input || '').trim().replace(/^v/i, '')
    // 本仓版本可以是三段（1.261215.1）或四段（0.1.261025.01）：第四段是修订号。
    const m = /^(\d+)\.(\d+)\.(\d+)(?:\.(\d+))?(?:-([0-9A-Za-z.-]+))?(?:\+([0-9A-Za-z.-]+))?$/.exec(text)
  if (!m) {
    // 容错：允许只有两位的版本（`1.2` → `1.2.0`），这是历史清单里真实存在的写法。
    const loose = /^(\d+)(?:\.(\d+))?(?:\.(\d+))?(?:-([0-9A-Za-z.-]+))?(?:\+([0-9A-Za-z.-]+))?$/.exec(text)
    if (!loose) return { ok: false, raw: text }
    return {
      ok: true,
      raw: text,
      major: Number(loose[1] || 0),
      minor: Number(loose[2] || 0),
      patch: Number(loose[3] || 0),
        revision: 0,
      prerelease: loose[4] ? loose[4].split('.') : [],
      build: loose[5] || '',
    }
  }
  return {
    ok: true,
    raw: text,
    major: Number(m[1]),
    minor: Number(m[2]),
    patch: Number(m[3]),
      revision: Number(m[4] || 0),
      prerelease: m[5] ? m[5].split('.') : [],
      build: m[6] || '',
  }
}

/** 单个 prerelease 标识符比较：数字段按数值，其余按字典序，数字 < 字母（semver 规范）。 */
function comparePrereleaseIdentifier(a, b) {
  const aNum = /^\d+$/.test(a)
  const bNum = /^\d+$/.test(b)
  if (aNum && bNum) {
    const d = Number(a) - Number(b)
    return d === 0 ? 0 : d > 0 ? 1 : -1
  }
  if (aNum) return -1
  if (bNum) return 1
  if (a === b) return 0
  return a > b ? 1 : -1
}

/**
 * 语义化版本优先级比较（H57）：返回 1 / 0 / -1。
 *
 * 规则（semver §11）：数字段逐位比较；然后
 *   - 都是正式版 → 相等；
 *   - 一方有 prerelease → 有 prerelease 的**更低**（`2.0.0-beta < 2.0.0`）；
 *   - 都带 prerelease → 逐标识符比较，前缀相同则更长者更高。
 * `+build` 不参与优先级（只做标识）。
 */
/**
 * 本仓版本号把构建日期 YYMMDD 编进数字段：三段 `X.<YYMMDD>.<N>`，四段
 * `0.1.<YYMMDD>.<NN>`（见 scripts/set-version.mjs）。两种命名并存时必须按
 * `(日期, 当日序号)` 排序：否则 `0.1.261229.01` 会因 major 0 < 1 被标准 semver
 * 判成比 `1.261228.1` 旧，三段时代的客户端永远收不到四段时代的更新。
 * 普通 semver（日期位置不是 6 位数字段）返回 null，仍按标准 semver 比较。
 */
function buildOrderKey(parsed) {
    const numeric = String(parsed.raw || '')
        .split(/[-+]/)[0]
        .split('.')
        .map(Number)
    const dateIdx = numeric.findIndex(
        (n, i) => (i === 1 || i === 2) && Number.isInteger(n) && n >= 100000 && n <= 999999,
    )
    if (dateIdx < 0) return null
    const seq = dateIdx + 1 < numeric.length ? numeric[dateIdx + 1] : 0
    return {date: numeric[dateIdx], seq: Number.isFinite(seq) ? seq : 0}
}

function compareVersions(a, b) {
  const x = parseSemver(a)
  const y = parseSemver(b)
  if (!x.ok || !y.ok) {
    // 不可解析：退化到"字符串不等即视为不同"，且**不声称谁更高**（返回 0）。
    // 调用方 pickLatestRelease 会因此保留它已经选中的那个，而不是随机降级。
    return 0
  }
    const xBuild = buildOrderKey(x)
    const yBuild = buildOrderKey(y)
    if (xBuild && yBuild) {
        if (xBuild.date !== yBuild.date) return xBuild.date > yBuild.date ? 1 : -1
        if (xBuild.seq !== yBuild.seq) return xBuild.seq > yBuild.seq ? 1 : -1
    }
    for (const key of ['major', 'minor', 'patch', 'revision']) {
    const d = x[key] - y[key]
    if (d !== 0) return d > 0 ? 1 : -1
  }
  const xp = x.prerelease
  const yp = y.prerelease
  if (!xp.length && !yp.length) return 0
  if (!xp.length) return 1
  if (!yp.length) return -1
  const len = Math.max(xp.length, yp.length)
  for (let i = 0; i < len; i += 1) {
    if (i >= xp.length) return -1
    if (i >= yp.length) return 1
    const d = comparePrereleaseIdentifier(xp[i], yp[i])
    if (d !== 0) return d
  }
  return 0
}

/** 是否是预发布版本（带 prerelease 段）。 */
function isPrereleaseVersion(input) {
  const parsed = parseSemver(input)
  return parsed.ok && parsed.prerelease.length > 0
}
/**
 * 从 GitHub Releases API 的列表里挑最新的**可升级**版本。
 *
 * - 草稿排除（API 对未授权请求本来也不返回草稿，这里是第二道保险）；
 * - 必须带 `latest.yml`：没有清单就没有 SHA-512，下载阶段会拒绝执行；
 * - 只按版本号取最大者，**不**因 `prerelease` 标记降级 —— 本仓的发布全部是
 *   预发布（未签名），按 GitHub 的"稳定版优先"语义筛一次就等于"永远没有更新"。
 *   预发布标记只影响 `/releases/latest` 的指向，不影响它能不能装。
 */
/**
 * 返回所有可安装的候选 release，按版本号从高到低排序（已排除草稿、缺清单、
 * 撤回、渠道不允许的预发布与不比当前版本新的版本）。调用方通常逐个尝试其
 * `latest.yml`，直到拿到一份通过严格校验的清单。
 *
 * - `assetsKnown === false`（Atom feed 不列资产）时不能因缺 `latest.yml` 而淘汰；
 *   清单是否真实存在由调用方按 tag 下载并严格校验（404/非法就继续下一个）。
 * - 只有显式 `channel: 'stable'` 才过滤预发布；其余（空 / prerelease / beta / 任意
 *   命名渠道）都接受预发布 —— 本仓发版常态就是预发布，把未知渠道当 stable 会让
 *   客户端永远看不到更新。
 * - pin 只接受被钉住的那个 tag，且不允许把比 pin 更新的客户端降级；当前版本恰好
 *   就是 pin 时仍返回它（维持既有语义）。
 */
function selectReleaseCandidates(releases, options = {}) {
  const list = Array.isArray(releases) ? releases : []
  const channel = options.channel ? String(options.channel).toLowerCase() : ''
    const allowPrerelease = channel !== 'stable' || options.allowPrerelease === true
  // 撤回名单按 **semver 规范化后**比较：`v2.2.0` 与 `2.2.0` 是同一个版本。
  const normalizeTag = t => {
    const parsed = parseSemver(t)
    return parsed.ok ? parsed.raw.toLowerCase() : String(t || '').trim().toLowerCase()
  }
  const withdrawn = new Set(
    (Array.isArray(options.withdrawn) ? options.withdrawn : []).map(normalizeTag),
  )
  const pinned = String(options.pin || '').trim()
  const current = String(options.current || '').trim()

  const candidates = list
    .filter(r => r && r.draft !== true && typeof r.tag_name === 'string' && r.tag_name.trim())
      .map(r => {
          // Atom feed 不列资产：只有明确标了 assetsKnown=false 的来源才跳过清单资产检查。
          const assetsKnown = r.assetsKnown !== false
          return {
              tag: r.tag_name.trim(),
              htmlUrl: typeof r.html_url === 'string' ? r.html_url : '',
              prerelease: r.prerelease === true,
              assetsKnown,
              hasManifest:
                  !assetsKnown ||
                  (Array.isArray(r.assets) &&
                      r.assets.some(a => a && typeof a.name === 'string' && a.name.toLowerCase() === 'latest.yml')),
          }
      })
    .filter(r => r.hasManifest)
    // H57：撤回的版本绝不进候选 —— 撤回的语义是"这个包有问题"，
    // 光靠 tag 排序永远绕不过它（旧实现只按版本号取最大）。
    .filter(r => !withdrawn.has(normalizeTag(r.tag)))
    // H57：channel 语义 —— stable 渠道不接受带 prerelease 段的版本。
    // 默认仍是"接受"（本仓发布全是 prerelease，见文件头注释），
    // 但显式传 channel=stable 时必须真的过滤，否则这个参数就是摆设。
    .filter(r => allowPrerelease || !isPrereleaseVersion(r.tag))

    if (!candidates.length) return []

    // H57：pin 语义 —— 被 pin 的版本不自动"升级"到别的版本，也不自动降级到比
    // 当前客户端更旧的版本。只有当候选里**恰好**存在被 pin 的那个 tag 时才返回它，
    // 否则视为"没有可升级项"。
  if (pinned) {
    const exact = candidates.find(c => c.tag.toLowerCase() === pinned.toLowerCase())
      if (!exact) return []
      if (current && compareVersions(exact.tag, current) < 0) return []
      return [exact]
  }

    const sorted = [...candidates].sort((a, b) => compareVersions(b.tag, a.tag))
    // 不降级：候选不比当前版本新时，什么都不做（返回空由调用方当成"已是最新"）。
  // 旧实现只取"最大"，在清单里混进旧 tag 时会把用户**降级**到旧包。
    return current ? sorted.filter(c => compareVersions(c.tag, current) > 0) : sorted
}

function pickLatestRelease(releases, options = {}) {
    return selectReleaseCandidates(releases, options)[0] || null
}

/**
 * 解析 GitHub Releases 的 Atom feed（`https://github.com/<repo>/releases.atom`）。
 *
 * feed 不列资产清单：标 `assetsKnown: false` 让选择器不因缺 `latest.yml` 淘汰该 tag，
 * 清单是否真的存在由调用方按 tag 逐个下载并严格校验（404/非法就回退下一个候选，
 * 不会因为最新的 tag 忘了上传资产而卡死所有可安装版本）。
 * 非 feed 文本（例如 200 的错误页）返回空数组，由调用方决定是否回退到 REST API。
 */
function parseReleasesAtom(xml) {
  const text = String(xml || '')
  if (!/<feed[\s>]/i.test(text)) return []
  const releases = []
  const seen = new Set()
  const entryRe = /<entry[\s>][\s\S]*?<\/entry>/gi
  let block
  while ((block = entryRe.exec(text)) !== null) {
    const link = /<link\b[^>]*\bhref="([^"]+)"/i.exec(block[0])
    if (!link) continue
    const href = link[1].replace(/&amp;/g, '&')
    // 只认 github.com 的发布页链接；后续展示/下载地址都用固定 repo 重新拼装。
    if (!/^https:\/\/github\.com\//i.test(href)) continue
    const match = /\/releases\/tag\/([^"?#]+)/.exec(href)
    if (!match) continue
    let tag = match[1]
    try {
      tag = decodeURIComponent(tag)
    } catch (_) {
      // 非法 percent-encoding：保留原样，地址拼接处会再 encodeURIComponent。
    }
    tag = tag.trim()
    if (!tag) continue
    const key = tag.toLowerCase()
    if (seen.has(key)) continue
    seen.add(key)
    releases.push({
      tag_name: tag,
      html_url: href,
      draft: false,
      prerelease: isPrereleaseVersion(tag),
        assets: [],
        assetsKnown: false,
    })
  }
  return releases
}

/** 指定 tag 的清单地址（草稿/预发布也能用，不经过 /releases/latest） */
function manifestUrlForTag(repo, tag) {
  return `https://github.com/${repo}/releases/download/${encodeURIComponent(tag)}/latest.yml`
}

/** 指定 tag 的安装包地址；tag 缺省时沿用 /releases/latest 语义 */
function installerUrlForTag(repo, tag, file) {
  const dir = tag
    ? `releases/download/${encodeURIComponent(tag)}`
    : 'releases/latest/download'
  return `https://github.com/${repo}/${dir}/${encodeURIComponent(file)}`
}

/** 安装包签名资产地址：同一 release 下 `<installer>.sig`（仅限 GitHub HTTPS 发布地址）。 */
function signatureUrlForInstaller(installerUrl) {
    const raw = String(installerUrl || '').trim()
    if (!raw) return ''
    try {
        const url = new URL(raw)
        if (url.protocol !== 'https:' || url.hostname.toLowerCase() !== 'github.com') return ''
        url.pathname = `${url.pathname}.sig`
        url.search = ''
        url.hash = ''
        return url.toString()
    } catch {
        return ''
    }
}

module.exports = {
    signatureUrlForInstaller,
  parseSemver,
  isPrereleaseVersion,
  comparePrereleaseIdentifier,
  parseLatestYml,
  compareVersions,
    selectReleaseCandidates,
  pickLatestRelease,
  parseReleasesAtom,
  manifestUrlForTag,
  installerUrlForTag,
}
