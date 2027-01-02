//! routes/runtime.rs — OmniSessionVault 运行时内存观测与权威驱逐端点（Slice 3 · v1.8）
//!
//! 端点契约：
//! - `GET  /v1/runtime/memory` & `/api/v1/runtime/memory`：返回真实 OS 进程内存快照 + 全量槽位状态与代际。
//! - `POST /v1/runtime/evict`  & `/api/v1/runtime/evict`：按 `slot_id` + 必传 `expected_epoch` 执行驱逐，
//!   严禁 `all_idle`（策略唯一所有者为 Desktop `ResourceArbiter`），支持 `request_id` 幂等重放。
//! - 安全门禁：配合 `enforce_local_origin_host` 中间件，并在设置 `FIREFLY_OMNI_TOKEN` 时强制校验 Bearer / `X-Omni-Token`。

use axum::{
    http::{Extensions, HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

use omni_core::{global_session_vault, EvictSlotStatus};

/// 进程级唯一实例 ID（绑定客户端熔断复位：仅实例变更/重启时重置 `evictApiUnsupported`）
pub fn omni_instance_id() -> &'static str {
    static INSTANCE_ID: OnceLock<String> = OnceLock::new();
    INSTANCE_ID.get_or_init(|| {
        format!(
            "omni-{}-{}",
            std::process::id(),
            omni_core::session_vault::now_epoch_ms()
        )
    })
}

fn attach_instance_header(mut resp: axum::response::Response) -> axum::response::Response {
    if let Ok(val) = HeaderValue::from_str(omni_instance_id()) {
        resp.headers_mut().insert("x-omni-instance-id", val);
    }
    resp
}

#[derive(Debug, Deserialize)]
pub struct RuntimeEvictRequest {
    pub slot_id: String,
    pub expected_epoch: u64,
    #[serde(default)]
    pub request_id: Option<String>,
    /// 仅供热切槽步骤 ② 拓扑特权卸载使用（必须同时携带显式 allowed_slot_ids 白名单）
    #[serde(default)]
    pub force_topology: bool,
    #[serde(default)]
    pub allowed_slot_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
struct RuntimeErrorBody {
    error_code: &'static str,
    message: String,
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn check_omni_token(
    extensions: &Extensions,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, Json<RuntimeErrorBody>)> {
    // Spec v3.0 §4.4 / Ticket 03：外层 Pro 会话中间件验签通过并注入 `ProSessionVerified` 扩展标记时，
    // 复用外层单一会话凭证放行（严禁用 `omni_pro::is_pro_enabled()` 直接短路）。
    if extensions.get::<crate::ProSessionVerified>().is_some() {
        return Ok(());
    }

    let expected = match std::env::var("FIREFLY_OMNI_TOKEN") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            // 仅测试态或显式设置本地免鉴权开发开关时放行；生产态默认 fail-closed
            let allow_unauth = cfg!(test)
                || std::env::var("FIREFLY_OMNI_ALLOW_UNAUTHENTICATED_LOCAL")
                    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    .unwrap_or(false);
            if allow_unauth {
                return Ok(());
            }
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(RuntimeErrorBody {
                    error_code: "UNAUTHORIZED_OMNI_TOKEN",
                    message: "FIREFLY_OMNI_TOKEN is not configured".to_string(),
                }),
            ));
        }
    };
    let provided = headers
        .get("x-omni-token")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .or_else(|| {
            headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer "))
                .map(|s| s.trim().to_string())
        });

    if provided
        .as_deref()
        .map(|p| constant_time_eq(p.as_bytes(), expected.as_bytes()))
        .unwrap_or(false)
    {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(RuntimeErrorBody {
                error_code: "UNAUTHORIZED_OMNI_TOKEN",
                message: "missing or invalid FIREFLY_OMNI_TOKEN".to_string(),
            }),
        ))
    }
}

/// GET /v1/runtime/memory
pub async fn get_runtime_memory_handler(
    extensions: Extensions,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(err) = check_omni_token(&extensions, &headers) {
        return err.into_response();
    }
    let snapshot = tokio::task::spawn_blocking(|| global_session_vault().snapshot())
        .await
        .unwrap_or_else(|_| global_session_vault().snapshot());
    attach_instance_header((StatusCode::OK, Json(snapshot)).into_response())
}

/// POST /v1/runtime/evict
pub async fn post_runtime_evict_handler(
    extensions: Extensions,
    headers: HeaderMap,
    Json(req): Json<RuntimeEvictRequest>,
) -> impl IntoResponse {
    if let Err(err) = check_omni_token(&extensions, &headers) {
        return err.into_response();
    }

    let trimmed_slot = req.slot_id.trim().to_string();
    // @pitfall: 严禁支持 all_idle 自治清扫，驱逐策略唯一所有者必须为 Desktop ResourceArbiter（ISS-17）。
    if trimmed_slot.is_empty() || trimmed_slot.eq_ignore_ascii_case("all_idle") {
        return (
            StatusCode::BAD_REQUEST,
            Json(RuntimeErrorBody {
                error_code: "INVALID_EVICT_TARGET",
                message: "slot_id must be a specific registered slot; 'all_idle' is prohibited"
                    .to_string(),
            }),
        )
            .into_response();
    }

    let expected_epoch = req.expected_epoch;
    let request_id = req.request_id.clone();
    let force_topology = req.force_topology;
    let allowed_slot_ids = req.allowed_slot_ids.clone();
    let result = match tokio::task::spawn_blocking(move || {
        global_session_vault().evict_slot_with_options(
            &trimmed_slot,
            expected_epoch,
            request_id.as_deref(),
            force_topology,
            &allowed_slot_ids,
        )
    })
    .await
    {
        Ok(res) => res,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(RuntimeErrorBody {
                    error_code: "EVICT_TASK_JOIN_ERROR",
                    message: format!("spawn_blocking join error: {e}"),
                }),
            )
                .into_response();
        }
    };

    let status_code = match result.status {
        EvictSlotStatus::Evicted | EvictSlotStatus::AlreadyAbsent => StatusCode::OK,
        EvictSlotStatus::SkippedBusy | EvictSlotStatus::EpochMismatch => StatusCode::CONFLICT,
        EvictSlotStatus::NotFound => StatusCode::NOT_FOUND,
    };

    attach_instance_header((status_code, Json(result)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::Request,
        routing::{get, post},
        Router,
    };
    use tower::ServiceExt;

    fn test_router() -> Router {
        Router::new()
            .route("/v1/runtime/memory", get(get_runtime_memory_handler))
            .route("/v1/runtime/evict", post(post_runtime_evict_handler))
    }

    #[tokio::test]
    async fn test_runtime_evict_rejects_all_idle() {
        let app = test_router();
        let req = Request::builder()
            .method("POST")
            .uri("/v1/runtime/evict")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"slot_id":"all_idle","expected_epoch":0}"#,
            ))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_runtime_memory_and_evict_not_found() {
        let app = test_router();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/runtime/memory")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp2 = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/runtime/evict")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"slot_id":"nonexistent_slot_xyz","expected_epoch":0}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::NOT_FOUND);
    }
}
