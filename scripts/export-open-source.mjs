#!/usr/bin/env node
/**
 * 轨道 A 开源白名单快照导出与零 omni-pro 泄露审计脚本
 *
 * 用法：
 *   node apps/omni/scripts/export-open-source.mjs --out <dir>
 */

import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const __filename = fileURLToPath(import.meta.url)
const __dirname = path.dirname(__filename)
const OMNI_ROOT = path.resolve(__dirname, '..')

const WHITELIST_CRATES = [
  'crates/omni-core',
  'crates/omni-fs-search',
  'crates/omni-extract',
  'crates/omni-mcp',
  'crates/omni-pro-stub',
  'crates/ffp-crypto'
]

const WHITELIST_ROOT_FILES = ['deny.toml', 'LICENSE']

function parseArgs(argv) {
  let outDir = ''
  for (let i = 2; i < argv.length; i++) {
    if (argv[i] === '--out' && argv[i + 1]) {
      outDir = path.resolve(argv[++i])
    } else if (argv[i].startsWith('--out=')) {
      outDir = path.resolve(argv[i].split('=')[1])
    }
  }
  if (!outDir) {
    console.error('用法: node export-open-source.mjs --out <dir>')
    process.exit(1)
  }
  return { outDir }
}

function copyDirFiltered(src, dst) {
  fs.mkdirSync(dst, { recursive: true })
  for (const entry of fs.readdirSync(src, { withFileTypes: true })) {
    if (entry.name === 'target' || entry.name === '.git' || entry.name === 'node_modules') {
      continue
    }
    const srcPath = path.join(src, entry.name)
    const dstPath = path.join(dst, entry.name)
    if (entry.isDirectory()) {
      copyDirFiltered(srcPath, dstPath)
    } else if (entry.isFile()) {
      fs.copyFileSync(srcPath, dstPath)
    }
  }
}

function sanitizeWorkspaceCargoToml(raw) {
  const membersBlock = `members = [\n${WHITELIST_CRATES.map(c => `    "${c}",`).join('\n')}\n]`
  let out = raw.replace(/members\s*=\s*\[[\s\S]*?\]/, membersBlock)
  out = out.replace(/\[patch\.crates-io\][\s\S]*?(?=\n\[profile\.|\n\[workspace\.|$)/, '')
  const closedCrates = [
    'omni-vision',
    'omni-text',
    'omni-pro',
    'omni-geo',
    'omni-cleanup',
    'omni-cover',
    'omni-server'
  ]
  for (const crateName of closedCrates) {
    const re = new RegExp(`\\[profile\\.[a-z-]+\\.package\\.${crateName}\\][^\\[]*`, 'g')
    out = out.replace(re, '')
  }
  return out.replace(/\n{3,}/g, '\n\n')
}

function sanitizeExtractCargoToml(raw) {
  let out = raw.replace(/default\s*=\s*\[\s*\]/, 'default = ["stub"]')
  out = out.replace(/^pro\s*=\s*\["dep:omni-pro"\]\r?\n?/m, '')
  out = out.replace(/^omni-pro\s*=\s*\{[^\n]*\}\r?\n?/m, '')
  return out
}

function sanitizeMcpCargoToml(raw) {
  let out = raw.replace(/^pro\s*=\s*\[[^\n]*\]\r?\n?/m, '')
  out = out.replace(/^omni-pro\s*=\s*\{[^\n]*\}\r?\n?/m, '')
  return out
}

function scanForProLeaks(rootDir) {
  const leaks = []
  const forbiddenPatterns = [
    /omni-pro(?!-stub)/g,
    /omni_pro(?!_stub)/g,
    /omni-vision/g,
    /omni-text/g,
    /omni-geo/g,
    /omni-cleanup/g,
    /omni-cover/g
  ]

  function walk(dir) {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name)
      if (entry.isDirectory()) {
        if (entry.name === 'target' || entry.name === '.git') continue
        if (entry.name === 'omni-pro') {
          leaks.push(`禁止目录存在: ${full}`)
          continue
        }
        walk(full)
      } else if (entry.isFile()) {
        const ext = path.extname(entry.name)
        if (!['.toml', '.rs', '.lock', '.md', '.json', '.js', '.mjs'].includes(ext)) continue
        const rel = path.relative(rootDir, full).replace(/\\/g, '/')
        const content = fs.readFileSync(full, 'utf8')
        const lines = content.split(/\r?\n/)
        lines.forEach((line, idx) => {
          if (line.includes('omni_pro_stub') || line.includes('omni-pro-stub')) return
          if (line.trim().startsWith('//') || line.trim().startsWith('#')) return
          if (
            (rel.includes('omni-pro-stub') || rel.includes('omni-core/src/binarylens')) &&
            (line.includes('Open-core mode:') || line.includes('requires omni-pro'))
          ) {
            return
          }
          for (const pat of forbiddenPatterns) {
            pat.lastIndex = 0
            if (pat.test(line)) {
              if (
                (rel.endsWith('omni-extract/src/lib.rs') || rel.endsWith('omni-mcp/src/main.rs')) &&
                (line.includes('omni_pro::') || line.includes('feature = "pro"'))
              ) {
                continue
              }
              leaks.push(`${rel}:${idx + 1}: ${line.trim()}`)
            }
          }
        })
      }
    }
  }

  walk(rootDir)
  return leaks
}

const { outDir } = parseArgs(process.argv)
fs.rmSync(outDir, { recursive: true, force: true })
fs.mkdirSync(outDir, { recursive: true })

for (const relCrate of WHITELIST_CRATES) {
  const src = path.join(OMNI_ROOT, relCrate)
  if (!fs.existsSync(src)) continue
  copyDirFiltered(src, path.join(outDir, relCrate))
}

for (const file of WHITELIST_ROOT_FILES) {
  const src = path.join(OMNI_ROOT, file)
  if (fs.existsSync(src)) {
    fs.copyFileSync(src, path.join(outDir, file))
  }
}

const rootCargo = fs.readFileSync(path.join(OMNI_ROOT, 'Cargo.toml'), 'utf8')
fs.writeFileSync(path.join(outDir, 'Cargo.toml'), sanitizeWorkspaceCargoToml(rootCargo), 'utf8')

const extractTomlPath = path.join(outDir, 'crates', 'omni-extract', 'Cargo.toml')
fs.writeFileSync(
  extractTomlPath,
  sanitizeExtractCargoToml(fs.readFileSync(extractTomlPath, 'utf8')),
  'utf8'
)

const mcpTomlPath = path.join(outDir, 'crates', 'omni-mcp', 'Cargo.toml')
fs.writeFileSync(mcpTomlPath, sanitizeMcpCargoToml(fs.readFileSync(mcpTomlPath, 'utf8')), 'utf8')

const leaks = scanForProLeaks(outDir)
if (leaks.length > 0) {
  console.error('❌ 开源快照审计失败，发现闭源符号/路径残留：')
  for (const item of leaks.slice(0, 30)) console.error(`  - ${item}`)
  process.exit(1)
}

console.log(`✅ 开源快照已导出至 ${outDir}（零 omni-pro 残留，omni-extract default=["stub"]）`)
