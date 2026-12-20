use zeroize::Zeroizing;

use crate::error::FfpError;

/// 解密载荷：单缓冲持有完整明文，对外暴露不可变切片视图（W-01 / M-07 零二次堆分配）
pub struct DecryptedPayload {
    /// 底层连续内存（允许前缀为已校验 Header、尾部含 16B Tag），私有封装强制经切片视图访问，Drop 时自动 zeroize
    storage: Zeroizing<Vec<u8>>,
    /// 明文起始偏移量（原地解密场景等于 v2 Header 长度，兼容场景为 0）
    offset: usize,
    pub(crate) onnx_len: usize,
    pub(crate) tok_len: usize,
}

impl std::fmt::Debug for DecryptedPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecryptedPayload")
            .field("storage_len", &self.storage.len())
            .field("offset", &self.offset)
            .field("onnx_len", &self.onnx_len)
            .field("tok_len", &self.tok_len)
            .finish()
    }
}

impl DecryptedPayload {
    /// 兼容旧调用方的零偏移构造器（严禁对外部容器长度触发 panic 的新路径使用，请迁至 `try_with_offset`）
    #[deprecated(note = "请改用无 panic 构造器 DecryptedPayload::try_with_offset")]
    pub fn new(storage: Zeroizing<Vec<u8>>, onnx_len: usize, tok_len: usize) -> Self {
        assert_eq!(
            storage.len(),
            onnx_len + tok_len,
            "载荷总大小必须严格等于 onnx_len + tok_len"
        );
        Self {
            storage,
            offset: 0,
            onnx_len,
            tok_len,
        }
    }

    /// 无 panic 带偏移构造器：允许尾部保留 Tag 字节（仅校验 `offset + onnx_len + tok_len <= storage.len()`）
    pub fn try_with_offset(
        storage: Zeroizing<Vec<u8>>,
        offset: usize,
        onnx_len: usize,
        tok_len: usize,
    ) -> Result<Self, FfpError> {
        let end = offset
            .checked_add(onnx_len)
            .and_then(|v| v.checked_add(tok_len))
            .ok_or_else(|| FfpError::InvalidFormat("载荷偏移与长度相加溢出".into()))?;
        if end > storage.len() {
            return Err(FfpError::InvalidFormat(format!(
                "载荷切片越界: offset={}, onnx_len={}, tok_len={}, storage_len={}",
                offset,
                onnx_len,
                tok_len,
                storage.len()
            )));
        }
        Ok(Self {
            storage,
            offset,
            onnx_len,
            tok_len,
        })
    }

    /// 借出 ONNX 模型字节切片视图
    pub fn onnx_slice(&self) -> &[u8] {
        &self.storage[self.offset..self.offset + self.onnx_len]
    }

    /// 借出可选分词器切片视图（`tok_len == 0` 时恒返 `None`）
    pub fn tok_slice(&self) -> Option<&[u8]> {
        if self.tok_len > 0 {
            let tok_start = self.offset + self.onnx_len;
            Some(&self.storage[tok_start..tok_start + self.tok_len])
        } else {
            None
        }
    }

    /// 获取 ONNX 字节数
    pub fn onnx_len(&self) -> usize {
        self.onnx_len
    }

    /// 获取 Tokenizer 字节数
    pub fn tok_len(&self) -> usize {
        self.tok_len
    }

    /// 获取逻辑明文载荷总大小（`onnx_len + tok_len`）
    pub fn total_len(&self) -> usize {
        self.onnx_len + self.tok_len
    }
}
