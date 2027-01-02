// @oss-thin-shell: Integration test verifying router auth middleware, X-Omni-Instance-Id, and CE create_app_router compatibility
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use omni_core::decision_runtime::Zeroizing;
use omni_core::OmniConfig;
use omni_server::{create_app_router, create_pro_authenticated_router, AppState};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

fn build_test_state() -> AppState {
    AppState {
        config: Arc::new(Mutex::new(OmniConfig::default())),
        geo: Arc::new(omni_pro::geo::GeoService::unavailable()),
        hownet: Arc::new(omni_pro::hownet::OmniHowNetService::unavailable()),
        search: Arc::new(omni_pro::search::OmniSearchService::default()),
        omw: omni_server::OmwDb::unavailable(),
        vector: Arc::new(omni_server::VectorEngine::in_memory()),
        master_db_path: Arc::new(Mutex::new(None)),
        dimension_policies: Arc::new(std::sync::RwLock::new(
            omni_core::get_default_dimension_policies(),
        )),
        policy_revision: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        taxonomy_read_pool: Arc::new(omni_server::routes::taxonomy::TaxonomyReadPool::new()),
        taxonomy_tree_cache: Arc::new(omni_server::routes::taxonomy::TaxonomyTreeCache::default()),
        sherpa: Arc::new(omni_server::SherpaManager::new()),
        asr_gate: Arc::new(omni_server::routes::asr_cues::AsrPriorityGate::new()),
        moss: Arc::new(omni_server::MossTtsManager::new()),
        m5: Arc::new(omni_server::M5TtsManager::new()),
        anchor_cache: Arc::new(omni_core::anchor_cache::AnchorCache::default()),
        target_vectors_dir: None,
        cpu_slot: Arc::new(omni_server::cpu_engine::CpuSlot::new(None, None)),
        instance_id: omni_server::service_discovery::generate_uuid_v4(),
        revision: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        actual_port: omni_server::OMNI_DEFAULT_PORT_START,
        user_data_dir: None,
        status_broadcast: tokio::sync::broadcast::channel(32).0,
        shutdown_tx: tokio::sync::watch::channel(false).0,
    }
}

fn encode_hex_32(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[tokio::test]
async fn pro_authenticated_router_rejects_missing_and_invalid_tokens_with_instance_id() {
    let state = build_test_state();
    let expected_instance_id = state.instance_id.clone();
    let token_bytes = Zeroizing::new([0xABu8; 32]);
    let bad_token_hex = encode_hex_32(&[0xCDu8; 32]);
    let app = create_pro_authenticated_router(state, token_bytes);

    let endpoints: Vec<(Method, &str, &str)> = vec![
        (Method::GET, "/health", ""),
        (Method::GET, "/api/version", ""),
        (Method::GET, "/api/v1/omni/events", ""),
        (Method::POST, "/api/perceive", "{}"),
        (Method::POST, "/api/v1/decision/evaluate", "{}"),
        (Method::POST, "/v1/engines/cpu/session", "{}"),
        (Method::POST, "/v1/tokenize", "{}"),
        (Method::POST, "/v1/chat/completions", "{}"),
        (Method::GET, "/v1/runtime/memory", ""),
    ];

    for (method, uri, body_str) in endpoints {
        // 1. Missing token -> 401 UNAUTHORIZED_PRO_SESSION + X-Omni-Instance-Id
        let req_missing = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header("host", "127.0.0.1:38200")
            .header("content-type", "application/json")
            .body(Body::from(body_str.to_string()))
            .unwrap();
        let resp = app.clone().oneshot(req_missing).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "missing token must return 401 on {method} {uri}"
        );
        assert_eq!(
            resp.headers()
                .get("x-omni-instance-id")
                .and_then(|v| v.to_str().ok()),
            Some(expected_instance_id.as_str()),
            "401 response must carry X-Omni-Instance-Id on {method} {uri}"
        );
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            json["error_code"], "UNAUTHORIZED_PRO_SESSION",
            "missing token error_code mismatch on {method} {uri}"
        );

        // 2. Wrong Bearer token -> 401 UNAUTHORIZED_PRO_SESSION + X-Omni-Instance-Id
        let req_wrong = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header("host", "127.0.0.1:38200")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {bad_token_hex}"))
            .body(Body::from(body_str.to_string()))
            .unwrap();
        let resp_wrong = app.clone().oneshot(req_wrong).await.unwrap();
        assert_eq!(
            resp_wrong.status(),
            StatusCode::UNAUTHORIZED,
            "invalid token must return 401 on {method} {uri}"
        );
        assert_eq!(
            resp_wrong
                .headers()
                .get("x-omni-instance-id")
                .and_then(|v| v.to_str().ok()),
            Some(expected_instance_id.as_str())
        );
    }
}

#[tokio::test]
async fn pro_authenticated_router_accepts_bearer_and_x_omni_token_and_reuses_runtime_auth() {
    if !omni_server::is_pro_enabled() {
        // CE stub mode: verify_session_token_hex is fail-closed no-op
        return;
    }

    let state = build_test_state();
    let token_raw = [0x42u8; 32];
    let token_hex = encode_hex_32(&token_raw);
    let app = create_pro_authenticated_router(state, Zeroizing::new(token_raw));

    // 1. Bearer token on GET /api/version -> 200 with decisionLoadState
    let req_ver = Request::builder()
        .method(Method::GET)
        .uri("/api/version")
        .header("authorization", format!("Bearer {token_hex}"))
        .body(Body::empty())
        .unwrap();
    let resp_ver = app.clone().oneshot(req_ver).await.unwrap();
    assert_eq!(resp_ver.status(), StatusCode::OK);
    let ver_bytes = axum::body::to_bytes(resp_ver.into_body(), usize::MAX)
        .await
        .unwrap();
    let ver_json: serde_json::Value = serde_json::from_slice(&ver_bytes).unwrap();
    assert!(
        ver_json["decisionLoadState"].is_string(),
        "/api/version must expose decisionLoadState"
    );

    // 2. X-Omni-Token on GET /v1/runtime/memory -> passes check_omni_token via ProSessionVerified
    let req_mem = Request::builder()
        .method(Method::GET)
        .uri("/v1/runtime/memory")
        .header("host", "127.0.0.1:38200")
        .header("x-omni-token", token_hex.as_str())
        .body(Body::empty())
        .unwrap();
    let resp_mem = app.clone().oneshot(req_mem).await.unwrap();
    assert_eq!(
        resp_mem.status(),
        StatusCode::OK,
        "valid X-Omni-Token must authorize /v1/runtime/memory via ProSessionVerified"
    );

    // 3. Bearer token on /api/v1/engine/status -> 200 with decisionLoadState
    let req_status = Request::builder()
        .method(Method::GET)
        .uri("/api/v1/engine/status")
        .header("authorization", format!("Bearer {token_hex}"))
        .body(Body::empty())
        .unwrap();
    let resp_status = app.clone().oneshot(req_status).await.unwrap();
    assert_eq!(resp_status.status(), StatusCode::OK);
    let status_bytes = axum::body::to_bytes(resp_status.into_body(), usize::MAX)
        .await
        .unwrap();
    let status_json: serde_json::Value = serde_json::from_slice(&status_bytes).unwrap();
    assert!(
        status_json["decisionLoadState"].is_string(),
        "/api/v1/engine/status must expose decisionLoadState"
    );

    // 4. Bearer token on CPU engine & decision & SSE endpoints passes auth (non-401)
    for (method, uri, body_str) in [
        (Method::GET, "/health", ""),
        (Method::GET, "/api/v1/omni/events", ""),
        (
            Method::POST,
            "/api/v1/decision/evaluate",
            r#"{"state":{},"questions":[],"language":"zh"}"#,
        ),
        (Method::POST, "/v1/engines/cpu/session", "{}"),
        (Method::POST, "/v1/tokenize", "{}"),
        (Method::POST, "/v1/chat/completions", "{}"),
    ] {
        let req = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header("host", "127.0.0.1:38200")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token_hex}"))
            .body(Body::from(body_str.to_string()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_ne!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "valid Bearer token must pass auth on {method} {uri}"
        );
    }
}

#[tokio::test]
async fn legacy_create_app_router_and_sse_status_event_expose_decision_load_state() {
    let state = build_test_state();
    let evt = state.build_status_event("ok");
    let evt_json = serde_json::to_value(&evt).unwrap();
    assert!(
        evt_json["decisionLoadState"].is_string(),
        "OmniStatusEvent must serialize camelCase decisionLoadState"
    );

    let app = create_app_router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/version")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(json["decisionLoadState"].is_string());
}
