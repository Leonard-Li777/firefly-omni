use std::path::Path;
use std::time::Instant;
use chacha20poly1305::{
    aead::{AeadInPlace, KeyInit},
    ChaCha20Poly1305, Nonce, Tag,
};
use zeroize::Zeroizing;

use crate::{
    error::FfpError,
    header::TAG_LEN,
    key::{derive_app_key, LOCAL_KEY_EPOCH},
    payload::DecryptedPayload,
};

/// 校验 v2 Header 的 key_epoch、资源哈希前缀与槽位绑定
fn validate_v2_header_binding(
    file_bytes: &[u8],
    expected_id_hash: &str,
    expected_slot: &str,
    expected_version: &str,
) -> Result<(), FfpError> {
    let header = crate::header::parse_v2_header(file_bytes)?;
    if header.key_epoch != LOCAL_KEY_EPOCH as u32 {
        return Err(FfpError::KeyEpochMismatch(
            header.key_epoch.min(u16::MAX as u32) as u16,
            LOCAL_KEY_EPOCH,
        ));
    }
    let h = &header.resource_id_hash;
    let actual_id_prefix = format!("{:02x}{:02x}{:02x}{:02x}", h[0], h[1], h[2], h[3]);
    if actual_id_prefix != expected_id_hash || header.slot != expected_slot {
        return Err(FfpError::AadMismatch {
            expected_id_hash: expected_id_hash.to_string(),
            expected_slot: expected_slot.to_string(),
            expected_version: expected_version.to_string(),
            actual_id_hash: actual_id_prefix,
            actual_slot: header.slot.to_string(),
            actual_version: "v2".to_string(),
        });
    }
    Ok(())
}

/// 从加密的 .ffpc 复合流容器中零拷贝原地解密载荷，并严格校验全头部与 AAD。
pub fn decrypt_ffpc_payload(
    ffpc_path: &Path,
    expected_id_hash: &str,
    expected_slot: &str,
    expected_version: &str,
) -> Result<DecryptedPayload, FfpError> {
    let t_read = Instant::now();
    let file_bytes = std::fs::read(ffpc_path)?;
    let read_ms = t_read.elapsed().as_millis();
    let payload = decrypt_ffpc_vec(
        file_bytes,
        expected_id_hash,
        expected_slot,
        expected_version,
    )?;
    tracing::debug!(
        path = %ffpc_path.display(),
        read_ms,
        onnx_len = payload.onnx_len(),
        "ffp-crypto 文件读取与零拷贝原地解密完成"
    );
    Ok(payload)
}

/// 零拷贝原地解密自有缓冲（0 额外密文 `to_vec()` 堆分配，Drop 时整块自动清零）
pub fn decrypt_ffpc_vec(
    file_bytes: Vec<u8>,
    expected_id_hash: &str,
    expected_slot: &str,
    expected_version: &str,
) -> Result<DecryptedPayload, FfpError> {
    validate_v2_header_binding(&file_bytes, expected_id_hash, expected_slot, expected_version)?;
    let master_key = derive_app_key();
    let (storage, ct_start, pt_len) = decrypt_v2_stream_in_place(file_bytes, &master_key)?;
    DecryptedPayload::try_with_offset(storage, ct_start, pt_len, 0)
}

/// 核心内存字节解密实现（V4 纯 v2 容器协议，保留向后兼容切片入口）
pub fn decrypt_ffpc_bytes(
    file_bytes: &[u8],
    expected_id_hash: &str,
    expected_slot: &str,
    expected_version: &str,
) -> Result<DecryptedPayload, FfpError> {
    validate_v2_header_binding(file_bytes, expected_id_hash, expected_slot, expected_version)?;
    let master_key = derive_app_key();
    let plaintext = decrypt_v2_stream(file_bytes, &master_key)?;
    let onnx_len = plaintext.len();
    DecryptedPayload::try_with_offset(plaintext, 0, onnx_len, 0)
}

/// 原地解密 v2 密文容器流（零额外密文拷贝）
///
/// 返回 `(storage, ct_start, pt_len)`：明文位于 `&storage[ct_start..ct_start + pt_len]`，
/// 整个 `storage` 由 `Zeroizing<Vec<u8>>` 托管，析构时自动清零。
pub fn decrypt_v2_stream_in_place(
    file_bytes: Vec<u8>,
    master_key: &[u8; 32],
) -> Result<(Zeroizing<Vec<u8>>, usize, usize), FfpError> {
    use crate::header::parse_v2_header;
    use crate::key::derive_v2_aead_sub_key;
    use sha2::{Digest, Sha256};

    let (ct_start, ct_end, pt_len, aad_copy, nonce_bytes, tag_bytes, expected_sha256, sub_key) = {
        let header = parse_v2_header(&file_bytes)?;
        let header_len = header.header_len;
        let pt_len = usize::try_from(header.plaintext_len)
            .map_err(|_| FfpError::InvalidFormat("明文长度超出平台 usize 上限".into()))?;
        let expected_total_len = header_len
            .checked_add(pt_len)
            .and_then(|v| v.checked_add(TAG_LEN))
            .ok_or_else(|| FfpError::InvalidFormat("容器总长度计算溢出".into()))?;

        if file_bytes.len() != expected_total_len {
            return Err(FfpError::CiphertextLengthMismatch {
                declared: header.plaintext_len,
                actual: (file_bytes.len().saturating_sub(header_len.saturating_add(TAG_LEN))) as u64,
            });
        }

        let ct_start = header_len;
        let ct_end = ct_start + pt_len;
        let mut tag_bytes = [0u8; TAG_LEN];
        tag_bytes.copy_from_slice(&file_bytes[ct_end..ct_end + TAG_LEN]);

        let sub_key = Zeroizing::new(derive_v2_aead_sub_key(
            master_key,
            &header.resource_id_hash,
            header.slot,
            header.role,
            header.key_epoch,
        ));

        (
            ct_start,
            ct_end,
            pt_len,
            header.aad.to_vec(),
            header.nonce,
            tag_bytes,
            header.plaintext_sha256,
            sub_key,
        )
    };

    let mut storage = Zeroizing::new(file_bytes);

    let t_decrypt = Instant::now();
    let cipher = ChaCha20Poly1305::new_from_slice(&*sub_key)
        .map_err(|_| FfpError::InvalidFormat("初始化 ChaCha20Poly1305 失败".into()))?;
    cipher
        .decrypt_in_place_detached(
            Nonce::from_slice(&nonce_bytes),
            &aad_copy,
            &mut storage[ct_start..ct_end],
            Tag::from_slice(&tag_bytes),
        )
        .map_err(|_| FfpError::AeadDecryptFailed)?;
    let decrypt_ms = t_decrypt.elapsed().as_millis();

    // 解密后明文 SHA-256 完整性强断言
    let t_sha = Instant::now();
    let mut hasher = Sha256::new();
    hasher.update(&storage[ct_start..ct_end]);
    let actual_sha: [u8; 32] = hasher.finalize().into();
    let sha256_ms = t_sha.elapsed().as_millis();

    if actual_sha != expected_sha256 {
        return Err(FfpError::InvalidFormat("明文 SHA-256 摘要不匹配".into()));
    }

    tracing::debug!(
        pt_len,
        decrypt_ms,
        sha256_ms,
        "ffp-crypto v2 原地 AEAD 解密与 SHA-256 校验完成"
    );

    Ok((storage, ct_start, pt_len))
}

/// 从 v2 密文容器流中安全解密单个角色流明文 (规格书 §3.2 / §3.3)
///
/// 校验步骤：
/// 1. 解析 v2 Header 并执行全部前置边界门禁 (Magic, 版本, 长度粗筛, slotLen/roleLen 强自洽断言)；
/// 2. 校验文件总长度是否严格等于 headerLen + plaintextLen + 16 (禁止尾随垃圾追加, N-02)；
/// 3. 校验密文载荷长度严格等于 header.plaintext_len；
/// 4. 派生专属 v2 AEAD 子密钥；
/// 5. 原地解密并认证 Tag，使用 Header 原始字节切片作为 AAD；
/// 6. 解密后计算明文 SHA-256，强断言与 header.plaintext_sha256 100% 吻合；
/// 7. 返回解密明文字节 (被 Zeroizing 保护)。
pub fn decrypt_v2_stream(
    file_bytes: &[u8],
    master_key: &[u8; 32],
) -> Result<Zeroizing<Vec<u8>>, FfpError> {
    use sha2::{Digest, Sha256};
    use crate::header::parse_v2_header;
    use crate::key::derive_v2_aead_sub_key;

    let header = parse_v2_header(file_bytes)?;

    let header_len = header.header_len;
    let pt_len = usize::try_from(header.plaintext_len)
        .map_err(|_| FfpError::InvalidFormat("明文长度超出平台 usize 上限".into()))?;
    let expected_total_len = header_len
        .checked_add(pt_len)
        .and_then(|v| v.checked_add(TAG_LEN))
        .ok_or_else(|| FfpError::InvalidFormat("容器总长度计算溢出".into()))?;

    if file_bytes.len() != expected_total_len {
        return Err(FfpError::CiphertextLengthMismatch {
            declared: header.plaintext_len,
            actual: (file_bytes.len().saturating_sub(header_len + TAG_LEN)) as u64,
        });
    }

    let ct_start = header_len;
    let ct_end = ct_start + pt_len;
    let tag_bytes = &file_bytes[ct_end..ct_end + TAG_LEN];

    let sub_key = Zeroizing::new(derive_v2_aead_sub_key(
        master_key,
        &header.resource_id_hash,
        header.slot,
        header.role,
        header.key_epoch,
    ));

    let cipher = ChaCha20Poly1305::new_from_slice(&*sub_key)
        .map_err(|_| FfpError::InvalidFormat("初始化 ChaCha20Poly1305 失败".into()))?;

    let nonce = Nonce::from_slice(&header.nonce);
    let tag = Tag::from_slice(tag_bytes);

    let mut decrypted_storage = Zeroizing::new(file_bytes[ct_start..ct_end].to_vec());

    cipher
        .decrypt_in_place_detached(nonce, header.aad, &mut decrypted_storage, tag)
        .map_err(|_| FfpError::AeadDecryptFailed)?;

    // 解密后明文 SHA-256 完整性强断言
    let mut hasher = Sha256::new();
    hasher.update(&decrypted_storage);
    let actual_sha: [u8; 32] = hasher.finalize().into();

    if actual_sha != header.plaintext_sha256 {
        return Err(FfpError::InvalidFormat("明文 SHA-256 摘要不匹配".into()));
    }

    Ok(decrypted_storage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::build_v2_header_bytes;
    use crate::key::{derive_v2_aead_sub_key, derive_v2_siv_nonce};
    use sha2::{Digest, Sha256};

    /// 构造标准 FFPC v2 密文容器字节，供单测复现真实加解密路径
    fn build_v2_container(
        master_key: &[u8; 32],
        resource_id_hash: [u8; 16],
        slot: &str,
        role: &str,
        key_epoch: u32,
        plaintext: &[u8],
    ) -> Vec<u8> {
        let mut hasher = Sha256::new();
        hasher.update(plaintext);
        let plaintext_sha256: [u8; 32] = hasher.finalize().into();
        let siblings_digest = [0xABu8; 32];
        let nonce = derive_v2_siv_nonce(master_key, &resource_id_hash, slot, &plaintext_sha256);
        let header_bytes = build_v2_header_bytes(
            &resource_id_hash,
            slot,
            role,
            key_epoch,
            plaintext.len() as u64,
            &plaintext_sha256,
            &siblings_digest,
            &nonce,
        )
        .unwrap();
        let sub_key = derive_v2_aead_sub_key(master_key, &resource_id_hash, slot, role, key_epoch);
        let cipher = ChaCha20Poly1305::new_from_slice(&sub_key).unwrap();
        let mut ct = plaintext.to_vec();
        let tag = cipher
            .encrypt_in_place_detached(Nonce::from_slice(&nonce), &header_bytes, &mut ct)
            .unwrap();

        let mut out = header_bytes;
        out.extend_from_slice(&ct);
        out.extend_from_slice(&tag);
        out
    }

    #[test]
    fn test_decrypt_ffpc_vec_matches_decrypt_ffpc_bytes() {
        let master_key = derive_app_key();
        let mut id_hash = [0u8; 16];
        id_hash[0..4].copy_from_slice(&[0x48, 0x5c, 0x04, 0xb7]);
        let plaintext = b"ZERO_COPY_IN_PLACE_ONNX_PAYLOAD_BYTES_1234567890";

        let container = build_v2_container(
            &master_key,
            id_hash,
            "base_embedding",
            "model",
            LOCAL_KEY_EPOCH as u32,
            plaintext,
        );

        let via_bytes =
            decrypt_ffpc_bytes(&container, "485c04b7", "base_embedding", "v2").unwrap();
        let via_vec =
            decrypt_ffpc_vec(container, "485c04b7", "base_embedding", "v2").unwrap();

        assert_eq!(via_vec.onnx_slice(), via_bytes.onnx_slice());
        assert_eq!(via_vec.onnx_slice(), plaintext);
        assert!(via_vec.tok_slice().is_none());
        assert_eq!(via_vec.onnx_len(), plaintext.len());
        assert_eq!(via_vec.tok_len(), 0);
        assert_eq!(via_vec.total_len(), plaintext.len());
    }

    #[test]
    fn test_decrypt_ffpc_vec_single_byte_tamper_fails_aead() {
        let master_key = derive_app_key();
        let mut id_hash = [0u8; 16];
        id_hash[0..4].copy_from_slice(&[0x48, 0x5c, 0x04, 0xb7]);
        let plaintext = b"PAYLOAD_FOR_TAMPER_CHECK";

        let mut container = build_v2_container(
            &master_key,
            id_hash,
            "base_embedding",
            "model",
            LOCAL_KEY_EPOCH as u32,
            plaintext,
        );
        // 篡改密文区中间单字节
        let mid = container.len() - TAG_LEN - 4;
        container[mid] ^= 0x01;

        let err = decrypt_ffpc_vec(container, "485c04b7", "base_embedding", "v2")
            .expect_err("单字节篡改必须触发 AeadDecryptFailed");
        assert!(matches!(err, FfpError::AeadDecryptFailed), "实际错误: {:?}", err);
    }

    #[test]
    fn test_decrypt_ffpc_vec_trailing_garbage_rejected() {
        let master_key = derive_app_key();
        let mut id_hash = [0u8; 16];
        id_hash[0..4].copy_from_slice(&[0x48, 0x5c, 0x04, 0xb7]);
        let plaintext = b"PAYLOAD_FOR_TRAILING_GARBAGE";

        let mut container = build_v2_container(
            &master_key,
            id_hash,
            "base_embedding",
            "model",
            LOCAL_KEY_EPOCH as u32,
            plaintext,
        );
        container.push(0x99);

        let err = decrypt_ffpc_vec(container, "485c04b7", "base_embedding", "v2")
            .expect_err("尾随垃圾字节必须触发 CiphertextLengthMismatch");
        assert!(
            matches!(err, FfpError::CiphertextLengthMismatch { .. }),
            "实际错误: {:?}",
            err
        );
    }

    #[test]
    fn test_try_with_offset_boundaries_and_tok_none() {
        // 1. offset + onnx_len 恰好等于 storage.len() -> Ok 且 tok_len == 0 时 tok_slice() 恒返 None
        let storage = Zeroizing::new(b"HDR_ONNXDATA".to_vec());
        let p = DecryptedPayload::try_with_offset(storage, 4, 8, 0).unwrap();
        assert_eq!(p.onnx_slice(), b"ONNXDATA");
        assert!(p.tok_slice().is_none());
        assert_eq!(p.total_len(), 8);

        // 2. 允许尾部 Tag 保留在 storage 中
        let storage_with_tag = Zeroizing::new(b"HDR_ONNXDATA_TAG16".to_vec());
        let p_tag = DecryptedPayload::try_with_offset(storage_with_tag, 4, 8, 0).unwrap();
        assert_eq!(p_tag.onnx_slice(), b"ONNXDATA");
        assert!(p_tag.tok_slice().is_none());

        // 3. offset + onnx_len 超过 storage.len() 1 字节 -> Err
        let err_oob = DecryptedPayload::try_with_offset(Zeroizing::new(vec![0u8; 12]), 4, 9, 0)
            .expect_err("越界 1 字节必须返 Err");
        assert!(matches!(err_oob, FfpError::InvalidFormat(_)));

        // 4. checked_add 溢出边界 -> Err
        let err_ovf =
            DecryptedPayload::try_with_offset(Zeroizing::new(vec![0u8; 16]), usize::MAX, 1, 0)
                .expect_err("usize 溢出必须返 Err");
        assert!(matches!(err_ovf, FfpError::InvalidFormat(_)));

        let err_ovf2 =
            DecryptedPayload::try_with_offset(Zeroizing::new(vec![0u8; 16]), 1, usize::MAX, 1)
                .expect_err("onnx_len + tok_len 溢出必须返 Err");
        assert!(matches!(err_ovf2, FfpError::InvalidFormat(_)));
    }
}
