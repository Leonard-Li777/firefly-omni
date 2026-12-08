// @win-archive-contract: v1
/**
 * 下载预编译 MuPDF 静态库脚本 (download-libmupdf.js)
 * 目的：从 firefly-omni 仓库的 ci-resources Release 下载预编译好的
 * libmupdf 静态库（libmupdf-out/：*.a / *.lib + include/），解压到
 * omni 的构建期缓存 apps/omni/build/presetResources/libmupdf/<suffix>/，
 * 供 Rust build script 以 MUPDF_LIB 环境变量引用（见 omni-pro-release.yml / omni-ce-release.yml）。
 *
 * 落点契约：docs/developer/architecture/multi-product-resource-placement-plan.md §4.4
 * —— presetResources 只有 libmupdf/<platform-arch> 与 libclang 两个合法子目录，
 * 旧的摊平布局（libmupdf 根部直接放 include 与 *.lib）与 build/libmupdf/<suffix>
 * 已废止，本脚本不再向那两处写入。
 *
 * 用法:
 *   node scripts/download-libmupdf.js --asset <asset> [--force]
 *
 * 参数:
 *   --asset   上游资产名（必填），如 libmupdf-windows-x86_64.zip
 *   --repo    仓库坐标（默认 Leonard-Li777/firefly-omni）
 *   --tag     Release tag（默认 ci-resources）
 *   --force   忽略已有目标目录强制重新下载部署
 *
 * 环境变量:
 *   GITHUB_TOKEN   私有/受限下载时的认证令牌（可选）
 *
 * 资产名 → 部署后缀映射：
 *   libmupdf-windows-x86_64.zip    → windows-x86_64
 *   libmupdf-macos-universal.tar.gz → macos-x86_64 + macos-aarch64（通用库双份）
 *   libmupdf-linux-x86_64.tar.gz   → linux-x86_64
 *   libmupdf-linux-aarch64.tar.gz  → linux-aarch64
 *
 * 下载失败时兜底：若单源缓存目录下已有任一平台后缀可用（例如
 * libmupdf/windows-x86_64），则复用它部署本次目标后缀，保证纯离线环境
 * 仍可完成同平台构建，不再依赖已废止的摊平 vendored 目录。
 */

const fs = require('fs')
const path = require('path')
const os = require('os')
const crypto = require('crypto')
const { spawnSync } = require('child_process')
const { Readable } = require('stream')

const OMNI_ROOT = path.resolve(__dirname, '..')
const DEFAULT_REPO = 'Leonard-Li777/firefly-resources-private'
const DEFAULT_TAG = 'bundled'
const ALLOWED_REDIRECT_HOSTS = ['.githubusercontent.com', '.blob.core.windows.net']

function assertSafeRedirectUrl(locationUrl) {
  const parsed = new URL(locationUrl)
  if (parsed.protocol !== 'https:') {
    throw new Error(`ERR_REDIRECT_NON_HTTPS: 拒绝非 HTTPS 302 跳转: ${locationUrl}`)
  }
  const host = parsed.hostname.toLowerCase()
  const ok = ALLOWED_REDIRECT_HOSTS.some(suffix => host.endsWith(suffix))
  if (!ok) {
    throw new Error(`ERR_REDIRECT_HOST_FORBIDDEN: 302 跳转主机不在白名单中: ${host}`)
  }
  return parsed.toString()
}
/** 构建期缓存根：presetResources/libmupdf（其下按平台后缀分目录） */
const MUPDF_CACHE_ROOT = path.join(OMNI_ROOT, 'build', 'presetResources', 'libmupdf')

// 资产名 → 目标部署后缀映射（宿主 omni-build matrix 的 artifact_suffix）
const SUFFIX_MAP = {
  'libmupdf-windows-x86_64.zip': ['windows-x86_64'],
  'libmupdf-macos-universal.tar.gz': ['macos-x86_64', 'macos-aarch64'],
  'libmupdf-linux-x86_64.tar.gz': ['linux-x86_64'],
  'libmupdf-linux-aarch64.tar.gz': ['linux-aarch64']
}

function log(msg) {
  // eslint-disable-next-line no-console
  console.log(`[libmupdf] ${msg}`)
}

function ensureDir(dir) {
  fs.mkdirSync(dir, { recursive: true })
}

/**
 * 判断目录内是否包含 MuPDF 静态库（*.a / *.lib）或其头文件目录
 * @param {string} dir 目录
 * @returns {boolean}
 */
function hasStaticLib(dir) {
  if (!fs.existsSync(dir)) return false
  try {
    const entries = fs.readdirSync(dir)
    return entries.some(f => /\.(a|lib)$/.test(f) || f === 'include')
  } catch (e) {
    return false
  }
}

/**
 * 缓存目录是否**可用于构建**：静态库与规范嵌套头文件缺一不可。
 * 只判 `include/` 目录存在会让「头文件被摊平到根部」的残骸通过，随后
 * wrapper.c 的 `#include <mupdf/fitz.h>` 照样失败。
 * @param {string} dir 目录
 * @returns {boolean}
 */
function hasReadyMupdf(dir) {
  if (!hasStaticLib(dir)) return false
  return (
    fs.existsSync(path.join(dir, 'include', 'mupdf', 'fitz.h')) ||
    fs.existsSync(path.join(dir, 'mupdf', 'fitz.h'))
  )
}

/** 统一临时/旧/孤儿/探针残留正则常量（与 §3.1 全仓对齐） */
const RESIDUAL_ARTIFACT_REGEX = /\.(tmp|old|orphan|probe)-[0-9a-f]{8}(\.zip)?$/
const WINDOWS_RESERVED_NAME_RE = /^(CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|COM[1-9]|LPT[1-9])(\..*)?$/i
const DEFAULT_EXTRACT_TIMEOUT_MS = 300_000
const PS_MAX_PATH_LENGTH = 240

function randomHex8() {
  return crypto.randomBytes(4).toString('hex')
}

function createTerminalError(message, code = 'ARCHIVE_SECURITY_VIOLATION', extra = {}) {
  const err = new Error(message)
  err.code = code
  err.isTerminal = true
  Object.assign(err, extra)
  return err
}

function resolveWinTarExe(opts = {}) {
  const existsSync = opts.existsSync || fs.existsSync
  const arch = opts.arch || process.arch
  const systemRoot =
    opts.systemRoot || process.env.SystemRoot || process.env.WINDIR || 'C:\\Windows'
  if (arch === 'ia32') {
    const sysnative = path.win32.join(systemRoot, 'Sysnative', 'tar.exe')
    if (existsSync(sysnative)) return sysnative
  }
  const sys32 = path.win32.join(systemRoot, 'System32', 'tar.exe')
  if (existsSync(sys32)) return sys32
  return null
}

function resolveWinPowerShellExe(opts = {}) {
  const existsSync = opts.existsSync || fs.existsSync
  const arch = opts.arch || process.arch
  const systemRoot =
    opts.systemRoot || process.env.SystemRoot || process.env.WINDIR || 'C:\\Windows'
  if (arch === 'ia32') {
    const sysnative = path.win32.join(
      systemRoot,
      'Sysnative',
      'WindowsPowerShell',
      'v1.0',
      'powershell.exe'
    )
    if (existsSync(sysnative)) return sysnative
  }
  const sys32 = path.win32.join(
    systemRoot,
    'System32',
    'WindowsPowerShell',
    'v1.0',
    'powershell.exe'
  )
  if (existsSync(sys32)) return sys32
  throw createTerminalError(
    `未找到系统 PowerShell 5.1 可执行文件: ${sys32}`,
    'ARCHIVE_POWERSHELL_NOT_FOUND'
  )
}

function buildCleanPsEnv(baseEnv = process.env, extra = {}) {
  const cleaned = {}
  for (const [k, v] of Object.entries(baseEnv || {})) {
    if (k.toLowerCase() === 'psmodulepath') continue
    cleaned[k] = v
  }
  return { ...cleaned, ...extra }
}

function isMetadataEntryPath(normalizedPath) {
  if (!normalizedPath) return false
  const parts = normalizedPath.split('/')
  if (parts[0] === '__MACOSX') return true
  const base = parts[parts.length - 1]
  return base.startsWith('._')
}

/**
 * 唯一归档条目路径归一化与安全校验（§3.1）
 * @param {string} rawPath 原始条目路径
 * @param {string} [platform] 目标平台
 * @returns {{ normalized: string, segments: string[], isDir: boolean, isRootDir: boolean }}
 */
function normalizeArchiveEntryPath(rawPath, platform = process.platform) {
  if (typeof rawPath !== 'string' || rawPath.length === 0) {
    throw createTerminalError('归档条目路径为空或非法')
  }
  if (/[\u0000-\u001f]/.test(rawPath)) {
    throw createTerminalError(`归档条目包含控制字符或 NUL: ${JSON.stringify(rawPath)}`)
  }
  // 拒绝 UNC / Windows 设备命名空间 / 绝对路径 / Windows 根相对路径 / 盘符路径
  if (rawPath.startsWith('\\\\?\\') || rawPath.startsWith('\\\\.\\') || rawPath.startsWith('//')) {
    throw createTerminalError(`归档条目包含 UNC 或设备命名空间: ${rawPath}`)
  }
  if (rawPath.startsWith('/') || rawPath.startsWith('\\')) {
    throw createTerminalError(`归档条目为绝对路径或根相对路径: ${rawPath}`)
  }
  if (/^[A-Za-z]:/.test(rawPath)) {
    throw createTerminalError(`归档条目包含 Windows 盘符: ${rawPath}`)
  }

  let p = rawPath.replace(/\\/g, '/')
  const isDir = p.endsWith('/')
  if (isDir) {
    p = p.slice(0, -1)
  }
  while (p.startsWith('./')) {
    p = p.slice(2)
  }
  if (p === '' || p === '.') {
    return { normalized: '', segments: [], isDir: true, isRootDir: true }
  }

  const segments = p.split('/')
  for (const seg of segments) {
    if (seg === '') {
      throw createTerminalError(`归档条目包含中间空段: ${rawPath}`)
    }
    if (seg === '..' || seg === '.') {
      throw createTerminalError(`归档条目包含非法相对路径段 (${seg}): ${rawPath}`)
    }
    if (platform === 'win32') {
      if (seg.includes(':')) {
        throw createTerminalError(`归档条目包含 NTFS ADS 冒号: ${rawPath}`)
      }
      if (/[ .]$/.test(seg)) {
        throw createTerminalError(`归档条目包含 Windows 禁止的尾随空格或点: ${rawPath}`)
      }
      if (WINDOWS_RESERVED_NAME_RE.test(seg)) {
        throw createTerminalError(`归档条目命中 Windows 保留设备名 (${seg}): ${rawPath}`)
      }
    }
  }
  return {
    normalized: segments.join('/'),
    segments,
    isDir,
    isRootDir: false
  }
}

function resolveCanonicalPath(targetPath, platform = process.platform) {
  const abs = path.resolve(targetPath)
  const realpathFn =
    platform === 'win32' && typeof fs.realpathSync.native === 'function'
      ? fs.realpathSync.native
      : fs.realpathSync
  const tail = []
  let cur = abs
  while (true) {
    if (fs.existsSync(cur)) {
      const real = realpathFn(cur)
      return tail.length > 0 ? path.join(real, ...tail.reverse()) : real
    }
    const parent = path.dirname(cur)
    if (parent === cur) {
      return abs
    }
    tail.push(path.basename(cur))
    cur = parent
  }
}

/**
 * 边界感知根目录 containment 校验（防 root-evil 前缀绕过、8.3 短名与盘符根 C:\）
 */
function isWithinRoot(root, candidate, platform = process.platform) {
  const sep = platform === 'win32' ? '\\' : '/'
  let normRoot = resolveCanonicalPath(root, platform)
  let normCand = resolveCanonicalPath(candidate, platform)
  if (platform === 'win32') {
    normRoot = normRoot.replace(/\//g, '\\')
    normCand = normCand.replace(/\//g, '\\')
    while (normRoot.length > 1 && normRoot.endsWith('\\') && !/^[A-Za-z]:\\$/.test(normRoot)) {
      normRoot = normRoot.slice(0, -1)
    }
    while (normCand.length > 1 && normCand.endsWith('\\') && !/^[A-Za-z]:\\$/.test(normCand)) {
      normCand = normCand.slice(0, -1)
    }
    const r = normRoot.toLowerCase()
    const c = normCand.toLowerCase()
    const prefix = r.endsWith('\\') ? r : r + sep
    return c === r || c.startsWith(prefix)
  }
  while (normRoot.length > 1 && normRoot.endsWith('/')) {
    normRoot = normRoot.slice(0, -1)
  }
  if (normRoot === '/') {
    return normCand.startsWith('/')
  }
  return normCand === normRoot || normCand.startsWith(normRoot + sep)
}

function runSubprocessSync(cmd, args, options = {}) {
  const spawnFn = options.spawnSync || spawnSync
  const res = spawnFn(cmd, args, {
    stdio: 'pipe',
    encoding: 'utf8',
    shell: false,
    windowsHide: true,
    timeout: options.timeoutMs || DEFAULT_EXTRACT_TIMEOUT_MS,
    env: options.env || process.env,
    maxBuffer: 64 * 1024 * 1024
  })
  const spawnError = res.error || null
  const timedOut = Boolean(spawnError && spawnError.code === 'ETIMEDOUT')
  return {
    exitCode: typeof res.status === 'number' ? res.status : null,
    signal: res.signal || null,
    timedOut,
    spawnError,
    stdout: typeof res.stdout === 'string' ? res.stdout : (res.stdout || '').toString('utf8'),
    stderr: typeof res.stderr === 'string' ? res.stderr : (res.stderr || '').toString('utf8')
  }
}

function parseTarListOutput(stdout) {
  const entries = []
  const lines = String(stdout || '').split(/\r?\n/)
  const bsdtarRe =
    /^([-dlhbcps])[rwxstST-]{9}[@+.]?\s+\d+\s+\S+\s+\S+\s+(\d+)\s+(?:\S+\s+\d{1,2}|\d{1,2}\s+\S+)\s+(?:\d{2}:\d{2}|\d{4})\s+(.+)$/
  const gnutarRe =
    /^([-dlhbcps])[rwxstST-]{9}[@+.]?\s+\S+\s+(\d+)\s+\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}(?::\d{2})?\s+(.+)$/
  const deviceOrSpecialRe = /^([hbcps])[rwxstST-]{9}[@+.]?\s+(.+)$/

  for (const rawLine of lines) {
    const line = rawLine.trimEnd()
    if (!line.trim()) continue
    let m = line.match(bsdtarRe) || line.match(gnutarRe)
    if (m) {
      const type = m[1]
      const size = BigInt(m[2])
      let namePart = m[3]
      let linkTarget = null
      if (type === 'l' || type === 'h') {
        const sep = type === 'l' ? ' -> ' : ' link to '
        const idx = namePart.indexOf(sep)
        if (idx !== -1) {
          linkTarget = namePart.slice(idx + sep.length)
          namePart = namePart.slice(0, idx)
        }
      }
      entries.push({ type, size, rawPath: namePart, linkTarget })
      continue
    }
    const devM = line.match(deviceOrSpecialRe)
    if (devM) {
      entries.push({ type: devM[1], size: 0n, rawPath: devM[2], linkTarget: null })
      continue
    }
    throw createTerminalError(
      `无法解析 tar -tvf 输出行（Fail-Closed）: ${line}`,
      'ARCHIVE_PARSE_ERROR'
    )
  }
  return entries
}

function parseUnzipZOutput(stdout) {
  const entries = []
  const lines = String(stdout || '').split(/\r?\n/)
  const entryRe =
    /^([-dlhbcps])(?:[rwxstST-]{9}|[rwxahsAHS-]{6})\s+\S+\s+\S+\s+(\d+)\s+\S+\s+\S+\s+\d{2}-[A-Za-z]{3}-\d{2}\s+\d{2}:\d{2}\s+(.+)$/
  for (const rawLine of lines) {
    const line = rawLine.trimEnd()
    if (!line.trim()) continue
    if (
      /^Archive:\s/.test(line) ||
      /^Zip file size:\s/.test(line) ||
      /^\d+\s+files?,\s/.test(line) ||
      /^Empty zipfile\.?$/i.test(line)
    ) {
      continue
    }
    const m = line.match(entryRe)
    if (!m) {
      throw createTerminalError(
        `无法解析 unzip -Z 输出行（Fail-Closed）: ${line}`,
        'ARCHIVE_PARSE_ERROR'
      )
    }
    entries.push({
      type: m[1],
      size: BigInt(m[2]),
      rawPath: m[3],
      linkTarget: null
    })
  }
  return entries
}

function inspectArchiveEntries(archivePath, opts = {}) {
  const platform = opts.platform || process.platform
  const format = opts.format || (archivePath.endsWith('.zip') ? 'zip' : 'tar.gz')
  const timeoutMs = opts.timeoutMs || DEFAULT_EXTRACT_TIMEOUT_MS
  const env = { ...process.env, LANG: 'C.UTF-8', LC_ALL: 'C.UTF-8' }

  if (format === 'zip' && platform === 'linux') {
    const res = runSubprocessSync('unzip', ['-Z', archivePath], {
      ...opts,
      env: { ...process.env, LC_ALL: 'C', LANG: 'C' },
      timeoutMs
    })
    if (res.spawnError && res.spawnError.code === 'ENOENT') {
      throw createTerminalError(
        'Linux 缺少 unzip 命令，无法执行 .zip 安全预检',
        'ARCHIVE_MISSING_DEPENDENCY'
      )
    }
    if (res.timedOut) {
      throw createTerminalError(`unzip -Z 预检超时: ${archivePath}`, 'ARCHIVE_TIMEOUT')
    }
    if (res.spawnError || res.exitCode === null || res.exitCode >= 2) {
      throw new Error(
        `unzip -Z 预检失败 (exit=${res.exitCode}): ${(res.stderr || res.stdout || '').trim()}`
      )
    }
    return parseUnzipZOutput(res.stdout)
  }

  let tarCmd = 'tar'
  if (platform === 'win32') {
    tarCmd = opts.tarExe || resolveWinTarExe(opts)
    if (!tarCmd) {
      throw new Error('Windows 系统缺少 System32\\tar.exe')
    }
  }
  const tarArgs = format === 'tar.gz' ? ['-tzvf', archivePath] : ['-tvf', archivePath]
  const res = runSubprocessSync(tarCmd, tarArgs, { ...opts, env, timeoutMs })
  if (res.timedOut) {
    throw createTerminalError(`tar 预检超时: ${archivePath}`, 'ARCHIVE_TIMEOUT')
  }
  if (res.spawnError || res.exitCode !== 0) {
    throw new Error(
      `tar 预检失败 (exit=${res.exitCode}): ${(res.stderr || res.stdout || (res.spawnError && res.spawnError.message) || '').trim()}`
    )
  }
  return parseTarListOutput(res.stdout)
}

function isAllowedPosixSharedLibSymlink(normalizedPath, linkTarget) {
  const base = path.posix.basename(normalizedPath)
  if (!/(\.so(\.\d+)*|\.dylib)$/i.test(base)) return false
  if (!linkTarget || linkTarget.startsWith('/') || linkTarget.startsWith('\\')) return false
  const dir = path.posix.dirname(normalizedPath)
  const resolved = path.posix.normalize(dir === '.' ? linkTarget : path.posix.join(dir, linkTarget))
  if (resolved === '..' || resolved.startsWith('../') || resolved.startsWith('/')) return false
  return true
}

/**
 * 校验归档条目安全性并计算预期非目录非元数据条目总数与展开总大小
 */
function assertSafeArchiveEntries(entries, opts = {}) {
  const platform = opts.platform || process.platform
  const format = opts.format || 'zip'
  const seenFiles = new Set()
  const seenDirs = new Set()
  const seenCaseInsensitive = new Map()
  let expectedEntryCount = 0
  let declaredTotalBytes = 0n

  for (const entry of entries) {
    if (!['-', 'd', 'l'].includes(entry.type)) {
      throw createTerminalError(
        `归档包含禁止条目类型 (${entry.type}): ${entry.rawPath}`,
        'ARCHIVE_SECURITY_VIOLATION'
      )
    }
    const norm = normalizeArchiveEntryPath(entry.rawPath, platform)
    if (norm.isRootDir) continue

    if (entry.type === 'l') {
      if (platform === 'win32' || format === 'zip') {
        throw createTerminalError(
          `拒绝归档符号链接条目: ${entry.rawPath}`,
          'ARCHIVE_SECURITY_VIOLATION'
        )
      }
      if (!isAllowedPosixSharedLibSymlink(norm.normalized, entry.linkTarget)) {
        throw createTerminalError(
          `拒绝非版本化共享库或越界符号链接: ${entry.rawPath} -> ${entry.linkTarget}`,
          'ARCHIVE_SECURITY_VIOLATION'
        )
      }
    }

    const isDirEntry = entry.type === 'd' || norm.isDir
    const p = norm.normalized

    // 校验同归档文件/目录前缀冲突
    if (isDirEntry) {
      if (seenFiles.has(p)) {
        throw createTerminalError(`归档存在文件与目录同名冲突: ${p}`, 'ARCHIVE_SECURITY_VIOLATION')
      }
      seenDirs.add(p)
    } else {
      if (seenDirs.has(p)) {
        throw createTerminalError(`归档存在文件与目录同名冲突: ${p}`, 'ARCHIVE_SECURITY_VIOLATION')
      }
      seenFiles.add(p)
    }

    // 校验祖先段不能与已记录文件冲突
    for (let i = 1; i < norm.segments.length; i++) {
      const ancestor = norm.segments.slice(0, i).join('/')
      if (seenFiles.has(ancestor)) {
        throw createTerminalError(
          `归档存在文件/目录前缀冲突: ${ancestor} 与 ${p}`,
          'ARCHIVE_SECURITY_VIOLATION'
        )
      }
      seenDirs.add(ancestor)
    }

    if (platform === 'win32') {
      const lower = p.toLowerCase()
      const prev = seenCaseInsensitive.get(lower)
      if (prev && prev !== p) {
        throw createTerminalError(
          `归档存在 Windows 大小写不敏感路径碰撞: ${prev} 与 ${p}`,
          'ARCHIVE_SECURITY_VIOLATION'
        )
      }
      seenCaseInsensitive.set(lower, p)
    }

    if (!isDirEntry && !isMetadataEntryPath(p)) {
      expectedEntryCount += 1
      if (typeof entry.size === 'bigint' && entry.size > 0n) {
        declaredTotalBytes += entry.size
      }
    }
  }

  return { expectedEntryCount, declaredTotalBytes }
}

function runWriteProbe(probeBasePath) {
  const probePath = `${probeBasePath}.probe-${randomHex8()}`
  try {
    fs.writeFileSync(probePath, '1')
  } catch (err) {
    throw createTerminalError(
      `解压前同卷写探针失败 (${err.code || err.message}): ${probePath}`,
      err.code || 'ARCHIVE_PROBE_FAILED'
    )
  } finally {
    try {
      fs.rmSync(probePath, { force: true })
    } catch {
      // 忽略探针清理失败
    }
  }
}

function assertSufficientDiskSpace(dirPath, declaredTotalBytes, opts = {}) {
  if (!declaredTotalBytes || declaredTotalBytes <= 0n) return
  const statfsFn = opts.statfsSync || fs.statfsSync
  if (typeof statfsFn !== 'function') return
  let st
  try {
    st = statfsFn(dirPath)
  } catch {
    return
  }
  const available = BigInt(st.bavail) * BigInt(st.bsize)
  const required = (declaredTotalBytes * 11n + 9n) / 10n
  if (available < required) {
    throw createTerminalError(
      `磁盘可用空间不足: 需要 ${required} bytes，可用 ${available} bytes`,
      'ENOSPC'
    )
  }
}

function makeWritableRecursive(targetPath) {
  if (!fs.existsSync(targetPath)) return
  let lst
  try {
    lst = fs.lstatSync(targetPath)
  } catch {
    return
  }
  if (lst.isSymbolicLink()) return
  if (lst.isDirectory()) {
    try {
      fs.chmodSync(targetPath, 0o777)
    } catch {
      // ignore
    }
    let children = []
    try {
      children = fs.readdirSync(targetPath)
    } catch {
      children = []
    }
    for (const child of children) {
      makeWritableRecursive(path.join(targetPath, child))
    }
  } else {
    try {
      fs.chmodSync(targetPath, 0o666)
    } catch {
      // ignore
    }
  }
}

function removeDirSafe(dirPath) {
  if (!dirPath || !fs.existsSync(dirPath)) return
  makeWritableRecursive(dirPath)
  fs.rmSync(dirPath, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 })
}

function renameWithAvRetry(src, dst, opts = {}) {
  const renameFn = opts.renameSync || fs.renameSync
  const maxAttempts = opts.maxAttempts || 5
  const baseDelayMs = opts.baseDelayMs || 100
  let lastErr
  for (let i = 0; i < maxAttempts; i++) {
    try {
      renameFn(src, dst)
      return
    } catch (err) {
      lastErr = err
      if (!['EPERM', 'EBUSY', 'EACCES'].includes(err.code) || i === maxAttempts - 1) {
        throw err
      }
      const until = Date.now() + baseDelayMs * (i + 1)
      while (Date.now() < until) {
        // 同步退避等待 AV 释放句柄
      }
    }
  }
  throw lastErr
}

function installNewDirectory(tempDir, targetDir, opts = {}) {
  ensureDir(path.dirname(targetDir))
  try {
    renameWithAvRetry(tempDir, targetDir, opts)
  } catch (err) {
    if (err.code !== 'EXDEV') throw err
    try {
      fs.cpSync(tempDir, targetDir, { recursive: true })
    } catch (cpErr) {
      try {
        removeDirSafe(targetDir)
      } catch {
        // ignore
      }
      throw cpErr
    }
    try {
      removeDirSafe(tempDir)
    } catch {
      // ignore
    }
  }
}

/**
 * 替换既有目录：三步交换 + 失败回滚 + 回滚失败保护唯一恢复副本 oldPath
 */
function replaceDirectory(tempDir, targetDir, opts = {}) {
  if (!fs.existsSync(targetDir)) {
    installNewDirectory(tempDir, targetDir, opts)
    return
  }
  const oldPath = `${targetDir}.old-${randomHex8()}`
  let canDeleteOld = true
  let movedOld = false
  try {
    renameWithAvRetry(targetDir, oldPath, opts)
    movedOld = true
    try {
      installNewDirectory(tempDir, targetDir, opts)
    } catch (swapErr) {
      try {
        removeDirSafe(targetDir)
      } catch {
        // ignore partial target cleanup error
      }
      try {
        renameWithAvRetry(oldPath, targetDir, opts)
        movedOld = false
      } catch (rollbackErr) {
        canDeleteOld = false
        const fatal = new Error(
          `[FATAL] 目录替换失败且回滚失败，已保留唯一恢复副本 ${oldPath}: ${rollbackErr.message}`
        )
        fatal.code = rollbackErr.code || 'ARCHIVE_ROLLBACK_FAILED'
        fatal.oldPath = oldPath
        fatal.targetPath = targetDir
        fatal.cause = swapErr
        throw fatal
      }
      throw swapErr
    }
  } finally {
    if (movedOld && canDeleteOld) {
      try {
        removeDirSafe(oldPath)
      } catch (cleanErr) {
        log(`ERROR: 清理旧目录失败（不影响主流程）: ${oldPath}: ${cleanErr.message}`)
      }
    }
  }
}

function collectBusinessFiles(dir) {
  const files = []
  function walk(cur) {
    for (const name of fs.readdirSync(cur)) {
      if (
        name === '__MACOSX' ||
        name === 'Thumbs.db' ||
        name === 'desktop.ini' ||
        name.startsWith('.')
      ) {
        continue
      }
      const full = path.join(cur, name)
      const lst = fs.lstatSync(full)
      if (lst.isSymbolicLink()) continue
      if (lst.isDirectory()) {
        walk(full)
      } else if (lst.isFile() && lst.size > 0) {
        files.push(full)
      }
    }
  }
  if (fs.existsSync(dir)) walk(dir)
  return files
}

function verifyExtractedFiles(tempDir, expectedEntryCount, opts = {}) {
  const platform = opts.platform || process.platform
  const format = opts.format || 'zip'
  let actualCount = 0

  function walk(cur) {
    for (const name of fs.readdirSync(cur)) {
      const full = path.join(cur, name)
      const relPosix = path.relative(tempDir, full).replace(/\\/g, '/')
      const lst = fs.lstatSync(full)

      if (lst.isSymbolicLink()) {
        if (platform === 'win32' || format === 'zip') {
          throw createTerminalError(`解压后发现禁止的符号链接/重解析点: ${relPosix}`)
        }
        const linkTarget = fs.readlinkSync(full)
        if (!isAllowedPosixSharedLibSymlink(relPosix, linkTarget)) {
          throw createTerminalError(
            `解压后发现越界或非版本化共享库软链: ${relPosix} -> ${linkTarget}`
          )
        }
        let targetStat
        try {
          const realTarget = fs.realpathSync(full)
          if (!isWithinRoot(tempDir, realTarget, platform)) {
            throw createTerminalError(`软链目标逃逸临时根: ${relPosix} -> ${realTarget}`)
          }
          targetStat = fs.statSync(realTarget)
        } catch (err) {
          if (err.isTerminal) throw err
          throw createTerminalError(`解压后发现悬空或循环软链: ${relPosix}`)
        }
        if (!targetStat.isFile()) {
          throw createTerminalError(`软链目标非常规文件: ${relPosix}`)
        }
        if (!isMetadataEntryPath(relPosix)) {
          actualCount += 1
        }
        continue
      }

      if (!isWithinRoot(tempDir, full, platform)) {
        throw createTerminalError(`落盘路径越界临时根: ${full}`)
      }

      if (lst.isDirectory()) {
        walk(full)
      } else if (lst.isFile()) {
        if (!isMetadataEntryPath(relPosix)) {
          actualCount += 1
        }
      } else {
        throw createTerminalError(`落盘非常规文件类型: ${relPosix}`)
      }
    }
  }

  walk(tempDir)

  if (typeof expectedEntryCount === 'number' && actualCount !== expectedEntryCount) {
    throw new Error(
      `解压条目数不闭合: 预期 ${expectedEntryCount}，实际落盘 ${actualCount} (${tempDir})`
    )
  }
  const businessFiles = collectBusinessFiles(tempDir)
  if (businessFiles.length === 0) {
    throw new Error(`归档解压后无有效非空业务文件: ${tempDir}`)
  }
  return { actualCount, businessFiles }
}

function buildPs51ExtractScript() {
  return [
    '$OutputEncoding = [Text.Encoding]::UTF8',
    '[Console]::OutputEncoding = [Text.Encoding]::UTF8',
    "$ErrorActionPreference = 'Stop'",
    'try {',
    '  Add-Type -AssemblyName System.IO.Compression.FileSystem',
    '  $archive = $env:FF_ARCHIVE',
    '  $dest = $env:FF_DEST',
    '  $destRaw = [IO.Path]::GetFullPath($dest)',
    "  $destFull = if ($destRaw -match '^[A-Za-z]:\\\\$') { $destRaw } else { $destRaw.TrimEnd('\\') }",
    "  $destPrefix = if ($destFull.EndsWith('\\')) { $destFull } else { $destFull + '\\' }",
    "  $reservedRe = '^(CON|PRN|AUX|NUL|CONIN\\$|CONOUT\\$|COM[1-9]|LPT[1-9])(\\..*)?$'",
    "  $seenFiles = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::Ordinal)",
    "  $seenDirs = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::Ordinal)",
    "  $seenLower = New-Object 'System.Collections.Generic.Dictionary[string,string]' ([StringComparer]::OrdinalIgnoreCase)",
    '  [Int64]$declaredTotal = 0',
    '  [int]$expectedCount = 0',
    '  $zip = [System.IO.Compression.ZipFile]::OpenRead($archive)',
    '  try {',
    '    foreach ($e in $zip.Entries) {',
    "      if ($null -eq $e.PSObject.Properties['ExternalAttributes']) {",
    "        throw 'ARCHIVE_PS_EXTERNAL_ATTRIBUTES_MISSING: ZipArchiveEntry 缺少 ExternalAttributes 属性'",
    '      }',
    '      $raw = $e.FullName',
    "      if ([string]::IsNullOrEmpty($raw)) { throw 'ARCHIVE_SECURITY_VIOLATION: 空条目名' }",
    "      if ($raw -match '[^\\x00-\\x7F]') { throw ('ARCHIVE_NON_ASCII_PS_FALLBACK: ' + $raw) }",
    "      if ($raw -match '[\\x00-\\x1F]') { throw ('ARCHIVE_SECURITY_VIOLATION: 控制字符 ' + $raw) }",
    '      $unixMode = (([int]($e.ExternalAttributes -shr 16)) -band 0xF000)',
    "      if ($unixMode -ne 0 -and $unixMode -ne 0x8000 -and $unixMode -ne 0x4000) { throw ('ARCHIVE_SECURITY_VIOLATION: 拒绝软链或特殊文件 ' + $raw) }",
    "      if ($raw.StartsWith('/') -or $raw.StartsWith('\\') -or $raw -match '^[A-Za-z]:') {",
    "        throw ('ARCHIVE_SECURITY_VIOLATION: 绝对路径或盘符 ' + $raw)",
    '      }',
    "      $p = $raw.Replace('\\', '/')",
    "      $isDir = $p.EndsWith('/')",
    '      if ($isDir) { $p = $p.Substring(0, $p.Length - 1) }',
    "      while ($p.StartsWith('./')) { $p = $p.Substring(2) }",
    "      if ($p -eq '' -or $p -eq '.') { continue }",
    "      $segs = $p.Split('/')",
    '      foreach ($s in $segs) {',
    "        if ($s -eq '' -or $s -eq '..' -or $s -eq '.') { throw ('ARCHIVE_SECURITY_VIOLATION: 非法路径段 ' + $raw) }",
    "        if ($s.Contains(':')) { throw ('ARCHIVE_SECURITY_VIOLATION: 禁止 ADS 冒号 ' + $raw) }",
    "        if ($s -match '[ .]$') { throw ('ARCHIVE_SECURITY_VIOLATION: 禁止尾随空格或点 ' + $raw) }",
    "        if ($s -imatch $reservedRe) { throw ('ARCHIVE_SECURITY_VIOLATION: 保留设备名 ' + $raw) }",
    '      }',
    "      $norm = ($segs -join '/')",
    "      $relWin = ($segs -join '\\')",
    '      $fullTarget = [IO.Path]::GetFullPath([IO.Path]::Combine($destFull, $relWin))',
    '      if (-not ($fullTarget.Equals($destFull, [StringComparison]::OrdinalIgnoreCase) -or $fullTarget.StartsWith($destPrefix, [StringComparison]::OrdinalIgnoreCase))) {',
    "        throw ('ARCHIVE_SECURITY_VIOLATION: 目标越界 ' + $raw)",
    '      }',
    '      if ($fullTarget.Length -gt ' + PS_MAX_PATH_LENGTH + ') {',
    "        throw ('ARCHIVE_PATH_TOO_LONG: ' + $fullTarget.Length + ' > " +
      PS_MAX_PATH_LENGTH +
      " (' + $raw + ')')",
    '      }',
    '      if ($isDir) {',
    "        if ($seenFiles.Contains($norm)) { throw ('ARCHIVE_SECURITY_VIOLATION: 文件目录冲突 ' + $norm) }",
    '        [void]$seenDirs.Add($norm)',
    '      } else {',
    "        if ($seenDirs.Contains($norm)) { throw ('ARCHIVE_SECURITY_VIOLATION: 文件目录冲突 ' + $norm) }",
    '        [void]$seenFiles.Add($norm)',
    '      }',
    '      for ($i = 1; $i -lt $segs.Length; $i++) {',
    "        $anc = ($segs[0..($i-1)] -join '/')",
    "        if ($seenFiles.Contains($anc)) { throw ('ARCHIVE_SECURITY_VIOLATION: 前缀冲突 ' + $anc) }",
    '        [void]$seenDirs.Add($anc)',
    '      }',
    '      if ($seenLower.ContainsKey($norm) -and $seenLower[$norm] -cne $norm) {',
    "        throw ('ARCHIVE_SECURITY_VIOLATION: 大小写碰撞 ' + $seenLower[$norm] + ' vs ' + $norm)",
    '      }',
    '      $seenLower[$norm] = $norm',
    "      $isMeta = ($segs[0] -eq '__MACOSX' -or $segs[$segs.Length - 1].StartsWith('._'))",
    '      if (-not $isDir -and -not $isMeta) {',
    '        $expectedCount++',
    '        $declaredTotal += [Int64]$e.Length',
    '      }',
    '    }',
    '  } finally {',
    '    if ($null -ne $zip) { $zip.Dispose() }',
    '  }',
    '  if ($declaredTotal -gt 0) {',
    '    $rootDrive = [IO.Path]::GetPathRoot($destFull)',
    "    if ($rootDrive -and $rootDrive.Length -ge 2 -and $rootDrive[1] -eq ':') {",
    '      $freeBytes = ([IO.DriveInfo]::new($rootDrive)).AvailableFreeSpace',
    '      $needBytes = [Int64][Math]::Floor(([decimal]$declaredTotal * 11 + 9) / 10)',
    "      if ($freeBytes -lt $needBytes) { throw ('ENOSPC: 空间不足 need=' + $needBytes + ' free=' + $freeBytes) }",
    '    }',
    '  }',
    '  [System.IO.Compression.ZipFile]::ExtractToDirectory($archive, $dest)',
    "  Write-Output ('FF_PS_EXPECTED_COUNT=' + $expectedCount)",
    '  exit 0',
    '} catch {',
    '  [Console]::Error.WriteLine($_.Exception.ToString())',
    '  exit 1',
    '}'
  ].join('\n')
}

function extractZipWithPs51(archivePath, tempDir, opts = {}) {
  const psExe = opts.psExe || resolveWinPowerShellExe(opts)
  const psScript = buildPs51ExtractScript()
  const psEnv = buildCleanPsEnv(opts.env || process.env, {
    FF_ARCHIVE: path.resolve(archivePath),
    FF_DEST: path.resolve(tempDir)
  })
  const res = runSubprocessSync(
    psExe,
    ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-Command', psScript],
    { ...opts, env: psEnv }
  )
  if (res.timedOut) {
    throw createTerminalError(`PowerShell 5.1 解压超时: ${archivePath}`, 'ARCHIVE_TIMEOUT')
  }
  if (res.spawnError || res.exitCode !== 0) {
    const detail = (
      res.stderr ||
      res.stdout ||
      (res.spawnError && res.spawnError.message) ||
      ''
    ).trim()
    let code = 'ARCHIVE_PS_EXTRACT_FAILED'
    if (detail.includes('ARCHIVE_NON_ASCII_PS_FALLBACK')) code = 'ARCHIVE_NON_ASCII_PS_FALLBACK'
    else if (detail.includes('ARCHIVE_PATH_TOO_LONG')) code = 'ARCHIVE_PATH_TOO_LONG'
    else if (detail.includes('ARCHIVE_SECURITY_VIOLATION')) code = 'ARCHIVE_SECURITY_VIOLATION'
    else if (detail.includes('ENOSPC')) code = 'ENOSPC'
    const err = new Error(`PowerShell 5.1 安全解压失败: ${detail}`)
    err.code = code
    err.isTerminal = code !== 'ARCHIVE_PS_EXTRACT_FAILED'
    throw err
  }
  const m = res.stdout.match(/FF_PS_EXPECTED_COUNT=(\d+)/)
  if (!m) {
    throw new Error('PowerShell 5.1 解压未返回预期条目数计数')
  }
  return Number(m[1])
}

/**
 * 递归复制目录内容（保持相对结构）
 * @param {string} src 源目录
 * @param {string} dest 目标目录
 */
function copyDirSync(src, dest) {
  ensureDir(dest)
  for (const entry of fs.readdirSync(src)) {
    const s = path.join(src, entry)
    const d = path.join(dest, entry)
    if (fs.statSync(s).isDirectory()) {
      copyDirSync(s, d)
    } else {
      fs.copyFileSync(s, d)
    }
  }
}

/**
 * 安全解压压缩包（§3.1 统一归档安全契约）
 * @param {string} archive 压缩包路径
 * @param {string} destDir 解压目标
 * @param {object} [opts] 可选注入参数（测试与平台覆盖）
 */
function extractArchive(archive, destDir, opts = {}) {
  const platform = opts.platform || process.platform
  const lower = archive.toLowerCase()
  const isTarGz = lower.endsWith('.tar.gz') || lower.endsWith('.tgz')
  const isZip = lower.endsWith('.zip')
  if (!isTarGz && !isZip) {
    throw createTerminalError(`不支持的压缩包格式: ${archive}`, 'ARCHIVE_UNSUPPORTED_FORMAT')
  }
  if (!fs.existsSync(archive)) {
    throw createTerminalError(`归档文件不存在: ${archive}`, 'ENOENT')
  }

  const beforeStat = fs.statSync(archive)
  const resolvedDest = path.resolve(destDir)
  ensureDir(path.dirname(resolvedDest))

  let tempDir = `${resolvedDest}.tmp-${randomHex8()}`
  fs.mkdirSync(tempDir, { recursive: false })

  try {
    // 前置外置写探针（绝不污染 tempDir 计数）
    runWriteProbe(tempDir)

    if (isTarGz) {
      let tarCmd = 'tar'
      if (platform === 'win32') {
        tarCmd = opts.tarExe !== undefined ? opts.tarExe : resolveWinTarExe(opts)
        if (!tarCmd) {
          throw createTerminalError(
            'Windows 缺少 System32\\tar.exe，拒绝回退裸 tar 解压 .tar.gz',
            'ARCHIVE_TAR_NOT_FOUND'
          )
        }
      }
      const entries = inspectArchiveEntries(archive, {
        ...opts,
        platform,
        format: 'tar.gz',
        tarExe: tarCmd
      })
      const { expectedEntryCount } = assertSafeArchiveEntries(entries, {
        platform,
        format: 'tar.gz'
      })
      const res = runSubprocessSync(tarCmd, ['-xf', archive, '-C', tempDir], {
        ...opts,
        env: { ...process.env, LANG: 'C.UTF-8', LC_ALL: 'C.UTF-8' }
      })
      if (res.timedOut) {
        throw createTerminalError(`tar.gz 解压超时: ${archive}`, 'ARCHIVE_TIMEOUT')
      }
      if (res.spawnError || res.exitCode !== 0) {
        throw new Error(
          `tar.gz 解压失败 (exit=${res.exitCode}): ${(res.stderr || res.stdout || (res.spawnError && res.spawnError.message) || '').trim()}`
        )
      }
      verifyExtractedFiles(tempDir, expectedEntryCount, { platform, format: 'tar.gz' })
      log(`解压成功 (tar.gz): ${path.basename(archive)}`)
    } else if (platform === 'win32') {
      const tarExe = opts.tarExe !== undefined ? opts.tarExe : resolveWinTarExe(opts)
      let extracted = false

      if (tarExe) {
        try {
          const entries = inspectArchiveEntries(archive, {
            ...opts,
            platform,
            format: 'zip',
            tarExe
          })
          const { expectedEntryCount, declaredTotalBytes } = assertSafeArchiveEntries(entries, {
            platform,
            format: 'zip'
          })
          assertSufficientDiskSpace(path.dirname(tempDir), declaredTotalBytes, opts)

          const res = runSubprocessSync(tarExe, ['-xf', archive, '-C', tempDir], {
            ...opts,
            env: { ...process.env, LANG: 'C.UTF-8', LC_ALL: 'C.UTF-8' }
          })
          if (res.timedOut) {
            throw createTerminalError(`tar.exe 解压超时: ${archive}`, 'ARCHIVE_TIMEOUT')
          }
          if (!res.spawnError && res.exitCode === 0) {
            verifyExtractedFiles(tempDir, expectedEntryCount, { platform, format: 'zip' })
            extracted = true
            log(`解压成功 (zip, System32\\tar.exe): ${path.basename(archive)}`)
          }
        } catch (tarErr) {
          // 安全违规、空间不足、超时等终态错误严禁跨工具重试；其余非终态失败允许回退 PS 5.1 独立预检+解压
          if (tarErr && tarErr.isTerminal) throw tarErr
        }
      }

      if (!extracted) {
        // 清空临时目录；清理失败则改名隔离并另建新空目录
        try {
          removeDirSafe(tempDir)
          fs.mkdirSync(tempDir, { recursive: false })
        } catch {
          const orphanDir = `${tempDir}.orphan-${randomHex8()}`
          try {
            renameWithAvRetry(tempDir, orphanDir)
          } catch {
            // ignore
          }
          tempDir = `${resolvedDest}.tmp-${randomHex8()}`
          fs.mkdirSync(tempDir, { recursive: false })
        }

        const psExpectedCount = extractZipWithPs51(archive, tempDir, opts)
        verifyExtractedFiles(tempDir, psExpectedCount, { platform, format: 'zip' })
        log(`解压成功 (zip, PowerShell 5.1 .NET ZipFile): ${path.basename(archive)}`)
      }
    } else {
      // POSIX .zip：macOS 走系统 bsdtar，Linux 走 unzip（含 LC_ALL=C unzip -Z 预检）
      const entries = inspectArchiveEntries(archive, { ...opts, platform, format: 'zip' })
      const { expectedEntryCount, declaredTotalBytes } = assertSafeArchiveEntries(entries, {
        platform,
        format: 'zip'
      })
      assertSufficientDiskSpace(path.dirname(tempDir), declaredTotalBytes, opts)

      if (platform === 'linux') {
        const res = runSubprocessSync('unzip', ['-q', '-o', archive, '-d', tempDir], {
          ...opts,
          env: { ...process.env, LC_ALL: 'C', LANG: 'C' }
        })
        if (res.spawnError && res.spawnError.code === 'ENOENT') {
          throw createTerminalError('Linux 缺少 unzip 命令', 'ARCHIVE_MISSING_DEPENDENCY')
        }
        if (res.timedOut) {
          throw createTerminalError(`unzip 解压超时: ${archive}`, 'ARCHIVE_TIMEOUT')
        }
        if (res.spawnError || res.exitCode === null || res.exitCode >= 2) {
          throw new Error(
            `unzip 解压失败 (exit=${res.exitCode}): ${(res.stderr || res.stdout || '').trim()}`
          )
        }
      } else {
        const res = runSubprocessSync('tar', ['-xf', archive, '-C', tempDir], {
          ...opts,
          env: { ...process.env, LANG: 'C.UTF-8', LC_ALL: 'C.UTF-8' }
        })
        if (res.timedOut) {
          throw createTerminalError(`tar 解压超时: ${archive}`, 'ARCHIVE_TIMEOUT')
        }
        if (res.spawnError || res.exitCode !== 0) {
          throw new Error(
            `tar 解压失败 (exit=${res.exitCode}): ${(res.stderr || res.stdout || '').trim()}`
          )
        }
      }
      verifyExtractedFiles(tempDir, expectedEntryCount, { platform, format: 'zip' })
      log(`解压成功 (zip, ${platform}): ${path.basename(archive)}`)
    }

    // 解压前后校验归档不可变
    const afterStat = fs.statSync(archive)
    if (afterStat.size !== beforeStat.size || afterStat.mtimeMs !== beforeStat.mtimeMs) {
      throw createTerminalError(`归档在解压期间发生变更: ${archive}`, 'ARCHIVE_MUTATED')
    }

    replaceDirectory(tempDir, resolvedDest, opts)
  } finally {
    if (fs.existsSync(tempDir)) {
      try {
        removeDirSafe(tempDir)
      } catch (cleanErr) {
        log(`ERROR: 清理临时解压目录失败: ${tempDir}: ${cleanErr.message}`)
      }
    }
  }
}

/**
 * 摊平解压结果：资产包内含 libmupdf-out/ 单顶层目录，晋升其内容
 * 使 *.a / *.lib 与 include/ 直接位于部署目标下。
 * @param {string} extractRoot 解压根目录
 * @returns {string} 实际静态库所在目录
 */
function flattenLibRoot(extractRoot) {
  let src = extractRoot
  const entries = fs.readdirSync(src)
  const only = entries.length === 1 ? path.join(src, entries[0]) : null
  if (only && fs.statSync(only).isDirectory() && hasStaticLib(only)) {
    // 资产包裹了单一顶层目录（如 libmupdf-out/）
    src = only
  }
  if (!hasStaticLib(src)) {
    throw new Error(
      `解压结果中未找到静态库（*.a/*.lib）或 include/ 目录：${extractRoot}（内容：${fs.readdirSync(extractRoot).join(', ')}）`
    )
  }
  return src
}

/**
 * 部署解析后的静态库目录到指定 suffix（原子暂存替换，防止半成品落盘）
 * @param {string} libRoot 静态库实际目录
 * @param {string} suffix 目标后缀（如 linux-x86_64）
 * @param {string} [cacheRoot] 可选覆盖缓存根（用于单测）
 * @returns {string[]} 部署的库文件列表
 */
function deployTo(libRoot, suffix, cacheRoot = MUPDF_CACHE_ROOT) {
  const target = path.join(cacheRoot, suffix)
  ensureDir(path.dirname(target))
  const staging = `${target}.tmp-${randomHex8()}`
  try {
    copyDirSync(libRoot, staging)
    replaceDirectory(staging, target)
  } finally {
    if (fs.existsSync(staging)) {
      try {
        removeDirSafe(staging)
      } catch {
        // ignore
      }
    }
  }
  const libs = fs.readdirSync(target).filter(f => /\.(a|lib)$/.test(f))
  log(`✅ 已部署 ${suffix}/（${libs.join(', ') || '仅头文件'}）`)
  return libs
}

/**
 * 本地兜底：若单源缓存下已有任一平台后缀可用，则复用它部署本次目标后缀。
 * 这是「离线可用」而非「兼容旧布局」——只读单源目录，不再接受摊平残留。
 * @param {string[]} suffixes 目标后缀列表
 * @returns {boolean} 是否兜底成功
 */
function deployLocalFallback(suffixes) {
  if (!fs.existsSync(MUPDF_CACHE_ROOT)) {
    return false
  }
  const readyDirs = fs
    .readdirSync(MUPDF_CACHE_ROOT, { withFileTypes: true })
    .filter(e => e.isDirectory() && hasReadyMupdf(path.join(MUPDF_CACHE_ROOT, e.name)))
    .map(e => e.name)
  if (readyDirs.length === 0) {
    return false
  }
  const source = path.join(MUPDF_CACHE_ROOT, readyDirs[0])
  log(`⚠️ 下载不可用，复用单源缓存 ${readyDirs[0]}/ 作为兜底部署源`)
  for (const suffix of suffixes) {
    if (readyDirs.includes(suffix)) continue
    deployTo(source, suffix)
  }
  return true
}

/**
 * 下载到文件（优先使用 gh CLI，回退使用原生 fetch stream）
 * @param {string} url 下载地址
 * @param {string} destPath 落盘路径
 * @param {string} repo 仓库
 * @param {string} tag 标签
 * @param {string} asset 资产名
 * @returns {Promise<void>}
 */
function resolveExpectedMupdfSha256(asset) {
  const fromEnv = (process.env.LIBMUPDF_EXPECTED_SHA256 || '').trim().toLowerCase()
  if (fromEnv) return fromEnv
  const legacyPlatformMap = {
    'libmupdf-windows-x86_64.zip': 'win32-x64',
    'libmupdf-macos-universal.tar.gz': 'darwin-universal',
    'libmupdf-linux-x86_64.tar.gz': 'linux-x64',
    'libmupdf-linux-aarch64.tar.gz': 'linux-arm64'
  }
  const fallbackPlat = legacyPlatformMap[asset] || ''
  const privCandidates = [
    process.env.FIREFLY_PRIVATE_RESOURCES_DIR,
    path.resolve(__dirname, '../../../.firefly-resources-private'),
    path.resolve(__dirname, '../../../../firefly-resources-private'),
    path.resolve(process.cwd(), '_firefly_resources_private')
  ].filter(Boolean)
  for (const dir of privCandidates) {
    const idxPath = path.join(dir, 'index.json')
    if (!fs.existsSync(idxPath)) continue
    try {
      const idx = JSON.parse(fs.readFileSync(idxPath, 'utf8'))
      const res = idx?.resources?.libmupdf
      const versions = res?.versions || {}
      for (const plats of Object.values(versions)) {
        for (const info of Object.values(plats || {})) {
          if (info?.name === asset && info?.sha256) {
            return String(info.sha256).toLowerCase()
          }
        }
      }
      const latestPlats = res?.latest ? versions[res.latest] : Object.values(versions)[0]
      if (fallbackPlat && latestPlats?.[fallbackPlat]?.sha256) {
        return String(latestPlats[fallbackPlat].sha256).toLowerCase()
      }
    } catch {
      // ignore unreadable index
    }
  }
  return ''
}

function verifyDownloadedMupdfSha256(destPath, asset) {
  const actualSha = require('crypto')
    .createHash('sha256')
    .update(fs.readFileSync(destPath))
    .digest('hex')
    .toLowerCase()
  const expectedSha = resolveExpectedMupdfSha256(asset)
  if (expectedSha && actualSha !== expectedSha) {
    fs.unlinkSync(destPath)
    throw new Error(
      `ERR_LIBMUPDF_SHA256_MISMATCH: expected ${expectedSha}, got ${actualSha} (${asset})`
    )
  }
  console.log(
    `[libmupdf] Verified archive sha256=${actualSha.slice(0, 16)} (${asset})${expectedSha ? ' [index-matched]' : ''}`
  )
}

async function downloadToFile(url, destPath, repo, tag, asset) {
  const destDir = path.dirname(destPath)
  // 1. 优先尝试 gh CLI（CI 中原生认证与重定向处理）
  try {
    const gh = spawnSync(
      'gh',
      [
        'release',
        'download',
        tag,
        '--pattern',
        asset,
        '--repo',
        repo,
        '--dir',
        destDir,
        '--clobber'
      ],
      {
        stdio: 'inherit',
        env: {
          ...process.env,
          GH_TOKEN:
            process.env.PRO_RESOURCES_READ || process.env.GH_TOKEN || process.env.GITHUB_TOKEN || ''
        }
      }
    )
    if (gh.status === 0 && fs.existsSync(destPath)) {
      verifyDownloadedMupdfSha256(destPath, asset)
      return
    }
  } catch (e) {
    // gh 缺失时继续尝试 fetch
  }

  // 2. 原生 fetch 兜底（严格两步 302 剥离 Authorization + 校验重定向白名单，兼容私有仓 Release Asset API）
  const token = process.env.PRO_RESOURCES_READ || process.env.GITHUB_TOKEN || process.env.GH_TOKEN
  const apiHeaders = {
    Accept: 'application/vnd.github+json',
    'User-Agent': 'firefly-omni-libmupdf-downloader'
  }
  if (token) {
    apiHeaders.Authorization = `Bearer ${token}`
  }

  let downloadEndpoint = url
  if (url.includes('/releases/download/')) {
    const relMetaRes = await fetch(`https://api.github.com/repos/${repo}/releases/tags/${tag}`, {
      headers: apiHeaders,
      redirect: 'manual'
    })
    if (!relMetaRes.ok) {
      throw new Error(`HTTP ${relMetaRes.status}: failed to resolve private release ${repo}@${tag}`)
    }
    const relMeta = await relMetaRes.json()
    const matched = (relMeta.assets || []).find(a => a.name === asset)
    if (!matched || !matched.url) {
      throw new Error(`Asset ${asset} not found in ${repo}@${tag}`)
    }
    downloadEndpoint = matched.url
  }

  const step1Headers = {
    Accept: 'application/octet-stream',
    'User-Agent': 'firefly-omni-libmupdf-downloader'
  }
  if (token) {
    step1Headers.Authorization = `Bearer ${token}`
  }
  let res = await fetch(downloadEndpoint, { headers: step1Headers, redirect: 'manual' })
  if (res.status >= 300 && res.status < 400) {
    const loc = res.headers.get('location')
    if (!loc) throw new Error(`HTTP ${res.status}: missing redirect Location header`)
    assertSafeRedirectUrl(loc)
    // 第二跳直连对象存储：严禁携带 Authorization
    res = await fetch(loc, {
      headers: { 'User-Agent': 'firefly-omni-libmupdf-downloader' },
      redirect: 'manual'
    })
  }
  if (!res.ok) {
    throw new Error(`HTTP ${res.status}: ${res.statusText}`)
  }
  const writer = fs.createWriteStream(destPath)
  await new Promise((resolve, reject) => {
    Readable.fromWeb(res.body).pipe(writer)
    writer.on('finish', resolve)
    writer.on('error', reject)
  })
  verifyDownloadedMupdfSha256(destPath, asset)
}

function parseArgs(argv) {
  const out = {}
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]
    const m = a.match(/^--([\w-]+)(?:=(.*))?$/)
    if (!m) continue
    const key = m[1].replace(/-/g, '')
    const next = argv[i + 1]
    out[key] = m[2] || (typeof next === 'string' && !next.startsWith('--') ? argv[++i] : true)
  }
  return out
}

async function main() {
  const args = parseArgs(process.argv.slice(2))
  const resolveAsset = args.resolvedir
  if (resolveAsset) {
    if (!SUFFIX_MAP[resolveAsset]) {
      console.error(`❌ 未知资产名: ${resolveAsset}`)
      process.exit(1)
    }
    const candidates = SUFFIX_MAP[resolveAsset]
    const requestedSuffix = args.archsuffix
    const chosen =
      requestedSuffix && candidates.includes(requestedSuffix) ? requestedSuffix : candidates[0]
    console.log(path.join(MUPDF_CACHE_ROOT, chosen))
    return
  }
  const asset = args.asset
  if (!asset) {
    log('用法: node scripts/download-libmupdf.js --asset <asset> [--force]')
    process.exit(1)
  }
  if (!SUFFIX_MAP[asset]) {
    log(`❌ 未知资产名: ${asset}`)
    log(`   支持: ${Object.keys(SUFFIX_MAP).join(', ')}`)
    process.exit(1)
  }
  const suffixes = SUFFIX_MAP[asset]
  const repo = args.repo || process.env.OMNI_REPO || DEFAULT_REPO
  const tag = args.tag || DEFAULT_TAG
  const force = !!args.force

  // 幂等：目标 suffix 均已就位且未强制 → 跳过
  if (!force) {
    const ready = suffixes.filter(s => hasReadyMupdf(path.join(MUPDF_CACHE_ROOT, s)))
    if (ready.length === suffixes.length) {
      log(`ℹ️ 目标已就位，跳过下载（${ready.join(', ')}）；使用 --force 可重新部署`)
      return
    }
  }

  const url = `https://github.com/${repo}/releases/download/${tag}/${asset}`
  const tmpRoot = path.join(
    os.tmpdir(),
    `libmupdf-${crypto.createHash('md5').update(asset).digest('hex').slice(0, 12)}`
  )
  const archivePath = path.join(tmpRoot, asset)
  const extractRoot = path.join(tmpRoot, 'extracted')

  try {
    ensureDir(tmpRoot)
    log(`📥 下载 ${url}`)
    await downloadToFile(url, archivePath, repo, tag, asset)
    log(`   完成，大小 ${(fs.statSync(archivePath).size / 1048576).toFixed(1)} MiB`)
    extractArchive(archivePath, extractRoot)
    const libRoot = flattenLibRoot(extractRoot)
    for (const suffix of suffixes) {
      deployTo(libRoot, suffix)
      // 落位后立即校验：只判「有 .lib」会放过缺头文件的半成品，
      // 那种目录在下一轮 cargo check 才炸，且会被误判为「已就位」跳过重下。
      if (!hasReadyMupdf(path.join(MUPDF_CACHE_ROOT, suffix))) {
        throw new Error(
          `部署后校验失败：${suffix}/ 缺少静态库或 include/mupdf/fitz.h（目标 ${path.join(MUPDF_CACHE_ROOT, suffix)}）`
        )
      }
    }
  } catch (err) {
    log(`❌ 下载/部署失败: ${err.message}`)
    if (deployLocalFallback(suffixes)) {
      log('⚠️ 已复用单源缓存完成兜底部署（离线构建路径）')
      return
    }
    process.exit(1)
  } finally {
    try {
      removeDirSafe(tmpRoot)
    } catch (e) {
      /* 临时目录清理失败不影响主流程 */
    }
  }
}

module.exports = {
  RESIDUAL_ARTIFACT_REGEX,
  SUFFIX_MAP,
  resolveWinTarExe,
  resolveWinPowerShellExe,
  buildCleanPsEnv,
  normalizeArchiveEntryPath,
  isWithinRoot,
  parseTarListOutput,
  parseUnzipZOutput,
  inspectArchiveEntries,
  assertSafeArchiveEntries,
  runWriteProbe,
  assertSufficientDiskSpace,
  makeWritableRecursive,
  removeDirSafe,
  renameWithAvRetry,
  installNewDirectory,
  replaceDirectory,
  collectBusinessFiles,
  verifyExtractedFiles,
  extractZipWithPs51,
  extractArchive,
  flattenLibRoot,
  deployTo,
  hasStaticLib,
  hasReadyMupdf
}

if (require.main === module) {
  main().catch(err => {
    log(`执行失败: ${err.stack || err.message}`)
    process.exit(1)
  })
}
