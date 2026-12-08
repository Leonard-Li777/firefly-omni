// @win-archive-contract: v1
/**
 * 纯 Node.js 确定性 ZIP 病态测试向量生成器（零第三方依赖）
 * 用于精确构造标准压缩工具拒绝生成的病态条目（../、..\、盘符、ADS、保留设备名、Unix symlink 位等）。
 */
const fs = require('fs')

const CRC_TABLE = (() => {
  const table = new Uint32Array(256)
  for (let i = 0; i < 256; i++) {
    let c = i
    for (let k = 0; k < 8; k++) {
      c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1
    }
    table[i] = c >>> 0
  }
  return table
})()

function crc32(buf) {
  let c = 0xffffffff
  for (let i = 0; i < buf.length; i++) {
    c = CRC_TABLE[(c ^ buf[i]) & 0xff] ^ (c >>> 8)
  }
  return (c ^ 0xffffffff) >>> 0
}

/**
 * 构建未压缩 (STORED) ZIP 缓冲区，支持任意原始文件名与 Unix ExternalAttributes。
 * @param {Array<{ name: string, data?: string|Buffer, unixMode?: number }>} entries
 * @returns {Buffer}
 */
function buildZipBuffer(entries) {
  const localParts = []
  const centralParts = []
  let offset = 0

  for (const entry of entries) {
    const nameBuf = Buffer.from(entry.name, 'utf8')
    const dataBuf = Buffer.isBuffer(entry.data) ? entry.data : Buffer.from(entry.data || '', 'utf8')
    const crc = crc32(dataBuf)
    const isUtf8 = /[^\x00-\x7f]/.test(entry.name)
    const flags = isUtf8 ? 0x0800 : 0x0000
    const unixMode =
      typeof entry.unixMode === 'number'
        ? entry.unixMode
        : entry.name.endsWith('/')
          ? 0o040755
          : 0o100644
    const extAttrs = (unixMode << 16) >>> 0

    // Local File Header (30 bytes + name)
    const lfh = Buffer.alloc(30)
    lfh.writeUInt32LE(0x04034b50, 0)
    lfh.writeUInt16LE(20, 4) // version needed
    lfh.writeUInt16LE(flags, 6)
    lfh.writeUInt16LE(0, 8) // method: STORED
    lfh.writeUInt16LE(0, 10) // mod time
    lfh.writeUInt16LE(0x5421, 12) // mod date
    lfh.writeUInt32LE(crc, 14)
    lfh.writeUInt32LE(dataBuf.length, 18)
    lfh.writeUInt32LE(dataBuf.length, 22)
    lfh.writeUInt16LE(nameBuf.length, 26)
    lfh.writeUInt16LE(0, 28) // extra length

    localParts.push(lfh, nameBuf, dataBuf)

    // Central Directory Header (46 bytes + name)
    const cdh = Buffer.alloc(46)
    cdh.writeUInt32LE(0x02014b50, 0)
    cdh.writeUInt16LE(0x031e, 4) // version made by: Unix (3) + 3.0
    cdh.writeUInt16LE(20, 6) // version needed
    cdh.writeUInt16LE(flags, 8)
    cdh.writeUInt16LE(0, 10) // method: STORED
    cdh.writeUInt16LE(0, 12) // mod time
    cdh.writeUInt16LE(0x5421, 14) // mod date
    cdh.writeUInt32LE(crc, 16)
    cdh.writeUInt32LE(dataBuf.length, 20)
    cdh.writeUInt32LE(dataBuf.length, 24)
    cdh.writeUInt16LE(nameBuf.length, 28)
    cdh.writeUInt16LE(0, 30) // extra len
    cdh.writeUInt16LE(0, 32) // comment len
    cdh.writeUInt16LE(0, 34) // disk number
    cdh.writeUInt16LE(0, 36) // internal attrs
    cdh.writeUInt32LE(extAttrs, 38) // external attrs
    cdh.writeUInt32LE(offset, 42) // local header offset

    centralParts.push(cdh, nameBuf)
    offset += lfh.length + nameBuf.length + dataBuf.length
  }

  const centralBuf = Buffer.concat(centralParts)
  const eocd = Buffer.alloc(22)
  eocd.writeUInt32LE(0x06054b50, 0)
  eocd.writeUInt16LE(0, 4)
  eocd.writeUInt16LE(0, 6)
  eocd.writeUInt16LE(entries.length, 8)
  eocd.writeUInt16LE(entries.length, 10)
  eocd.writeUInt32LE(centralBuf.length, 12)
  eocd.writeUInt32LE(offset, 16)
  eocd.writeUInt16LE(0, 20)

  return Buffer.concat([...localParts, centralBuf, eocd])
}

function writeZipFile(filePath, entries) {
  fs.writeFileSync(filePath, buildZipBuffer(entries))
}

module.exports = {
  buildZipBuffer,
  writeZipFile
}
