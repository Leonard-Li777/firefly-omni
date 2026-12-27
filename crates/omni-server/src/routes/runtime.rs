//! routes/runtime.rs — OmniSessionVault 运行时内存观测与权威驱逐端点（Slice 3 · v1.8）
//!
//! 端点契约：
//! - `GET  /v1/runtime/memory` & `/api/v1/runtime/memory`：返回真实 OS 进程内存快照 + 全量槽位状态与代际。
//! - `POST /v1/runtime/evict`  & `/api/v1/runtime/evict`：按 `slot_id` + 必传 `expected_epoch` 执行驱逐，
//!   严禁 `all_idle`（策略唯一所有者为 Desktop `ResourceArbiter`），支持 `request_id` 幂等重放。
//! - 安全门禁：配合 `enforce_local_origin_host` 中间件，并在设置 `FIREFLY_OMNI_TOKEN` 时强制校验 Bearer / `X-Omni-Token`。

use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};

use omni_core::{global_session_vault, EvictSlotStatus};

#[derive(Debug, Deserialize)]
pub struct RuntimeEvictRequest {
    pub slot_id: String,
    pub expected_epoch: u64,
    #[serde(default)]
    pub request_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct RuntimeErrorBody {
    error_code: &'static str,
    message: String,
}

fn check_omni_token(headers: &HeaderMap) -> Result<(), (StatusCode, Json<RuntimeErrorBody>)> {
    let expected = match std::env::var("FIREFLY_OMNI_TOKEN") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => return Ok(()),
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

    if provided.as_deref() == Some(expected.as_str()) {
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
pub async fn get_runtime_memory_handler(headers: HeaderMap) -> impl IntoResponse {
    if let Err(err) = check_omni_token(&headers) {
        return err.into_response();
    }
    let snapshot = tokio::task::spawn_blocking(|| global_session_vault().snapshot())
        .await
        .unwrap_or_else(|_| global_session_vault().snapshot());
    (StatusCode::OK, Json(snapshot)).into_response()
}

/// POST /v1/runtime/evict
pub async fn post_runtime_evict_handler(
    headers: HeaderMap,
    Json(req): Json<RuntimeEvictRequest>,
) -> impl IntoResponse {
    if let Err(err) = check_omni_token(&headers) {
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
    let result = tokio::task::spawn_blocking(move || {
        global_session_vault().evict_slot(&trimmed_slot, expected_epoch, request_id.as_deref())
    })
    .await
    .unwrap_or_else(|e| omni_core::EvictSlotResult {
        slot_id: req.slot_id,
        status: EvictSlotStatus::NotFound,
        prev_epoch: 0,
        new_epoch: 0,
        before_rss_bytes: 0,
        after_rss_bytes: 0,
        released_bytes: 0,
        sample_epoch: 0,
        reason: format!("spawn_blocking join error: {e}"),
    });

    let status_code = match result.status {
        EvictSlotStatus::Evicted
        | EvictSlotStatus::AlreadyAbsent
        | EvictSlotStatus::SkippedBusy => StatusCode::OK,
        EvictSlotStatus::EpochMismatch => StatusCode::CONFLICT,
        EvictSlotStatus::NotFound => StatusCode::NOT_FOUND,
    };

    (status_code, Json(result)).into_response()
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
