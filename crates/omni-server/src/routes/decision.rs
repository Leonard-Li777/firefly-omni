//! Track A 决策模型 HTTP 路由：`POST /api/v1/decision/evaluate` 与专用 `POST /api/v1/decision/unload`
//!
//! 物理隔离：独立于 `/api/v1/assets/reload` 与嵌入/视觉/搜索会话，严禁相互干扰。

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::Json;
use serde::Deserialize;

use omni_core::decision_runtime::{
    DecisionBatchResult, DecisionError, DecisionEvaluateRequest, DecisionRuntimeConfig,
    DecisionRuntimeManager, DecisionTokenizer, DecisionUnloadResponse,
};

/// 进程级 Track A 决策运行时管理器（单活隔离）
static DECISION_MANAGER: LazyLock<Arc<DecisionRuntimeManager>> =
    LazyLock::new(|| Arc::new(DecisionRuntimeManager::new(DecisionRuntimeConfig::default())));

pub fn decision_manager() -> Arc<DecisionRuntimeManager> {
    Arc::clone(&DECISION_MANAGER)
}

/// 从磁盘模型目录加载真实 `OrtDecisionBackend` 到进程级单活决策运行时（支持可选独立校准子资源目录）
pub fn load_decision_model_dir(
    model_dir: &std::path::Path,
    override_calibration_dir: Option<&std::path::Path>,
) -> Result<(), DecisionError> {
    DECISION_MANAGER.load_model_dir(model_dir, override_calibration_dir)
}

/// 基于 `tokenizers::Tokenizer` 的分段编码适配器
pub struct TokenizersAdapter {
    inner: tokenizers::Tokenizer,
}

impl TokenizersAdapter {
    pub fn from_file(path: &std::path::Path) -> Result<Self, DecisionError> {
        let inner = tokenizers::Tokenizer::from_file(path)
            .map_err(|e| DecisionError::RuntimeError(format!("加载 tokenizer.json 失败: {e}")))?;
        Ok(Self { inner })
    }
}

impl DecisionTokenizer for TokenizersAdapter {
    fn encode_protocol_segment(&self, text: &str) -> Result<Vec<u32>, DecisionError> {
        let enc = self
            .inner
            .encode(text, true)
            .map_err(|e| DecisionError::RuntimeError(format!("协议段编码失败: {e}")))?;
        Ok(enc.get_ids().to_vec())
    }

    fn encode_text_plain(&self, text: &str) -> Result<Vec<u32>, DecisionError> {
        // add_special_tokens = false: 防止用户不可信文本触发特殊控制 token 注入
        let enc = self
            .inner
            .encode(text, false)
            .map_err(|e| DecisionError::RuntimeError(format!("文本段编码失败: {e}")))?;
        Ok(enc.get_ids().to_vec())
    }
}

/// `POST /api/v1/decision/unload` 可选请求体
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionUnloadRequest {
    #[serde(default)]
    pub drain_timeout_ms: Option<u64>,
}

/// `POST /api/v1/decision/evaluate`
///
/// 支持 `cancelled` 协作取消标记；未安装模型 / 队列背压 / 异常均平滑返回 `tier3_deterministic_fallback`。
pub async fn decision_evaluate_handler(
    Json(req): Json<DecisionEvaluateRequest>,
) -> Json<DecisionBatchResult> {
    let cancel = Arc::new(AtomicBool::new(req.cancelled));
    let result = DECISION_MANAGER.evaluate(req, cancel).await;
    Json(result)
}

/// 专用 `POST /api/v1/decision/unload`
///
/// 单飞锁 + 在途排空 + 显式 Drop Session 释放 Windows 文件句柄。
/// 严禁复用 `/api/v1/assets/reload`。
pub async fn decision_unload_handler(
    payload: Option<Json<DecisionUnloadRequest>>,
) -> Json<DecisionUnloadResponse> {
    let override_timeout = payload
        .and_then(|Json(p)| p.drain_timeout_ms)
        .map(Duration::from_millis);
    let resp = DECISION_MANAGER.unload(override_timeout).await;
    Json(resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::post;
    use axum::Router;
    use omni_core::decision_runtime::{
        DecisionBackend, DecisionDegradeReason, DecisionRuntimeTier,
    };
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use tower::ServiceExt;

    fn test_router(mgr: Arc<DecisionRuntimeManager>) -> Router {
        Router::new()
            .route(
                "/api/v1/decision/evaluate",
                post({
                    let m = Arc::clone(&mgr);
                    move |Json(req): Json<DecisionEvaluateRequest>| {
                        let m = Arc::clone(&m);
                        async move {
                            let cancel = Arc::new(AtomicBool::new(req.cancelled));
                            Json(m.evaluate(req, cancel).await)
                        }
                    }
                }),
            )
            .route(
                "/api/v1/decision/unload",
                post({
                    let m = Arc::clone(&mgr);
                    move |payload: Option<Json<DecisionUnloadRequest>>| {
                        let m = Arc::clone(&m);
                        async move {
                            let timeout = payload
                                .and_then(|Json(p)| p.drain_timeout_ms)
                                .map(Duration::from_millis);
                            Json(m.unload(timeout).await)
                        }
                    }
                }),
            )
    }

    #[tokio::test]
    async fn decision_evaluate_and_unload_routes_release_handle_cleanly() {
        struct MockHandle(Arc<AtomicBool>);
        impl Drop for MockHandle {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        impl DecisionBackend for MockHandle {
            fn evaluate(
                &self,
                _req: &DecisionEvaluateRequest,
                _cancel: &AtomicBool,
            ) -> Result<DecisionBatchResult, DecisionError> {
                Ok(DecisionBatchResult {
                    tier: DecisionRuntimeTier::Tier2CpuOnnx,
                    degrade_chain: vec![],
                    answers: HashMap::new(),
                })
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let mgr = Arc::new(DecisionRuntimeManager::new(DecisionRuntimeConfig::default()));
        mgr.install_backend(Box::new(MockHandle(Arc::clone(&dropped))));

        let app = test_router(Arc::clone(&mgr));

        // 1. evaluate returns tier2 while loaded
        let eval_req = Request::builder()
            .method("POST")
            .uri("/api/v1/decision/evaluate")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"state":{},"questions":[],"language":"zh"}"#,
            ))
            .unwrap();
        let eval_resp = app.clone().oneshot(eval_req).await.unwrap();
        assert_eq!(eval_resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(eval_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let eval_json: DecisionBatchResult = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(eval_json.tier, DecisionRuntimeTier::Tier2CpuOnnx);

        // 2. dedicated unload drops session handle cleanly
        let unload_req = Request::builder()
            .method("POST")
            .uri("/api/v1/decision/unload")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"drainTimeoutMs":1000}"#))
            .unwrap();
        let unload_resp = app.clone().oneshot(unload_req).await.unwrap();
        assert_eq!(unload_resp.status(), StatusCode::OK);
        let ubytes = axum::body::to_bytes(unload_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let ujson: DecisionUnloadResponse = serde_json::from_slice(&ubytes).unwrap();
        assert!(ujson.unloaded);
        assert!(ujson.had_session);
        assert!(ujson.drained_cleanly);
        assert_eq!(ujson.in_flight_remaining, 0);
        assert!(dropped.load(Ordering::Acquire));

        // 3. subsequent evaluate degrades cleanly to tier3 MODEL_NOT_INSTALLED
        let eval_req2 = Request::builder()
            .method("POST")
            .uri("/api/v1/decision/evaluate")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"state":{},"questions":[],"language":"zh"}"#,
            ))
            .unwrap();
        let eval_resp2 = app.oneshot(eval_req2).await.unwrap();
        assert_eq!(eval_resp2.status(), StatusCode::OK);
        let bytes2 = axum::body::to_bytes(eval_resp2.into_body(), usize::MAX)
            .await
            .unwrap();
        let eval_json2: DecisionBatchResult = serde_json::from_slice(&bytes2).unwrap();
        assert_eq!(eval_json2.tier, DecisionRuntimeTier::Tier3DeterministicFallback);
        assert_eq!(
            eval_json2.degrade_chain[0].reason,
            DecisionDegradeReason::ModelNotInstalled
        );
    }
}
