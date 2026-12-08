// @win-archive-contract: v1
const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('fs')
const os = require('os')
const path = require('path')
const crypto = require('crypto')

const mod = require('../download-libmupdf.js')
const { writeZipFile } = require('./fixtures/win-archive-vectors/generate-vectors.js')

const VECTORS_DIR = path.join(__dirname, 'fixtures', 'win-archive-vectors')
const EXPECTATIONS_PATH = path.join(VECTORS_DIR, 'expectations.json')
const CONTRACT_HASH_PATH = path.join(VECTORS_DIR, 'contract.sha256')
const EXPECTATIONS = JSON.parse(fs.readFileSync(EXPECTATIONS_PATH, 'utf8'))

function makeTempWorkDir(prefix = 'omni-libmupdf-test-') {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix))
}

test('契约标记与 vendored 测试向量 SHA-256 哈希一致性', () => {
  const src = fs.readFileSync(path.join(__dirname, '..', 'download-libmupdf.js'), 'utf8')
  assert.ok(
    src.startsWith('// @win-archive-contract: v1'),
    '顶部必须标注 @win-archive-contract: v1'
  )

  // 严禁跨仓运行时依赖
  assert.doesNotMatch(src, /scripts\/lib\/win-archive/, '独立子仓不得运行时引用根仓 win-archive')
  // Windows 分支严禁裸调 7z 或 Expand-Archive
  assert.doesNotMatch(src, /Expand-Archive/, '禁止裸调 PowerShell Expand-Archive')

  const actualHash = crypto
    .createHash('sha256')
    .update(fs.readFileSync(EXPECTATIONS_PATH))
    .digest('hex')
  const recordedHash = fs.readFileSync(CONTRACT_HASH_PATH, 'utf8').trim().split(/\s+/)[0]
  assert.equal(actualHash, recordedHash, 'expectations.json 与 contract.sha256 必须一致')
})

test('RESIDUAL_ARTIFACT_REGEX 覆盖 5 类后缀正反样本', () => {
  for (const s of EXPECTATIONS.residualPositiveSamples) {
    assert.ok(mod.RESIDUAL_ARTIFACT_REGEX.test(s), `应匹配残留样本: ${s}`)
  }
  for (const s of EXPECTATIONS.residualNegativeSamples) {
    assert.ok(!mod.RESIDUAL_ARTIFACT_REGEX.test(s), `不应误匹配正常文件: ${s}`)
  }
})

test('resolveWinTarExe 与 resolveWinPowerShellExe 遵循 Sysnative -> System32 且绝不回退裸 tar', () => {
  const sysRoot = 'C:\\Windows'
  const sysnativeTar = 'C:\\Windows\\Sysnative\\tar.exe'
  const sys32Tar = 'C:\\Windows\\System32\\tar.exe'
  const sysnativePs = 'C:\\Windows\\Sysnative\\WindowsPowerShell\\v1.0\\powershell.exe'
  const sys32Ps = 'C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe'

  assert.equal(
    mod.resolveWinTarExe({
      arch: 'ia32',
      systemRoot: sysRoot,
      existsSync: p => p === sysnativeTar
    }),
    sysnativeTar
  )
  assert.equal(
    mod.resolveWinTarExe({ arch: 'ia32', systemRoot: sysRoot, existsSync: p => p === sys32Tar }),
    sys32Tar
  )
  assert.equal(
    mod.resolveWinTarExe({ arch: 'x64', systemRoot: sysRoot, existsSync: () => false }),
    null
  )
  assert.equal(
    mod.resolveWinPowerShellExe({
      arch: 'ia32',
      systemRoot: sysRoot,
      existsSync: p => p === sysnativePs
    }),
    sysnativePs
  )
  assert.equal(
    mod.resolveWinPowerShellExe({
      arch: 'x64',
      systemRoot: sysRoot,
      existsSync: p => p === sys32Ps
    }),
    sys32Ps
  )
  assert.throws(
    () =>
      mod.resolveWinPowerShellExe({ arch: 'x64', systemRoot: sysRoot, existsSync: () => false }),
    /ARCHIVE_POWERSHELL_NOT_FOUND|未找到系统 PowerShell/
  )
})

test('buildCleanPsEnv 大小写不敏感清除全部 PSModulePath 变体', () => {
  const env = mod.buildCleanPsEnv(
    {
      PATH: 'C:\\Windows\\System32',
      PSModulePath: 'C:\\evil1',
      PSMODULEPATH: 'C:\\evil2',
      psmodulepath: 'C:\\evil3'
    },
    { FF_ARCHIVE: 'a.zip' }
  )
  for (const k of Object.keys(env)) {
    assert.notEqual(k.toLowerCase(), 'psmodulepath')
  }
  assert.equal(env.FF_ARCHIVE, 'a.zip')
})

test('normalizeArchiveEntryPath 与 isWithinRoot 边界校验', () => {
  assert.equal(
    mod.normalizeArchiveEntryPath('./libmupdf-out\\include\\mupdf\\fitz.h', 'win32').normalized,
    'libmupdf-out/include/mupdf/fitz.h'
  )
  assert.throws(() => mod.normalizeArchiveEntryPath('a//b.txt', 'win32'))
  assert.throws(() => mod.normalizeArchiveEntryPath('C:rel.txt', 'win32'))
  assert.throws(() => mod.normalizeArchiveEntryPath('\\\\?\\C:\\evil.txt', 'win32'))
  assert.throws(() => mod.normalizeArchiveEntryPath('\\\\.\\NUL', 'win32'))
  assert.throws(() => mod.normalizeArchiveEntryPath('sub/CON.txt', 'win32'))
  assert.throws(() => mod.normalizeArchiveEntryPath('sub/COM1', 'win32'))
  assert.throws(() => mod.normalizeArchiveEntryPath('sub/LPT9.dat', 'win32'))
  assert.throws(() => mod.normalizeArchiveEntryPath('a\0b.txt', 'linux'))

  const work = makeTempWorkDir()
  try {
    const root = path.join(work, 'root')
    const evil = path.join(work, 'root-evil')
    fs.mkdirSync(root)
    fs.mkdirSync(evil)
    assert.equal(mod.isWithinRoot(root, root), true)
    assert.equal(mod.isWithinRoot(root, path.join(root, 'sub', 'a.txt')), true)
    assert.equal(mod.isWithinRoot(root, evil), false)
    assert.equal(mod.isWithinRoot(root, path.join(evil, 'a.txt')), false)
    if (process.platform === 'win32') {
      assert.equal(mod.isWithinRoot('C:\\', 'C:\\', 'win32'), true)
      assert.equal(mod.isWithinRoot('C:\\', 'C:\\\\', 'win32'), true)
      assert.equal(mod.isWithinRoot('C:\\', 'C:\\Windows\\System32', 'win32'), true)
      assert.equal(mod.isWithinRoot('C:\\', 'D:\\other', 'win32'), false)
    }
  } finally {
    mod.removeDirSafe(work)
  }
})

test('parseTarListOutput 与 parseUnzipZOutput 严格解析与不可解析行 Fail-Closed', () => {
  const bsdSample = [
    'drwxrwxrwx  0 0      0           0 12月 08 15:52 ./',
    '-rw-rw-rw-  0 0      0          16 12月 08 15:52 ./libmupdf-out/hello world.txt',
    '-rw-rw-rw-  0 0      0          32 08 Dec 15:52 ./libmupdf-out/eu-date.txt'
  ].join('\n')
  const bsdEntries = mod.parseTarListOutput(bsdSample)
  assert.equal(bsdEntries.length, 3)
  assert.equal(bsdEntries[1].rawPath, './libmupdf-out/hello world.txt')
  assert.equal(bsdEntries[1].size, 16n)
  assert.equal(bsdEntries[2].rawPath, './libmupdf-out/eu-date.txt')

  const gnuSample = [
    'drwxr-xr-x root/root         0 2026-12-08 15:52 libmupdf-out/',
    '-rw-r--r-- root/root      1024 2026-12-08 15:52 libmupdf-out/libmupdf.a',
    'lrwxrwxrwx root/root         0 2026-12-08 15:52 libmupdf-out/libfoo.so -> libfoo.so.1'
  ].join('\n')
  const gnuEntries = mod.parseTarListOutput(gnuSample)
  assert.equal(gnuEntries.length, 3)
  assert.equal(gnuEntries[2].type, 'l')
  assert.equal(gnuEntries[2].linkTarget, 'libfoo.so.1')

  // POSIX tar.gz 放行相对路径版本化 .so 软链，拒绝逃逸或非共享库软链
  assert.doesNotThrow(() =>
    mod.assertSafeArchiveEntries(gnuEntries, { platform: 'linux', format: 'tar.gz' })
  )
  assert.throws(
    () =>
      mod.assertSafeArchiveEntries(
        [{ type: 'l', size: 0n, rawPath: 'evil.txt', linkTarget: '../secret' }],
        { platform: 'linux', format: 'tar.gz' }
      ),
    /ARCHIVE_SECURITY_VIOLATION|拒绝/
  )
  // 拒绝硬链 h 与设备节点 c
  assert.throws(
    () =>
      mod.assertSafeArchiveEntries(
        [{ type: 'h', size: 0n, rawPath: 'a.txt', linkTarget: 'b.txt' }],
        { platform: 'linux', format: 'tar.gz' }
      ),
    /禁止条目类型/
  )
  const devEntries = mod.parseTarListOutput('crw-rw-rw-  1 root wheel 1, 3 Dec 08 02:00 dev/null')
  assert.throws(
    () => mod.assertSafeArchiveEntries(devEntries, { platform: 'linux', format: 'tar.gz' }),
    err => err.code === 'ARCHIVE_SECURITY_VIOLATION' && err.isTerminal === true
  )
  // 不可解析行 Fail-Closed
  assert.throws(() => mod.parseTarListOutput('GARBAGE UNPARSEABLE LINE'), /Fail-Closed/)

  const unzipSample = [
    'Archive:  demo.zip',
    'Zip file size: 200 bytes, number of entries: 1',
    '-rw-r--r--  3.0 unx      123 tx defN 26-Dec-08 15:52 dir with space/file name.txt',
    '1 file, 123 bytes uncompressed, 100 bytes compressed:  18.7%'
  ].join('\n')
  const uzEntries = mod.parseUnzipZOutput(unzipSample)
  assert.equal(uzEntries.length, 1)
  assert.equal(uzEntries[0].rawPath, 'dir with space/file name.txt')
  assert.equal(uzEntries[0].size, 123n)
  assert.throws(() => mod.parseUnzipZOutput('WEIRD LINE'), /Fail-Closed/)
})

test('BigInt 磁盘空间硬校验拒绝空间不足', () => {
  assert.throws(
    () =>
      mod.assertSufficientDiskSpace(os.tmpdir(), 1000n, {
        statfsSync: () => ({ bavail: 10, bsize: 100 }) // 1000 < ceil(1000 * 1.1) = 1100
      }),
    err => err.code === 'ENOSPC' && err.isTerminal === true
  )
  assert.doesNotThrow(() =>
    mod.assertSufficientDiskSpace(os.tmpdir(), 1000n, {
      statfsSync: () => ({ bavail: 11, bsize: 100 }) // 1100 >= 1100
    })
  )
})

test('replaceDirectory 三步交换、只读目录清理与回滚失败保护 oldPath', () => {
  const work = makeTempWorkDir()
  try {
    const target = path.join(work, 'target')
    const staged = path.join(work, 'staged')
    fs.mkdirSync(target)
    const oldFile = path.join(target, 'old.txt')
    fs.writeFileSync(oldFile, 'old-v1')
    fs.chmodSync(oldFile, 0o444)

    fs.mkdirSync(staged)
    fs.writeFileSync(path.join(staged, 'new.txt'), 'new-v2')

    mod.replaceDirectory(staged, target)
    assert.equal(fs.readFileSync(path.join(target, 'new.txt'), 'utf8'), 'new-v2')
    assert.equal(fs.existsSync(oldFile), false)

    // 模拟第 2 步 rename 失败且回滚 rename 也失败 → 必须保留 oldPath 且抛出携带 oldPath 的 FATAL 错误
    const staged2 = path.join(work, 'staged2')
    fs.mkdirSync(staged2)
    fs.writeFileSync(path.join(staged2, 'v3.txt'), 'v3')
    let callCount = 0
    let fatalErr = null
    try {
      mod.replaceDirectory(staged2, target, {
        maxAttempts: 1,
        renameSync(src, dst) {
          callCount += 1
          if (callCount === 1) {
            return fs.renameSync(src, dst) // target -> target.old-xxxxxxxx 成功
          }
          const e = new Error('simulated swap/rollback failure')
          e.code = 'EIO'
          throw e
        }
      })
    } catch (e) {
      fatalErr = e
    }
    assert.ok(fatalErr, '应抛出 FATAL 错误')
    assert.ok(
      fatalErr.oldPath && fs.existsSync(fatalErr.oldPath),
      '回滚失败时必须保留唯一恢复副本 oldPath'
    )
    assert.equal(fs.readFileSync(path.join(fatalErr.oldPath, 'new.txt'), 'utf8'), 'new-v2')
  } finally {
    mod.removeDirSafe(work)
  }
})

test('Linux 缺少 unzip 时报环境缺依赖错而非归档损坏', () => {
  const work = makeTempWorkDir()
  try {
    const zipPath = path.join(work, 'a.zip')
    writeZipFile(zipPath, [{ name: 'a.txt', data: 'ok' }])
    assert.throws(
      () =>
        mod.inspectArchiveEntries(zipPath, {
          platform: 'linux',
          format: 'zip',
          spawnSync: () => ({ error: Object.assign(new Error('not found'), { code: 'ENOENT' }) })
        }),
      err => err.code === 'ARCHIVE_MISSING_DEPENDENCY' && err.isTerminal === true
    )
  } finally {
    mod.removeDirSafe(work)
  }
})

test(
  'Windows 全量病态归档测试向量矩阵（System32\\tar.exe 主路径 + PS 5.1 回退 + [test] 中文路径 + PSModulePath 污染）',
  { skip: process.platform !== 'win32' },
  () => {
    const work = makeTempWorkDir()
    try {
      for (const vec of EXPECTATIONS.zipVectors) {
        const zipPath = path.join(work, `${vec.id}.zip`)
        writeZipFile(zipPath, vec.entries)

        // 1. tar.exe 主路径
        const destTar = path.join(work, `out-tar-${vec.id}`)
        if (vec.expectTar === 'accept') {
          mod.extractArchive(zipPath, destTar, { platform: 'win32' })
          assert.ok(mod.collectBusinessFiles(destTar).length > 0, `${vec.id} tar 应成功解压`)
        } else {
          assert.throws(
            () => mod.extractArchive(zipPath, destTar, { platform: 'win32' }),
            err => {
              if (vec.expectCode) {
                assert.equal(err.code, vec.expectCode, `${vec.id} tar 错误码不符: ${err.message}`)
              }
              return true
            },
            `${vec.id} tar 应拒绝`
          )
        }

        // 2. PowerShell 5.1 回退路径（DI 注入 tarExe: null + 注入大小写污染 PSModulePath）
        const destPs = path.join(work, `out-ps-${vec.id}`)
        const pollutedEnv = {
          ...process.env,
          PSModulePath: 'C:\\nonexistent\\polluted1',
          PSMODULEPATH: 'C:\\nonexistent\\polluted2'
        }
        if (vec.expectPs51 === 'accept') {
          mod.extractArchive(zipPath, destPs, { platform: 'win32', tarExe: null, env: pollutedEnv })
          assert.ok(mod.collectBusinessFiles(destPs).length > 0, `${vec.id} PS51 应成功解压`)
        } else {
          assert.throws(
            () =>
              mod.extractArchive(zipPath, destPs, {
                platform: 'win32',
                tarExe: null,
                env: pollutedEnv
              }),
            err => {
              const expectedCode = vec.expectPs51Code || vec.expectCode
              if (expectedCode) {
                assert.equal(err.code, expectedCode, `${vec.id} PS51 错误码不符: ${err.message}`)
              }
              return true
            },
            `${vec.id} PS51 应拒绝`
          )
        }
      }

      // 3. [test] 方括号 + 中文路径经 tar.exe 成功解压
      const bracketDir = path.join(work, '[test] 中文目录')
      fs.mkdirSync(bracketDir, { recursive: true })
      const validZip = path.join(bracketDir, 'libmupdf-test.zip')
      writeZipFile(validZip, [
        { name: 'libmupdf-out/libmupdf.lib', data: 'LIBDATA' },
        { name: 'libmupdf-out/include/mupdf/fitz.h', data: '#pragma once\n' }
      ])
      const bracketDest = path.join(bracketDir, 'extracted')
      mod.extractArchive(validZip, bracketDest, { platform: 'win32' })
      const libRoot = mod.flattenLibRoot(bracketDest)
      assert.equal(mod.hasReadyMupdf(libRoot), true)

      // 4. PS 5.1 路径超长 (>240) 报 ARCHIVE_PATH_TOO_LONG
      const longName = 'a/'.repeat(115) + 'file.txt'
      const longZip = path.join(work, 'long-path.zip')
      writeZipFile(longZip, [{ name: longName, data: 'x' }])
      assert.throws(
        () =>
          mod.extractArchive(longZip, path.join(work, 'out-long'), {
            platform: 'win32',
            tarExe: null
          }),
        err => err.code === 'ARCHIVE_PATH_TOO_LONG'
      )

      // 5. Windows 缺少 tar.exe 解压 .tar.gz 必须直接抛错（无 PS 回退）
      const fakeTgz = path.join(work, 'fake.tar.gz')
      fs.writeFileSync(fakeTgz, 'not-empty')
      assert.throws(
        () =>
          mod.extractArchive(fakeTgz, path.join(work, 'out-tgz'), {
            platform: 'win32',
            tarExe: null
          }),
        err => err.code === 'ARCHIVE_TAR_NOT_FOUND'
      )

      // 6. tar.exe 预检返回非零退出码（非安全错误）时允许回退 PS 5.1 完成安全解压
      const fallbackZip = path.join(work, 'fallback-ok.zip')
      writeZipFile(fallbackZip, [{ name: 'libmupdf-out/ok.txt', data: 'fallback-works' }])
      const fallbackDest = path.join(work, 'out-fallback-ok')
      let psCalled = false
      mod.extractArchive(fallbackZip, fallbackDest, {
        platform: 'win32',
        tarExe: 'C:\\Windows\\System32\\tar.exe',
        spawnSync(cmd, args, options) {
          if (cmd.toLowerCase().endsWith('tar.exe')) {
            return { status: 1, stdout: '', stderr: 'simulated tar failure' }
          }
          psCalled = true
          return require('child_process').spawnSync(cmd, args, options)
        }
      })
      assert.equal(psCalled, true, 'tar.exe 非终态失败应触发 PS 5.1 回退')
      assert.equal(
        fs.readFileSync(path.join(fallbackDest, 'libmupdf-out', 'ok.txt'), 'utf8'),
        'fallback-works'
      )
    } finally {
      mod.removeDirSafe(work)
    }
  }
)
