//! 无状态纯函数视觉端点 `POST /api/vision`（Ticket 03 / Spec v1.8.4 §3.2）
//!
//! 契约要点：
//! - 仅 loopback + `Origin`/`Host` 校验（由 `enforce_local_origin_host` 中间件门控）
//! - `VISION_PIPELINE_SEM`（并发 ≥ 2）排队超时返 `429 PERCEPTION_OVERLOADED` + `Retry-After`
//! - `OwnedSemaphorePermit` 移入 `spawn_blocking` 并挂载 `AtomicBool` 取消哨兵
//! - `X-Deadline-Remaining-Ms` 单向截断（只能缩短 10s 上限，不可延长；`<= 0` 立即拒执）
//! - 整包 ≤ 12 MiB；解码前解析 PNG `IHDR` / WebP `VP8X`/`VP8`/`VP8L` 做 `preflight_raster`（≤ 1024px / ≤ 8 MiB），超限返 `413`
//! - `content_policy.allow_ocr` 与 `content_policy.allow_nsfw` 必填（缺失或 `null` 返 `400`）
//! - `max_edge ∉ {256, 512, 1024}` 返 `400 INVALID_MAX_EDGE`
//! - `context_tags` 超 32 KiB 自动截断并标记 `context_truncated: true`
//! - 经 `--decode-worker` 解码：池不可用返 `503 + Retry-After: 300`，损坏返 `422`
//! - `cover_webp_base64` 与 `cover_meta` 严格同存同空；`layer_errors` 仅允许 `layer == 3`；无 `snapshot_decision`

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::Engine;
use omni_core::{
    preflight_raster, CoverMeta, LayerError, LayerErrorCode, VISION_API_MAX_EDGE,
    VISION_API_MAX_PAYLOAD_BYTES, VISION_API_MAX_PIXEL_BYTES,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::routes::design_middleware::{
    api_error_response, api_error_with_retry, clamp_deadline_ms, ApiErrorBody,
};
use crate::{run_vision_pipeline_on_image_with_context, AppState};

pub const VISION_PIPELINE_CONCURRENCY: usize = 2;
pub const VISION_DEFAULT_DEADLINE_MS: u64 = 10_000;
pub const VISION_QUEUE_TIMEOUT_MS: u64 = 2_000;
pub const VISION_CONTEXT_TAGS_MAX_BYTES: usize = 32 * 1024; // 32 KiB

static VISION_PIPELINE_SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();

pub fn vision_pipeline_semaphore() -> Arc<Semaphore> {
    Arc::clone(
        VISION_PIPELINE_SEM.get_or_init(|| Arc::new(Semaphore::new(VISION_PIPELINE_CONCURRENCY))),
    )
}

#[derive(Debug, Clone, Deserialize)]
pub struct VisionContentPolicyInput {
    pub allow_ocr: Option<bool>,
    pub allow_nsfw: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VisionPureRequest {
    pub image_base64: String,
    #[serde(default)]
    pub content_policy: Option<VisionContentPolicyInput>,
    #[serde(default)]
    pub max_edge: Option<u16>,
    #[serde(default)]
    pub context_tags: Option<Vec<String>>,
    #[serde(default)]
    pub file_fingerprint: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisionPureResponse {
    pub visual_tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding_dense: Option<Vec<f32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding_encoder_id: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nsfw_probs: Option<[f32; 5]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ocr_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_webp_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_meta: Option<CoverMeta>,
    pub context_truncated: bool,
    #[serde(default)]
    pub layer_errors: Vec<LayerError>,
}

/// 解码前零分配解析 PNG (`IHDR`) 或 WebP (`VP8X`/`VP8 `/`VP8L`) 宽高
pub fn probe_png_or_webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // 1. PNG: 8-byte signature + 4-byte length + "IHDR" + 4-byte width + 4-byte height
    if bytes.len() >= 24 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return Some((w, h));
    }

    // 2. WebP: "RIFF" <4> "WEBP" <4-chunk-id> <4-chunk-size> ...
    if bytes.len() >= 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let chunk = &bytes[12..16];
        if chunk == b"VP8X" && bytes.len() >= 30 {
            let w_minus_1 = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
            let h_minus_1 = u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
            return Some((w_minus_1 + 1, h_minus_1 + 1));
        }
        if chunk == b"VP8L" && bytes.len() >= 25 && bytes[20] == 0x2f {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            return Some((w, h));
        }
        if chunk == b"VP8 " && bytes.len() >= 30 && &bytes[23..26] == &[0x9d, 0x01, 0x2a] {
            let w = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF) as u32;
            let h = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF) as u32;
            return Some((w, h));
        }
    }

    None
}

/// 校验并截断 `context_tags` 至 32 KiB 以内
pub fn truncate_context_tags(tags: Option<Vec<String>>) -> (Vec<String>, bool) {
    let Some(list) = tags else {
        return (Vec::new(), false);
    };
    let mut out = Vec::new();
    let mut used = 2usize; // "[]"
    let mut truncated = false;
    for tag in list {
        let add = tag.len() + 3; // quotes + comma
        if used + add > VISION_CONTEXT_TAGS_MAX_BYTES {
            truncated = true;
            break;
        }
        used += add;
        out.push(tag);
    }
    (out, truncated)
}

/// 验证必填 `content_policy.{allow_ocr, allow_nsfw}`
pub fn validate_content_policy(
    policy: &Option<VisionContentPolicyInput>,
) -> Result<(bool, bool), &'static str> {
    let Some(p) = policy else {
        return Err("INVALID_CONTENT_POLICY");
    };
    match (p.allow_ocr, p.allow_nsfw) {
        (Some(ocr), Some(nsfw)) => Ok((ocr, nsfw)),
        _ => Err("INVALID_CONTENT_POLICY"),
    }
}

/// `POST /api/vision` 处理器
pub async fn vision_pure_handler(
    headers: HeaderMap,
    State(state): State<AppState>,
    Json(req): Json<VisionPureRequest>,
) -> Response {
    // 1. X-Deadline-Remaining-Ms 单向截断（<= 0 立即拒执）
    let deadline_ms = match clamp_deadline_ms(&headers, VISION_DEFAULT_DEADLINE_MS) {
        Ok(ms) => ms,
        Err(()) => return api_error_response(StatusCode::REQUEST_TIMEOUT, "TIMEOUT"),
    };

    // 2. 必填 content_policy 校验
    let (allow_ocr, allow_nsfw) = match validate_content_policy(&req.content_policy) {
        Ok(v) => v,
        Err(code) => return api_error_response(StatusCode::BAD_REQUEST, code),
    };

    // 3. max_edge 白名单校验
    let max_edge = req.max_edge.unwrap_or(1024);
    if !matches!(max_edge, 256 | 512 | 1024) {
        return api_error_response(StatusCode::BAD_REQUEST, "INVALID_MAX_EDGE");
    }

    // 4. context_tags 32 KiB 截断
    let (_context_tags, context_truncated) = truncate_context_tags(req.context_tags);

    // 5. Base64 解码与整包 12 MiB 上限
    if req.image_base64.len() > (VISION_API_MAX_PAYLOAD_BYTES * 4 / 3) + 64 {
        return api_error_response(StatusCode::PAYLOAD_TOO_LARGE, "PIXEL_BUDGET_EXCEEDED");
    }
    let raw_bytes = match base64::engine::general_purpose::STANDARD.decode(req.image_base64.trim()) {
        Ok(b) if !b.is_empty() => b,
        _ => return api_error_response(StatusCode::UNPROCESSABLE_ENTITY, "CORRUPT_ASSET"),
    };
    if raw_bytes.len() > VISION_API_MAX_PAYLOAD_BYTES {
        return api_error_response(StatusCode::PAYLOAD_TOO_LARGE, "PIXEL_BUDGET_EXCEEDED");
    }

    // 6. 解码前 PNG IHDR / WebP VP8X 头部尺寸预检（超 1024px 或 8 MiB 返 413）
    let (w, h) = match probe_png_or_webp_dimensions(&raw_bytes) {
        Some((w, h)) if w > 0 && h > 0 => (w, h),
        _ => return api_error_response(StatusCode::UNPROCESSABLE_ENTITY, "CORRUPT_ASSET"),
    };
    if w > VISION_API_MAX_EDGE || h > VISION_API_MAX_EDGE {
        return api_error_response(StatusCode::PAYLOAD_TOO_LARGE, "PIXEL_BUDGET_EXCEEDED");
    }
    let max_pixels = (VISION_API_MAX_EDGE as u64) * (VISION_API_MAX_EDGE as u64);
    if preflight_raster(
        w,
        h,
        4,
        8,
        raw_bytes.len() as u64,
        max_pixels,
        VISION_API_MAX_PIXEL_BYTES,
    )
    .is_err()
    {
        return api_error_response(StatusCode::PAYLOAD_TOO_LARGE, "PIXEL_BUDGET_EXCEEDED");
    }

    // 7. VISION_PIPELINE_SEM 排队准入（超时返 429 + Retry-After）
    let sem = vision_pipeline_semaphore();
    let queue_wait_ms = deadline_ms.min(VISION_QUEUE_TIMEOUT_MS);
    let permit = match tokio::time::timeout(
        Duration::from_millis(queue_wait_ms),
        sem.acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => {
            return api_error_with_retry(
                StatusCode::TOO_MANY_REQUESTS,
                "PERCEPTION_OVERLOADED",
                2,
            );
        }
    };

    // 8. 移交许可至 spawn_blocking + 协作取消哨兵
    struct CancelGuard(Arc<AtomicBool>);
    impl Drop for CancelGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let _cancel_guard = CancelGuard(Arc::clone(&cancel_flag));

    let cfg = state.config.lock().unwrap().clone();
    let omw = state.omw.clone();
    let lang = req.language.clone();
    let file_fp = req.file_fingerprint.clone();
    let is_pro = omni_pro::is_pro_enabled();
    let cancel_for_task = Arc::clone(&cancel_flag);

    let blocking_task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if cancel_for_task.load(Ordering::Relaxed) {
            return Err(VisionTaskErr::Timeout);
        }

        // 8a. 经 `--decode-worker` 隔离解码（严禁主进程裸解不可信外部像素）
        let img = match omni_pro::decode_vision_buffer_via_worker(&raw_bytes, max_edge as u32) {
            Ok(im) => im,
            Err(err) => {
                if err.is_pool_unavailable() {
                    return Err(VisionTaskErr::PoolUnavailable(err.message()));
                }
                return Err(VisionTaskErr::DecodeFailed(err.code(), err.message()));
            }
        };

        if cancel_for_task.load(Ordering::Relaxed) {
            return Err(VisionTaskErr::Timeout);
        }

        // 8b. 视觉管线推理
        let mut layer_errors: Vec<LayerError> = Vec::new();
        let (visual_tags, embedding_dense, embedding_encoder_id, nsfw_probs, ocr_text) = if is_pro {
            let closure_opt = if omni_pro::vision::current_runtime_snapshot().is_none()
                && omw.is_available()
            {
                omw.build_visual_semantic_closure().ok()
            } else {
                None
            };
            match run_vision_pipeline_on_image_with_context(
                &img,
                None,
                true,
                lang.as_deref(),
                &cfg.embedding_profile,
                allow_nsfw,
                allow_ocr,
                Some(cfg.ocr_model_size.as_str()),
                omni_pro::vision::MediaDomain::Image,
                "vision_snapshot.png",
                closure_opt.as_ref(),
            ) {
                Ok(vc) => {
                    let ocr = if allow_ocr && vc.has_text == Some(true) {
                        omni_pro::OmniVisionEngine::recognize_ocr_dynamic_image(
                            &img,
                            &cfg.ocr_model_size,
                        )
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                    } else {
                        None
                    };
                    (
                        vc.clip_tags,
                        vc.image_embedding,
                        vc.image_encoder_id,
                        vc.nsfw_probs,
                        ocr,
                    )
                }
                Err(e) => {
                    layer_errors.push(LayerError {
                        layer: 3,
                        code: LayerErrorCode::COVER_UNAVAILABLE,
                        message: Some(e.to_string()),
                    });
                    (Vec::new(), None, None, None, None)
                }
            }
        } else {
            (Vec::new(), None, None, None, None)
        };

        // 8c. WebP 降档阶梯编码（确保 cover_webp_base64 与 cover_meta 严格同存同空）
        let ladder: Vec<u32> = [1024u32, 512u32, 256u32]
            .into_iter()
            .filter(|&e| e <= max_edge as u32)
            .collect();
        let (cover_webp_base64, cover_meta) =
            match omni_pro::encode_webp_budgeted(&img, &ladder, 80, file_fp) {
                Ok((bytes, meta)) => (
                    Some(base64::engine::general_purpose::STANDARD.encode(&bytes)),
                    Some(meta),
                ),
                Err(code) => {
                    layer_errors.push(LayerError {
                        layer: 3,
                        code,
                        message: Some("WebP 封面编码超限".to_string()),
                    });
                    (None, None)
                }
            };

        Ok(VisionPureResponse {
            visual_tags,
            embedding_dense,
            embedding_encoder_id,
            nsfw_probs,
            ocr_text,
            cover_webp_base64,
            cover_meta,
            context_truncated,
            layer_errors,
        })
    });

    match tokio::time::timeout(Duration::from_millis(deadline_ms), blocking_task).await {
        Ok(Ok(Ok(resp))) => (StatusCode::OK, Json(resp)).into_response(),
        Ok(Ok(Err(VisionTaskErr::PoolUnavailable(_)))) => api_error_with_retry(
            StatusCode::SERVICE_UNAVAILABLE,
            "COVER_UNAVAILABLE",
            omni_pro::WORKER_RETRY_AFTER_SECS,
        ),
        Ok(Ok(Err(VisionTaskErr::DecodeFailed(code, msg)))) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ApiErrorBody {
                code: code.as_str(),
                retry_after_ms: None,
                layer_errors: Some(vec![LayerError {
                    layer: 3,
                    code,
                    message: Some(msg),
                }]),
            }),
        )
            .into_response(),
        Ok(Ok(Err(VisionTaskErr::Timeout))) | Err(_) => {
            cancel_flag.store(true, Ordering::Relaxed);
            api_error_response(StatusCode::REQUEST_TIMEOUT, "TIMEOUT")
        }
        Ok(Err(_join)) => api_error_response(StatusCode::INTERNAL_SERVER_ERROR, "DECODE_WORKER_CRASH"),
    }
}

enum VisionTaskErr {
    PoolUnavailable(String),
    DecodeFailed(LayerErrorCode, String),
    Timeout,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_fake_png_header(w: u32, h: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        buf.extend_from_slice(&13u32.to_be_bytes());
        buf.extend_from_slice(b"IHDR");
        buf.extend_from_slice(&w.to_be_bytes());
        buf.extend_from_slice(&h.to_be_bytes());
        buf.extend_from_slice(&[8, 6, 0, 0, 0]);
        buf
    }

    fn make_fake_webp_vp8x(w: u32, h: u32) -> Vec<u8> {
        let mut buf = vec![0u8; 30];
        buf[0..4].copy_from_slice(b"RIFF");
        buf[8..12].copy_from_slice(b"WEBP");
        buf[12..16].copy_from_slice(b"VP8X");
        let wm1 = (w - 1).to_le_bytes();
        let hm1 = (h - 1).to_le_bytes();
        buf[24..27].copy_from_slice(&wm1[0..3]);
        buf[27..30].copy_from_slice(&hm1[0..3]);
        buf
    }

    #[test]
    fn probes_png_ihdr_and_webp_vp8x_before_decode() {
        let png = make_fake_png_header(1024, 768);
        assert_eq!(probe_png_or_webp_dimensions(&png), Some((1024, 768)));

        let oversized_png = make_fake_png_header(4096, 4096);
        let (w, h) = probe_png_or_webp_dimensions(&oversized_png).unwrap();
        assert!(w > VISION_API_MAX_EDGE);
        assert!(preflight_raster(
            w,
            h,
            4,
            8,
            oversized_png.len() as u64,
            (VISION_API_MAX_EDGE as u64) * (VISION_API_MAX_EDGE as u64),
            VISION_API_MAX_PIXEL_BYTES
        )
        .is_err());

        let webp = make_fake_webp_vp8x(512, 256);
        assert_eq!(probe_png_or_webp_dimensions(&webp), Some((512, 256)));
    }

    #[test]
    fn content_policy_requires_both_booleans() {
        assert!(validate_content_policy(&None).is_err());
        assert!(validate_content_policy(&Some(VisionContentPolicyInput {
            allow_ocr: Some(true),
            allow_nsfw: None,
        }))
        .is_err());
        assert!(validate_content_policy(&Some(VisionContentPolicyInput {
            allow_ocr: None,
            allow_nsfw: Some(false),
        }))
        .is_err());
        assert_eq!(
            validate_content_policy(&Some(VisionContentPolicyInput {
                allow_ocr: Some(false),
                allow_nsfw: Some(false),
            })),
            Ok((false, false))
        );
    }

    #[test]
    fn context_tags_truncates_at_32_kib() {
        let small = vec!["design".to_string(), "poster".to_string()];
        let (out, trunc) = truncate_context_tags(Some(small));
        assert!(!trunc);
        assert_eq!(out.len(), 2);

        let big: Vec<String> = (0..500).map(|i| format!("tag_{}_{}", i, "x".repeat(100))).collect();
        let (out2, trunc2) = truncate_context_tags(Some(big));
        assert!(trunc2);
        assert!(!out2.is_empty());
        assert!(out2.len() < 500);
    }
}
