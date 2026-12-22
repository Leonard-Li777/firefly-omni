//! HTTP 集成测试：验证 `/api/audio/asr-cues` 与 `/api/audio/asr-cues/cancel` 契约、
//! 缺失/非法 `priority` 严格返回 400、排队取消返回 499 并释放门控、以及等待超时返回 503。

use axum::body::Body;
use axum::http::{Request, StatusCode};
use omni_server::routes::asr_cues::{AsrPriority, AsrPriorityGate};
use omni_server::{create_app_router, AppState};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower::ServiceExt;

fn build_test_state_with_gate(asr_gate: Arc<AsrPriorityGate>) -> AppState {
    AppState {
        config: Arc::new(Mutex::new(omni_core::OmniConfig::default())),
        geo: Arc::new(omni_pro::geo::GeoService::unavailable()),
        hownet: Arc::new(omni_pro::hownet::OmniHowNetService::unavailable()),
        search: Arc::new(omni_pro::search::OmniSearchService::default()),
        omw: omni_server::OmwDb::unavailable(),
        vector: Arc::new(omni_server::VectorEngine::in_memory()),
        master_db_path: Arc::new(Mutex::new(None)),
        target_vectors_dir: None,
        dimension_policies: Arc::new(std::sync::RwLock::new(
            omni_core::get_default_dimension_policies(),
        )),
        policy_revision: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        taxonomy_read_pool: Arc::new(omni_server::routes::taxonomy::TaxonomyReadPool::new()),
        taxonomy_tree_cache: Arc::new(omni_server::routes::taxonomy::TaxonomyTreeCache::default()),
        sherpa: Arc::new(omni_server::SherpaManager::new()),
        asr_gate,
        moss: Arc::new(omni_server::MossTtsManager::new_deferred()),
        m5: Arc::new(omni_server::M5TtsManager::new_deferred()),
        anchor_cache: Arc::new(omni_core::anchor_cache::AnchorCache::default()),
        cpu_slot: Arc::new(omni_server::cpu_engine::CpuSlot::new(None, None)),
        instance_id: "test-asr-cues-instance".to_string(),
        revision: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        actual_port: 38200,
        user_data_dir: None,
        status_broadcast: tokio::sync::broadcast::channel(16).0,
        shutdown_tx: tokio::sync::watch::channel(false).0,
    }
}

#[tokio::test]
async fn test_asr_cues_missing_or_invalid_priority_returns_400() {
    if !omni_pro::is_pro_enabled() {
        return;
    }
    let state = build_test_state_with_gate(Arc::new(AsrPriorityGate::new()));
    let app = create_app_router(state);

    // 1. 缺失 priority -> 400
    let req_missing = Request::builder()
        .method("POST")
        .uri("/api/audio/asr-cues")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "file_path": "C:/nonexistent.mp4",
                "start_ms": 0,
                "end_ms": 5000,
                "padding_ms": 500,
                "request_id": "req-missing-prio"
            })
            .to_string(),
        ))
        .unwrap();
    let resp = app.clone().oneshot(req_missing).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 2. 非法 priority -> 400
    let req_invalid = Request::builder()
        .method("POST")
        .uri("/api/audio/asr-cues")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "file_path": "C:/nonexistent.mp4",
                "start_ms": 0,
                "end_ms": 5000,
                "padding_ms": 500,
                "request_id": "req-invalid-prio",
                "priority": "HIGH"
            })
            .to_string(),
        ))
        .unwrap();
    let resp = app.clone().oneshot(req_invalid).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 3. end_ms <= start_ms -> 400
    let req_bad_win = Request::builder()
        .method("POST")
        .uri("/api/audio/asr-cues")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "file_path": "C:/nonexistent.mp4",
                "start_ms": 5000,
                "end_ms": 5000,
                "padding_ms": 500,
                "request_id": "req-bad-win",
                "priority": "P0_REALTIME"
            })
            .to_string(),
        ))
        .unwrap();
    let resp = app.clone().oneshot(req_bad_win).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_asr_cues_cancel_endpoint_cancels_queued_request_and_releases_gate() {
    if !omni_pro::is_pro_enabled() {
        return;
    }
    let gate = Arc::new(AsrPriorityGate::new());
    let holder = gate
        .acquire(AsrPriority::MainQueue, None, Some(Duration::from_secs(2)))
        .await
        .expect("hold gate");

    let state = build_test_state_with_gate(Arc::clone(&gate));
    let app = create_app_router(state);

    let tmp_file = std::env::temp_dir().join("test_asr_cues_cancel_dummy.mp4");
    std::fs::write(&tmp_file, b"").expect("create dummy file");
    let tmp_path_str = tmp_file.to_string_lossy().to_string();

    // 发起一个 P0_REALTIME 请求（此时门控被 holder 占用，会进入排队态）
    let app_for_asr = app.clone();
    let asr_task = tokio::spawn(async move {
        let req = Request::builder()
            .method("POST")
            .uri("/api/audio/asr-cues")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({
                    "file_path": tmp_path_str,
                    "start_ms": 0,
                    "end_ms": 4000,
                    "padding_ms": 500,
                    "request_id": "req-cancel-via-http",
                    "priority": "P0_REALTIME"
                })
                .to_string(),
            ))
            .unwrap();
        app_for_asr.oneshot(req).await.unwrap()
    });

    tokio::time::sleep(Duration::from_millis(40)).await;

    // 调用 POST /api/audio/asr-cues/cancel 取消该排队请求
    let cancel_req = Request::builder()
        .method("POST")
        .uri("/api/audio/asr-cues/cancel")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "request_id": "req-cancel-via-http" }).to_string(),
        ))
        .unwrap();
    let cancel_resp = app.clone().oneshot(cancel_req).await.unwrap();
    assert_eq!(cancel_resp.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(cancel_resp.into_body(), 1024 * 64)
        .await
        .unwrap();
    let cancel_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(cancel_json["cancelled"], serde_json::json!(true));

    // 原请求应以 499 快速退出
    let asr_resp = asr_task.await.unwrap();
    assert_eq!(asr_resp.status().as_u16(), 499);

    drop(holder);
    let _ = std::fs::remove_file(&tmp_file);
    assert!(gate.is_idle(), "取消后释放原占位，门控必须恢复空闲");
}

#[tokio::test]
async fn test_asr_cues_gate_wait_timeout_returns_503() {
    if !omni_pro::is_pro_enabled() {
        return;
    }
    let tmp_file = std::env::temp_dir().join("test_asr_cues_timeout_dummy.mp4");
    std::fs::write(&tmp_file, b"").expect("create dummy file");
    let tmp_path_str = tmp_file.to_string_lossy().to_string();

    let gate = Arc::new(AsrPriorityGate::with_timeouts(
        Duration::from_millis(50),
        Duration::from_millis(50),
        Duration::from_secs(1),
    ));
    let holder = gate
        .acquire(AsrPriority::MainQueue, None, Some(Duration::from_secs(2)))
        .await
        .expect("hold gate");

    let state = build_test_state_with_gate(Arc::clone(&gate));
    let app = create_app_router(state);

    let req = Request::builder()
        .method("POST")
        .uri("/api/audio/asr-cues")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "file_path": tmp_path_str,
                "start_ms": 0,
                "end_ms": 4000,
                "padding_ms": 500,
                "request_id": "req-timeout-via-http",
                "priority": "P0_REALTIME"
            })
            .to_string(),
        ))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

    drop(holder);
    let _ = std::fs::remove_file(&tmp_file);
    assert!(gate.is_idle());
}
