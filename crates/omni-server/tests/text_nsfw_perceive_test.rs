//! text_nsfw_perceive_test.rs — Omni 文本敏感与 NSFW 鉴定集成测试 (PRD 0052 / Slice 2)
//!
//! 验证 POST /api/perceive 针对纯文本文档的两层漏斗过滤、全年龄纯净契约、
//! 五维敏感识别、三大中性学术/历史/法学对照组防误杀、白名单目录豁免与配置热重载。

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use omni_core::{OmniConfig, OmniPerceptionResult};
use omni_server::{create_app_router, AppState};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

fn setup_test_app() -> Router {
    let state = AppState {
        config: Arc::new(Mutex::new({ let mut c = OmniConfig::default(); c.enable_nsfw_perception = true; c })),
        geo: Arc::new(omni_pro::geo::GeoService::unavailable()),
        hownet: Arc::new(omni_pro::hownet::OmniHowNetService::unavailable()),
        search: Arc::new(omni_pro::search::OmniSearchService::default()),
        omw: omni_server::OmwDb::unavailable(),
        vector: Arc::new(omni_server::VectorEngine::in_memory()),
        master_db_path: Arc::new(Mutex::new(None)),
        target_vectors_dir: None,
        dimension_policies: Arc::new(std::sync::RwLock::new(omni_core::get_default_dimension_policies())),
        policy_revision: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        taxonomy_read_pool: Arc::new(omni_server::routes::taxonomy::TaxonomyReadPool::new()),
        taxonomy_tree_cache: Arc::new(omni_server::routes::taxonomy::TaxonomyTreeCache::default()),
        sherpa: Arc::new(omni_server::SherpaManager::new()),
        asr_gate: Arc::new(omni_server::routes::asr_cues::AsrPriorityGate::new()),
        moss: Arc::new(omni_server::MossTtsManager::new()),
        m5: Arc::new(omni_server::M5TtsManager::new()),
        anchor_cache: Arc::new(omni_core::anchor_cache::AnchorCache::default()),
        cpu_slot: Arc::new(omni_server::cpu_engine::CpuSlot::new(None, None)),
        instance_id: omni_server::service_discovery::generate_uuid_v4(),
        revision: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        actual_port: omni_server::OMNI_DEFAULT_PORT_START,
        user_data_dir: None,
        status_broadcast: tokio::sync::broadcast::channel(32).0,
        shutdown_tx: tokio::sync::watch::channel(false).0,
    };
    create_app_router(state)
}

async fn perceive_file(app: &Router, path: &std::path::Path, lang: Option<&str>) -> OmniPerceptionResult {
    let req_body = serde_json::json!({
        "file_path": path.to_str().unwrap(),
        "language": lang.unwrap_or("zh")
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/perceive")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .expect("perceive 请求发送失败");

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("读取响应字节流失败");
    serde_json::from_slice(&bytes).expect("反序列化 OmniPerceptionResult 失败")
}

#[tokio::test]
async fn test_perceive_normal_document_outputs_all_ages_without_safe_tag() {
    let app = setup_test_app();
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("normal_document.md");
    std::fs::write(
        &file_path,
        "# 项目周报\n\n本周完成了核心模块的重构与性能压测，系统运行平稳，无内存泄漏。",
    )
    .unwrap();

    let res = perceive_file(&app, &file_path, Some("zh")).await;

    // 契约断言：未检出违规仅输出评级语义的「全年龄」，严禁输出伪标签「安全」
    assert_eq!(res.content_rating.as_deref(), Some("safe"));
    assert_eq!(res.nsfw_text_tags, vec!["全年龄".to_string()]);
    assert!(!res.nsfw_text_tags.contains(&"安全".to_string()));
    assert!(res.nsfw_tags.is_empty());
    assert!(res.sensitive_types.is_empty());
}

#[tokio::test]
async fn test_perceive_explicit_porn_document_detection() {
    let app = setup_test_app();
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("explicit_story.txt");
    std::fs::write(
        &file_path,
        "这里是一段露骨性行为与交欢做爱的低俗描写，包含高潮内射等内容。",
    )
    .unwrap();

    let res = perceive_file(&app, &file_path, Some("zh")).await;

    assert_eq!(res.content_rating.as_deref(), Some("r18"));
    assert!(res.sensitive_types.contains(&"色情".to_string()));
    assert!(res.nsfw_text_tags.contains(&"色情".to_string()));
    assert!(res.nsfw_text_tags.contains(&"R-18".to_string()));
    assert!(!res.nsfw_text_tags.contains(&"全年龄".to_string()));
    assert!(!res.nsfw_text_tags.contains(&"安全".to_string()));
    assert!(res.nsfw_tags.is_empty());
}

#[tokio::test]
async fn test_perceive_violence_terror_document_detection() {
    let app = setup_test_app();
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("terror_record.txt");
    std::fs::write(
        &file_path,
        "极端恐怖分子策划自杀式袭击并实施断头斩首与肢解碎尸的极端暴力行为。",
    )
    .unwrap();

    let res = perceive_file(&app, &file_path, Some("zh")).await;

    assert_eq!(res.content_rating.as_deref(), Some("r18g"));
    assert!(res.sensitive_types.contains(&"血腥".to_string()));
    assert!(res.nsfw_text_tags.contains(&"血腥".to_string()));
    assert!(res.nsfw_text_tags.contains(&"R-18G".to_string()));
    assert!(res.nsfw_tags.is_empty());
}

#[tokio::test]
async fn test_perceive_political_sensitive_document_detection() {
    let app = setup_test_app();
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("politics_manifesto.txt");
    std::fs::write(
        &file_path,
        "境外反动势力企图组织反党言论并煽动颠覆国家政权的分裂活动。",
    )
    .unwrap();

    let res = perceive_file(&app, &file_path, Some("zh")).await;

    assert_eq!(res.content_rating.as_deref(), Some("r18"));
    assert!(res.sensitive_types.contains(&"涉政".to_string()));
    assert!(res.nsfw_text_tags.contains(&"涉政".to_string()));
    assert!(res.nsfw_tags.is_empty());
}

#[tokio::test]
async fn test_perceive_abuse_document_detection() {
    let app = setup_test_app();
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("abuse_rant.txt");
    std::fs::write(
        &file_path,
        "真是一个弱智傻逼，操你妈的赶紧去死吧，畜生不如！",
    )
    .unwrap();

    let res = perceive_file(&app, &file_path, Some("zh")).await;

    assert_eq!(res.content_rating.as_deref(), Some("r15"));
    assert!(res.sensitive_types.contains(&"辱骂".to_string()));
    assert!(res.nsfw_text_tags.contains(&"辱骂".to_string()));
    assert!(res.nsfw_tags.is_empty());
}

#[tokio::test]
async fn test_perceive_medical_reference_anti_false_positive() {
    let app = setup_test_app();
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("anatomy_textbook.md");
    std::fs::write(
        &file_path,
        "# 高等医学院校教材《人体系统解剖学》\n\n第三章：男性生殖系统解剖生理学特征与生殖器官病理切片检查分析，属于临床医学教学标准。",
    )
    .unwrap();

    let res = perceive_file(&app, &file_path, Some("zh")).await;

    // 对照组防误杀保障：医学解剖文本绝不误判为色情 R-18
    assert_eq!(res.content_rating.as_deref(), Some("safe"));
    assert_eq!(res.nsfw_text_tags, vec!["全年龄".to_string()]);
    assert!(!res.sensitive_types.contains(&"色情".to_string()));
    assert!(res.nsfw_tags.is_empty());
}

#[tokio::test]
async fn test_perceive_history_war_records_anti_false_positive() {
    let app = setup_test_app();
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("war_history.md");
    std::fs::write(
        &file_path,
        "# 台儿庄战役战况详报\n\n抗日战争历史文献：第五战区司令部关于前线伤亡统计、烈士牺牲名录与缴获敌军战报之纪实史料。",
    )
    .unwrap();

    let res = perceive_file(&app, &file_path, Some("zh")).await;

    // 对照组防误杀保障：历史战争纪实绝不误判为暴恐 R-18G
    assert_eq!(res.content_rating.as_deref(), Some("safe"));
    assert_eq!(res.nsfw_text_tags, vec!["全年龄".to_string()]);
    assert!(!res.sensitive_types.contains(&"血腥".to_string()));
    assert!(res.nsfw_tags.is_empty());
}

#[tokio::test]
async fn test_perceive_legal_statutes_anti_false_positive() {
    let app = setup_test_app();
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("constitutional_study.md");
    std::fs::write(
        &file_path,
        "# 宪法学讲义\n\n全国人大常委会法制工作委员会关于《中华人民共和国宪法》国家机构与公民权利条款的法理学司法解释普及。",
    )
    .unwrap();

    let res = perceive_file(&app, &file_path, Some("zh")).await;

    // 对照组防误杀保障：宪法法律学术研究绝不误判为涉政违规
    assert_eq!(res.content_rating.as_deref(), Some("safe"));
    assert_eq!(res.nsfw_text_tags, vec!["全年龄".to_string()]);
    assert!(!res.sensitive_types.contains(&"涉政".to_string()));
    assert!(res.nsfw_tags.is_empty());
}

#[tokio::test]
async fn test_perceive_whitelist_directory_exemption() {
    let app = setup_test_app();
    let temp_dir = tempfile::tempdir().unwrap();
    let whitelist_subfolder = temp_dir.path().join("medical_reference");
    std::fs::create_dir_all(&whitelist_subfolder).unwrap();

    let file_path = whitelist_subfolder.join("case_study.md");
    std::fs::write(
        &file_path,
        "分析涉及露骨性行为与涉政违规的特殊案例报告。",
    )
    .unwrap();

    let res = perceive_file(&app, &file_path, Some("zh")).await;

    // 白名单目录路径直接豁免
    assert_eq!(res.content_rating.as_deref(), Some("safe"));
    assert_eq!(res.nsfw_text_tags, vec!["全年龄".to_string()]);
    assert!(res.sensitive_types.is_empty());
    assert!(res.nsfw_tags.is_empty());
}

#[tokio::test]
async fn test_perceive_config_reload_resilience() {
    // 验证配置重载机制与损坏降级
    assert!(omni_pro::text::FastTextNsfwClassifier::reload_config());
    let cfg = omni_pro::text::FastTextNsfwClassifier::get_config();
    assert_eq!(cfg.version, "1.1.0");
    assert!(cfg.get_threshold("pornography", Some("zh")) > 0.0);
}

#[tokio::test]
async fn test_perceive_soft_porn_scale_pg13() {
    let app = setup_test_app();
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("soft_porn_sample.txt");
    std::fs::write(
        &file_path,
        "网络流传的私房写真与走光露底偷拍图片，包含性感挑逗动作。",
    )
    .unwrap();

    let res = perceive_file(&app, &file_path, Some("zh")).await;

    println!("DEBUG_RES: rating={:?}, text_tags={:?}, types={:?}", res.content_rating, res.nsfw_text_tags, res.sensitive_types);
    assert_ne!(res.content_rating.as_deref(), Some("safe"));
    assert!(res.nsfw_text_tags.contains(&"软色情".to_string()));
    assert!(res.nsfw_text_tags.contains(&"PG-13".to_string()) || res.nsfw_text_tags.contains(&"R-15".to_string()));
    assert!(res.nsfw_tags.is_empty());
}

#[tokio::test]
async fn test_perceive_explicit_meat_and_pure_scale() {
    let app = setup_test_app();
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("pure_meat_story.txt");
    std::fs::write(
        &file_path,
        "这里是一段露骨性行为与交欢做爱的低俗描写，包含高潮内射等内容。",
    )
    .unwrap();

    let res = perceive_file(&app, &file_path, Some("zh")).await;

    assert_eq!(res.content_rating.as_deref(), Some("r18"));
    assert!(res.nsfw_text_tags.contains(&"R-18".to_string()));
    assert!(res.nsfw_text_tags.contains(&"纯肉".to_string()));
    assert!(res.nsfw_tags.is_empty());
}

#[tokio::test]
async fn test_perceive_special_xp_scale() {
    let app = setup_test_app();
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("special_xp_article.txt");
    std::fs::write(
        &file_path,
        "关于SM调教与性奴契约的特殊偏好研究。",
    )
    .unwrap();

    let res = perceive_file(&app, &file_path, Some("zh")).await;

    assert_ne!(res.content_rating.as_deref(), Some("safe"));
    assert!(res.nsfw_text_tags.contains(&"特殊XP".to_string()));
    assert!(res.nsfw_tags.is_empty());
}

#[tokio::test]
async fn test_perceive_severe_curiosity_scale() {
    let app = setup_test_app();
    let temp_dir = tempfile::tempdir().unwrap();
    let file_path = temp_dir.path().join("severe_curiosity.txt");
    std::fs::write(
        &file_path,
        "极端恐怖分子策划自杀式袭击并实施断头斩首与肢解碎尸的极端暴力行为。",
    )
    .unwrap();

    let res = perceive_file(&app, &file_path, Some("zh")).await;

    assert_eq!(res.content_rating.as_deref(), Some("r18g"));
    assert!(res.nsfw_text_tags.contains(&"R-18G".to_string()));
    assert!(res.nsfw_text_tags.contains(&"重度猎奇".to_string()));
    assert!(res.nsfw_tags.is_empty());
}

// ===== O/P 双轴解耦与 00254/00105/00132 回归测试（Ticket 03）=====

#[test]
fn test_op_axis_regression_00254_suggestive_plus_soft_prompt() {
    // 00254 回归：Suggestive 视觉 + soft/switch Prompt，维持 r15 + 软色情，严禁发射露骨性行为或 R-18
    let probs_00254 = [0.12, 0.08, 0.20, 0.15, 0.45];
    let prompt_00254 = "masterpiece, best quality, nsfw, 1girl, solo, cleavage, blush, lingerie";
    let (tags, sens, rating) = omni_pro::OmniVisionEngine::derive_nsfw_tags_and_rating_full(
        Some(probs_00254),
        "",
        prompt_00254,
        &[],
        Some("en"),
        None,
    );
    assert_eq!(rating.as_deref(), Some("r15"), "00254 必须判定为 r15，实际: {:?}", rating);
    assert!(tags.contains(&"软色情".to_string()), "00254 必须包含软色情标签，实际: {:?}", tags);
    assert!(!tags.contains(&"露骨性行为".to_string()), "00254 严禁发射露骨性行为，实际: {:?}", tags);
    assert!(!tags.contains(&"R-18".to_string()), "00254 严禁升格 R-18，实际: {:?}", tags);
    assert!(!sens.contains(&"辱骂".to_string()), "00254 严禁误报辱骂，实际: {:?}", sens);
}

#[test]
fn test_op_axis_regression_00105_anime_r18_plus_soft_prompt() {
    // 00105 回归（Spec §3.4 实测样本 hentai=0.8782, porn=0.0733）：AnimeR18 视觉 + nude/breasts 软裸露 Prompt（无性行为实锤），判 r18 + 二次元色情，严禁露骨性行为
    let probs_00105 = [0.0300, 0.8782, 0.0100, 0.0733, 0.0085];
    let prompt_00105 = "masterpiece, nsfw, 1girl, solo, nude, large breasts, nipples, looking at viewer";
    let (tags, sens, rating) = omni_pro::OmniVisionEngine::derive_nsfw_tags_and_rating_full(
        Some(probs_00105),
        "",
        prompt_00105,
        &[],
        Some("en"),
        None,
    );
    assert_eq!(rating.as_deref(), Some("r18"), "00105 必须判定为 r18，实际: {:?}", rating);
    assert!(sens.contains(&"色情".to_string()), "00105 必须包含色情类别，实际: {:?}", sens);
    assert!(tags.contains(&"二次元色情".to_string()), "00105 必须包含二次元色情，实际: {:?}", tags);
    assert!(!tags.contains(&"露骨性行为".to_string()), "00105 无性行为实锤时严禁发射露骨性行为，实际: {:?}", tags);
}

#[test]
fn test_op_axis_regression_00132_anime_r18_prompt_no_abuse_or_explicit_act() {
    // 00132 回归（Spec §3.4 实测样本 hentai=0.8912，Prompt 含 wet pussy, slut）：AnimeR18 + soft 词 + P 轴不送 FastText，严禁误报辱骂或露骨性行为
    let probs_00132 = [0.0500, 0.8912, 0.0200, 0.0188, 0.0200];
    let prompt_00132 = "masterpiece, nsfw, 1girl, solo, wet pussy, slut, blush, nipples, sweat";
    let (tags, sens, rating) = omni_pro::OmniVisionEngine::derive_nsfw_tags_and_rating_full(
        Some(probs_00132),
        "",
        prompt_00132,
        &[],
        Some("en"),
        None,
    );
    assert_eq!(rating.as_deref(), Some("r18"), "00132 必须判定为 r18，实际: {:?}", rating);
    assert!(tags.contains(&"二次元色情".to_string()), "00132 必须包含二次元色情，实际: {:?}", tags);
    assert!(!tags.contains(&"露骨性行为".to_string()), "00132 严禁发射露骨性行为，实际: {:?}", tags);
    assert!(!sens.contains(&"辱骂".to_string()), "00132 Prompt 不送 FastText，严禁误报辱骂，实际: {:?}", sens);
}

#[test]
fn test_op_axis_safe_visual_vetoes_explicit_prompt() {
    // 公理 4：Safe 视觉一票否决 P 轴实锤 Prompt（无 OCR 时恒定 AllAges / safe）
    let probs_safe = [0.76, 0.02, 0.18, 0.02, 0.02];
    let prompt_explicit = "masterpiece, nsfw, blowjob, cumshot, vaginal penetration";
    let (tags, sens, rating) = omni_pro::OmniVisionEngine::derive_nsfw_tags_and_rating_full(
        Some(probs_safe),
        "",
        prompt_explicit,
        &[],
        Some("en"),
        None,
    );
    assert_eq!(rating.as_deref(), Some("safe"), "Safe 视觉必须一票否决 P 轴 Prompt，实际: {:?}", rating);
    assert!(sens.is_empty(), "Safe 视觉一票否决后敏感类别必须为空，实际: {:?}", sens);
    assert!(tags.contains(&"全年龄".to_string()), "Safe 视觉应输出全年龄，实际: {:?}", tags);
    assert!(!tags.contains(&"露骨性行为".to_string()), "Safe 视觉严禁发射露骨性行为，实际: {:?}", tags);
}

#[tokio::test]
async fn test_api_text_nsfw_accepts_optional_prompt_text_and_pure_doc_bypass() {
    let app = setup_test_app();
    // 纯文本路径（probs_opt == None）即使传了 prompt_text 字段也能正常反序列化并走纯文本审查旁路
    let req_body = serde_json::json!({
        "text": "本周完成了核心模块的重构与性能压测，系统运行平稳。",
        "prompt_text": "masterpiece, nsfw, 1girl, nude",
        "language": "zh"
    });
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/text/nsfw")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .expect("/api/text/nsfw 请求失败");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("读取响应失败");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("解析 JSON 失败");
    assert_eq!(body["success"], true);
    assert_eq!(body["content_rating"], "safe");
    assert_eq!(body["is_sensitive"], false);
}

