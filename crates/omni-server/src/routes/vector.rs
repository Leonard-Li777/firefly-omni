//! vector.rs — 嵌入式向量引擎 HTTP 交互端点 (zvec / RaBitQ / INT8)
//!
//! 依据 ADR-0038 / ADR-0046 / ADR-0054 与 docs/specs/embeddinggemma-dual-profile-and-wemm-retirement-spec.md 架构决议：
//! - POST /api/v1/vector/upsert: 写入/更新特征向量 (自动按长度路由 256d, 384d, 512d, 768d)；
//! - POST /api/v1/vector/search: < 1ms Top-K ANN 检索 (RaBitQ 初筛 + INT8 重排，自动按查询向量维度路由)；
//! - POST /api/v1/vector/get: 批量按指纹与维度读取反量化浮点向量；
//! - DELETE /api/v1/vector/delete: 批量删除特征向量 (同步清理四槽位)。

use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use omni_pro::text::TextEmbedder;
use serde::{Deserialize, Serialize};
use std::time::Instant;

use crate::AppState;

/// FFV1 二进制向量流内容类型（Spec §2.4.2 / §3.2 / AC-4）
pub const FFV1_CONTENT_TYPE: &str = "application/x-firefly-f32vec";
pub const FFV1_MAGIC: &[u8; 4] = b"FFV1";
pub const FFV1_VERSION: u16 = 1;
pub const FFV1_FLAGS: u16 = 0;
/// 未命中哨兵（0..=15 为合法命中 encoder_id，0 保留给 Unknown/Legacy，16..=254 显式拒绝）
pub const FFV1_ENCODER_MISSING: u8 = 0xFF;
pub const FFV1_MAX_ENCODER_ID: u8 = 15;

/// 检测请求 Accept 头是否协商 FFV1 二进制向量流
pub fn accepts_ffv1(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase().contains(FFV1_CONTENT_TYPE))
        .unwrap_or(false)
}

/// 将按请求序排列的向量结果编码为小端序 FFV1 二进制帧：
/// `[0..16)` Header (`"FFV1"`, `version=1: u16`, `flags=0: u16`, `N: u32`, `D: u32`) +
/// `[16..16+N)` `encoder_ids: u8[N]` (`0xFF` = miss, `0..=15` = hit) +
/// `0..3B` 4 字节对齐零填充 + `hit_count * D * 4` 字节小端序 `f32`。
pub fn encode_ffv1(dim: u32, items: &[Option<(u8, &[f32])>]) -> anyhow::Result<Vec<u8>> {
    let n = u32::try_from(items.len())
        .map_err(|_| anyhow::anyhow!("FFV1 requested_count overflow"))?;
    let mut hit_count: usize = 0;
    for (idx, item) in items.iter().enumerate() {
        if let Some((enc_id, vec)) = item {
            if *enc_id > FFV1_MAX_ENCODER_ID {
                anyhow::bail!(
                    "FFV1 invalid encoder_id {} at index {} (allowed 0..=15 or 0xFF miss)",
                    enc_id,
                    idx
                );
            }
            if vec.len() != dim as usize {
                anyhow::bail!(
                    "FFV1 vector dim mismatch at index {}: expected {}, got {}",
                    idx,
                    dim,
                    vec.len()
                );
            }
            if let Some(&bad) = vec.iter().find(|v| !v.is_finite()) {
                anyhow::bail!("FFV1 non-finite float ({bad}) at index {idx}");
            }
            hit_count += 1;
        }
    }

    let meta_len = 16usize + items.len();
    let pad = (4 - (meta_len % 4)) % 4;
    let payload_bytes = hit_count
        .checked_mul(dim as usize)
        .and_then(|v| v.checked_mul(4))
        .ok_or_else(|| anyhow::anyhow!("FFV1 payload byte size overflow"))?;
    let total_bytes = meta_len
        .checked_add(pad)
        .and_then(|v| v.checked_add(payload_bytes))
        .ok_or_else(|| anyhow::anyhow!("FFV1 total byte size overflow"))?;

    let mut out = Vec::with_capacity(total_bytes);
    out.extend_from_slice(FFV1_MAGIC);
    out.extend_from_slice(&FFV1_VERSION.to_le_bytes());
    out.extend_from_slice(&FFV1_FLAGS.to_le_bytes());
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&dim.to_le_bytes());

    for item in items {
        match item {
            Some((enc_id, _)) => out.push(*enc_id),
            None => out.push(FFV1_ENCODER_MISSING),
        }
    }
    for _ in 0..pad {
        out.push(0u8);
    }
    for item in items {
        if let Some((_, vec)) = item {
            for &v in *vec {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
    }

    debug_assert_eq!(out.len(), total_bytes);
    Ok(out)
}

/// 单个向量条目
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VectorUpsertItem {
    #[serde(alias = "file_fingerprint")]
    pub file_fingerprint: String,
    pub vector: Vec<f32>,
    /// 编码器身份（0=Unknown/Legacy, 1=Bekko, 2=ChineseCLIP, 3=MobileCLIP, 4=Gemma, 5=WeMM-Omni-0.9B）。
    /// HTTP 层用 `Option<u8>` 接收以便区分缺省；缺省一律 400 `encoder_id_required`
    /// （缺字节默认 0 只适用于旧落盘文件读取，不适用于 HTTP 入参）。
    #[serde(default)]
    pub encoder_id: Option<u8>,
}

/// 灵活支持单项或批量的 Upsert 载荷
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum VectorUpsertPayload {
    Single(VectorUpsertItem),
    Batch(Vec<VectorUpsertItem>),
    Wrapped { items: Vec<VectorUpsertItem> },
}

/// Upsert 响应体
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VectorUpsertResponse {
    pub success: bool,
    pub count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 检索请求体
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VectorSearchRequest {
    /// 256 维 / 384 维 / 512 维 / 768 维 浮点查询特征向量
    pub vector: Vec<f32>,
    /// 最大召回数 (默认 10)
    #[serde(default = "default_top_k", alias = "top_k")]
    pub top_k: usize,
    /// 相似度阈值 ([-1.0, 1.0]，低于此阈值的项被过滤)
    pub threshold: Option<f32>,
    /// 编码器白名单：必填且不得为空数组，仅对命中编码器的记录打分（过滤发生在
    /// RaBitQ 预判 / 打分 / 排序 / truncate 之前，防止 top-K 被异空间记录占满而饿死）。
    /// 缺省或空数组一律 400 `encoder_filter_required`，禁止解释为「不过滤」。
    #[serde(default)]
    pub encoder_filter: Option<Vec<u8>>,
    /// 可选工作区作用域过滤：传入后仅在该 workspace_id 所属文件（含 :cN / :tcN 切片）内执行 Top-K 检索，
    /// 彻底阻断其他工作区的海量向量（如长视频切片）占满全局 Top-K 导致当前工作区召回归零。
    #[serde(default, alias = "workspace_id")]
    pub workspace_id: Option<i64>,
}

fn default_top_k() -> usize {
    10
}

/// 检索命中项
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VectorMatchItem {
    pub file_fingerprint: String,
    pub score: f32,
    pub rank: usize,
    /// 命中记录的编码器身份（zvec v3 encoder_id）
    pub encoder_id: u8,
}

/// 检索响应体
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VectorSearchResponse {
    pub matches: Vec<VectorMatchItem>,
    pub duration_us: u128,
    pub count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 批量读取反量化向量请求体: POST /api/v1/vector/get
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VectorGetRequest {
    #[serde(alias = "file_fingerprints")]
    pub file_fingerprints: Vec<String>,
    #[serde(default = "default_get_dim")]
    pub dim: usize,
    /// 是否返回反量化浮点向量（默认 true）；为 false 时仅返回存在性与 encoderId，跳过 INT8 反量化与 JSON 浮点数组序列化
    #[serde(default = "default_true", alias = "include_vectors")]
    pub include_vectors: bool,
}

fn default_get_dim() -> usize {
    384
}

fn default_true() -> bool {
    true
}

/// 单个反量化读取项
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VectorGetItem {
    pub file_fingerprint: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vector: Vec<f32>,
    /// 该向量落盘时携带的编码器身份（zvec v3 encoder_id），供 desktop 探活/白名单判定
    pub encoder_id: u8,
}

/// 批量读取反量化向量响应体
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VectorGetResponse {
    pub vectors: Vec<VectorGetItem>,
    pub count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 删除请求体 (灵活支持数组或对象封装，兼容 camelCase 与 snake_case)
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum VectorDeletePayload {
    #[serde(rename_all = "camelCase")]
    List {
        #[serde(alias = "file_fingerprints")]
        file_fingerprints: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    Single {
        #[serde(alias = "file_fingerprint")]
        file_fingerprint: String,
    },
    RawList(Vec<String>),
}

/// 删除响应体
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VectorDeleteResponse {
    pub success: bool,
    pub deleted_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 批量按指纹与维度读取反量化向量: POST /api/v1/vector/get
/// 支持 `Accept: application/x-firefly-f32vec` 协商返回零拷贝 FFV1 二进制流（仅 `include_vectors == true`）。
pub async fn vector_get_handler(
    headers: HeaderMap,
    State(state): State<AppState>,
    Json(req): Json<VectorGetRequest>,
) -> Response {
    if req.dim != 256 && req.dim != 384 && req.dim != 512 && req.dim != 768 {
        return (
            StatusCode::BAD_REQUEST,
            Json(VectorGetResponse {
                vectors: Vec::new(),
                count: 0,
                error: Some(format!("不支持的向量维度: {} (仅支持 256, 384, 512, 768)", req.dim)),
            }),
        )
            .into_response();
    }

    let want_ffv1 = req.include_vectors && accepts_ffv1(&headers);

    if req.file_fingerprints.is_empty() {
        if want_ffv1 {
            if let Ok(bytes) = encode_ffv1(req.dim as u32, &[]) {
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, HeaderValue::from_static(FFV1_CONTENT_TYPE))
                    .body(Body::from(bytes))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
        }
        return (
            StatusCode::OK,
            Json(VectorGetResponse {
                vectors: Vec::new(),
                count: 0,
                error: None,
            }),
        )
            .into_response();
    }

    let vector_engine = state.vector.clone();
    let dim = req.dim;
    let fps = req.file_fingerprints;
    let include_vectors = req.include_vectors;

    if want_ffv1 {
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<u8>> {
            let mut entries: Vec<Option<(u8, Vec<f32>)>> = Vec::with_capacity(fps.len());
            for fp in fps {
                if let Some((vec, enc)) = vector_engine.get_vector_entry(&fp, dim) {
                    entries.push(Some((enc, vec)));
                } else {
                    entries.push(None);
                }
            }
            let refs: Vec<Option<(u8, &[f32])>> = entries
                .iter()
                .map(|e| e.as_ref().map(|(enc, v)| (*enc, v.as_slice())))
                .collect();
            encode_ffv1(dim as u32, &refs)
        })
        .await;

        return match result {
            Ok(Ok(bytes)) => Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, HeaderValue::from_static(FFV1_CONTENT_TYPE))
                .body(Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
            Ok(Err(err)) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(VectorGetResponse {
                    vectors: Vec::new(),
                    count: 0,
                    error: Some(format!("FFV1 encode failed: {err}")),
                }),
            )
                .into_response(),
            Err(join_err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(VectorGetResponse {
                    vectors: Vec::new(),
                    count: 0,
                    error: Some(format!("Task execution panic: {join_err}")),
                }),
            )
                .into_response(),
        };
    }

    let result = tokio::task::spawn_blocking(move || {
        let mut items = Vec::with_capacity(fps.len());
        for fp in fps {
            // 不做白名单过滤：encoderId 原样透出，由 desktop 按当前档位判定（探活/白名单）
            if include_vectors {
                if let Some((vec, enc)) = vector_engine.get_vector_entry(&fp, dim) {
                    items.push(VectorGetItem {
                        file_fingerprint: fp,
                        vector: vec,
                        encoder_id: enc,
                    });
                }
            } else if let Some(enc) = vector_engine.get_vector_encoder_id(&fp, dim) {
                items.push(VectorGetItem {
                    file_fingerprint: fp,
                    vector: Vec::new(),
                    encoder_id: enc,
                });
            }
        }
        items
    })
    .await;

    match result {
        Ok(vectors) => {
            let count = vectors.len();
            (
                StatusCode::OK,
                Json(VectorGetResponse {
                    vectors,
                    count,
                    error: None,
                }),
            )
                .into_response()
        }
        Err(join_err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(VectorGetResponse {
                vectors: Vec::new(),
                count: 0,
                error: Some(format!("Task execution panic: {join_err}")),
            }),
        )
            .into_response(),
    }
}

/// upsert 入参校验：把 HTTP 条目转换为引擎条目。
///
/// 缺 `encoderId` 一律 400 `encoder_id_required`。本函数是纯校验，不触碰引擎，
/// 由 handler 在 `spawn_blocking` 与任何写入之前调用；缺字节默认 0 仅适用于旧落盘文件读取，
/// 不适用于 HTTP 入参。
fn resolve_upsert_batch(
    items: Vec<VectorUpsertItem>,
) -> Result<Vec<omni_pro::vector_engine::VectorUpsertItem>, (StatusCode, &'static str)> {
    let mut batch = Vec::with_capacity(items.len());
    for it in items {
        let encoder_id = it
            .encoder_id
            .ok_or((StatusCode::BAD_REQUEST, "encoder_id_required"))?;
        batch.push(omni_pro::vector_engine::VectorUpsertItem {
            file_fingerprint: it.file_fingerprint,
            vector: it.vector,
            encoder_id,
        });
    }
    Ok(batch)
}

/// 检索入参校验：`encoderFilter` 必填且不得为空数组，缺省/空数组一律
/// 400 `encoder_filter_required`；仅接受已注册编码器身份（`0..=5`），
/// 且严格禁止 WeMM-Omni-0.9B (`[5]`) 与 Gemma (`[4]`) 或其他编码器跨空间混查。
/// 纯校验，由 handler 在 `spawn_blocking` 与检索之前调用。
fn resolve_encoder_filter(
    filter: Option<Vec<u8>>,
) -> Result<Vec<u8>, (StatusCode, &'static str)> {
    use omni_pro::vector_engine::encoder_id;

    let list = match filter {
        Some(list) if !list.is_empty() => list,
        _ => return Err((StatusCode::BAD_REQUEST, "encoder_filter_required")),
    };

    for &id in &list {
        match id {
            encoder_id::UNKNOWN
            | encoder_id::BEKKO
            | encoder_id::CHINESE_CLIP
            | encoder_id::MOBILE_CLIP
            | encoder_id::GEMMA
            | encoder_id::WEMM_OMNI_0_9B => {}
            _ => return Err((StatusCode::BAD_REQUEST, "encoder_filter_invalid")),
        }
    }

    // 同源隔离铁律（v4-end-to-end-architecture.md §4.7 / WeMM Spec v1.10.0 §3.3）：
    // WeMM-Omni-0.9B [5] 必须独立检索，严禁与 Gemma [4] 或其他编码器混查。
    if list.contains(&encoder_id::WEMM_OMNI_0_9B)
        && list.iter().any(|&id| id != encoder_id::WEMM_OMNI_0_9B)
    {
        return Err((StatusCode::BAD_REQUEST, "encoder_filter_mixed_space"));
    }

    Ok(list)
}

/// 构造 upsert 拒绝响应（与校验函数返回的状态码/错误串一一对应）
fn upsert_rejection(
    status: StatusCode,
    error: &'static str,
) -> (StatusCode, Json<VectorUpsertResponse>) {
    (
        status,
        Json(VectorUpsertResponse {
            success: false,
            count: 0,
            error: Some(error.to_string()),
        }),
    )
}

/// 构造 search 拒绝响应（与校验函数返回的状态码/错误串一一对应）

/// 判定错误链中是否包含 AEAD 权重解密失败语义（供 `OmniError::ModelLoadFailed` 与非 `OmniError` 分支共用）
///
/// 避免单靠裸 `"aead"` 误判无关文本：要求显式错误码/中文关键词，或同一消息中同时出现
/// `"aead"`（忽略大小写）与 `"decrypt"` / `"解密"` / `"密钥"`。
fn is_aead_decrypt_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        let msg = cause.to_string();
        if msg.contains("AEAD_DECRYPT_FAILED")
            || msg.contains("AeadDecryptFailed")
            || msg.contains("DECRYPT_FAILED")
            || msg.contains("解密失败")
            || msg.contains("密钥版本不匹配")
        {
            return true;
        }
        let lower = msg.to_ascii_lowercase();
        lower.contains("aead")
            && (lower.contains("decrypt") || msg.contains("解密") || msg.contains("密钥"))
    })
}

/// 将底层产生的 OmniError 或 anyhow::Error 映射为统一的 HTTP 状态码与稳定错误码字符串 (Ticket 07 / 03)
///
/// 遍历完整 `err.chain()` 识别外层 `OmniError`；对非 `OmniError` 的底层错误（如 `ort::Error`），
/// 优先识别 AEAD 解密失败并映射为 `503 AEAD_DECRYPT_FAILED`，其余统一脱敏为 `500 internal_inference_error`，
/// 严禁把原始 ORT/CoreML/C++ 错误堆栈透传给客户端。
pub fn map_omni_error_response(err: &anyhow::Error) -> (StatusCode, String) {
    if let Some(oe) = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<omni_core::OmniError>())
    {
        return match oe {
            omni_core::OmniError::ModelMissing { .. } => {
                (StatusCode::NOT_FOUND, "model_missing".to_string())
            }
            omni_core::OmniError::ModelLoadFailed { .. } => {
                let code = if is_aead_decrypt_error(err) {
                    "AEAD_DECRYPT_FAILED"
                } else {
                    "model_load_failed"
                };
                (StatusCode::SERVICE_UNAVAILABLE, code.to_string())
            }
            omni_core::OmniError::HardwareEpRuntimeFailed { .. } => {
                (StatusCode::INTERNAL_SERVER_ERROR, "hardware_ep_runtime_failed".to_string())
            }
            omni_core::OmniError::InvalidInput { .. } => {
                (StatusCode::BAD_REQUEST, "invalid_input".to_string())
            }
            other => {
                let status = StatusCode::from_u16(other.http_status_code())
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                (status, other.kind().to_string())
            }
        };
    }

    if is_aead_decrypt_error(err) {
        (StatusCode::SERVICE_UNAVAILABLE, "AEAD_DECRYPT_FAILED".to_string())
    } else {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_inference_error".to_string(),
        )
    }
}
fn search_rejection(
    status: StatusCode,
    error: &'static str,
) -> (StatusCode, Json<VectorSearchResponse>) {
    (
        status,
        Json(VectorSearchResponse {
            matches: Vec::new(),
            duration_us: 0,
            count: 0,
            error: Some(error.to_string()),
        }),
    )
}

/// 写入或更新特征向量: POST /api/v1/vector/upsert
pub async fn vector_upsert_handler(
    State(state): State<AppState>,
    Json(payload): Json<VectorUpsertPayload>,
) -> Result<Json<VectorUpsertResponse>, (StatusCode, Json<VectorUpsertResponse>)> {
    let items = match payload {
        VectorUpsertPayload::Single(item) => vec![item],
        VectorUpsertPayload::Batch(items) => items,
        VectorUpsertPayload::Wrapped { items } => items,
    };

    if items.is_empty() {
        return Ok(Json(VectorUpsertResponse {
            success: true,
            count: 0,
            error: None,
        }));
    }

    // 契约已收紧：缺 `encoderId` 一律 400，且必须在任何写入（含 spawn_blocking）之前完成校验。
    let batch_items = match resolve_upsert_batch(items) {
        Ok(batch) => batch,
        Err((status, error)) => return Err(upsert_rejection(status, error)),
    };

    let vector_engine = state.vector.clone();

    // 在 spawn_blocking 中执行批量量化与单次原子落盘，消除磁盘写放大
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<usize> {
        vector_engine.batch_upsert(&batch_items)
    })
    .await;

    match result {
        Ok(Ok(saved_count)) => Ok(Json(VectorUpsertResponse {
            success: true,
            count: saved_count,
            error: None,
        })),
        Ok(Err(err)) => {
            let (status, err_code) = map_omni_error_response(&err);
            Err((
                status,
                Json(VectorUpsertResponse {
                    success: false,
                    count: 0,
                    error: Some(err_code),
                }),
            ))
        }
        Err(join_err) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(VectorUpsertResponse {
                success: false,
                count: 0,
                error: Some(format!("Task execution panic: {join_err}")),
            }),
        )),
    }
}

/// 只读查询指定工作区在主库 `workspace_files` 中的全部基础文件指纹集合。
/// 若主库路径缺失或 SQLite 查询失败，显式告警并返回 500，严禁静默降级为跨工作区检索。
fn load_workspace_fingerprints(
    master_db_path: Option<&std::path::Path>,
    workspace_id: i64,
) -> Result<std::collections::HashSet<String>, (StatusCode, &'static str)> {
    let Some(db_path) = master_db_path else {
        tracing::warn!(
            "[VectorSearch] 传入 workspaceId={} 但 master_db_path 未配置，拒绝降级为跨工作区检索",
            workspace_id
        );
        return Err((StatusCode::INTERNAL_SERVER_ERROR, "workspace_scope_db_unconfigured"));
    };
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| {
        tracing::warn!(
            "[VectorSearch] 打开主库读取工作区 {} 指纹范围失败 ({:?}): {}",
            workspace_id,
            db_path,
            e
        );
        (StatusCode::INTERNAL_SERVER_ERROR, "workspace_scope_query_failed")
    })?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(2000));
    let mut stmt = conn
        .prepare("SELECT DISTINCT file_fingerprint FROM workspace_files WHERE workspace_id = ?1 AND file_fingerprint IS NOT NULL")
        .map_err(|e| {
            tracing::warn!(
                "[VectorSearch] 预编译工作区 {} 指纹范围查询失败: {}",
                workspace_id,
                e
            );
            (StatusCode::INTERNAL_SERVER_ERROR, "workspace_scope_query_failed")
        })?;
    let rows = stmt
        .query_map([workspace_id], |row| row.get::<_, String>(0))
        .map_err(|e| {
            tracing::warn!(
                "[VectorSearch] 执行工作区 {} 指纹范围查询失败: {}",
                workspace_id,
                e
            );
            (StatusCode::INTERNAL_SERVER_ERROR, "workspace_scope_query_failed")
        })?;
    let mut fps = std::collections::HashSet::new();
    for r in rows {
        if let Ok(fp) = r {
            if !fp.is_empty() {
                fps.insert(fp);
            }
        }
    }
    Ok(fps)
}

/// 极速 Top-K ANN 相似度检索: POST /api/v1/vector/search
pub async fn vector_search_handler(
    State(state): State<AppState>,
    Json(req): Json<VectorSearchRequest>,
) -> Result<Json<VectorSearchResponse>, (StatusCode, Json<VectorSearchResponse>)> {
    let vector_engine = state.vector.clone();

    // 契约已收紧：`encoderFilter` 缺省或空数组一律 400，且必须在任何检索（含 spawn_blocking）之前完成校验。
    // 产品契约上该字段必填，禁止把缺省解释为「不过滤」。
    let encoder_filter = match resolve_encoder_filter(req.encoder_filter) {
        Ok(list) => list,
        Err((status, error)) => return Err(search_rejection(status, error)),
    };

    let workspace_id = req.workspace_id;
    let master_db_path = if workspace_id.is_some() {
        state.master_db_path.lock().ok().and_then(|opt| opt.clone())
    } else {
        None
    };

    let start = Instant::now();
    let result = tokio::task::spawn_blocking(move || {
        let scope_fps = if let Some(ws_id) = workspace_id {
            Some(load_workspace_fingerprints(master_db_path.as_deref(), ws_id)?)
        } else {
            None
        };
        if let Some(ref fps) = scope_fps {
            if fps.is_empty() {
                return Ok(Ok(Vec::new()));
            }
        }
        Ok(vector_engine.search_with_scope(
            &req.vector,
            req.top_k,
            req.threshold,
            Some(encoder_filter.as_slice()),
            scope_fps.as_ref(),
        ))
    })
    .await;

    let duration_us = start.elapsed().as_micros();

    match result {
        Ok(Err((status, err_code))) => Err(search_rejection(status, err_code)),
        Ok(Ok(Ok(matches))) => {
            let items: Vec<VectorMatchItem> = matches
                .into_iter()
                .enumerate()
                .map(|(idx, m)| VectorMatchItem {
                    file_fingerprint: m.file_fingerprint,
                    score: m.score,
                    rank: idx + 1,
                    encoder_id: m.encoder_id,
                })
                .collect();

            let count = items.len();
            Ok(Json(VectorSearchResponse {
                matches: items,
                duration_us,
                count,
                error: None,
            }))
        }
        Ok(Ok(Err(err))) => {
            let (status, err_code) = map_omni_error_response(&err);
            Err((
                status,
                Json(VectorSearchResponse {
                    matches: Vec::new(),
                    duration_us,
                    count: 0,
                    error: Some(err_code),
                }),
            ))
        }
        Err(join_err) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(VectorSearchResponse {
                matches: Vec::new(),
                duration_us,
                count: 0,
                error: Some(format!("Task execution panic: {join_err}")),
            }),
        )),
    }
}

/// 批量删除特征向量: DELETE /api/v1/vector/delete
pub async fn vector_delete_handler(
    State(state): State<AppState>,
    Json(payload): Json<VectorDeletePayload>,
) -> Result<Json<VectorDeleteResponse>, (StatusCode, Json<VectorDeleteResponse>)> {
    let fingerprints = match payload {
        VectorDeletePayload::List { file_fingerprints } => file_fingerprints,
        VectorDeletePayload::Single { file_fingerprint } => vec![file_fingerprint],
        VectorDeletePayload::RawList(list) => list,
    };

    if fingerprints.is_empty() {
        return Ok(Json(VectorDeleteResponse {
            success: true,
            deleted_count: 0,
            error: None,
        }));
    }

    let vector_engine = state.vector.clone();

    let result = tokio::task::spawn_blocking(move || {
        vector_engine.delete(&fingerprints)
    })
    .await;

    match result {
        Ok(Ok(deleted_count)) => Ok(Json(VectorDeleteResponse {
            success: true,
            deleted_count,
            error: None,
        })),
        Ok(Err(err)) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(VectorDeleteResponse {
                success: false,
                deleted_count: 0,
                error: Some(err.to_string()),
            }),
        )),
        Err(join_err) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(VectorDeleteResponse {
                success: false,
                deleted_count: 0,
                error: Some(format!("Task execution panic: {join_err}")),
            }),
        )),
    }
}

/// 段落对齐单文件候选段落列表
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchPassagesItem {
    #[serde(alias = "file_fingerprint")]
    pub file_fingerprint: String,
    pub passages: Vec<String>,
}

/// 向量段落对齐请求体: POST /api/v1/vector/match-passages
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchPassagesRequest {
    pub query: String,
    pub items: Vec<MatchPassagesItem>,
    /// 当前嵌入档位：`classic_light` (bekko-a8m 384d) | `gemma_unified` (EmbeddingGemma 文本塔 MRL 256/512/768d)。
    /// 缺省按 `classic_light` 处理（兼容 ADR-0039 历史契约与既有测试）。
    /// gemma_unified 档位下**严禁**回退 bekko-a8m——那正是「已选 gemma 却仍在加载 bekko 模型」的缺陷根因。
    #[serde(default)]
    pub profile: Option<String>,
    /// gemma_unified 档位的目标 MRL 维度；缺省时取引擎当前 MRL 维度。
    /// 仅 256/512/768 合法，其余值忽略并按引擎维度处理。
    #[serde(default)]
    pub dim: Option<usize>,
    /// 服务端耗时预算（毫秒）；超出后提前返回已完成对齐的候选，防止孤儿任务长时间占锁。
    /// 缺省 2500ms（合法范围 100..=15000ms）。
    #[serde(default)]
    pub budget_ms: Option<u64>,
}

/// 单文件最佳段落对齐命中结果
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PassageMatchResult {
    pub file_fingerprint: String,
    pub best_passage_index: usize,
    pub best_passage: String,
    pub similarity: f32,
}

/// 向量段落对齐响应体
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchPassagesResponse {
    pub matches: Vec<PassageMatchResult>,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 段落嵌入进程级缓存：key = 档位|维度|文本 FNV-1a 哈希，value = L2 归一化向量
/// 用于 match-passages 重复候选段落命中时跳过 ONNX 冷推理，对齐 ADR-0039「按需动态计算」性能契约。
/// key 必须含档位与维度：同一段落在 classic_light (bekko 384d) 与 gemma_unified (MRL) 下
/// 产出的是不同空间、不同维度的向量，混用缓存会造成跨空间余弦误算。
static PASSAGE_EMBED_CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Vec<f32>>>> =
    std::sync::OnceLock::new();

const PASSAGE_EMBED_CACHE_MAX: usize = 8192;

fn passage_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, Vec<f32>>> {
    PASSAGE_EMBED_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn fnv1a64(text: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// 段落对齐编码器：按当前嵌入档位选择文本塔。
///
/// - `Bekko`：classic_light 档，bekko-a8m 384d（ADR-0039 原始契约）；
/// - `Gemma`：gemma_unified 档，EmbeddingGemma 文本塔 + MRL 截断到目标维度。
///
/// 双档位向量空间正交（384d bekko 与 256/512/768d Gemma MRL 不兼容），编码器必须与
/// 库内槽位向量的编码器一致，否则余弦相似度跨空间无意义。
enum PassageEncoder {
    Bekko(omni_pro::text::BekkoEmbedder),
    Gemma { dim: usize },
}

impl PassageEncoder {
    /// 按档位编码单段文本（L2 归一化）。gemma 档位编码失败时显式返回错误，
    /// 由调用方上报 400，严禁静默回退 bekko（避免再次加载已退役档位的模型）。
    fn encode(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        match self {
            Self::Bekko(embedder) => embedder.embed(text),
            Self::Gemma { dim } => {
                let vec = omni_pro::OmniVisionEngine::encode_gemma_text(text)?;
                crate::fit_embedding_to_dim(vec, *dim).ok_or_else(|| {
                    anyhow::anyhow!("gemma 文本向量无法对齐到目标 MRL 维度 {}d", dim)
                })
            }
        }
    }
}

/// 获取段落向量：优先命中进程级缓存，否则按当前档位编码并回填
fn embed_passage_cached(
    encoder: &PassageEncoder,
    cache_scope: &str,
    passage: &str,
) -> anyhow::Result<Vec<f32>> {
    let key = format!("{}|{}", cache_scope, fnv1a64(passage));
    if let Ok(cache) = passage_cache().lock() {
        if let Some(v) = cache.get(&key) {
            return Ok(v.clone());
        }
    }
    let vec = encoder.encode(passage)?;
    if let Ok(mut cache) = passage_cache().lock() {
        if cache.len() >= PASSAGE_EMBED_CACHE_MAX {
            cache.clear();
        }
        cache.insert(key, vec.clone());
    }
    Ok(vec)
}

/// 密集向量段落对齐处理器: POST /api/v1/vector/match-passages
///
/// 依据 ADR-0039 与 PRD 0039 契约，并按双档位模型（embeddinggemma 规格 §2.1）分派文本塔：
/// 1. 仅对 query 编码 1 次生成当前档位特征向量；
/// 2. 利用当前档位常驻会话对候选段落批量打分（段落向量进程级缓存，重复候选零推理）；
/// 3. 返回最佳匹配段落及其下标与相似度；小样本冷路径目标 <15ms，缓存命中路径为纯点积。
///
/// 档位分派：`gemma_unified` → EmbeddingGemma 文本塔（MRL 256/512/768d，与库内 gemma 槽位同空间）；
/// 缺省/`classic_light` → bekko-a8m 384d（历史契约不变）。gemma 档位编码失败返回 400，
/// 严禁静默回退 bekko——那会让「已选 gemma_unified」的会话再次加载 bekko-a8m 模型。
pub async fn match_passages_handler(
    Json(req): Json<MatchPassagesRequest>,
) -> Result<Json<MatchPassagesResponse>, (StatusCode, Json<MatchPassagesResponse>)> {
    let start = Instant::now();

    // 档位判定与 batch-embed-text 同源：profile 含 gemma 即 gemma_unified；
    // 目标维度仅接受合法 MRL 槽位，非法值回退引擎当前 MRL 维度。
    let is_gemma = req
        .profile
        .as_deref()
        .map(|p| p.to_ascii_lowercase().contains("gemma"))
        .unwrap_or(false);
    let target_dim = if is_gemma {
        req.dim
            .filter(|d| matches!(d, 256 | 512 | 768))
            .unwrap_or_else(omni_pro::OmniVisionEngine::gemma_mrl_dimension)
    } else {
        384
    };
    // 段落缓存作用域：档位 + 维度，杜绝 classic/gemma 向量串用（见 PASSAGE_EMBED_CACHE 注释）
    let cache_scope = if is_gemma {
        format!("gemma_unified|{target_dim}")
    } else {
        "classic_light|384".to_string()
    };
    let budget_ms = req.budget_ms.unwrap_or(2500).clamp(100, 15_000);
    let deadline = std::time::Duration::from_millis(budget_ms);

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<PassageMatchResult>> {
        // 按当前嵌入档位装配编码器：gemma_unified 走 EmbeddingGemma 文本塔，classic_light 走 bekko-a8m
        let encoder = if is_gemma {
            PassageEncoder::Gemma { dim: target_dim }
        } else {
            PassageEncoder::Bekko(omni_pro::text::BekkoEmbedder::new())
        };
        // 核心契约：query 仅单次编码
        let query_vec = encoder.encode(&req.query)?;

        let total_items = req.items.len();
        let mut matches = Vec::with_capacity(total_items);

        for item in req.items {
            // 耗时预算闸口：超出预算立即返回已完成对齐的部分结果，剩余由桌面端降级首段摘要，避免孤儿请求占满推理线程
            if !matches.is_empty() && start.elapsed() >= deadline {
                tracing::warn!(
                    "[match-passages] 触发耗时预算截断 ({}ms >= {}ms)，提前返回 {}/{} 个文件对齐结果 (scope={})",
                    start.elapsed().as_millis(),
                    budget_ms,
                    matches.len(),
                    total_items,
                    cache_scope
                );
                break;
            }
            if item.passages.is_empty() {
                matches.push(PassageMatchResult {
                    file_fingerprint: item.file_fingerprint,
                    best_passage_index: 0,
                    best_passage: String::new(),
                    similarity: 0.0,
                });
                continue;
            }

            let mut best_idx = 0;
            let mut best_sim = -2.0f32;
            let mut best_text = String::new();

            for (idx, passage) in item.passages.iter().enumerate() {
                if idx > 0 && start.elapsed() >= deadline {
                    tracing::warn!(
                        "[match-passages] 单文件段落对齐触发耗时预算截断 ({}ms >= {}ms)，已评估 {}/{} 段 (fp={}, scope={})",
                        start.elapsed().as_millis(),
                        budget_ms,
                        idx,
                        item.passages.len(),
                        item.file_fingerprint,
                        cache_scope
                    );
                    break;
                }
                let p_vec = embed_passage_cached(&encoder, &cache_scope, passage)?;
                let sim = omni_pro::text::BekkoEmbedder::cosine_similarity(&query_vec, &p_vec);
                if sim > best_sim {
                    best_sim = sim;
                    best_idx = idx;
                    best_text = passage.clone();
                }
            }

            matches.push(PassageMatchResult {
                file_fingerprint: item.file_fingerprint,
                best_passage_index: best_idx,
                best_passage: best_text,
                similarity: best_sim.clamp(-1.0, 1.0),
            });
        }

        Ok(matches)
    })
    .await;

    let duration_ms = start.elapsed().as_millis() as u64;

    match result {
        Ok(Ok(matches)) => Ok(Json(MatchPassagesResponse {
            matches,
            duration_ms,
            error: None,
        })),
        Ok(Err(err)) => Err((
            StatusCode::BAD_REQUEST,
            Json(MatchPassagesResponse {
                matches: Vec::new(),
                duration_ms,
                error: Some(err.to_string()),
            }),
        )),
        Err(join_err) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(MatchPassagesResponse {
                matches: Vec::new(),
                duration_ms,
                error: Some(format!("Task execution panic: {join_err}")),
            }),
        )),
    }
}

/// 批量文本向量编码请求体: POST /api/v1/vector/batch-embed-text
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchEmbedTextRequest {
    pub texts: Vec<String>,
    #[serde(default)]
    pub profile: Option<String>, // "classic_light" (bekko) | "gemma_unified"
    #[serde(default)]
    pub dim: Option<usize>,      // 缺省时：bekko 为 384，gemma 为当前 mrl_dimension (256/512/1024)
}

/// 批量文本向量编码响应体: POST /api/v1/vector/batch-embed-text
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchEmbedTextResponse {
    pub vectors: Vec<Vec<f32>>,
    pub count: usize,
    pub dim: usize,
    pub profile: String,
    pub duration_ms: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 批量文本向量化处理器: POST /api/v1/vector/batch-embed-text
///
/// 依据 batch-organize-hybrid-vector-classification-spec.md 规格契约：
/// 1. 支持根据当前系统 Profile 与用户自选维度动态自适应分派；
/// 2. 当 profile == "classic_light" 或未传且 dim == Some(384) 时：路由至 BekkoEmbedder (384d)；
/// 3. 当 profile == "gemma_unified" 或 dim 为 256/512/1024 时：路由至 OmniVisionEngine::encode_gemma_text，执行 MRL 截断与强制 L2 归一化；
/// 4. 杜绝阻塞事件循环，使用 tokio::task::spawn_blocking 并在批量 > 1000 时进行硬安全截断。
pub async fn batch_embed_text_handler(
    headers: HeaderMap,
    Json(req): Json<BatchEmbedTextRequest>,
) -> Response {
    let start = Instant::now();
    let want_ffv1 = accepts_ffv1(&headers);

    // 硬上限截断 1000 条，防止超大请求拖垮内存与推理池
    let mut texts = req.texts;
    if texts.len() > 1000 {
        texts.truncate(1000);
    }

    let profile = req.profile.clone().unwrap_or_default();
    let is_gemma = profile.to_ascii_lowercase().contains("gemma")
        || req.dim == Some(256)
        || req.dim == Some(512)
        || req.dim == Some(768);

    let active_profile = if is_gemma {
        "gemma_unified".to_string()
    } else {
        "classic_light".to_string()
    };

    let target_dim = if is_gemma {
        req.dim
            .filter(|d| matches!(d, 256 | 512 | 768))
            .unwrap_or_else(omni_pro::OmniVisionEngine::gemma_mrl_dimension)
    } else {
        384
    };

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<(Vec<Vec<f32>>, usize)> {
        if texts.is_empty() {
            return Ok((Vec::new(), target_dim));
        }

        let text_refs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
        if !is_gemma {
            let embedder = omni_pro::text::BekkoEmbedder::new();
            debug_assert!(
                embedder.cache_identity().is_none() || embedder.supports_true_batch(),
                "生产 BekkoEmbedder 必须覆写 supports_true_batch()"
            );
            let mut vectors = embedder.embed_texts(&text_refs, None)?;
            if vectors.len() != text_refs.len() {
                anyhow::bail!(
                    "ModelUnavailable: Bekko embed_texts returned {} vectors for {} inputs",
                    vectors.len(),
                    text_refs.len()
                );
            }
            for (raw_text, v) in text_refs.iter().zip(vectors.iter_mut()) {
                if v.len() != 384 {
                    anyhow::bail!(
                        "ModelUnavailable: Bekko vector dim {} != 384",
                        v.len()
                    );
                }
                if raw_text.trim().is_empty() {
                    continue;
                }
                let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                if norm <= 1e-6 {
                    anyhow::bail!("ModelUnavailable: Bekko returned zero-norm vector");
                }
                for x in v.iter_mut() {
                    *x /= norm;
                }
            }
            Ok((vectors, 384))
        } else {
            let embedder = crate::GemmaTextEmbedder;
            debug_assert!(
                embedder.cache_identity().is_none() || embedder.supports_true_batch(),
                "生产 GemmaTextEmbedder 必须覆写 supports_true_batch()"
            );
            let mut vectors = embedder.embed_texts(&text_refs, None)?;
            if vectors.len() != text_refs.len() {
                anyhow::bail!(
                    "ModelUnavailable: Gemma embed_texts returned {} vectors for {} inputs",
                    vectors.len(),
                    text_refs.len()
                );
            }
            for (raw_text, v) in text_refs.iter().zip(vectors.iter_mut()) {
                if v.len() < target_dim {
                    anyhow::bail!(
                        "ModelUnavailable: Gemma vector dim {} < target_dim {}",
                        v.len(),
                        target_dim
                    );
                }
                v.truncate(target_dim);
                if raw_text.trim().is_empty() {
                    continue;
                }
                // 强制 L2 归一化（拒绝零向量填充假成功）
                let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                if norm <= 1e-6 {
                    anyhow::bail!("ModelUnavailable: Gemma returned zero-norm vector");
                }
                for x in v.iter_mut() {
                    *x /= norm;
                }
            }
            Ok((vectors, target_dim))
        }
    })
    .await;

    let duration_ms = start.elapsed().as_millis();

    match result {
        Ok(Ok((vectors, actual_dim))) => {
            if want_ffv1 {
                let enc_id: u8 = if is_gemma {
                    omni_core::encoder_id::GEMMA
                } else {
                    omni_core::encoder_id::BEKKO
                };
                let refs: Vec<Option<(u8, &[f32])>> = vectors
                    .iter()
                    .map(|v| Some((enc_id, v.as_slice())))
                    .collect();
                match encode_ffv1(actual_dim as u32, &refs) {
                    Ok(bytes) => {
                        let mut builder = Response::builder()
                            .status(StatusCode::OK)
                            .header(
                                header::CONTENT_TYPE,
                                HeaderValue::from_static(FFV1_CONTENT_TYPE),
                            );
                        if let Ok(hv) = HeaderValue::from_str(&active_profile) {
                            builder = builder.header("x-omni-profile", hv);
                        }
                        if let Ok(hv) = HeaderValue::from_str(&duration_ms.to_string()) {
                            builder = builder.header("x-omni-duration-ms", hv);
                        }
                        return builder
                            .body(Body::from(bytes))
                            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                    }
                    Err(err) => {
                        tracing::error!("FFV1 编码失败（严格失败闭环）: {}", err);
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({
                                "error": format!("FFV1_ENCODE_FAILED: {}", err)
                            })),
                        )
                            .into_response();
                    }
                }
            }
            let count = vectors.len();
            (
                StatusCode::OK,
                Json(BatchEmbedTextResponse {
                    vectors,
                    count,
                    dim: actual_dim,
                    profile: active_profile,
                    duration_ms,
                    error: None,
                }),
            )
                .into_response()
        }
        Ok(Err(err)) => {
            let (mapped_status, mapped_code) = map_omni_error_response(&err);
            let err_text = err.to_string();
            let status = if mapped_status == StatusCode::NOT_FOUND
                || mapped_status == StatusCode::SERVICE_UNAVAILABLE
                || err_text.contains("ModelUnavailable")
                || err_text.contains("ModelMissing")
                || err_text.contains("ModelLoadFailed")
                || err_text.contains("未就绪")
                || err_text.contains("挂载门禁")
                || err_text.contains("熔断")
            {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                mapped_status
            };
            // 完整错误链仅写入服务端 tracing 日志（严禁记录 payload.texts），HTTP 响应严禁透传底层 ORT/C++ 原文
            if status == StatusCode::BAD_REQUEST {
                tracing::warn!(
                    profile = %active_profile,
                    code = %mapped_code,
                    "batch-embed-text invalid input"
                );
            } else {
                tracing::error!(
                    profile = %active_profile,
                    code = %mapped_code,
                    error = %format!("{err:#}"),
                    "batch-embed-text inference failed"
                );
            }
            let error_message = if status == StatusCode::SERVICE_UNAVAILABLE {
                if mapped_code == "AEAD_DECRYPT_FAILED" {
                    "AEAD_DECRYPT_FAILED".to_string()
                } else {
                    format!("ModelUnavailable ({mapped_code})")
                }
            } else {
                mapped_code
            };
            (
                status,
                Json(BatchEmbedTextResponse {
                    vectors: Vec::new(),
                    count: 0,
                    dim: target_dim,
                    profile: active_profile,
                    duration_ms,
                    error: Some(error_message),
                }),
            )
                .into_response()
        }
        Err(join_err) => {
            tracing::error!(
                profile = %active_profile,
                error = %join_err,
                "batch-embed-text task panicked"
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(BatchEmbedTextResponse {
                    vectors: Vec::new(),
                    count: 0,
                    dim: target_dim,
                    profile: active_profile,
                    duration_ms,
                    error: Some("internal_inference_error".to_string()),
                }),
            )
                .into_response()
        }
    }
}


/* ------------------------------------------------------------------ *
 * 工单 10：Chinese-CLIP 文本塔编码接口 POST /api/v1/vector/embed-clip-text
 * ------------------------------------------------------------------ */

/// CLIP 文本编码并发上限（规格 §4.2：Semaphore(2)，同时只允许 2 次编码）
static CLIP_TEXT_ENCODE_SEMAPHORE: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();

/// 并发等待超时（规格 §4.2：等待超过 200ms 返回 429 busy，**不返回 504**）
const CLIP_TEXT_ENCODE_WAIT_MS: u64 = 200;

fn clip_text_encode_semaphore() -> &'static tokio::sync::Semaphore {
    CLIP_TEXT_ENCODE_SEMAPHORE.get_or_init(|| tokio::sync::Semaphore::new(2))
}

/// CLIP 文本编码请求体
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbedClipTextRequest {
    pub text: String,
    #[serde(default)]
    pub lang: Option<String>,
}

/// CLIP 文本编码响应体（规格 §4.2 契约）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbedClipTextResponse {
    pub success: bool,
    /// 512 维 L2 归一化文本向量（ChineseCLIP 文本空间）
    pub vector: Vec<f32>,
    pub dim: usize,
    /// 固定 2（ChineseCLIP），供写入侧直接透传 zvec v3 encoder_id
    pub encoder_id: u8,
    /// 首次调用是否触发模型加载（仅供埋点/UI，**不参与超时预算**）
    pub cold_start: bool,
    pub load_ms: u128,
    pub encode_ms: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// CLIP 文本编码错误响应体（与成功响应同型，便于 desktop 单一路径解析）
fn clip_text_error(
    status: StatusCode,
    error: &'static str,
    encoder_id: u8,
) -> (StatusCode, Json<EmbedClipTextResponse>) {
    (
        status,
        Json(EmbedClipTextResponse {
            success: false,
            vector: Vec::new(),
            dim: omni_pro::vision::CLIP_TEXT_DIM,
            encoder_id,
            cold_start: false,
            // 失败路径不东拼西凑：`encode_ms` 恒 0（未发生编码），
            // 不拿「请求总耗时」冒充编码耗时（那会把并发排队时间算成推理时间）。
            load_ms: 0,
            encode_ms: 0,
            error: Some(error.to_string()),
        }),
    )
}

/// POST /api/v1/vector/embed-clip-text（工单 10）
///
/// 契约（规格 §4.2 / §6 故障矩阵）：
/// - 文本为空 → 422 `empty_text`；
/// - 模型三件套缺失 / 词表不可读 / 输出无 text_embeds / 加载失败 → 503，
///   分别 `model_missing` / `vocab_missing` / `unsupported_text_output` / `load_failed`；
/// - 并发饱和（等待 > 200ms）→ 429 `busy`；
/// - **永不返回 504**：超时由 desktop 侧的冷/热预算控制，服务端只做并发上限。
pub async fn embed_clip_text_handler(
    Json(req): Json<EmbedClipTextRequest>,
) -> Result<Json<EmbedClipTextResponse>, (StatusCode, Json<EmbedClipTextResponse>)> {
    let text = req.text.trim().to_string();
    let lang = req.lang.clone();
    let is_zh = lang.as_deref().map(|l| l.starts_with("zh")).unwrap_or(true);
    let default_encoder_id = if is_zh {
        omni_pro::vector_engine::encoder_id::CHINESE_CLIP
    } else {
        omni_pro::vector_engine::encoder_id::MOBILE_CLIP
    };

    if text.is_empty() {
        return Err(clip_text_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "empty_text",
            default_encoder_id,
        ));
    }

    // 并发上限：Semaphore(2) + 200ms 等待上限，超限即 429 busy（不算失败、不计熔断）
    let permit = match tokio::time::timeout(
        std::time::Duration::from_millis(CLIP_TEXT_ENCODE_WAIT_MS),
        clip_text_encode_semaphore().acquire(),
    )
    .await
    {
        Ok(Ok(permit)) => permit,
        _ => {
            return Err(clip_text_error(
                StatusCode::TOO_MANY_REQUESTS,
                "busy",
                default_encoder_id,
            ));
        }
    };

    // 模型加载与推理包在 spawn_blocking，避免阻塞 Reactor
    let joined = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        use omni_pro::vector_engine::encoder_id;
        if is_zh {
            let clip_dir = match omni_pro::OmniVisionEngine::resolve_chinese_clip_model_dir() {
                Some(d) => d,
                None => return Err(("model_missing", encoder_id::CHINESE_CLIP, 0u128, 0u128)),
            };
            if !omni_pro::vision::clip_text_model_ready(&clip_dir) {
                return Err(("model_missing", encoder_id::CHINESE_CLIP, 0u128, 0u128));
            }
            if !omni_pro::vision::clip_text_vocab_ready(&clip_dir) {
                return Err(("vocab_missing", encoder_id::CHINESE_CLIP, 0u128, 0u128));
            }
            let cold_start = omni_pro::vision::clip_text_session_is_cold();
            match omni_pro::OmniVisionEngine::encode_text_with_clip_timed(&text, &clip_dir) {
                Ok((v, load_ms, encode_ms)) => {
                    Ok((v, encoder_id::CHINESE_CLIP, cold_start, load_ms, encode_ms))
                }
                Err(reason) => Err((reason, encoder_id::CHINESE_CLIP, 0u128, 0u128)),
            }
        } else {
            let clip_dir = match omni_pro::OmniVisionEngine::resolve_mobile_clip_model_dir() {
                Some(d) => d,
                None => {
                    return Err(("model_missing", encoder_id::MOBILE_CLIP, 0u128, 0u128));
                }
            };
            if !omni_pro::vision::mobileclip_text_model_ready(&clip_dir) {
                return Err(("model_missing", encoder_id::MOBILE_CLIP, 0u128, 0u128));
            }
            if !omni_pro::vision::mobileclip_tokenizer_ready(&clip_dir) {
                return Err(("vocab_missing", encoder_id::MOBILE_CLIP, 0u128, 0u128));
            }
            let cold_start = omni_pro::vision::mobileclip_text_session_is_cold();
            match omni_pro::OmniVisionEngine::encode_text_with_mobileclip_timed(&text, &clip_dir) {
                Ok((v, load_ms, encode_ms)) => {
                    Ok((v, encoder_id::MOBILE_CLIP, cold_start, load_ms, encode_ms))
                }
                Err(reason) => Err((reason, encoder_id::MOBILE_CLIP, 0u128, 0u128)),
            }
        }
    })
    .await;

    match joined {
        Ok(Ok((vector, encoder_id, cold_start, load_ms, encode_ms))) => Ok(Json(EmbedClipTextResponse {
            success: true,
            dim: vector.len(),
            vector,
            encoder_id,
            cold_start,
            load_ms,
            encode_ms,
            error: None,
        })),
        Ok(Err((reason, encoder_id, _, _))) => {
            // 四个已登记原因（model_missing / vocab_missing /
            // unsupported_text_output / load_failed）一律 503；
            // 未登记原因同样按 503 处理，**永不降级/升级为 504**。
            Err(clip_text_error(StatusCode::SERVICE_UNAVAILABLE, reason, encoder_id))
        }
        Err(join_err) => {
            tracing::warn!("CLIP 文本编码任务 panic: {join_err}");
            Err(clip_text_error(StatusCode::SERVICE_UNAVAILABLE, "load_failed", default_encoder_id))
        }
    }
}

#[cfg(test)]
mod tests {
    /// Ticket 07 验收单测：断言 4 个稳定错误码与对应 HTTP 状态码映射一致
    #[test]
    fn test_omni_error_mapping_to_http_codes() {
        let e_missing: anyhow::Error = omni_core::OmniError::ModelMissing {
            path: std::path::PathBuf::from("models/vision.onnx"),
        }.into();
        let (status, code) = map_omni_error_response(&e_missing);
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(code, "model_missing");

        let e_load: anyhow::Error = omni_core::OmniError::ModelLoadFailed {
            path: std::path::PathBuf::from("models/vision.onnx"),
            source: "bad onnx".into(),
        }.into();
        let (status, code) = map_omni_error_response(&e_load);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(code, "model_load_failed");

        let e_hw_ep: anyhow::Error = omni_core::OmniError::HardwareEpRuntimeFailed {
            encoder: "gemma.vision",
            source: "device lost".into(),
        }.into();
        let (status, code) = map_omni_error_response(&e_hw_ep);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(code, "hardware_ep_runtime_failed");

        let e_input: anyhow::Error = omni_core::OmniError::InvalidInput {
            field: "vector",
            reason: "dim != 512".into(),
        }.into();
        let (status, code) = map_omni_error_response(&e_input);
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(code, "invalid_input");

        // 被 anyhow::context 包装的 OmniError 也必须通过 err.chain() 精确识别
        let e_wrapped = anyhow::Error::from(omni_core::OmniError::ModelMissing {
            path: std::path::PathBuf::from("models/gemma.onnx"),
        })
        .context("batch-embed-text outer context");
        let (status, code) = map_omni_error_response(&e_wrapped);
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(code, "model_missing");

        // ModelLoadFailed 携带 AEAD 解密失败语义时必须透出 503 + AEAD_DECRYPT_FAILED
        let e_load_aead: anyhow::Error = omni_core::OmniError::ModelLoadFailed {
            path: std::path::PathBuf::from("models/gemma.omnx"),
            source: "AEAD_DECRYPT_FAILED: key mismatch".into(),
        }
        .into();
        let (status, code) = map_omni_error_response(&e_load_aead);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(code, "AEAD_DECRYPT_FAILED");

        // 模拟未包装的 ORT/CoreML 底层错误：必须映射为 500 + 脱敏错误码，严禁透传原文
        let e_ort = anyhow::anyhow!(
            "Non-zero status code returned while running CoreMLExecutionProvider node 'MatMul_12': /Users/dev/onnxruntime/coreml.cc:42"
        );
        let (status, code) = map_omni_error_response(&e_ort);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(code, "internal_inference_error");
        assert!(!code.contains("CoreML"));
        assert!(!code.contains("Non-zero"));
    }

    /// Ticket 03 验收单测：非 OmniError 的 AEAD 解密失败链映射为 503 AEAD_DECRYPT_FAILED，裸 "aead" 不误判
    #[test]
    fn test_non_omni_aead_error_maps_to_503_not_500() {
        for raw in [
            "AEAD_DECRYPT_FAILED: invalid auth tag",
            "AeadDecryptFailed in loader",
            "DECRYPT_FAILED while reading encrypted weights",
            "权重解密失败: 校验和不匹配",
            "密钥版本不匹配 (expected v2)",
            "aead decrypt failed on stream",
        ] {
            let err = anyhow::anyhow!("{raw}").context("outer wrapper");
            let (status, code) = map_omni_error_response(&err);
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "AEAD 错误不应被归类为 500: {raw}"
            );
            assert_eq!(code, "AEAD_DECRYPT_FAILED", "错误码不匹配: {raw}");
        }

        // 仅含裸 "aead" 而无解密/密钥语义的无关错误不得误判为 503
        let unrelated = anyhow::anyhow!("unexpected token 'aead' in tensor shape");
        let (status, code) = map_omni_error_response(&unrelated);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(code, "internal_inference_error");
    }

    use super::*;
    use omni_pro::vector_engine::encoder_id;

    /// 构造一条合法的引擎侧写入条目（384d，便于落到 384 槽）
    fn engine_item(fp: &str, encoder: u8) -> omni_pro::vector_engine::VectorUpsertItem {
        omni_pro::vector_engine::VectorUpsertItem {
            file_fingerprint: fp.to_string(),
            vector: vec![0.1_f32; 384],
            encoder_id: encoder,
        }
    }

    /// AC: upsert 缺 `encoderId` → 400 `encoder_id_required`，且校验发生在任何写入之前
    #[test]
    fn upsert_without_encoder_id_returns_400_and_writes_nothing() {
        let engine = omni_pro::VectorEngine::in_memory();
        // 预置一条合法记录：用于证明 400 分支不会产生额外落盘
        engine
            .batch_upsert(&[engine_item("fp_seed", encoder_id::BEKKO)])
            .expect("预置合法向量失败");
        assert_eq!(engine.count(), 1);

        let (status, error) = resolve_upsert_batch(vec![VectorUpsertItem {
            file_fingerprint: "fp_missing_encoder".to_string(),
            vector: vec![0.1_f32; 384],
            encoder_id: None,
        }])
        .expect_err("缺 encoderId 必须被拒绝");

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error, "encoder_id_required");

        // 错误体（HTTP 实际返回体）断言
        let (body_status, Json(body)) = upsert_rejection(status, error);
        assert_eq!(body_status, StatusCode::BAD_REQUEST);
        assert!(!body.success);
        assert_eq!(body.count, 0);
        assert_eq!(body.error.as_deref(), Some("encoder_id_required"));

        // 未发生写入：记录数不变，且缺 encoderId 的指纹不存在任何槽位记录
        assert_eq!(engine.count(), 1, "400 分支不得发生写入");
        assert!(
            engine.get_vector_entry("fp_missing_encoder", 384).is_none(),
            "缺 encoderId 的条目不得落盘"
        );
    }

    /// 合法入参不得被误拒：显式 encoderId 可正常转换
    #[test]
    fn upsert_with_encoder_id_is_accepted() {
        let batch = resolve_upsert_batch(vec![VectorUpsertItem {
            file_fingerprint: "fp_ok".to_string(),
            vector: vec![0.1_f32; 384],
            encoder_id: Some(encoder_id::GEMMA),
        }])
        .expect("显式 encoderId 必须通过校验");
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].encoder_id, encoder_id::GEMMA);
    }

    /// AC: search 的 `encoderFilter` 缺省或空数组 → 400 `encoder_filter_required`
    #[test]
    fn search_without_encoder_filter_returns_400_and_reads_nothing() {
        let engine = omni_pro::VectorEngine::in_memory();
        engine
            .batch_upsert(&[engine_item("fp_seed", encoder_id::BEKKO)])
            .expect("预置合法向量失败");
        let before = engine.count();

        for filter in [None, Some(Vec::new())] {
            let (status, error) =
                resolve_encoder_filter(filter).expect_err("缺省或空 encoderFilter 必须被拒绝");
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(error, "encoder_filter_required");

            let (body_status, Json(body)) = search_rejection(status, error);
            assert_eq!(body_status, StatusCode::BAD_REQUEST);
            assert_eq!(body.count, 0);
            assert!(body.matches.is_empty());
            assert_eq!(body.error.as_deref(), Some("encoder_filter_required"));
        }

        // 未发生写入：检索拒绝路径不触碰引擎
        assert_eq!(engine.count(), before, "400 分支不得发生写入");
    }

    /// 合法白名单不得被误拒
    #[test]
    fn search_with_encoder_filter_is_accepted() {
        assert_eq!(
            resolve_encoder_filter(Some(vec![encoder_id::UNKNOWN, encoder_id::BEKKO]))
                .expect("classic 384 白名单必须通过"),
            vec![encoder_id::UNKNOWN, encoder_id::BEKKO]
        );
        assert_eq!(
            resolve_encoder_filter(Some(vec![encoder_id::GEMMA])).expect("gemma 白名单必须通过"),
            vec![encoder_id::GEMMA]
        );
    }

    /* ---------------- 工单 10：embed-clip-text 契约测试 ---------------- */

    /// 错误矩阵：`clip_text_error` 必须把状态码与 error 码同时带给 desktop
    #[test]
    fn clip_text_error_carries_status_and_code() {
        for (status, code) in [
            (StatusCode::UNPROCESSABLE_ENTITY, "empty_text"),
            (StatusCode::TOO_MANY_REQUESTS, "busy"),
            (StatusCode::SERVICE_UNAVAILABLE, "model_missing"),
            (StatusCode::SERVICE_UNAVAILABLE, "vocab_missing"),
            (StatusCode::SERVICE_UNAVAILABLE, "unsupported_text_output"),
            (StatusCode::SERVICE_UNAVAILABLE, "load_failed"),
        ] {
            let (got_status, Json(body)) =
                clip_text_error(status, code, encoder_id::CHINESE_CLIP);
            assert_eq!(got_status, status, "{code} 的状态码必须稳定");
            assert_eq!(body.error.as_deref(), Some(code));
            assert!(!body.success);
            assert!(body.vector.is_empty());
            // 固定 encoderId=2，供写入侧直接透传 zvec v3
            assert_eq!(body.encoder_id, encoder_id::CHINESE_CLIP);
            assert_eq!(body.dim, omni_pro::vision::CLIP_TEXT_DIM);
        }
    }

    /// 错误矩阵不得出现 504：超时由 desktop 侧预算控制，服务端只做并发上限
    #[test]
    fn clip_text_error_never_uses_gateway_timeout() {
        for code in [
            "empty_text",
            "busy",
            "model_missing",
            "vocab_missing",
            "unsupported_text_output",
            "load_failed",
        ] {
            let (status, _) = clip_text_error(StatusCode::SERVICE_UNAVAILABLE, code, encoder_id::CHINESE_CLIP);
            assert_ne!(status, StatusCode::GATEWAY_TIMEOUT, "{code} 不得映射为 504");
        }
    }

    /// 请求体按 camelCase 反序列化，`text` 为唯一必填字段
    #[test]
    fn clip_text_request_deserializes_camel_case() {
        let req: EmbedClipTextRequest =
            serde_json::from_str(r#"{"text":"一只橘猫"}"#).expect("text 字段必须可解析");
        assert_eq!(req.text, "一只橘猫");

        let missing: Result<EmbedClipTextRequest, _> = serde_json::from_str(r#"{}"#);
        assert!(missing.is_err(), "缺 text 必须反序列化失败（后续走 422）");

        let req_with_lang: EmbedClipTextRequest =
            serde_json::from_str(r#"{"text":"a red car","lang":"en"}"#).expect("带 lang 的请求必须可解析");
        assert_eq!(req_with_lang.text, "a red car");
        assert_eq!(req_with_lang.lang.as_deref(), Some("en"));
    }

    /// 并发上限：`Semaphore(2)` —— 第三次 acquire 在 200ms 预算内必然拿不到许可
    #[tokio::test]
    async fn clip_text_encode_semaphore_caps_at_two() {
        let sem = clip_text_encode_semaphore();
        let _a = sem.acquire().await.expect("第 1 个许可");
        let _b = sem.acquire().await.expect("第 2 个许可");
        // 许可已耗尽：第三条必须在 200ms 内超时，对应 429 busy
        let third = tokio::time::timeout(
            std::time::Duration::from_millis(CLIP_TEXT_ENCODE_WAIT_MS),
            sem.acquire(),
        )
        .await;
        assert!(third.is_err(), "Semaphore(2) 必须让第 3 次获取超时");

        // 归还后立即可用（证明不是死锁/永久占用）
        drop(_a);
        let again = tokio::time::timeout(
            std::time::Duration::from_millis(CLIP_TEXT_ENCODE_WAIT_MS),
            sem.acquire(),
        )
        .await;
        assert!(again.is_ok(), "归还许可后必须可再获取");
    }

    /// 成功响应契约：encoderId 恒为 2，vector 与 dim 自洽
    #[test]
    fn clip_text_success_response_shape() {
        let vector = vec![0.5_f32; omni_pro::vision::CLIP_TEXT_DIM];
        let body = EmbedClipTextResponse {
            success: true,
            dim: vector.len(),
            vector,
            encoder_id: encoder_id::CHINESE_CLIP,
            cold_start: true,
            load_ms: 12,
            encode_ms: 3,
            error: None,
        };
        let json = serde_json::to_string(&body).expect("响应必须可序列化");
        assert!(json.contains("\"success\":true"));
        assert!(json.contains("\"dim\":512"));
        assert!(json.contains("\"encoderId\":2"));
        assert!(json.contains("\"coldStart\":true"));
        // 成功路径不得出现 error 字段
        assert!(!json.contains("\"error\""), "成功响应不得携带 error");
    }

    /// 探活不加载模型：`clip_text_model_ready` / `clip_text_vocab_ready` 只做元数据/内容判断，
    /// 走的是只读代码路径（不构建 session），因此 RSS 不增长。
    #[test]
    fn clip_text_health_probes_are_read_only() {
        // 空目录：三件套俱缺 → 探活全 false
        let empty = std::env::temp_dir().join("firefly-clip-probe-empty-does-not-exist");
        let _ = std::fs::remove_dir_all(&empty);
        assert!(!omni_pro::vision::clip_text_model_ready(&empty));
        assert!(!omni_pro::vision::clip_text_vocab_ready(&empty));

        // 只有模型没有词表 → modelReady=true / vocabReady=false（可分辨，不是恒 false）
        let dir = std::env::temp_dir().join("firefly-clip-probe-model-only");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        std::fs::write(dir.join("cn_clip_text.onnx"), b"not-a-real-model").expect("写桩文件");
        assert!(omni_pro::vision::clip_text_model_ready(&dir));
        assert!(!omni_pro::vision::clip_text_vocab_ready(&dir));

        // 词表为空文件 → 仍不可用（空词表会污染 OnceLock，必须拒绝）
        std::fs::write(dir.join("cn_clip_vocab.txt"), b"\n\n").expect("写空词表");
        assert!(!omni_pro::vision::clip_text_vocab_ready(&dir));

        // 非空词表 → 就绪
        std::fs::write(dir.join("cn_clip_vocab.txt"), "[PAD]\n[UNK]\ncat\n").expect("写词表");
        assert!(omni_pro::vision::clip_text_vocab_ready(&dir));

        // MobileCLIP 探活只读断言
        assert!(!omni_pro::vision::mobileclip_text_model_ready(&empty));
        assert!(!omni_pro::vision::mobileclip_tokenizer_ready(&empty));
        std::fs::write(dir.join("mobileclip-b-int8-text.onnx"), b"not-a-real-model").expect("写桩文件");
        assert!(omni_pro::vision::mobileclip_text_model_ready(&dir));
        assert!(!omni_pro::vision::mobileclip_tokenizer_ready(&dir));
        std::fs::write(dir.join("mobileclip-tokenizer.json"), vec![b'a'; 200]).expect("写桩分词器");
        assert!(omni_pro::vision::mobileclip_tokenizer_ready(&dir));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn batch_embed_text_fails_closed_with_503_when_model_unmounted() {
        let req = BatchEmbedTextRequest {
            texts: vec!["这是一段需要编码的测试文本".to_string()],
            profile: Some("gemma_unified".to_string()),
            dim: Some(512),
        };
        let resp = batch_embed_text_handler(HeaderMap::new(), Json(req)).await;
        assert_eq!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "未挂载模型时必须 Fail-Closed 返回 503，严禁返回 200 零向量或伪向量"
        );
        let body_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .expect("读取 503 响应体失败");
        let body: serde_json::Value =
            serde_json::from_slice(&body_bytes).expect("解析 503 JSON 响应体失败");
        let msg = body.get("error").and_then(|v| v.as_str()).unwrap_or_default();
        assert!(
            msg.contains("ModelUnavailable") || msg.contains("ModelMissing") || msg.contains("模型") || msg.contains("挂载"),
            "错误描述必须显式反映模型不可用: {msg}"
        );
        assert!(
            body.get("vectors")
                .and_then(|v| v.as_array())
                .map(|a| a.is_empty())
                .unwrap_or(true),
            "503 响应严禁携带任何零填充向量"
        );
    }

    #[test]
    fn load_workspace_fingerprints_isolates_workspaces_and_fails_closed_without_db() {
        // 1. master_db_path 缺失时必须显式返回 500，严禁静默穿透为跨工作区检索
        let err = load_workspace_fingerprints(None, 2)
            .expect_err("缺少主库路径时必须拒绝降级");
        assert_eq!(err.0, StatusCode::INTERNAL_SERVER_ERROR);

        // 2. 临时 SQLite 主库：仅返回目标 workspace_id 的指纹集合
        let tmp = tempfile::NamedTempFile::new().expect("创建临时 SQLite 失败");
        let conn = rusqlite::Connection::open(tmp.path()).expect("打开临时 SQLite 失败");
        conn.execute_batch(
            "CREATE TABLE workspace_files (workspace_id INTEGER, file_fingerprint TEXT);
             INSERT INTO workspace_files VALUES (1, 'av_fp_1'), (1, 'av_fp_2'), (2, 'art_fp_1'), (2, 'art_fp_1');",
        )
        .expect("灌入测试数据失败");
        drop(conn);

        let ws2 = load_workspace_fingerprints(Some(tmp.path()), 2).expect("查询 ws2 失败");
        assert_eq!(ws2.len(), 1);
        assert!(ws2.contains("art_fp_1"));
        assert!(!ws2.contains("av_fp_1"));

        let ws99 = load_workspace_fingerprints(Some(tmp.path()), 99).expect("查询空工作区失败");
        assert!(ws99.is_empty());
    }

    #[test]
    fn vector_get_include_vectors_false_skips_payload_and_preserves_encoder_id() {
        // 1. 校验 camelCase 与 snake_case 两种入参别名及默认 true
        let req_default: VectorGetRequest =
            serde_json::from_str(r#"{"fileFingerprints":["fp_a"],"dim":512}"#).unwrap();
        assert!(req_default.include_vectors);

        let req_camel: VectorGetRequest = serde_json::from_str(
            r#"{"fileFingerprints":["fp_a"],"dim":512,"includeVectors":false}"#,
        )
        .unwrap();
        assert!(!req_camel.include_vectors);

        let req_snake: VectorGetRequest = serde_json::from_str(
            r#"{"file_fingerprints":["fp_a"],"dim":512,"include_vectors":false}"#,
        )
        .unwrap();
        assert!(!req_snake.include_vectors);

        // 2. 校验 VectorGetItem 空向量序列化省略 vector 键且可反序列化为 VectorGetResponse
        let light_resp = VectorGetResponse {
            vectors: vec![VectorGetItem {
                file_fingerprint: "fp_a".to_string(),
                vector: Vec::new(),
                encoder_id: 4,
            }],
            count: 1,
            error: None,
        };
        let json_str = serde_json::to_string(&light_resp).unwrap();
        assert!(
            !json_str.contains("\"vector\""),
            "includeVectors=false 响应不得包含 vector 浮点数组字段: {json_str}"
        );
        let decoded: VectorGetResponse = serde_json::from_str(&json_str).unwrap();
        assert_eq!(decoded.count, 1);
        assert_eq!(decoded.vectors[0].file_fingerprint, "fp_a");
        assert_eq!(decoded.vectors[0].encoder_id, 4);
        assert!(decoded.vectors[0].vector.is_empty());

        // 3. 校验底层 VectorEngine 轻量查询与完整反量化查询返回一致的 encoder_id
        let engine = omni_pro::VectorEngine::in_memory();
        let mut raw_vec = vec![0.0f32; 512];
        raw_vec[0] = 1.0;
        engine
            .batch_upsert(&[omni_pro::vector_engine::VectorUpsertItem {
                file_fingerprint: "fp_wave2_probe".to_string(),
                vector: raw_vec,
                encoder_id: 4,
            }])
            .expect("batch_upsert 失败");

        let full = engine
            .get_vector_entry("fp_wave2_probe", 512)
            .expect("full 查询应命中");
        let light_enc = engine
            .get_vector_encoder_id("fp_wave2_probe", 512)
            .expect("light 查询应命中");
        assert_eq!(light_enc, full.1);
        assert_eq!(light_enc, 4);
        assert_eq!(engine.get_vector_encoder_id("fp_missing", 512), None);
    }

    /* ---------------- WeMM Spec v1.10.0 Ticket 05：[5] 路白名单、同源隔离与精确批量删 ---------------- */

    /// 构造指定维度的单元测试向量（在给定主轴上置高权，确保不同向量可控区分相似度）
    fn unit_512_vec(primary_idx: usize, secondary_idx: usize, secondary_weight: f32) -> Vec<f32> {
        let mut v = vec![0.0_f32; 512];
        v[primary_idx % 512] = 1.0;
        v[secondary_idx % 512] += secondary_weight;
        v
    }

    /// Ticket 05 AC: `encoder_id::WEMM_OMNI_0_9B = 5` 与 `WEMM_OMNI_ALLOWED` 白名单校验，
    /// 同时保证空/缺省仍 400 `encoder_filter_required`、严禁 `[4]`/`[5]` 混查与未注册编码器。
    #[test]
    fn wemm_omni_encoder_filter_whitelist_and_rejection() {
        assert_eq!(encoder_id::WEMM_OMNI_0_9B, 5);
        assert_eq!(encoder_id::WEMM_OMNI_ALLOWED, &[5u8]);

        // upsert 接受 encoderId = 5
        let batch = resolve_upsert_batch(vec![VectorUpsertItem {
            file_fingerprint: "fp_av:w1:v5:s0:v1:0".to_string(),
            vector: unit_512_vec(0, 1, 0.2),
            encoder_id: Some(encoder_id::WEMM_OMNI_0_9B),
        }])
        .expect("WeMM encoderId=5 必须通过 upsert 校验");
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].encoder_id, encoder_id::WEMM_OMNI_0_9B);

        // search 白名单接受 [5] 与 [4]
        assert_eq!(
            resolve_encoder_filter(Some(encoder_id::WEMM_OMNI_ALLOWED.to_vec()))
                .expect("encoderFilter=[5] 必须合法放行"),
            vec![encoder_id::WEMM_OMNI_0_9B]
        );
        assert_eq!(
            resolve_encoder_filter(Some(encoder_id::GEMMA_ALLOWED.to_vec()))
                .expect("encoderFilter=[4] 必须合法放行"),
            vec![encoder_id::GEMMA]
        );

        // 缺省或空数组仍 100% 返回 400 encoder_filter_required
        for empty in [None, Some(Vec::new())] {
            let (status, code) =
                resolve_encoder_filter(empty).expect_err("缺省或空 encoderFilter 必须拒绝");
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(code, "encoder_filter_required");
        }

        // 严禁跨编码器 [4]/[5] 或 [5]/[2] 混查
        for mixed in [
            vec![encoder_id::GEMMA, encoder_id::WEMM_OMNI_0_9B],
            vec![encoder_id::WEMM_OMNI_0_9B, encoder_id::GEMMA],
            vec![encoder_id::WEMM_OMNI_0_9B, encoder_id::CHINESE_CLIP],
        ] {
            let (status, code) =
                resolve_encoder_filter(Some(mixed)).expect_err("跨 [5] 混查必须返回 400");
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(code, "encoder_filter_mixed_space");
        }

        // 未注册编码器 ID 必须被拒绝
        let (status, code) =
            resolve_encoder_filter(Some(vec![99])).expect_err("未注册 encoder_id 必须拒绝");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(code, "encoder_filter_invalid");
    }

    /// Ticket 05 AC: 同文件 `[4]`（Gemma）与 `[5]`（WeMM）共用 `vectors_512.bin` 且 100% 物理隔离，
    /// 支持真前缀键幂等写入与 `k' = 2k` 超取召回返回完整键名和分数。
    #[test]
    fn wemm_v5_and_gemma_v4_share_512_slot_with_strict_isolation_and_2k_recall() {
        let engine = omni_pro::VectorEngine::in_memory();
        let query = unit_512_vec(10, 11, 0.0);

        // 同文件既写入 [4] Gemma 512 维向量（整文件 + 旧切片），又写入 [5] WeMM 真前缀键 5 条切片
        let gemma_items = vec![
            omni_pro::vector_engine::VectorUpsertItem {
                file_fingerprint: "fp_video_iso".to_string(),
                vector: query.clone(),
                encoder_id: encoder_id::GEMMA,
            },
            omni_pro::vector_engine::VectorUpsertItem {
                file_fingerprint: "fp_video_iso:c0".to_string(),
                vector: unit_512_vec(10, 12, 0.1),
                encoder_id: encoder_id::GEMMA,
            },
        ];
        let wemm_keys = [
            "fp_video_iso:w42:v5:s0:m1:0",
            "fp_video_iso:w42:v5:s0:m1:1",
            "fp_video_iso:w42:v5:s0:m1:2",
            "fp_video_iso:w42:v5:s0:m1:3",
            "fp_video_iso:w42:v5:s0:m1:4",
        ];
        let wemm_items: Vec<omni_pro::vector_engine::VectorUpsertItem> = wemm_keys
            .iter()
            .enumerate()
            .map(|(idx, key)| omni_pro::vector_engine::VectorUpsertItem {
                file_fingerprint: (*key).to_string(),
                vector: unit_512_vec(10, 20 + idx, (idx as f32) * 0.25),
                encoder_id: encoder_id::WEMM_OMNI_0_9B,
            })
            .collect();

        engine.batch_upsert(&gemma_items).expect("写入 [4] 向量失败");
        engine.batch_upsert(&wemm_items).expect("写入 [5] 向量失败");

        // 验证零格式变更：直接复用 vectors_512.bin，不存在 1024 维槽位文件
        assert_eq!(engine.count_by_dim(512), 7);
        assert!(engine.dir().join("vectors_512.bin").is_file());
        assert!(!engine.dir().join("vectors_1024.bin").exists());

        // 幂等覆盖写入同一真前缀键：总条数不变，且不影响 [4] 路
        engine
            .batch_upsert(&[omni_pro::vector_engine::VectorUpsertItem {
                file_fingerprint: wemm_keys[0].to_string(),
                vector: query.clone(),
                encoder_id: encoder_id::WEMM_OMNI_0_9B,
            }])
            .expect("幂等覆写 [5] 键失败");
        assert_eq!(engine.count_by_dim(512), 7, "幂等覆写不得产生重复记录");

        // 按 encoderFilter=[5] 执行 k' = 2k（k=2 -> k'=4）超取召回：零泄露 [4] 向量
        let filter_v5 = resolve_encoder_filter(Some(encoder_id::WEMM_OMNI_ALLOWED.to_vec()))
            .expect("[5] 白名单必须合法");
        let k = 2usize;
        let k_prime = 2 * k;
        let hits_v5 = engine
            .search_with_scope(&query, k_prime, None, Some(filter_v5.as_slice()), None)
            .expect("[5] 路检索失败");
        assert_eq!(hits_v5.len(), k_prime, "k'=2k 超取必须返回 4 条候选");
        assert!(
            hits_v5
                .iter()
                .all(|m| m.encoder_id == encoder_id::WEMM_OMNI_0_9B),
            "[5] 路检索严禁泄露 [4] 向量"
        );
        assert!(
            hits_v5
                .iter()
                .all(|m| m.file_fingerprint.starts_with("fp_video_iso:w42:v5:s0:m1:")),
            "[5] 路召回必须保留完整真前缀键名"
        );
        assert!(
            hits_v5.iter().all(|m| m.score.is_finite()),
            "召回分数必须为有限浮点"
        );
        assert!(
            hits_v5.windows(2).all(|w| w[0].score >= w[1].score),
            "召回结果必须按相似度降序排列"
        );
        assert_eq!(
            hits_v5[0].file_fingerprint, wemm_keys[0],
            "与 query 100% 重合的切片必须排首位"
        );

        // 按 encoderFilter=[4] 检索：零泄露 [5] 向量
        let filter_v4 = resolve_encoder_filter(Some(encoder_id::GEMMA_ALLOWED.to_vec()))
            .expect("[4] 白名单必须合法");
        let hits_v4 = engine
            .search_with_scope(&query, 10, None, Some(filter_v4.as_slice()), None)
            .expect("[4] 路检索失败");
        assert_eq!(hits_v4.len(), 2, "[4] 路应精确召回 2 条 Gemma 记录");
        assert!(
            hits_v4.iter().all(|m| m.encoder_id == encoder_id::GEMMA),
            "[4] 路检索严禁泄露 [5] 向量"
        );
    }

    /// Ticket 05 AC-5: 精确批量删除 `{fp}:w{ws}:v5:s0:{ver}:{0..N-1}` 后，
    /// 目标 `[5]` 键 100% 清零且同文件 `[4]`（Gemma）检索零受损。
    #[test]
    fn wemm_v5_exact_batch_delete_preserves_gemma_v4_vectors() {
        let engine = omni_pro::VectorEngine::in_memory();
        let vec_512 = unit_512_vec(3, 4, 0.15);

        let gemma_keys = ["fp_ac5", "fp_ac5:c0", "fp_ac5:c1"];
        let wemm_keys = [
            "fp_ac5:w7:v5:s0:v1:0",
            "fp_ac5:w7:v5:s0:v1:1",
            "fp_ac5:w7:v5:s0:v1:2",
        ];

        let mut all_items = Vec::new();
        for key in gemma_keys {
            all_items.push(omni_pro::vector_engine::VectorUpsertItem {
                file_fingerprint: key.to_string(),
                vector: vec_512.clone(),
                encoder_id: encoder_id::GEMMA,
            });
        }
        for key in wemm_keys {
            all_items.push(omni_pro::vector_engine::VectorUpsertItem {
                file_fingerprint: key.to_string(),
                vector: vec_512.clone(),
                encoder_id: encoder_id::WEMM_OMNI_0_9B,
            });
        }
        engine.batch_upsert(&all_items).expect("批量写入失败");
        assert_eq!(engine.count_by_dim(512), 6);

        // 模拟 DELETE /api/v1/vector/delete 精确批量删除 [5] 路真前缀键
        let delete_json = serde_json::json!({
            "fileFingerprints": wemm_keys
        });
        let payload: VectorDeletePayload =
            serde_json::from_value(delete_json).expect("DELETE 载荷解析失败");
        let target_keys = match payload {
            VectorDeletePayload::List { file_fingerprints } => file_fingerprints,
            _ => panic!("应解析为 List 载荷"),
        };

        let deleted = engine.delete(&target_keys).expect("精确批量删除失败");
        assert_eq!(deleted, 3, "必须精确删除全部 3 条 [5] 路真前缀键");

        // 目标 [5] 键 100% 清零
        for key in wemm_keys {
            assert_eq!(
                engine.get_vector_encoder_id(key, 512),
                None,
                "已删 [5] 键不得残留: {key}"
            );
        }
        let hits_v5 = engine
            .search_with_scope(&vec_512, 10, None, Some(encoder_id::WEMM_OMNI_ALLOWED), None)
            .expect("删除后 [5] 路检索失败");
        assert!(hits_v5.is_empty(), "删除后 [5] 路检索必须 100% 为空");

        // 同文件 [4]（Gemma）向量 100% 不受影响
        assert_eq!(engine.count_by_dim(512), 3);
        for key in gemma_keys {
            assert_eq!(
                engine.get_vector_encoder_id(key, 512),
                Some(encoder_id::GEMMA),
                "同文件 [4] 向量不得受损: {key}"
            );
        }
        let hits_v4 = engine
            .search_with_scope(&vec_512, 10, None, Some(encoder_id::GEMMA_ALLOWED), None)
            .expect("删除 [5] 后 [4] 路检索失败");
        assert_eq!(hits_v4.len(), 3, "删除 [5] 后 [4] 路全部 3 条记录必须完好召回");
        assert!(hits_v4.iter().all(|m| m.encoder_id == encoder_id::GEMMA));
    }

    /// Ticket 03: FFV1 二进制流精确字节长度与 `0`/`0xFF` 哨兵契约测试
    #[test]
    fn ffv1_encode_exact_bytes_and_sentinels() {
        // 200 条全命中 768d：Header(16B) + status(200B) + pad(0B, 200%4==0) + 200*768*4(614,400B) = 614,616 B
        let dim = 768usize;
        let vec_sample: Vec<f32> = (0..dim).map(|i| (i as f32) * 0.01).collect();
        let all_hits: Vec<Option<(u8, &[f32])>> = (0..200)
            .map(|_| Some((encoder_id::GEMMA, vec_sample.as_slice())))
            .collect();
        let bytes = encode_ffv1(dim as u32, &all_hits).expect("200x768d 全命中编码必须成功");
        assert_eq!(bytes.len(), 614_616, "200x768d 全命中 FFV1 字节长度必须精确为 614,616 B");
        assert_eq!(&bytes[0..4], b"FFV1");
        assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), 1);
        assert_eq!(u16::from_le_bytes([bytes[6], bytes[7]]), 0);
        assert_eq!(u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]), 200);
        assert_eq!(u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]), 768);

        // 0 命中 + 非 4 字节对齐状态表（N=3 -> pad=1B）
        let all_miss: Vec<Option<(u8, &[f32])>> = vec![None, None, None];
        let miss_bytes = encode_ffv1(4, &all_miss).expect("0 命中编码必须成功");
        assert_eq!(miss_bytes.len(), 16 + 3 + 1);
        assert_eq!(&miss_bytes[16..19], &[0xFF, 0xFF, 0xFF]);
        assert_eq!(miss_bytes[19], 0, "对齐填充字节必须为 0");

        // encoder_id = 0 与 0xFF 混排（0 是合法 Legacy 命中，绝不与 0xFF 混淆）
        let v_a = [1.5f32, -2.25f32, 0.0f32, 3.75f32];
        let v_b = [-0.5f32, 4.0f32, 8.25f32, -1.0f32];
        let mixed: Vec<Option<(u8, &[f32])>> = vec![
            Some((0u8, &v_a)),
            None,
            Some((encoder_id::GEMMA, &v_b)),
        ];
        let mixed_bytes = encode_ffv1(4, &mixed).expect("混排编码必须成功");
        assert_eq!(mixed_bytes.len(), 16 + 3 + 1 + 2 * 4 * 4);
        assert_eq!(mixed_bytes[16], 0u8);
        assert_eq!(mixed_bytes[17], 0xFFu8);
        assert_eq!(mixed_bytes[18], encoder_id::GEMMA);
        assert_eq!(mixed_bytes[19], 0u8);
        assert_eq!(
            f32::from_le_bytes(mixed_bytes[20..24].try_into().unwrap()),
            1.5f32
        );
        assert_eq!(
            f32::from_le_bytes(mixed_bytes[36..40].try_into().unwrap()),
            -0.5f32
        );

        // 非法 encoder_id（16..=254）必须被拒绝
        let invalid: Vec<Option<(u8, &[f32])>> = vec![Some((16u8, &v_a))];
        assert!(encode_ffv1(4, &invalid).is_err(), "encoder_id=16 必须被拒绝");
        let invalid2: Vec<Option<(u8, &[f32])>> = vec![Some((254u8, &v_a))];
        assert!(encode_ffv1(4, &invalid2).is_err(), "encoder_id=254 必须被拒绝");

        // Accept 头协商
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::ACCEPT,
            "application/x-firefly-f32vec, application/json".parse().unwrap(),
        );
        assert!(accepts_ffv1(&headers));
        let mut json_only = axum::http::HeaderMap::new();
        json_only.insert(axum::http::header::ACCEPT, "application/json".parse().unwrap());
        assert!(!accepts_ffv1(&json_only));
    }
}
