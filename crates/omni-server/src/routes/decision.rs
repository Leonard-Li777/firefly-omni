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

/// 按单轨挂载清单 `active-mounts-*.json`（优先）或环境变量 `OMNI_DECISION_MODEL_PATH`
/// （及可选 `OMNI_DECISION_CALIBRATION_PATH`）在服务启动期自动加载决策模型。
/// 失败仅记日志并优雅降级 Tier 3，绝不阻断服务启动。
/// 仅应在启动路径调用，严禁在 evaluate 中隐式调用以免破坏 `/api/v1/decision/unload` 语义。
pub fn load_decision_model_from_env() -> bool {
    let mounted_model = [
        "decision-model-cpu-onnx-vnni",
        "decision-model-cpu-onnx-avx2",
        "decision-model-cpu-onnx-arm64",
    ]
    .iter()
    .find_map(|rid| {
        omni_core::plugin_dir::resolve_mounted_dir(rid)
            .ok()
            .flatten()
            .map(|p| p.to_string_lossy().into_owned())
    });
    let mounted_cal = omni_core::plugin_dir::resolve_mounted_dir("decision-calibration-cpu-onnx")
        .ok()
        .flatten()
        .map(|p| p.to_string_lossy().into_owned());

    let model_env = mounted_model.or_else(|| std::env::var("OMNI_DECISION_MODEL_PATH").ok());
    let cal_env = mounted_cal.or_else(|| std::env::var("OMNI_DECISION_CALIBRATION_PATH").ok());
    load_decision_model_from_env_values(
        &DECISION_MANAGER,
        model_env.as_deref(),
        cal_env.as_deref(),
    )
}

fn load_decision_model_from_env_values(
    mgr: &DecisionRuntimeManager,
    model_env: Option<&str>,
    cal_env: Option<&str>,
) -> bool {
    let Some(raw_model_dir) = model_env.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let model_dir = std::path::Path::new(raw_model_dir);
    if !model_dir.is_dir() {
        tracing::warn!(
            "[DecisionRuntime] OMNI_DECISION_MODEL_PATH 指向的路径不存在或非目录 ({})，跳过加载并降级 Tier 3",
            model_dir.display()
        );
        return false;
    }

    let cal_path = cal_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::Path::new);
    let effective_cal = match cal_path {
        Some(p) if p.is_dir() => Some(p),
        Some(p) => {
            tracing::warn!(
                "[DecisionRuntime] OMNI_DECISION_CALIBRATION_PATH 指向的路径不存在或非目录 ({})，忽略覆盖",
                p.display()
            );
            None
        }
        None => None,
    };

    match mgr.load_model_dir(model_dir, effective_cal) {
        Ok(()) => {
            tracing::info!(
                "[DecisionRuntime] 已从环境变量自动加载决策模型 (model_dir={}, calibration_dir={:?})",
                model_dir.display(),
                effective_cal
            );
            true
        }
        Err(err) => {
            tracing::warn!(
                "[DecisionRuntime] 自动加载决策模型失败 (model_dir={}, calibration_dir={:?}): {}，优雅降级 Tier 3",
                model_dir.display(),
                effective_cal,
                err
            );
            false
        }
    }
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

/// HTTP 连接断开自动触发协作取消的 Drop 守卫
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

/// `POST /api/v1/decision/evaluate`
///
/// 支持 `cancelled` 协作取消标记与 HTTP 断连取消；未安装模型 / 队列背压 / 异常均平滑返回 `tier3_deterministic_fallback`。
pub async fn decision_evaluate_handler(
    Json(req): Json<DecisionEvaluateRequest>,
) -> Json<DecisionBatchResult> {
    let started = std::time::Instant::now();
    let questions = req.total_question_count();
    let priority = req.priority;
    let cancel = Arc::new(AtomicBool::new(req.cancelled));
    let _cancel_guard = CancelOnDrop(Arc::clone(&cancel));
    let result = DECISION_MANAGER.evaluate(req, cancel).await;
    let degraded = !result.degrade_chain.is_empty();
    tracing::info!(
        questions,
        priority = ?priority,
        elapsed_ms = started.elapsed().as_millis(),
        tier = ?result.tier,
        degraded,
        "[DecisionRuntime] evaluate completed"
    );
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
                r#"{"state":"invoice","questions":[{"id":"q1","type":"noul","instructions":"is invoice"}],"language":"zh"}"#,
            ))
            .unwrap();
        let eval_resp = app.clone().oneshot(eval_req).await.unwrap();
        assert_eq!(eval_resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(eval_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let eval_json: DecisionBatchResult = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(eval_json.tier, DecisionRuntimeTier::Tier2CpuOnnx);

        // 1b. empty batch or conflicting legacy + batchItems returns schema_invalid
        let conflict_req = Request::builder()
            .method("POST")
            .uri("/api/v1/decision/evaluate")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"state":"a","questions":[{"id":"q1","type":"noul","instructions":"x"}],"batchItems":[{"itemId":"i1","stateText":"b","questions":[{"id":"q2","type":"noul","instructions":"y"}]}],"language":"zh"}"#,
            ))
            .unwrap();
        let conflict_resp = app.clone().oneshot(conflict_req).await.unwrap();
        assert_eq!(conflict_resp.status(), StatusCode::OK);
        let cbytes = axum::body::to_bytes(conflict_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let cjson: DecisionBatchResult = serde_json::from_slice(&cbytes).unwrap();
        assert_eq!(cjson.tier, DecisionRuntimeTier::Tier3DeterministicFallback);
        assert_eq!(
            cjson.degrade_chain[0].sub_reason.as_deref(),
            Some("schema_invalid")
        );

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

    #[test]
    fn env_autoload_degrades_gracefully_on_missing_or_invalid_dir() {
        let mgr = DecisionRuntimeManager::new(DecisionRuntimeConfig::default());
        assert!(!load_decision_model_from_env_values(&mgr, None, None));
        assert!(!load_decision_model_from_env_values(&mgr, Some("   "), None));
        assert!(!load_decision_model_from_env_values(
            &mgr,
            Some("Z:\\nonexistent_decision_model_dir_12345"),
            Some("Z:\\nonexistent_cal_dir_12345"),
        ));
        assert!(!mgr.is_loaded());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn decision_evaluate_route_accepts_interactive_priority_and_fast_fails_when_busy() {
        struct SlowBackend {
            started: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        }
        impl DecisionBackend for SlowBackend {
            fn evaluate(
                &self,
                _req: &DecisionEvaluateRequest,
                _cancel: &AtomicBool,
            ) -> Result<DecisionBatchResult, DecisionError> {
                if let Some(tx) = self.started.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = self
                    .release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
                Ok(DecisionBatchResult {
                    tier: DecisionRuntimeTier::Tier2CpuOnnx,
                    degrade_chain: vec![],
                    answers: HashMap::new(),
                })
            }
        }

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mgr = Arc::new(DecisionRuntimeManager::new(DecisionRuntimeConfig {
            max_concurrency: 1,
            queue_wait_timeout_ms: 500,
            unload_drain_timeout_ms: 1_000,
        }));
        mgr.install_backend(Box::new(SlowBackend {
            started: std::sync::Mutex::new(Some(started_tx)),
            release: std::sync::Mutex::new(release_rx),
        }));
        let app = test_router(Arc::clone(&mgr));

        // 1. 启动一个后台请求占满唯一信号量槽位
        let bg_app = app.clone();
        let bg_handle = tokio::spawn(async move {
            let bg_req = Request::builder()
                .method("POST")
                .uri("/api/v1/decision/evaluate")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"state":"bg","priority":"background","questions":[{"id":"q_bg","type":"noul","instructions":"bg"}],"language":"zh"}"#,
                ))
                .unwrap();
            bg_app.oneshot(bg_req).await.unwrap()
        });
        tokio::task::spawn_blocking(move || {
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        })
        .await
        .unwrap();

        // 2. 在槽位占用期间发起 interactive 请求：必须 < 100ms 瞬退 ENGINE_SLOT_BUSY_OR_TIMEOUT
        let t0 = std::time::Instant::now();
        let fast_req = Request::builder()
            .method("POST")
            .uri("/api/v1/decision/evaluate")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"state":"search query","priority":"interactive","questions":[{"id":"q0","type":"noul","instructions":"rel","targetText":"card"}],"language":"zh"}"#,
            ))
            .unwrap();
        let fast_resp = app.oneshot(fast_req).await.unwrap();
        let elapsed_ms = t0.elapsed().as_millis();
        assert_eq!(fast_resp.status(), StatusCode::OK);
        assert!(
            elapsed_ms < 100,
            "interactive 路由快车道瞬退必须 < 100ms，实际 {elapsed_ms}ms"
        );
        let bytes = axum::body::to_bytes(fast_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: DecisionBatchResult = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json.tier, DecisionRuntimeTier::Tier3DeterministicFallback);
        assert_eq!(
            json.degrade_chain[0].reason,
            DecisionDegradeReason::EngineSlotBusyOrTimeout
        );
        assert_eq!(
            json.degrade_chain[0].sub_reason.as_deref(),
            Some("ENGINE_SLOT_BUSY_OR_TIMEOUT")
        );

        let _ = release_tx.send(());
        let bg_resp = bg_handle.await.unwrap();
        assert_eq!(bg_resp.status(), StatusCode::OK);
    }
}
