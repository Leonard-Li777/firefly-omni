#!/usr/bin/env node
/**
 * 跨平台 Rust 编译期路径脱敏配置脚本 (CARGO_ENCODED_RUSTFLAGS)
 *
 * 通过 \x1f 分隔的 CARGO_ENCODED_RUSTFLAGS 注入 --remap-path-prefix，
 * 避免 Windows 路径含空格/反斜杠在传统 RUSTFLAGS 字符串中发生拆裂或转义失效。
 * 统一映射三类宿主敏感前缀：
 *   1. 项目工作区路径 (github.workspace) -> /firefly-omni
 *   2. CARGO_HOME (~/.cargo)             -> /cargo
 *   3. RUSTUP_HOME (~/.rustup)           -> /rustup
 */

const fs = require('fs')
const os = require('os')
const path = require('path')

function parseArgs(argv) {
  let workspace = process.env.GITHUB_WORKSPACE || process.cwd()
  let githubEnv = process.env.GITHUB_ENV || ''

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]
    if (arg === '--workspace' && argv[i + 1]) {
      workspace = argv[++i]
    } else if (arg.startsWith('--workspace=')) {
      workspace = arg.slice('--workspace='.length)
    } else if (arg === '--github-env' && argv[i + 1]) {
      githubEnv = argv[++i]
    } else if (arg.startsWith('--github-env=')) {
      githubEnv = arg.slice('--github-env='.length)
    }
  }

  return { workspace, githubEnv }
}

/**
 * 为同一路径生成跨分隔符变体（Windows 下同时覆盖 `C:\...` 与 `C:/...`）
 */
function expandPathVariants(rawPath) {
  if (!rawPath) return []
  const resolved = path.resolve(rawPath)
  const variants = new Set([resolved])
  const posixForm = resolved.replace(/\\/g, '/')
  variants.add(posixForm)
  // 去掉末尾分隔符，保持前缀精确匹配
  return Array.from(variants)
    .map(p => p.replace(/[\\/]+$/, ''))
    .filter(Boolean)
}

function buildEncodedRustflags(workspace, env = process.env) {
  const existingEncoded = env.CARGO_ENCODED_RUSTFLAGS
    ? env.CARGO_ENCODED_RUSTFLAGS.split('\x1f').filter(Boolean)
    : env.RUSTFLAGS
      ? env.RUSTFLAGS.split(/\s+/).filter(Boolean)
      : []

  const homeDir = os.homedir()
  const cargoHome =
    env.CARGO_HOME && env.CARGO_HOME.trim() ? env.CARGO_HOME.trim() : path.join(homeDir, '.cargo')
  const rustupHome =
    env.RUSTUP_HOME && env.RUSTUP_HOME.trim()
      ? env.RUSTUP_HOME.trim()
      : path.join(homeDir, '.rustup')

  const mappings = [
    { from: workspace, to: '/firefly-omni' },
    { from: cargoHome, to: '/cargo' },
    { from: rustupHome, to: '/rustup' },
    { from: homeDir, to: '/home' }
  ]

  const flags = [...existingEncoded]
  for (const { from, to } of mappings) {
    for (const variant of expandPathVariants(from)) {
      flags.push(`--remap-path-prefix=${variant}=${to}`)
    }
  }

  // 为 C/C++ 依赖 (mupdf-sys, numkong, usearch, libsqlite3-sys 等) 同步注入 -ffile-prefix-map，
  // 防止 GCC/Clang 在 __FILE__ / 断言字符串中残留宿主路径前缀
  const cPrefixFlags =
    process.platform !== 'win32'
      ? mappings.flatMap(({ from, to }) =>
          expandPathVariants(from).map(variant => `-ffile-prefix-map=${variant}=${to}`)
        )
      : []

  return {
    encoded: flags.join('\x1f'),
    flags,
    cPrefixFlags
  }
}

function main() {
  const { workspace, githubEnv } = parseArgs(process.argv.slice(2))
  const { encoded, flags, cPrefixFlags } = buildEncodedRustflags(workspace)

  if (githubEnv) {
    // 使用多行 EOF 语法安全写入含 \x1f 控制符的环境变量
    const delimiter = `FF_RUSTFLAGS_EOF_${Date.now()}`
    let payload = `CARGO_ENCODED_RUSTFLAGS<<${delimiter}\n${encoded}\n${delimiter}\n`
    if (cPrefixFlags.length > 0) {
      const cExtra = cPrefixFlags.join(' ')
      const mergedCflags = [process.env.CFLAGS || '', cExtra].filter(Boolean).join(' ')
      const mergedCxxflags = [process.env.CXXFLAGS || '', cExtra].filter(Boolean).join(' ')
      payload += `CFLAGS=${mergedCflags}\n`
      payload += `CXXFLAGS=${mergedCxxflags}\n`
    }
    fs.appendFileSync(githubEnv, payload, 'utf-8')
    console.log(
      `✅ [setup-remap-rustflags] 已向 GITHUB_ENV 写入 ${flags.length} 条 Rust 脱敏参数 + ${cPrefixFlags.length} 条 C/C++ 脱敏参数`
    )
  } else {
    console.log(JSON.stringify({ flags, cPrefixFlags }, null, 2))
  }
}

if (require.main === module) {
  main()
}

module.exports = { buildEncodedRustflags, expandPathVariants }
