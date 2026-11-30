#!/usr/bin/env node
/**
 * Omni Release 裸二进制构建暴露审计脚本（UPX 压缩前执行）
 *
 * 零外部二进制依赖（纯 Node.js Buffer 解析），执行 3 项 Fail-Closed 断言：
 *   1. 构建路径零泄露：不得残留宿主 workspace 路径及常见 CI/本地用户目录前缀
 *   2. 调试段剥离核验：解析 ELF64 Section Header / PE32+ IMAGE_DEBUG_DIRECTORY / Mach-O 64 Load Commands
 *   3. 高敏密钥零明文：扫描可打印 ASCII 片段中的高置信度 Token / 私钥特征
 *
 * 用法：
 *   node scripts/audit-release-binary.js --bin <binary_path> --workspace <workspace_dir>
 *   node scripts/audit-release-binary.js --self-test
 */

const fs = require('fs')
const path = require('path')

const FORBIDDEN_HOST_PREFIXES = [
  '/home/runner/',
  '/Users/runner/',
  'C:\\Users\\',
  'D:\\workspace\\'
]

const SECRET_PATTERNS = [
  { name: 'GitHub Classic Token (ghp_)', regex: /\bghp_[A-Za-z0-9]{20,}\b/g },
  { name: 'GitHub Fine-Grained PAT (github_pat_)', regex: /\bgithub_pat_[A-Za-z0-9_]{20,}\b/g },
  { name: 'OpenAI Project Key (sk-proj-)', regex: /\bsk-proj-[A-Za-z0-9_-]{20,}\b/g },
  { name: 'PEM Private Key Header', regex: /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----/g }
]

const ELF_DEBUG_SECTIONS = new Set(['.debug_info', '.debug_line', '.debug_abbrev', '.debug_str'])

function parseArgs(argv) {
  let binPath = ''
  let workspace = ''
  let selfTest = false

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]
    if (arg === '--self-test') {
      selfTest = true
    } else if (arg === '--bin' && argv[i + 1]) {
      binPath = argv[++i]
    } else if (arg.startsWith('--bin=')) {
      binPath = arg.slice('--bin='.length)
    } else if (arg === '--workspace' && argv[i + 1]) {
      workspace = argv[++i]
    } else if (arg.startsWith('--workspace=')) {
      workspace = arg.slice('--workspace='.length)
    }
  }

  return { binPath, workspace, selfTest }
}

/**
 * 解析 ELF64 Section Header Table，检测是否残留 DWARF 调试节
 */
function inspectElf64DebugSections(buf) {
  const findings = []
  if (buf.length < 64 || buf[0] !== 0x7f || buf[1] !== 0x45 || buf[2] !== 0x4c || buf[3] !== 0x46) {
    return { format: null, findings }
  }
  if (buf[4] !== 2 || buf[5] !== 1) {
    return { format: 'elf-other', findings }
  }
  const shoff = Number(buf.readBigUInt64LE(40))
  const shentsize = buf.readUInt16LE(58)
  const shnum = buf.readUInt16LE(60)
  const shstrndx = buf.readUInt16LE(62)

  if (
    shnum === 0 ||
    shentsize < 64 ||
    shstrndx >= shnum ||
    shoff + shnum * shentsize > buf.length
  ) {
    return { format: 'elf64', findings }
  }

  const strShdr = shoff + shstrndx * shentsize
  const strOff = Number(buf.readBigUInt64LE(strShdr + 24))
  const strSize = Number(buf.readBigUInt64LE(strShdr + 32))
  if (strOff + strSize > buf.length) {
    return { format: 'elf64', findings }
  }
  const shstrtab = buf.subarray(strOff, strOff + strSize)

  for (let i = 0; i < shnum; i++) {
    const shdr = shoff + i * shentsize
    const nameOff = buf.readUInt32LE(shdr)
    if (nameOff >= shstrtab.length) continue
    let end = nameOff
    while (end < shstrtab.length && shstrtab[end] !== 0) end++
    const name = shstrtab.subarray(nameOff, end).toString('utf8')
    if (ELF_DEBUG_SECTIONS.has(name)) {
      findings.push(`ELF64 残留调试节: ${name}`)
    }
  }
  return { format: 'elf64', findings }
}

/**
 * 解析 PE32 / PE32+ IMAGE_DEBUG_DIRECTORY，检测是否残留绝对 .pdb 路径
 */
function inspectPeDebugInfo(buf) {
  const findings = []
  if (buf.length < 0x40 || buf[0] !== 0x4d || buf[1] !== 0x5a) {
    return { format: null, findings }
  }
  const lfanew = buf.readUInt32LE(0x3c)
  if (lfanew + 24 > buf.length || buf.readUInt32LE(lfanew) !== 0x00004550) {
    return { format: null, findings }
  }
  const numSections = buf.readUInt16LE(lfanew + 6)
  const optSize = buf.readUInt16LE(lfanew + 20)
  const optOff = lfanew + 24
  if (optOff + optSize > buf.length) {
    return { format: 'pe', findings }
  }
  const optMagic = buf.readUInt16LE(optOff)
  const ddBase = optMagic === 0x20b ? optOff + 112 : optMagic === 0x10b ? optOff + 96 : -1
  if (ddBase < 0 || ddBase + 7 * 8 > buf.length) {
    return { format: 'pe', findings }
  }
  // DataDirectory[6] = IMAGE_DIRECTORY_ENTRY_DEBUG
  const debugRva = buf.readUInt32LE(ddBase + 6 * 8)
  const debugSize = buf.readUInt32LE(ddBase + 6 * 8 + 4)
  if (debugRva === 0 || debugSize < 28) {
    return { format: 'pe', findings }
  }

  // 解析 Section 表以将 RVA 映射为文件偏移
  const secBase = optOff + optSize
  function rvaToFileOffset(rva) {
    for (let i = 0; i < numSections; i++) {
      const s = secBase + i * 40
      if (s + 40 > buf.length) break
      const vSize = buf.readUInt32LE(s + 8)
      const vAddr = buf.readUInt32LE(s + 12)
      const rawSize = buf.readUInt32LE(s + 16)
      const rawPtr = buf.readUInt32LE(s + 20)
      const span = Math.max(vSize, rawSize)
      if (rva >= vAddr && rva < vAddr + span) {
        return rawPtr + (rva - vAddr)
      }
    }
    return -1
  }

  const debugFileOff = rvaToFileOffset(debugRva)
  if (debugFileOff < 0 || debugFileOff + debugSize > buf.length) {
    return { format: 'pe', findings }
  }

  const count = Math.floor(debugSize / 28)
  for (let i = 0; i < count; i++) {
    const entryOff = debugFileOff + i * 28
    const type = buf.readUInt32LE(entryOff + 12)
    const sizeOfData = buf.readUInt32LE(entryOff + 16)
    const ptrToRawData = buf.readUInt32LE(entryOff + 24)
    // IMAGE_DEBUG_TYPE_CODEVIEW === 2
    if (type === 2 && sizeOfData > 24 && ptrToRawData + sizeOfData <= buf.length) {
      const cvSig = buf.subarray(ptrToRawData, ptrToRawData + 4).toString('ascii')
      if (cvSig === 'RSDS') {
        const rawPdb = buf.subarray(ptrToRawData + 24, ptrToRawData + sizeOfData)
        const nul = rawPdb.indexOf(0)
        const pdbPath = (nul >= 0 ? rawPdb.subarray(0, nul) : rawPdb).toString('utf8')
        if (/^[A-Za-z]:[\\/]|^\//.test(pdbPath)) {
          findings.push(`PE 残留绝对 PDB 路径: ${pdbPath}`)
        }
      }
    }
  }
  return { format: 'pe', findings }
}

/**
 * 解析 Mach-O 64 Load Commands，检测是否存在 __DWARF 段
 */
function inspectMacho64DebugSegments(buf) {
  const findings = []
  if (buf.length < 32) return { format: null, findings }
  const magicBE = buf.readUInt32BE(0)
  const is64LE = magicBE === 0xcffaedfe
  const is64BE = magicBE === 0xfeedfacf
  if (!is64LE && !is64BE) return { format: null, findings }

  const readU32 = off => (is64LE ? buf.readUInt32LE(off) : buf.readUInt32BE(off))
  const ncmds = readU32(16)
  const sizeofcmds = readU32(20)
  let cur = 32
  const end = Math.min(buf.length, 32 + sizeofcmds)

  for (let i = 0; i < ncmds && cur + 8 <= end; i++) {
    const cmd = readU32(cur)
    const cmdsize = readU32(cur + 4)
    if (cmdsize < 8 || cur + cmdsize > end) break
    // LC_SEGMENT_64 === 0x19
    if (cmd === 0x19 && cur + 24 <= end) {
      const segNameRaw = buf.subarray(cur + 8, cur + 24)
      const nul = segNameRaw.indexOf(0)
      const segName = (nul >= 0 ? segNameRaw.subarray(0, nul) : segNameRaw).toString('ascii')
      if (segName === '__DWARF') {
        findings.push('Mach-O 64 残留 __DWARF 调试段')
      }
    }
    cur += cmdsize
  }
  return { format: 'macho64', findings }
}

/**
 * 对裸二进制缓冲区执行全量暴露审计
 */
function auditBinaryBuffer(buf, options = {}) {
  const errors = []

  // 1. 调试段解析
  const elfRes = inspectElf64DebugSections(buf)
  const peRes = elfRes.format ? { format: null, findings: [] } : inspectPeDebugInfo(buf)
  const machoRes =
    elfRes.format || peRes.format
      ? { format: null, findings: [] }
      : inspectMacho64DebugSegments(buf)

  const detectedFormat = elfRes.format || peRes.format || machoRes.format || 'raw'
  errors.push(...elfRes.findings, ...peRes.findings, ...machoRes.findings)

  // 2. 构建路径泄露检查
  const latin1 = buf.toString('latin1')
  const pathNeedles = new Set(FORBIDDEN_HOST_PREFIXES)
  if (options.workspace) {
    const normalized = path.resolve(options.workspace).replace(/[\\/]+$/, '')
    pathNeedles.add(normalized)
    pathNeedles.add(normalized.replace(/\\/g, '/'))
  }

  for (const needle of pathNeedles) {
    if (!needle) continue
    const idx = latin1.indexOf(needle)
    if (idx >= 0) {
      const snippet = latin1
        .slice(idx, Math.min(latin1.length, idx + 120))
        .replace(/[^\x20-\x7e].*$/s, '')
      errors.push(`二进制内残留未脱敏宿主路径前缀: ${needle} (样本: ${snippet})`)
    }
  }

  // 3. 高置信度密钥明文检查
  for (const { name, regex } of SECRET_PATTERNS) {
    regex.lastIndex = 0
    if (regex.test(latin1)) {
      errors.push(`二进制内检出高敏密钥明文模式: ${name}`)
    }
  }

  return {
    ok: errors.length === 0,
    format: detectedFormat,
    errors
  }
}

/**
 * 内置正/负向自检用例（覆盖 AC5 负向验证）
 */
function runSelfTest() {
  const cleanBuf = Buffer.from(
    'firefly-omni /firefly-omni/crates/omni-cli/src/main.rs ok\0',
    'utf8'
  )
  const cleanRes = auditBinaryBuffer(cleanBuf, { workspace: '/home/runner/work/firefly-omni' })
  if (!cleanRes.ok) {
    throw new Error(`自检失败：干净样本误报: ${cleanRes.errors.join('; ')}`)
  }

  const dirtyPathBuf = Buffer.from('panic at /home/runner/work/firefly-omni/src/main.rs\0', 'utf8')
  const dirtyPathRes = auditBinaryBuffer(dirtyPathBuf, {
    workspace: '/home/runner/work/firefly-omni'
  })
  if (dirtyPathRes.ok) {
    throw new Error('自检失败：未拦截宿主构建路径泄露')
  }

  // 动态拼接测试夹具，避免源码字面量触发 Gitleaks 误报
  const fakePat = `${['ghp', '_'].join('')}${'1234567890abcdef'.repeat(2)}1234`
  const dirtyTokenBuf = Buffer.from(`token=${fakePat}\0`, 'utf8')
  const dirtyTokenRes = auditBinaryBuffer(dirtyTokenBuf)
  if (dirtyTokenRes.ok) {
    throw new Error('自检失败：未拦截高敏密钥明文泄露')
  }

  // 构造最小含 .debug_info 节的伪 ELF64 样本
  const strtab = Buffer.from('\0.shstrtab\0.debug_info\0', 'utf8')
  const shoff = 64 + strtab.length
  const elfBuf = Buffer.alloc(shoff + 3 * 64)
  elfBuf.set([0x7f, 0x45, 0x4c, 0x46, 2, 1, 1], 0)
  elfBuf.writeBigUInt64LE(BigInt(shoff), 40)
  elfBuf.writeUInt16LE(64, 58)
  elfBuf.writeUInt16LE(3, 60)
  elfBuf.writeUInt16LE(1, 62)
  strtab.copy(elfBuf, 64)
  // Section 1: .shstrtab
  elfBuf.writeUInt32LE(1, shoff + 64)
  elfBuf.writeBigUInt64LE(64n, shoff + 64 + 24)
  elfBuf.writeBigUInt64LE(BigInt(strtab.length), shoff + 64 + 32)
  // Section 2: .debug_info
  elfBuf.writeUInt32LE(11, shoff + 128)
  const dirtyElfRes = auditBinaryBuffer(elfBuf)
  if (dirtyElfRes.ok) {
    throw new Error('自检失败：未拦截 ELF64 .debug_info 调试节残留')
  }

  console.log('✅ [audit-release-binary] 正/负向自检全部通过 (4/4)')
}

function main() {
  const { binPath, workspace, selfTest } = parseArgs(process.argv.slice(2))
  if (selfTest) {
    runSelfTest()
    process.exit(0)
  }

  if (!binPath || !fs.existsSync(binPath)) {
    console.error(`❌ [audit-release-binary] 目标二进制不存在: ${binPath || '(未指定 --bin)'}`)
    process.exit(1)
  }

  const buf = fs.readFileSync(binPath)
  const res = auditBinaryBuffer(buf, { workspace })
  console.log(
    `🔍 [audit-release-binary] 目标=${binPath} 格式=${res.format} 大小=${(buf.length / 1024 / 1024).toFixed(2)} MB`
  )

  if (!res.ok) {
    console.error('❌ [audit-release-binary] 构建暴露审计未通过（Fail-Closed 阻断）:')
    for (const err of res.errors) {
      console.error(`   - ${err}`)
    }
    process.exit(1)
  }

  console.log(
    '✅ [audit-release-binary] 构建暴露审计通过：零路径泄露、零调试段残留、零高敏密钥明文。'
  )
  process.exit(0)
}

if (require.main === module) {
  main()
}

module.exports = {
  auditBinaryBuffer,
  inspectElf64DebugSections,
  inspectPeDebugInfo,
  inspectMacho64DebugSegments
}
