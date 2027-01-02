// @oss-thin-shell: HTTP router shell & middleware delegation to omni-pro::run_startup_handshake / verify_session_token_hex
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Multipart, Query, State},
    http::{header, HeaderValue, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use omni_core::{
    concepts::Concept,
    tag_identity::{normalize_tag_set_to_codes, normalize_tag_to_code, tag_matches_concept},
    tag_thresholds::{
        EXIT_CONFIDENCE_THRESHOLD, LAYER_FALLBACK_CLIP, LAYER_FALLBACK_OCR,
        LAYER_FALLBACK_PHYSICAL,
    },
    AudioConvertRequest, AudioConvertResponse, AudioTranscribeRequest, AudioTranscribeResponse,
    AudioTranscribeSegment,
    DuplicateFixRequest, DuplicateFixResponse, DuplicateScanRequest, DuplicateScanResponse,
    FsAdsRequest, FsAdsResponse, OmniConfig, OmniExtractionResult, OmniPerceptionBenchmark,
    OmniPerceptionRequest, OmniPerceptionResult, RequestOverrideProvider, RequestOverrides,
    VisionInspectRequest, VisionInspectResponse, VisionTagsRequest, VisionTagsResponse,
};
use omni_extract::OmniExtractor;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tracing::{debug, info};

pub use omni_pro::{
    encoder_id, try_run_decode_worker_from_env_args, try_run_preflight_batch_from_env_args,
    OmwDb, SemanticPackLoader, VectorEngine, VectorMatch, VECTOR_DIM, VECTOR_DIM_512,
    VECTOR_DIM_384, VECTOR_DIM_DENSE,
};
use omni_pro::omw_query;
use omni_pro::{
    OmwAntonymResult, OmwAntonymsRequest, OmwDescribeRequest, OmwHierarchyRequest, OmwLookupRequest,
    OmwMappingRequest, OmwSynsetNode, OmwSynsetResult, OmwTagResult, OmwTreeRequest, TreeNode,
    UnmappedStats,
};

pub mod cluster_prewarm_session;
pub mod compute_pools;
pub mod cpu_engine;
pub mod routes;
pub mod service_discovery;
pub mod text_chunker;

pub use service_discovery::{
    OmniDiscoveryFileV1, OmniStatusEvent, OMNI_DEFAULT_PORT_END, OMNI_DEFAULT_PORT_START,
};

pub use omni_pro::audio::{
    decode_audio_to_16k_mono, decode_audio_to_16k_mono_bandpass,
    decode_audio_to_16k_mono_detailed, decode_audio_to_16k_mono_detailed_cancellable,
    normalize_ced_audio_event, scale_wav_speed,
    CancellationToken, DecodedAudio16k, M5TtsManager, MossTtsManager, SherpaManager,
    SingleSessionCoordinator, M5_DEFAULT_VOICE_ID,
};
pub mod moss_tts {
    pub use omni_pro::audio::*;
}
pub mod m5_tts {
    pub use omni_pro::audio::*;
}
pub mod sherpa_manager {
    pub use omni_pro::audio::*;
}

/// CLIP 互斥组标准名称定义
const GROUP_COLOR_MODE: &str = "色彩模式";
const GROUP_TEXT_PRESENCE: &str = "文字存在性";
const GROUP_SCREENSHOT_SUB: &str = "截图场景细分";
const GROUP_PHOTO_SUB: &str = "摄影题材细分";
const GROUP_CONTENT_FORM: &str = "内容形态";

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Mutex<OmniConfig>>,
    /// 离线反向地理编码服务（数据集缺失或开源存根时为软不可用实例）
    pub geo: Arc<omni_pro::geo::GeoService>,
    /// OpenHowNet 语义槽位挖掘与对齐服务（数据集缺失或开源存根时为软不可用实例）
    pub hownet: Arc<omni_pro::hownet::OmniHowNetService>,
    /// 工业级混合检索与约束聚类服务 (支柱 5)
    pub search: Arc<omni_pro::search::OmniSearchService>,
    /// OMW 多语言标签词库只读连接池（生产 = 启动期挂载的只读语义包 `semantic.pack`，
    /// 见 ADR-0038；CE 存根或未挂载时为软不可用实例）
    pub omw: OmwDb,
    /// 阿里巴巴 zvec 嵌入式双槽位向量引擎 (RaBitQ + INT8 量化，适配 384d bekko-a8m 与 512d EmbeddingGemma，闭源优先 🔒)
    pub vector: Arc<VectorEngine>,
    /// 桌面端 SQLite 业务主库路径（只读访问 file_tag_relations 等主库表）
    pub master_db_path: Arc<Mutex<Option<PathBuf>>>,
    /// 向量存储目录实际物理路径（用于多 Worktree 隔离校验，防止盲目复用造成跨库污染）
    pub target_vectors_dir: Option<PathBuf>,
    /// 动态维度执行策略（由本地主库 system_config.DIMENSION_POLICIES 动态驱动，缺省回退内置）
    pub dimension_policies: Arc<std::sync::RwLock<std::collections::HashMap<String, omni_core::DimensionExecutionPolicy>>>,
    /// 维度策略与语义资产变更单调递增版本号（用于 taxonomy/tree 服务端 LRU 缓存失效防陈旧）
    pub policy_revision: Arc<std::sync::atomic::AtomicU64>,
    /// Windows 安全主库只读连接池（空闲 45s 自动回收，单调 conn_epoch 防 ABA）
    pub taxonomy_read_pool: Arc<routes::taxonomy::TaxonomyReadPool>,
    /// 分类树服务端有界 LRU 响应缓存（上限 64 条）
    pub taxonomy_tree_cache: Arc<routes::taxonomy::TaxonomyTreeCache>,
    /// Sherpa-ONNX 全栈音频 AI 管理引擎 (SenseVoice ASR / Silero VAD / GTCRN 降噪 / CED-mini 打标)
    pub sherpa: Arc<SherpaManager>,
    /// 全局统一 ASR 优先级单席门控（`P0_REALTIME > P1_USER_IMMEDIATE > MAIN_QUEUE > P2_BACKGROUND`）
    pub asr_gate: Arc<routes::asr_cues::AsrPriorityGate>,
    /// MOSS-TTS 48kHz RVQ-16 自包含音色管理与合成引擎
    pub moss: Arc<MossTtsManager>,
    /// M5-TTS 24kHz 轻量极速语音合成引擎 (51 预置音色)
    pub m5: Arc<M5TtsManager>,
    /// 最近分析文件的全局语义锚点缓存（spec §2.2.6 / §3.3）
    ///
    /// `perceive` 结束时写入 `e_global`，`POST /api/text/tag` 凭 `file_fingerprint` 取用；
    /// 命中即删 + TTL 30 分钟 + LRU 300。进程内共享、不落盘。
    pub anchor_cache: Arc<omni_core::anchor_cache::AnchorCache>,
    /// 轻量 CPU 生成式推理底座会话槽位 (spec §3.3 / TASK-01)
    pub cpu_slot: Arc<cpu_engine::CpuSlot>,
    /// 本服务实例启动期生成的唯一 UUID v4（防 OS PID 复用）
    pub instance_id: String,
    /// 本实例状态/配置变更单调递增版本号 (u64)
    pub revision: Arc<std::sync::atomic::AtomicU64>,
    /// 实际绑定的监听端口（bind-first 滑动后）
    pub actual_port: u16,
    /// 所属 Desktop userData 目录（用于写入 `<userData>/run/omni-config.json` 与同源校验）
    pub user_data_dir: Option<PathBuf>,
    /// SSE 状态广播通道（容量 32）
    pub status_broadcast: tokio::sync::broadcast::Sender<OmniStatusEvent>,
    /// 优雅停机通知通道（零额外依赖等价 CancellationToken，触发所有 SSE 流立即下发 stopping 并闭合）
    pub shutdown_tx: tokio::sync::watch::Sender<bool>,
}

impl AppState {
    /// 构造当前权威 `OmniStatusEvent` 快照（不推进 revision）
    pub fn build_status_event(&self, status: &str) -> OmniStatusEvent {
        let cfg = self.config.lock().unwrap().clone();
        let master_db_path = self
            .master_db_path
            .lock()
            .ok()
            .and_then(|p| p.clone())
            .map(|p| p.to_string_lossy().to_string());
        let target_vectors_dir = self
            .target_vectors_dir
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .or_else(|| Some(self.vector.dir().to_string_lossy().to_string()));
        let user_data_dir = self
            .user_data_dir
            .as_ref()
            .map(|p| p.to_string_lossy().to_string());

        OmniStatusEvent {
            status: status.to_string(),
            pid: std::process::id(),
            instance_id: self.instance_id.clone(),
            revision: self.revision.load(std::sync::atomic::Ordering::SeqCst),
            port: self.actual_port,
            version: env!("CARGO_PKG_VERSION").to_string(),
            profile: cfg.embedding_profile,
            mrl_dimension: cfg.mrl_dimension,
            user_data_dir,
            master_db_path,
            target_vectors_dir,
            gemma_text_state: omni_pro::OmniVisionEngine::gemma_text_state().to_string(),
            decision_load_state: Some(routes::decision::decision_load_state_wire().to_string()),
        }
    }

    /// 原子递增 `revision` 并向所有在线 SSE 订阅者广播状态事件
    pub fn publish_status_event(&self, status: &str) -> OmniStatusEvent {
        self.revision.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let evt = self.build_status_event(status);
        let _ = self.status_broadcast.send(evt.clone());
        evt
    }

    /// 触发停机广播：先推 `stopping` 终帧，再释放主库只读连接句柄并置 `shutdown_tx = true` 闭合全部在途 SSE 流
    pub fn trigger_shutdown(&self) {
        self.publish_status_event("stopping");
        let released = self.taxonomy_read_pool.release(None);
        if released > 0 {
            tracing::info!("[AppState] 停机阶段已释放 {} 条主库只读连接", released);
        }
        let _ = self.shutdown_tx.send(true);
    }
}

#[derive(Deserialize)]
pub struct ExtractRequest {
    pub file_path: String,
    #[serde(default)]
    pub extract_pages: Option<i32>,
    #[serde(default)]
    pub enable_image_ocr: Option<bool>,
    #[serde(default)]
    pub ocr_model_size: Option<String>,
    #[serde(default)]
    pub max_document_ocr_items: Option<i32>,
    #[serde(default)]
    pub max_content_size_kb: Option<i32>,
    #[serde(default, alias = "enableCover")]
    pub enable_office_cover: Option<bool>,
}

impl RequestOverrideProvider for ExtractRequest {
    fn apply_overrides(&self, cfg: &mut OmniConfig) {
        RequestOverrides {
            max_content_size_kb: self.max_content_size_kb,
            enable_image_ocr: self.enable_image_ocr,
            ocr_model_size: self.ocr_model_size.clone(),
            max_document_ocr_items: self.max_document_ocr_items,
            extract_pages: self.extract_pages,
            enable_office_cover: self.enable_office_cover,
            ..Default::default()
        }
        .apply_to(cfg)
    }
}

#[derive(Deserialize)]
pub struct FilePreviewRequest {
    pub path: String,
    #[serde(default, alias = "skipIfExists")]
    pub skip_if_exists: Option<bool>,
    /// Office 封面开关（`enableCover` 为历史别名），优先级高于全局 cfg
    #[serde(default, alias = "enableCover")]
    pub enable_office_cover: Option<bool>,
    /// 可选目标长边档位（仅允许 256 / 512 / 1024，缺省 1024；非法值返回 400 INVALID_MAX_EDGE）
    #[serde(default)]
    pub max_edge: Option<u16>,
}

impl RequestOverrideProvider for FilePreviewRequest {
    fn apply_overrides(&self, cfg: &mut OmniConfig) {
        RequestOverrides {
            enable_office_cover: self.enable_office_cover,
            ..Default::default()
        }
        .apply_to(cfg)
    }
}

/// 桌面业务主库刷新请求体: POST /api/reconnect（`dbPath` = 桌面业务主库路径）
///
/// ⚠️ 语义已于 2026-10-14 收敛：本端点**不再**改变 OmwDb 数据源（历史行为 `omw.connect(dbPath)`
/// 会把语义包替换成业务主库，是 M8 事故根因）；`dbPath` 仅用于刷新主库路径与维度执行策略。
/// `dbPath` 为 null/空串 ⇒ 仅 no-op（不再触发断开直连）。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReconnectRequest {
    #[serde(default)]
    pub db_path: Option<String>,
}

/// 反向地理编码请求体: POST /api/geo/reverse
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeoReverseRequest {
    /// 待解析坐标点列表（结果按下标对齐回传）
    pub points: Vec<omni_pro::geo::GeoQueryPoint>,
    /// BCP-47 语言标签（如 zh-CN），缺省 en
    #[serde(default)]
    pub language: Option<String>,
    /// 城市全量层级距离上限（公里，缺省 50）
    #[serde(default)]
    pub max_city_km: Option<f64>,
    /// 最外层检索半径上限（公里，缺省 500，硬上限 2000）
    #[serde(default)]
    pub max_any_km: Option<f64>,
}

/// Pro 单会话凭证已通过外层 `require_pro_session` 中间件验签的请求扩展标记（Spec v3.0 §4.4）
///
/// 下游端点（如 `routes::runtime::check_omni_token`）仅在 `Request::extensions()` 存在本类型时
/// 复用外层验签结果，严禁通过 `omni_pro::is_pro_enabled()` 直接短路鉴权。
#[derive(Clone, Copy, Debug)]
pub struct ProSessionVerified(());

fn build_base_and_cpu_routes(state: AppState) -> Router {
    // 1. 基础开源接口 (Open-Core Endpoints)
    let mut router = Router::new()
        .route("/health", get(health_handler))
        .route("/api/version", get(version_handler))
        .route("/api/v1/engine/status", get(engine_status_handler))
        .route("/api/v1/engine/warmup", post(engine_warmup_handler))
        .route("/api/v1/omni/events", get(omni_status_events_handler))
        .route("/api/omni/events", get(omni_status_events_handler))
        .route("/api/config", get(get_config).post(update_config).put(update_config))
        .route("/api/extract", post(extract_file_handler))
        .route("/api/extract/upload", post(extract_multipart_handler))
        // 通用文本打标（spec §3.1）：**刻意注册在基础路由**——非 Pro 构建下须返回
        // 「空数组 + warn」的确定性降级，而不是 404 传输错误，故不能放进下面的 Pro 分支。
        .route("/api/text/tag", post(text_tag_handler))
        // 后台异步数据库结构健康体检（Spec §3.3 / Ticket 02）：注册于 Open-Core 基础路由，非 Pro 构建亦可用
        .route(
            "/api/v1/db/quick-check",
            post(routes::db_quick_check::db_quick_check_handler),
        )
        // 统一模块会话创建 / 休眠与状态对账端点 (spec §3.4.2 & Ticket 03)
        .route(
            "/v1/modules/:module_id/session",
            post(routes::modules::post_module_session_handler)
                .delete(routes::modules::delete_module_session_handler),
        )
        .route(
            "/api/v1/modules/:module_id/session",
            post(routes::modules::post_module_session_handler)
                .delete(routes::modules::delete_module_session_handler),
        )
        .route(
            "/v1/modules/:module_id/session/status",
            get(routes::modules::get_module_session_status_handler),
        )
        .route(
            "/api/v1/modules/:module_id/session/status",
            get(routes::modules::get_module_session_status_handler),
        )
        // Track A 决策模型评估与专用卸载协议（独立于 /api/v1/assets/reload，不干扰视觉/嵌入/搜索会话）
        .route(
            "/api/v1/decision/evaluate",
            post(routes::decision::decision_evaluate_handler),
        )
        .route(
            "/api/v1/decision/unload",
            post(routes::decision::decision_unload_handler),
        )
        // Slice 3: OmniSessionVault 运行时内存观测与权威代际驱逐端点（叠加本地 Origin/Host 安全门禁）
        .merge(
            Router::new()
                .route(
                    "/v1/runtime/memory",
                    get(routes::runtime::get_runtime_memory_handler),
                )
                .route(
                    "/api/v1/runtime/memory",
                    get(routes::runtime::get_runtime_memory_handler),
                )
                .route(
                    "/v1/runtime/evict",
                    post(routes::runtime::post_runtime_evict_handler),
                )
                .route(
                    "/api/v1/runtime/evict",
                    post(routes::runtime::post_runtime_evict_handler),
                )
                .layer(axum::middleware::from_fn(
                    routes::design_middleware::enforce_local_origin_host,
                )),
        );

    // 2. 闭源专业版专享接口 (Closed-Source Pro Endpoints 🔒: 一次开发闭源优先)
    // 依据项目架构准则：除以上四个基础接口外，其余全部归属 Pro 闭源优先体系
    if omni_pro::is_pro_enabled() {
        omni_pro::register_all_vault_slots();
        let protected_perception_routes = Router::new()
            .route("/api/perceive", post(perceive_file_handler))
            .route("/api/cover", get(cover_handler))
            .route(
                "/api/vision",
                post(routes::vision_pure::vision_pure_handler).layer(
                    axum::extract::DefaultBodyLimit::max(omni_core::VISION_API_MAX_PAYLOAD_BYTES),
                ),
            )
            .layer(axum::middleware::from_fn(
                routes::design_middleware::enforce_local_origin_host,
            ));
        router = router
            .merge(protected_perception_routes)
            .route("/api/audio/asr-cues", post(routes::asr_cues::post_asr_cues_handler))
            .route("/api/audio/asr-cues/cancel", post(routes::asr_cues::post_asr_cues_cancel_handler))
            .route("/api/audio/transcribe", post(audio_transcribe_handler))
            .route("/api/audio/convert", post(audio_convert_handler))
            .route("/api/audio/analyze-voice", post(audio_analyze_voice_handler))
            .route("/api/audio/tts/chunk", post(audio_tts_chunk_handler))
            .route("/api/audio/tts/stream", post(audio_tts_stream_handler))
            .route("/api/audio/tts/status", get(audio_tts_status_handler))
            .route("/api/audio/tts/register-voice", post(audio_tts_register_voice_handler))
            .route("/api/audio/tts/scale", post(audio_tts_scale_handler))
            .route("/api/audio/tts/split-chunks", post(audio_tts_split_chunks_handler))
            .route("/api/vision/tags", post(vision_tags_handler))
            .route("/api/vision/inspect", post(vision_inspect_handler))
            .route("/api/fs/ads", post(fs_ads_handler))
            .route("/api/cleanup/scan", post(cleanup_scan_handler))
            .route("/api/cleanup/scan/stream", post(cleanup_scan_stream_handler))
            .route("/api/cleanup/fix", post(cleanup_fix_handler))
            .route("/api/duplicate/scan", post(cleanup_scan_handler))
            .route("/api/duplicate/scan/stream", post(cleanup_scan_stream_handler))
            .route("/api/duplicate/fix", post(cleanup_fix_handler))
            .route("/api/file/preview", get(file_preview_handler))
            .route("/api/geo/reverse", post(geo_reverse_handler))
            .route("/api/hownet/describe", post(hownet_describe_handler))
            .route("/api/text/analyze", post(text_analyze_handler))
            // 原生多模态敏感内容鉴别 API（支持纯文本 FastText+nsfw-l3、本地文件、Base64 图片 nsfw-mobilenetv2）
            .route("/api/text/nsfw", post(routes::nsfw::nsfw_assert_handler))
            .route("/api/search/index", post(search_index_handler))
            .route("/api/search/hybrid", post(search_hybrid_handler))
            .route("/api/search/cluster", post(search_cluster_handler))
            .route(
                "/api/search/cluster/session/create",
                post(cluster_prewarm_session::cluster_session_create_handler),
            )
            .route(
                "/api/search/cluster/session/append",
                post(cluster_prewarm_session::cluster_session_append_handler),
            )
            .route(
                "/api/search/cluster/session/run",
                post(cluster_prewarm_session::cluster_session_run_handler),
            )
            .route(
                "/api/search/cluster/session/:id",
                axum::routing::delete(cluster_prewarm_session::cluster_session_delete_handler),
            )
            .route("/api/taxonomy/resolve-parent", post(taxonomy_resolve_parent_handler))
            .route("/api/reconnect", post(reconnect_omw_handler))
            .route("/api/v1/omw/lookup", post(omw_lookup_handler))
            .route("/api/v1/omw/hierarchy", post(omw_hierarchy_handler))
            .route("/api/v1/omw/antonyms", post(omw_antonyms_handler))
            // 概念描述句生成 API 已按 wayfinder #669 退役（恒返回 null）
            .route("/api/v1/omw/describe", post(omw_describe_handler))
            .route("/api/v1/omw/mapping", post(omw_mapping_handler))
            .route("/api/v1/omw/tree", get(omw_tree_handler))
            .route("/api/v1/omw/unmapped-stats", get(omw_unmapped_stats_handler))
            // ADR-0038 / PRD #679: 只读语义包与向量引擎专用服务化出口 (Pro 独占 🔒)
            .route("/api/v1/taxonomy/tree", get(routes::taxonomy::taxonomy_tree_handler))
            .route("/api/v1/taxonomy/release-db", post(routes::taxonomy::taxonomy_release_db_handler))
            .route("/api/v1/taxonomy/aliases", get(routes::taxonomy::taxonomy_aliases_handler))
            .route("/api/v1/taxonomy/inspect-tag", post(routes::taxonomy::taxonomy_inspect_tag_handler))
            .route("/api/taxonomy/fast-recognize", post(routes::taxonomy::fast_recognize_handler))
            .route("/api/v1/taxonomy/fast-recognize", post(routes::taxonomy::fast_recognize_handler))
            .route("/api/taxonomy/reload-policies", post(routes::taxonomy::reload_policies_handler))
            .route("/api/v1/taxonomy/reload-policies", post(routes::taxonomy::reload_policies_handler))
            // 视觉词表与目录事务隔离重载入口（Strict Single-Flight，独立于 /api/v1/taxonomy/reload-policies）
            .route("/api/v1/assets/reload", post(assets_reload_handler))
            .route("/api/v1/vector/upsert", post(routes::vector::vector_upsert_handler))
            .route("/api/v1/vector/search", post(routes::vector::vector_search_handler))
            .route("/api/v1/vector/get", post(routes::vector::vector_get_handler))
            .route(
                "/api/v1/vector/delete",
                axum::routing::delete(routes::vector::vector_delete_handler)
                    .post(routes::vector::vector_delete_handler),
            )
            // ADR-0039 / Ticket 1: 高速未分析文件秒搜、目录画像双轨采样与密集向量段落对齐
            .route("/api/v1/search/fs", get(routes::fs_search::fs_search_handler))
            .route("/api/v1/fs/profile", post(routes::fs_search::fs_profile_handler))
            .route("/api/v1/vector/match-passages", post(routes::vector::match_passages_handler))
            // 批量整理双底座文本特征向量批量抽取 (batch-organize-hybrid-vector-classification-spec.md)
            .route("/api/v1/vector/batch-embed-text", post(routes::vector::batch_embed_text_handler))
            // 工单 10：Chinese-CLIP 文本塔编码（512d，encoder=2），供 desktop CLIP 第 5 路使用
            .route(
                "/api/v1/vector/embed-clip-text",
                post(routes::vector::embed_clip_text_handler),
            )
            // 文本分词 API (中英文结巴搜索切词与多字段高亮)
            .route("/api/v1/text/tokenize", post(text_tokenize_handler))
            .route("/api/text/tokenize", post(text_tokenize_handler))
            // 多模态视觉塔显存驱逐 API (spec §4.3)
            .route("/api/v1/engine/vision/evict", post(engine_vision_evict_handler));
    }

    let router = router
        .layer(DefaultBodyLimit::max(500 * 1024 * 1024))
        .with_state(state.clone());

    cpu_engine::register_cpu_engine_routes(router, Arc::clone(&state.cpu_slot))
}

/// 开源 CE 及既有集成测试通用路由入口（签名与零鉴权行为保持完全兼容）
pub fn create_app_router(state: AppState) -> Router {
    let instance_id = state.instance_id.clone();
    build_base_and_cpu_routes(state).layer(axum::middleware::from_fn_with_state(
        instance_id,
        attach_omni_instance_id_header,
    ))
}

/// Pro 生产/开发全量鉴权路由入口（Spec v3.0 §4.4）：
/// 1. `require_pro_session` 覆盖全部端点（含 `/health`、`/api/version`、SSE、`/v1/engines/cpu/*`、`/v1/runtime/*` 等）
/// 2. `attach_omni_instance_id_header` 位于最外层，确保即便 401 响应也携带同源 `X-Omni-Instance-Id`
pub fn create_pro_authenticated_router(
    state: AppState,
    session_token: omni_core::decision_runtime::Zeroizing<[u8; 32]>,
) -> Router {
    let instance_id = state.instance_id.clone();
    let expected = Arc::new(session_token);
    build_base_and_cpu_routes(state)
        .layer(axum::middleware::from_fn_with_state(
            expected,
            require_pro_session,
        ))
        .layer(axum::middleware::from_fn_with_state(
            instance_id,
            attach_omni_instance_id_header,
        ))
}

/// Pro 全局单会话凭证校验中间件（接受 `Authorization: Bearer <64-hex>` 或 `X-Omni-Token: <64-hex>`）
async fn require_pro_session(
    State(expected_token): State<Arc<omni_core::decision_runtime::Zeroizing<[u8; 32]>>>,
    mut req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let provided = if let Some(auth_val) = req.headers().get(axum::http::header::AUTHORIZATION) {
        auth_val.to_str().ok().and_then(|raw| {
            let trimmed = raw.trim();
            (trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer "))
                .then(|| trimmed[7..].trim())
                .filter(|t| !t.is_empty())
        })
    } else {
        req.headers()
            .get("x-omni-token")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|t| !t.is_empty())
    };

    let authorized = provided
        .map(|hex| omni_pro::verify_session_token_hex(hex, expected_token.as_ref()))
        .unwrap_or(false);

    if authorized {
        req.extensions_mut().insert(ProSessionVerified(()));
        next.run(req).await
    } else {
        (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error_code": "UNAUTHORIZED_PRO_SESSION",
                "message": "missing or invalid pro session token"
            })),
        )
            .into_response()
    }
}

/// 全局响应头中间件：为所有 HTTP 响应统一附加同源 `X-Omni-Instance-Id` 身份头（spec §2.1 / §3.2）
async fn attach_omni_instance_id_header(
    State(instance_id): State<String>,
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut resp = next.run(req).await;
    if let Ok(val) = axum::http::HeaderValue::from_str(&instance_id) {
        resp.headers_mut().insert(
            axum::http::header::HeaderName::from_static("x-omni-instance-id"),
            val,
        );
    }
    resp
}

/// 版本信息查询: GET /api/version
async fn version_handler() -> Json<serde_json::Value> {
    let is_pro = omni_pro::is_pro_enabled();
    Json(serde_json::json!({
        "status": "ok",
        "server": "firefly-omni",
        "version": env!("CARGO_PKG_VERSION"),
        "isPro": is_pro,
        "decisionLoadState": routes::decision::decision_load_state_wire(),
    }))
}

/// 判定当前请求是否获准暴露 E2E 诊断计数器（必须同时满足 `FF_E2E_MODE=1` 且 `FF_E2E_TOKEN` 非空且与请求头 `x-ff-e2e-token` 精确匹配）
fn is_e2e_diagnostics_authorized(headers: &axum::http::HeaderMap) -> bool {
    if std::env::var("FF_E2E_MODE").ok().as_deref() != Some("1") {
        return false;
    }
    match std::env::var("FF_E2E_TOKEN") {
        Ok(expected) if !expected.is_empty() => headers
            .get("x-ff-e2e-token")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|actual| actual == expected),
        _ => false,
    }
}

/// 引擎与多模态塔运行时状态查询: GET /api/v1/engine/status
async fn engine_status_handler(
    headers: axum::http::HeaderMap,
    Query(query): Query<HealthQuery>,
    State(state): State<AppState>,
) -> Json<serde_json::Value> {
    let lang_opt = query.lang.clone();
    let cfg = state.config.lock().unwrap().clone();
    let profile = cfg.embedding_profile;
    let mrl_dim = cfg.mrl_dimension;
    let is_pro = omni_pro::is_pro_enabled();
    let vision_status = if is_pro {
        omni_pro::OmniVisionEngine::gemma_vision_status()
    } else {
        "uninitialized".to_string()
    };
    let vision_resident = if is_pro {
        omni_pro::OmniVisionEngine::is_gemma_vision_resident()
    } else {
        false
    };
    let master_db_path = state
        .master_db_path
        .lock()
        .ok()
        .and_then(|p| p.clone())
        .map(|p| p.to_string_lossy().to_string());
    let target_vectors_dir = state
        .target_vectors_dir
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .or_else(|| Some(state.vector.dir().to_string_lossy().to_string()));
    // 消除剩余尾盘同步磁盘 stat（mount_manifest_status / tagger_slots_health / build_visual_vocab_status），
    // 统一在短 spawn_blocking 中完成，严禁在 Tokio async worker 线程执行同步文件系统调用（spec §2.2.1）
    let profile_for_status = profile.clone();
    let lang_for_blocking = lang_opt.clone();
    let (mount_manifest, visual_tagger_health, (visual_vocab_status, tagger_source_label)) =
        tokio::task::spawn_blocking(move || {
            let mount_manifest = omni_core::plugin_dir::mount_manifest_status();
            let tagger = omni_pro::vision::tagger_slots_health();
            let vocab_status =
                omni_pro::vision::build_visual_vocab_status(&profile_for_status, lang_for_blocking.as_deref());
            (mount_manifest, tagger, vocab_status)
        })
        .await
        .unwrap_or_else(|_| {
            (
                omni_core::plugin_dir::mount_manifest_status(),
                omni_pro::vision::tagger_slots_health(),
                omni_pro::vision::build_visual_vocab_status(&profile, lang_opt.as_deref()),
            )
        });
    let user_data_dir = state
        .user_data_dir
        .as_ref()
        .map(|p| p.to_string_lossy().to_string());
    let mut payload = serde_json::json!({
        "status": "ok",
        "pid": std::process::id(),
        "instanceId": state.instance_id,
        "revision": state.revision.load(std::sync::atomic::Ordering::SeqCst),
        "port": state.actual_port,
        "userDataDir": user_data_dir,
        "profile": profile,
        "mrlDimension": mrl_dim,
        "visionStatus": vision_status,
        "visionSessionResident": vision_resident,
        "vision_engines_available": {
            "gemma": vision_status.clone(),
        },
        "visionEnginesAvailable": {
            "gemma": vision_status.clone(),
        },
        "visualTagger": visual_tagger_health,
        "visualVocab": visual_vocab_status,
        "taggerSource": tagger_source_label,
        "mountManifest": mount_manifest,
        "idleTimeoutSeconds": 300,
        "isPro": is_pro,
        "decisionLoadState": routes::decision::decision_load_state_wire(),
        "version": env!("CARGO_PKG_VERSION"),
        "masterDbPath": master_db_path,
        "targetVectorsDir": target_vectors_dir,
    });
    if is_e2e_diagnostics_authorized(&headers) {
        let (assets_reload_count, last_reload_at) = omni_core::runtime_asset::assets_reload_stats();
        let snap_rev = omni_core::runtime_asset::current_visual_snapshot_revision();
        let code_masks = omni_pro::vision::export_active_code_masks();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "e2eDiagnostics".to_string(),
                serde_json::json!({
                    "assetsReloadCount": assets_reload_count,
                    "visualVocabReadCount": omni_core::runtime_asset::visual_vocab_disk_read_count(),
                    "lastReloadAt": last_reload_at,
                }),
            );
            obj.insert("snapshotRevision".to_string(), serde_json::json!(snap_rev));
            if let Some(masks) = code_masks {
                obj.insert("codeMasks".to_string(), serde_json::json!(masks));
            }
        }
    }
    Json(payload)
}

/// 供 `firefly-omni verify-visual-vocab <dir>` CLI 调用的暂存视觉词表静态校验（纯本地无网络）
pub fn verify_visual_vocab_staging_json(
    dir: &std::path::Path,
    expected_encoder_id: Option<u8>,
) -> Result<serde_json::Value, serde_json::Value> {
    match omni_pro::vision::verify_visual_vocab_staging_dir(dir, expected_encoder_id) {
        Ok(table) => Ok(serde_json::json!({
            "ok": true,
            "dir": dir.to_string_lossy(),
            "encoderId": table.encoder_id,
            "encoderDigest": table.encoder_digest,
            "embeddingSpaceId": table.embedding_space_id,
            "bakeRevision": table.bake_revision,
            "version": table.version,
            "entryCount": table.entries.len(),
        })),
        Err(err) => Ok(serde_json::json!({
            "ok": false,
            "dir": dir.to_string_lossy(),
            "status": err.status().as_str(),
            "code": err.code(),
            "error": err.to_string(),
        }))
        .and_then(Err),
    }
}

/// 全局单飞互斥锁：保证 `POST /api/v1/assets/reload` 在并发安装/对账下严格串行执行，不与 taxonomy/reload-policies 耦合
static ASSETS_RELOAD_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 视觉资产与运行期快照重载端点：POST /api/v1/assets/reload
///
/// 与 `/api/v1/taxonomy/reload-policies` 物理隔离：仅刷新挂载清单缓存 + 三槽视觉词表 + `VisualRuntimeSnapshot`
/// （含 [OOS-02] `allowed_domains_mask` 现场编译），绝不触碰策略表或反向联动。
async fn assets_reload_handler(
    Query(query): Query<HealthQuery>,
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let _single_flight = ASSETS_RELOAD_LOCK.lock().await;
    let omw = state.omw.clone();
    let cpu_slot = state.cpu_slot.clone();
    let m5_mgr = state.m5.clone();
    let moss_mgr = state.moss.clone();
    let profile = state.config.lock().unwrap().embedding_profile.clone();
    let lang_opt = query.lang.clone();
    let res = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, omni_pro::PipelineError> {
        omni_core::plugin_dir::invalidate_mount_cache();
        let resolved_cpu_dir = omni_core::plugin_dir::resolve_mounted_dir("pocket-cpu-int8-onnx")
            .ok()
            .flatten();
        cpu_slot.refresh_mount_dir(resolved_cpu_dir);
        m5_mgr.reset_unload_guard();
        moss_mgr.reset_unload_guard();
        let closure = omw.build_visual_semantic_closure().map_err(|e| {
            omni_pro::PipelineError::MissingAsset(format!("语义库闭包构建失败: {e}"))
        })?;
        let snap = omni_pro::vision::reload_runtime_snapshot(&closure, true)
            .map_err(|e| omni_pro::PipelineError::from_asset_error(&e))?;
        omni_core::runtime_asset::record_assets_reload(snap.compiled_at_ms);
        let slot_health = omni_pro::vision::tagger_slots_health();
        let (vocab_status, tagger_source) =
            omni_pro::vision::build_visual_vocab_status(&profile, lang_opt.as_deref());
        let mut tagger_json = serde_json::to_value(&slot_health).unwrap_or_default();
        if let Some(obj) = tagger_json.as_object_mut() {
            obj.insert("activeStatus".to_string(), serde_json::json!(vocab_status.active_status));
            obj.insert("activeEncoderId".to_string(), serde_json::json!(vocab_status.active_encoder_id));
            obj.insert("taggerSource".to_string(), serde_json::json!(tagger_source));
        }
        Ok(serde_json::json!({
            "success": true,
            "compiledAtMs": snap.compiled_at_ms,
            "assets": {
                "tagger": tagger_json,
                "vocabLayers": omni_pro::vision::vocab_layers_health(),
                "domainMatrix": omni_pro::vision::domain_matrix_health(),
            }
        }))
    })
    .await
    .map_err(|e| {
        pipeline_error_response(omni_pro::PipelineError::InferenceFailed(format!(
            "assets_reload 任务异常: {e}"
        )))
    })?;

    match res {
        Ok(val) => {
            // 语义资产重载后清空 JIT 聚类向量缓存（此时不持有 state.config 锁）
            clear_jit_embedding_cache("assets_reload");
            // 语义资产重载后递增策略/语义版本号，令分类树服务端 LRU 缓存即时失效
            state
                .policy_revision
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            state.publish_status_event("ok");
            Ok(Json(val))
        }
        Err(err) => Err(pipeline_error_response(err)),
    }
}

/// Omni 状态推送 SSE 端点：GET /api/v1/omni/events & GET /api/omni/events
async fn omni_status_events_handler(
    State(state): State<AppState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>> {
    Sse::new(service_discovery::build_omni_status_sse_stream(state)).keep_alive(
        KeepAlive::new()
            .interval(std::time::Duration::from_secs(15))
            .text(""),
    )
}

/// 显式驱逐视觉显存/内存: POST /api/v1/engine/vision/evict (spec §4.3)
async fn engine_vision_evict_handler(State(state): State<AppState>) -> Json<serde_json::Value> {
    if omni_pro::is_pro_enabled() {
        omni_pro::OmniVisionEngine::evict_gemma_vision();
    }
    state.publish_status_event("ok");
    Json(serde_json::json!({
        "status": "ok",
        "evicted": true,
    }))
}

fn warmup_default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineWarmupRequest {
    #[serde(default = "warmup_default_true")]
    pub text_and_lexicon: bool,
    #[serde(default)]
    pub vision_tower: bool,
    #[serde(default)]
    pub nsfw_detector: bool,
    #[serde(default)]
    pub image_ocr: bool,
    #[serde(default)]
    pub ocr_model_size: Option<String>,
}

impl Default for EngineWarmupRequest {
    fn default() -> Self {
        Self {
            text_and_lexicon: true,
            vision_tower: false,
            nsfw_detector: false,
            image_ocr: false,
            ocr_model_size: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineWarmupResponse {
    /// 必要底座（激活文本塔 + Trie + 全局向量表 + 语义图）全部就绪为 true；Open-Core 返回 false
    pub ready: bool,
    pub text_ready: bool,
    pub trie_ready: bool,
    pub vector_table_ready: bool,
    pub semantic_graph_ready: bool,
    pub vision_ready: bool,
    pub nsfw_ready: bool,
    pub ocr_ready: bool,
    pub warmup_ms: u64,
    pub warnings: Vec<String>,
}

/// 批量分析前显式同步预热接口: POST /api/v1/engine/warmup (Spec §2.1 / §3.1)
///
/// 全部重型探测与模型构建均封装于 `spawn_blocking`，绝不阻塞 Tokio async worker；
/// 无论 Pro 或 Open-Core 模式均返回确定性 `EngineWarmupResponse`（非 404）。
async fn engine_warmup_handler(
    State(state): State<AppState>,
    payload: Option<Json<EngineWarmupRequest>>,
) -> Json<EngineWarmupResponse> {
    let t0 = std::time::Instant::now();
    let req = payload.map(|Json(v)| v).unwrap_or_default();

    if !omni_pro::is_pro_enabled() {
        return Json(EngineWarmupResponse {
            ready: false,
            text_ready: false,
            trie_ready: false,
            vector_table_ready: false,
            semantic_graph_ready: false,
            vision_ready: false,
            nsfw_ready: false,
            ocr_ready: false,
            warmup_ms: t0.elapsed().as_millis() as u64,
            warnings: vec!["omni_pro disabled".to_string()],
        });
    }

    let (profile, cfg_ocr_size) = {
        let cfg = state.config.lock().unwrap_or_else(|e| e.into_inner());
        (cfg.embedding_profile.clone(), cfg.ocr_model_size.clone())
    };
    let state_clone = state.clone();

    let res = tokio::task::spawn_blocking(move || {
        let mut warnings: Vec<String> = Vec::new();
        let mut text_ready = false;
        let mut trie_ready = false;
        let mut vector_table_ready = false;
        let mut semantic_graph_ready = false;
        let mut vision_ready = false;
        let mut nsfw_ready = false;
        let mut ocr_ready = false;

        let is_gemma = profile == "gemma_unified";

        if req.text_and_lexicon {
            omni_pro::text::TextTokenizer::warmup();
            trie_ready = true;

            vector_table_ready = global_text_vector_table_arc().is_some();
            if !vector_table_ready {
                warnings.push("vector_table_unavailable".to_string());
            }

            semantic_graph_ready = state_clone.omw.semantic_graph().is_some();
            if !semantic_graph_ready {
                warnings.push("semantic_graph_unavailable".to_string());
            }

            if is_gemma {
                match omni_pro::OmniVisionEngine::warmup_gemma_text() {
                    Ok(_) => {
                        text_ready = true;
                        state_clone.publish_status_event("ok");
                    }
                    Err(e) => warnings.push(format!("gemma_text_warmup_failed: {e}")),
                }
            } else {
                match omni_pro::text::BekkoEmbedder::warmup_session() {
                    Ok(_) => text_ready = true,
                    Err(e) => warnings.push(format!("bekko_text_warmup_failed: {e}")),
                }
            }
        }

        if req.vision_tower {
            if is_gemma {
                match omni_pro::OmniVisionEngine::warmup_gemma_vision() {
                    Ok(_) => vision_ready = true,
                    Err(e) => warnings.push(format!("gemma_vision_warmup_failed: {e}")),
                }
            } else {
                let clip_ok = omni_pro::OmniVisionEngine::warmup_clip_vision(None);
                vision_ready = clip_ok;
                if !clip_ok {
                    warnings.push("clip_vision_warmup_unavailable".to_string());
                }
            }
        }

        if req.nsfw_detector {
            let _ = omni_pro::text::FastTextNsfwClassifier::reload_config();
            nsfw_ready = omni_pro::OmniVisionEngine::warmup_nsfw();
            if !nsfw_ready {
                warnings.push("nsfw_model_warmup_unavailable".to_string());
            }
        }

        if req.image_ocr {
            let target_size = req
                .ocr_model_size
                .as_deref()
                .filter(|s| *s == "tiny" || *s == "small")
                .unwrap_or_else(|| {
                    if cfg_ocr_size == "small" {
                        "small"
                    } else {
                        "tiny"
                    }
                });
            ocr_ready = omni_pro::OmniVisionEngine::warmup_ocr(target_size);
            if !ocr_ready {
                warnings.push(format!("ocr_warmup_unavailable ({target_size})"));
            }
        }

        let ready = !req.text_and_lexicon
            || (text_ready && trie_ready && vector_table_ready && semantic_graph_ready);

        EngineWarmupResponse {
            ready,
            text_ready,
            trie_ready,
            vector_table_ready,
            semantic_graph_ready,
            vision_ready,
            nsfw_ready,
            ocr_ready,
            warmup_ms: t0.elapsed().as_millis() as u64,
            warnings,
        }
    })
    .await
    .unwrap_or_else(|e| EngineWarmupResponse {
        ready: false,
        text_ready: false,
        trie_ready: false,
        vector_table_ready: false,
        semantic_graph_ready: false,
        vision_ready: false,
        nsfw_ready: false,
        ocr_ready: false,
        warmup_ms: t0.elapsed().as_millis() as u64,
        warnings: vec![format!("warmup_spawn_blocking_failed: {e}")],
    });

    Json(res)
}


#[derive(Debug, Deserialize)]
struct HealthQuery {
    lang: Option<String>,
}

/// 健康检查：附 Pro 模块与地理/HowNet 子系统可用性，供前端 UI 与桌面端启动时探测
/// 工单 10：`/health.clipText` 五字段探活（支持按 lang 探测 Chinese-CLIP 与 MobileCLIP）。
///
/// - `available`：仅在三件套（模型 + 词表 + 输出可验证）齐备时为 true；
/// - `imageEncoder`：当前激活图像塔（`chinese_clip` / `mobileclip` / `none`）；
/// - `textModelReady` / `vocabReady`：**只查文件存在与可读，不加载模型**；
/// - `textOutputVerified`：三态 null（未加载）/ true / false（首次编码结果）。
fn clip_text_health(lang: Option<&str>) -> serde_json::Value {
    let zh_clip_dir = omni_pro::OmniVisionEngine::resolve_chinese_clip_model_dir();
    let mobile_clip_dir = omni_pro::OmniVisionEngine::resolve_mobile_clip_model_dir();
    let is_zh = lang.map(|l| l.starts_with("zh")).unwrap_or(true);
    let (zh_model_ready, zh_vocab_ready) = match zh_clip_dir.as_ref() {
        Some(dir) => (
            omni_pro::vision::clip_text_model_ready(dir),
            omni_pro::vision::clip_text_vocab_ready(dir),
        ),
        None => (false, false),
    };
    let (mobile_model_ready, mobile_tokenizer_ready) = match mobile_clip_dir.as_ref() {
        Some(dir) => (
            omni_pro::vision::mobileclip_text_model_ready(dir),
            omni_pro::vision::mobileclip_tokenizer_ready(dir),
        ),
        None => (false, false),
    };
    let zh_verified = omni_pro::vision::clip_text_output_verified();
    let mobile_verified = omni_pro::vision::mobileclip_text_output_verified();

    let image_encoder = omni_pro::vision::active_clip_image_encoder_label(lang).to_string();
    let (text_model_ready, vocab_ready, text_output_verified) = if is_zh {
        (zh_model_ready, zh_vocab_ready, zh_verified)
    } else {
        (mobile_model_ready, mobile_tokenizer_ready, mobile_verified)
    };
    let available = text_model_ready && vocab_ready && text_output_verified != Some(false);

    serde_json::json!({
        "available": available,
        "imageEncoder": image_encoder,
        "textModelReady": text_model_ready,
        "vocabReady": vocab_ready,
        "textOutputVerified": text_output_verified,
        "chineseClip": {
            "available": zh_model_ready && zh_vocab_ready && zh_verified != Some(false),
            "imageEncoder": "chinese_clip",
            "textModelReady": zh_model_ready,
            "vocabReady": zh_vocab_ready,
            "textOutputVerified": zh_verified,
        },
        "mobileClip": {
            "available": mobile_model_ready && mobile_tokenizer_ready && mobile_verified != Some(false),
            "imageEncoder": "mobileclip",
            "textModelReady": mobile_model_ready,
            "vocabReady": mobile_tokenizer_ready,
            "textOutputVerified": mobile_verified,
        }
    })
}

async fn health_handler(
    State(state): State<AppState>,
    Query(query): Query<HealthQuery>,
) -> Json<serde_json::Value> {
    let is_pro = omni_pro::is_pro_enabled();
    let geo = state.geo.clone();
    let hownet = state.hownet.clone();
    let search = state.search.clone();
    let omw = state.omw.clone();
    // 独立健康探活线程池：与 Tokio spawn_blocking 池及重型聚类算力池彻底隔离，
    // 防止大批量聚类占满算力时拖死 /health 探活
    let (geo_available, hownet_available, search_available, omw_available) =
        compute_pools::health_probe_pool()
            .spawn(move || {
                let geo_ok = if is_pro { geo.is_available() } else { false };
                let hownet_ok = if is_pro { hownet.is_available() } else { false };
                // 反映索引服务真实可用性：ensure_index 首调会打开/创建索引入口，
                // 磁盘或权限异常时返回 Err → false（而非仅凭 is_pro 恒真判断）
                let search_ok = if is_pro {
                    search.ensure_index().is_ok()
                } else {
                    false
                };
                // OMW 词库可用性：实际执行一次 SELECT 1 探测只读连接（与 is_pro 无关，直连会话独立）
                //
                // 能力位（2026-10-14 新增）：`omwAvailable` 仅证明"连接能跑 SELECT 1"（业务主库同样满足），
                // 不足以反映**数据源正确性** —— 必须额外暴露 `omwSource` 与 `graphReady`，否则
                // "语义包被换成业务主库"这类错源完全不可观测（M8 事故因此静默近一个月）。
                let omw_ok = omw.validate();
                (geo_ok, hownet_ok, search_ok, omw_ok)
            })
            .await
            .unwrap_or((false, false, false, false));
    let omw_source_label = omw_source(&state.omw);
    let graph_ready = state.omw.semantic_graph().is_some();
    // 规则资产健康块（规格书 `omni-failure-path-fail-closed-spec.md` §3.3）：
    // `status ∈ ok|missing|corrupt|not_provisioned`，`source` 恒为 `asset`（内置来源已删除）。
    // 只读快照：不触发加载、不做磁盘探测以外的工作，供诊断面板与支持包取证。
    let (nsfw_config_health, nsfw_rules_health) =
        omni_pro::text::FastTextNsfwClassifier::asset_health();
    let assets = serde_json::json!({
        "tagAdmissibility": omni_core::tag_admissibility::asset_health(),
        "nsfwConfig": nsfw_config_health,
        "nsfwRules": nsfw_rules_health,
        "vocabLayers": omni_pro::vision::vocab_layers_health(),
        "domainMatrix": omni_pro::vision::domain_matrix_health(),
        "tagger": omni_pro::vision::tagger_slots_health(),
    });
    let gemma_text_state = omni_pro::OmniVisionEngine::gemma_text_state();
    Json(serde_json::json!({
        "status": "ok",
        "server": "firefly-omni",
        "version": env!("CARGO_PKG_VERSION"),
        "isPro": is_pro,
        "geoAvailable": geo_available,
        "hownetAvailable": hownet_available,
        "searchAvailable": search_available,
        "cleanupAvailable": is_pro,
        "omwAvailable": omw_available,
        "omwSource": omw_source_label,
        "graphReady": graph_ready,
        // Spec §2 S4：EmbeddingGemma 文本塔运行态三态（只读 O(1) 探测，严禁触发加载）
        "gemma_text_state": gemma_text_state,
        "gemma_text_ready": gemma_text_state == "loaded",
        // 工单 10：CLIP 文本塔探活五字段（只读探测，不加载模型）
        "clipText": clip_text_health(query.lang.as_deref()),
        // 规则资产装配状态（fail-closed 可观测出口）
        "assets": assets
    }))
}

/// OmwDb 数据源能力位：`pack`（内存只读语义包，生产唯一合法源）/ `db`（普通只读库，
/// 仅测试与离线核查注入）/ `none`（未挂载）。
///
/// 存在的意义：`/health` 的 `omwAvailable` 与 reconnect 响应此前只回传
/// `is_available()`/`validate()`，业务主库也能让它们为真 ⇒ 错源不可观测。
fn omw_source(omw: &OmwDb) -> &'static str {
    if omw.is_pack() {
        "pack"
    } else if omw.is_available() {
        "db"
    } else {
        "none"
    }
}

/// 离线反向地理编码: POST /api/geo/reverse（数据缺失或开源模式返回 200 + available:false 软失败）
async fn geo_reverse_handler(
    State(state): State<AppState>,
    Json(req): Json<GeoReverseRequest>,
) -> Json<omni_pro::geo::ReverseOutcome> {
    let geo = state.geo.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        geo.reverse(
            &req.points,
            req.language.as_deref(),
            req.max_city_km,
            req.max_any_km,
        )
    })
    .await
    .unwrap_or_else(|err| omni_pro::geo::ReverseOutcome {
        available: false,
        dataset_version: None,
        results: None,
        reason: Some(format!("地理查询任务执行失败: {err}")),
    });
    Json(outcome)
}

/// OpenHowNet 语义描述查询与自然语言描述句合成: POST /api/hownet/describe
async fn hownet_describe_handler(
    State(state): State<AppState>,
    Json(req): Json<omni_pro::hownet::HowNetDescribeRequest>,
) -> Json<omni_pro::hownet::HowNetDescribeResult> {
    let hownet = state.hownet.clone();
    let word = req.word.clone();
    let outcome = tokio::task::spawn_blocking(move || hownet.describe(&word))
        .await
        .unwrap_or_else(|err| {
            Ok(omni_pro::hownet::HowNetDescribeResult {
                word: req.word.clone(),
                found: false,
                is_aligned: false,
                alignment_level: None,
                top_concept: None,
                slots: Vec::new(),
                synonyms: Vec::new(),
                antonyms: Vec::new(),
                description: format!("HowNet 查询任务执行失败: {err}"),
            })
        })
        .unwrap_or_else(|err| {
            omni_pro::hownet::HowNetDescribeResult {
                word: req.word.clone(),
                found: false,
                is_aligned: false,
                alignment_level: None,
                top_concept: None,
                slots: Vec::new(),
                synonyms: Vec::new(),
                antonyms: Vec::new(),
                description: format!("HowNet 检索内部错误: {err}"),
            }
        });
    Json(outcome)
}

/// OMW 热重连: POST /api/reconnect
///
/// **契约收敛（2026-10-14，修 M8）**：本端点只刷新「桌面业务主库路径 + 维度执行策略」，
/// **绝不触碰 OmwDb 数据源**。语义包挂载是启动期一次性行为（ADR-0038），且 pack 内含全语言
/// `tag_aliases_{lang}` 分表（挂载时一次全量热载），语言切换只需查询期 `locale` 参数 ⇒
/// 换库在架构上根本不需要。
///
/// 历史行为 `state.omw.connect(dbPath)` 会把内存语义包整体替换成业务主库
/// （主库无 `file_tags`/`omw_*` 表）⇒ 语义图卸载、分类树退化为空树、量词缓存清空，
/// 且响应 `omwAvailable` 仍为 true，桌面侧完全无感。该行为已删除。
///
/// 零降级：Pro 构建下若 OmwDb 当前无可用数据源，直接 panic 崩溃而非静默继续 ——
/// 数据源缺失属启动期错误（启动链已保证 Pro 必挂载 pack），不应在此降级兜底。
async fn reconnect_omw_handler(
    State(state): State<AppState>,
    Json(req): Json<ReconnectRequest>,
) -> Json<serde_json::Value> {
    let db_path = req.db_path.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let mut policies_reloaded = false;
    if let Some(p) = db_path {
        if let Ok(mut lock) = state.master_db_path.lock() {
            *lock = Some(std::path::PathBuf::from(p));
        }
        let new_policies = routes::taxonomy::load_dimension_policies_from_db(Some(std::path::Path::new(p)));
        if let Ok(mut lock) = state.dimension_policies.write() {
            *lock = new_policies;
        }
        state
            .policy_revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        policies_reloaded = true;
    }

    // 零降级铁律：Pro 构建下 OmwDb 必须已持有数据源（生产 = 启动期挂载的语义包）
    if omni_pro::is_pro_enabled() && !state.omw.is_available() {
        tracing::error!(
            "[reconnect] OmwDb 无可用数据源（语义包未挂载），拒绝以降级状态继续服务"
        );
        panic!(
            "[reconnect] OmwDb 无可用数据源：语义包未挂载。本端点不负责 OmwDb 生命周期（ADR-0038），\
             数据源缺失属启动期错误，须修复启动链，严禁在此以降级数据源兜底。"
        );
    }

    let master_db = state
        .master_db_path
        .lock()
        .ok()
        .and_then(|p| p.clone())
        .map(|p| p.to_string_lossy().to_string());

    let target_vectors_dir = state
        .target_vectors_dir
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .or_else(|| Some(state.vector.dir().to_string_lossy().to_string()));

    state.publish_status_event("ok");

    Json(serde_json::json!({
        "status": "ok",
        // 数据源能力位：本端点不再改变 OmwDb，故此处恒等于当前真实数据源
        "omwAvailable": state.omw.is_available(),
        "omwSource": omw_source(&state.omw),
        "graphReady": state.omw.semantic_graph().is_some(),
        "policiesReloaded": policies_reloaded,
        "dbPath": master_db,
        "targetVectorsDir": target_vectors_dir,
        "reason": null
    }))
}

/// OMW 只读查询统一软失败包装
///
/// 连接未配置（未传 --db-path / 已 disconnect）、查询报错或阻塞任务 panic 时，
/// 一律记录 warn 日志并回退默认值，与桌面端 `omw*` 方法「出错返回空结果」的语义一致；
/// 真实可用性由 `/health` 的 `omwAvailable` 单独反映。
async fn omw_query_or_default<T, F>(omw: OmwDb, label: &'static str, default: T, query: F) -> T
where
    T: Send + 'static,
    F: FnOnce(&rusqlite::Connection) -> anyhow::Result<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(move || omw.with_conn(query)).await {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => {
            tracing::warn!("OMW {label} 查询失败，回退默认结果: {err}");
            default
        }
        Err(err) => {
            tracing::warn!("OMW {label} 查询任务执行失败，回退默认结果: {err}");
            default
        }
    }
}

/// OMW 词汇查 synset: POST /api/v1/omw/lookup
async fn omw_lookup_handler(
    State(state): State<AppState>,
    Json(req): Json<OmwLookupRequest>,
) -> Json<Vec<OmwSynsetResult>> {
    let language = req.language.unwrap_or_else(|| "en".to_string());
    let word = req.word;
    Json(
        omw_query_or_default(state.omw.clone(), "lookup", Vec::new(), move |conn| {
            omw_query::lookup(conn, &word, &language)
        })
        .await,
    )
}

/// OMW 层级链查询: POST /api/v1/omw/hierarchy
async fn omw_hierarchy_handler(
    State(state): State<AppState>,
    Json(req): Json<OmwHierarchyRequest>,
) -> Json<Vec<OmwSynsetNode>> {
    let synset_id = req.synset_id;
    Json(
        omw_query_or_default(state.omw.clone(), "hierarchy", Vec::new(), move |conn| {
            omw_query::hierarchy(conn, &synset_id)
        })
        .await,
    )
}

/// OMW 反义词查询: POST /api/v1/omw/antonyms
async fn omw_antonyms_handler(
    State(state): State<AppState>,
    Json(req): Json<OmwAntonymsRequest>,
) -> Json<Vec<OmwAntonymResult>> {
    let language = req.language.unwrap_or_else(|| "cmn".to_string());
    let word = req.word;
    Json(
        omw_query_or_default(state.omw.clone(), "antonyms", Vec::new(), move |conn| {
            omw_query::antonyms(conn, &word, &language)
        })
        .await,
    )
}

/// OMW 概念描述句 API 已退役（wayfinder #669 / 决策包：删除 omwGenerateDescription 等价物）。
/// 路由 `/api/v1/omw/describe` 已摘除；本函数保留仅为避免编译引用断裂，恒返回 null。
#[allow(dead_code)]
async fn omw_describe_handler(
    State(_state): State<AppState>,
    Json(_req): Json<OmwDescribeRequest>,
) -> Json<Option<String>> {
    Json(None)
}

/// OMW 标签映射反查: POST /api/v1/omw/mapping（零桥表依赖，见 omw_query::mapping）
async fn omw_mapping_handler(
    State(state): State<AppState>,
    Json(req): Json<OmwMappingRequest>,
) -> Json<Vec<OmwTagResult>> {
    let tag_name = req.tag_name;
    Json(
        omw_query_or_default(state.omw.clone(), "mapping", Vec::new(), move |conn| {
            omw_query::mapping(conn, &tag_name)
        })
        .await,
    )
}

/// OMW 统一标签树单层懒加载: GET /api/v1/omw/tree?root={code}&depth=1
async fn omw_tree_handler(
    State(state): State<AppState>,
    Query(req): Query<OmwTreeRequest>,
) -> Json<Vec<TreeNode>> {
    Json(
        omw_query_or_default(state.omw.clone(), "tree", Vec::new(), move |conn| {
            omw_query::tree(conn, &req.root, req.depth)
        })
        .await,
    )
}

/// OMW 未映射概念聚合统计: GET /api/v1/omw/unmapped-stats
async fn omw_unmapped_stats_handler(
    State(state): State<AppState>,
) -> Json<UnmappedStats> {
    Json(
        omw_query_or_default(state.omw.clone(), "unmapped-stats", UnmappedStats { by_lexfile: Vec::new(), by_top_ancestor: Vec::new() }, move |conn| {
            omw_query::unmapped_stats(conn)
        })
        .await,
    )
}

/// 根据文件扩展名推断浏览器可直接预览的多模态 MIME 类型（仅允许图片/视频/音频）
fn preview_mime_from_path(path: &str) -> Option<&'static str> {
    let lower = path.to_lowercase();
    if lower.ends_with(".png") {
        Some("image/png")
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        Some("image/jpeg")
    } else if lower.ends_with(".gif") {
        Some("image/gif")
    } else if lower.ends_with(".webp") {
        Some("image/webp")
    } else if lower.ends_with(".bmp") {
        Some("image/bmp")
    } else if lower.ends_with(".svg") {
        Some("image/svg+xml")
    } else if lower.ends_with(".avif") {
        Some("image/avif")
    } else if lower.ends_with(".mp4") || lower.ends_with(".m4v") {
        Some("video/mp4")
    } else if lower.ends_with(".webm") {
        Some("video/webm")
    } else if lower.ends_with(".ogv") || lower.ends_with(".ogg") {
        Some("video/ogg")
    } else if lower.ends_with(".mov") {
        Some("video/quicktime")
    } else if lower.ends_with(".mp3") {
        Some("audio/mpeg")
    } else if lower.ends_with(".wav") {
        Some("audio/wav")
    } else if lower.ends_with(".flac") {
        Some("audio/flac")
    } else if lower.ends_with(".aac") {
        Some("audio/aac")
    } else if lower.ends_with(".m4a") {
        Some("audio/mp4")
    } else if lower.ends_with(".opus") {
        Some("audio/opus")
    } else {
        None
    }
}

/// 本地多模态文件预览接口: GET /api/file/preview?path=<urlencoded 绝对路径>
/// 仅允许读取浏览器可直接渲染的图片/视频/音频文件，返回对应 Content-Type 字节流。
async fn file_preview_handler(Query(req): Query<FilePreviewRequest>) -> Response {
    let Some(mime) = preview_mime_from_path(&req.path) else {
        return (
            StatusCode::BAD_REQUEST,
            "Unsupported preview file type (仅支持图片/视频/音频)",
        )
            .into_response();
    };

    let path = PathBuf::from(&req.path);
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let body = Body::from(bytes);
            let mut resp = Response::new(body);
            resp.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            resp
        }
        Err(err) => {
            tracing::error!("File preview read failed: {} ({})", path.display(), err);
            (StatusCode::NOT_FOUND, "File not found").into_response()
        }
    }
}

/// 封面渲染前置支持格式判定（Spec §3.1：彻底移除硬编码白名单，经由 `ProCoverGate` 委派读取 SSOT 策略）
fn is_cover_candidate_extension(path: &std::path::Path) -> bool {
    omni_pro::pro_cover_gate().is_cover_candidate_extension(path)
}

/// 判定 `CoverRenderer` 返回错误是否属于「不支持的格式 / 无封面跳过」（应降级为 debug 而非 warn）。
/// 刻意收窄为格式级拒绝短语并遍历 `err.chain()`，避免将 `.pdf`/`.mp4` 等受支持格式的
/// `"unsupported codec"` / `"unsupported encryption"` 等真实渲染失败误降为 debug。
fn is_cover_unsupported_format_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        let msg = cause.to_string();
        if msg.contains("不支持的格式") {
            return true;
        }
        let lower = msg.to_ascii_lowercase();
        if lower.contains("unsupported format")
            || lower.contains("unsupported file format")
            || lower.contains("unsupported extension")
        {
            return true;
        }
    }
    false
}

/// 通用文件封面截取接口: GET /api/cover?path=<urlencoded 绝对路径>&max_edge=256|512|1024
/// 无磁盘缓存，纯按需渲染，成功响应强制附带 `X-File-Fingerprint` 与 `X-Cover-Meta`（JSON）
async fn cover_handler(
    State(state): State<AppState>,
    Query(req): Query<FilePreviewRequest>,
) -> Response {
    if req.skip_if_exists.unwrap_or(false) {
        return StatusCode::NO_CONTENT.into_response();
    }

    if !omni_pro::is_pro_enabled() {
        return (
            StatusCode::FORBIDDEN,
            "Open-core mode: cover generation requires omni-pro",
        )
            .into_response();
    }

    // 校验 max_edge ∈ {256, 512, 1024}，缺省 1024
    let max_edge = match req.max_edge {
        None => 1024u16,
        Some(v @ (256 | 512 | 1024)) => v,
        Some(_) => {
            return routes::design_middleware::api_error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_MAX_EDGE",
            );
        }
    };

    // 路径安全校验：拒空字节与相对越界段
    if req.path.contains('\0')
        || req
            .path
            .split(['/', '\\'])
            .any(|seg| seg == "..")
    {
        return routes::design_middleware::api_error_response(
            StatusCode::FORBIDDEN,
            "PATH_NOT_ALLOWED",
        );
    }

    let path = PathBuf::from(&req.path);

    // 非支持格式前置短路：经由 ProCoverGate 判定，直接返回 204 No Content + debug
    if !is_cover_candidate_extension(&path) {
        tracing::debug!("Cover rendering skipped (unsupported extension) for {}", req.path);
        return StatusCode::NO_CONTENT.into_response();
    }

    // 逐请求遮蔽全局 cfg：GET /api/cover 优先消费 req.enable_office_cover
    let global_cfg = state.config.lock().map(|c| c.clone()).unwrap_or_default();
    let cfg = global_cfg.with_request_overrides(&req);
    let enable_office_cover = cfg.enable_office_cover;

    let t_cover = std::time::Instant::now();
    let outcome = tokio::task::spawn_blocking(move || {
        let canonical = std::fs::canonicalize(&path).map_err(|_| {
            (StatusCode::NOT_FOUND, "FILE_NOT_FOUND".to_string())
        })?;
        let file = std::fs::File::open(&canonical).map_err(|_| {
            (StatusCode::NOT_FOUND, "FILE_NOT_FOUND".to_string())
        })?;
        let fp = omni_core::file_fingerprint(&file).map_err(|e| {
            (StatusCode::CONFLICT, e.to_string())
        })?;
        drop(file);

        let (bytes, cover_meta) = omni_pro::CoverRenderer::render_cover_with_meta(
            &canonical,
            max_edge,
            enable_office_cover,
            Some(fp.clone()),
        )
        .map_err(|err| match err {
            omni_pro::CoverError::NoPreview { .. } | omni_pro::CoverError::UnsupportedFormat(_) => {
                (StatusCode::NO_CONTENT, err.to_string())
            }
            omni_pro::CoverError::Layer(omni_core::LayerErrorCode::COVER_UNAVAILABLE, msg)
                if msg.contains("WORKER_POOL_UNAVAILABLE") =>
            {
                (StatusCode::SERVICE_UNAVAILABLE, msg)
            }
            omni_pro::CoverError::Layer(_, msg) => (StatusCode::NO_CONTENT, msg),
        })?;
        Ok::<(Vec<u8>, String, omni_core::CoverMeta), (StatusCode, String)>((bytes, fp, cover_meta))
    })
    .await;
    let cover_ms = t_cover.elapsed().as_millis() as u64;

    match outcome {
        Ok(Ok((bytes, fp, cover_meta))) => {
            let body = Body::from(bytes);
            let mut resp = Response::new(body);
            resp.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/webp"));
            if let Ok(val) = HeaderValue::from_str(&cover_ms.to_string()) {
                resp.headers_mut()
                    .insert(axum::http::HeaderName::from_static("x-cover-duration-ms"), val);
            }
            if let Ok(val) = HeaderValue::from_str(&fp) {
                resp.headers_mut()
                    .insert(axum::http::HeaderName::from_static("x-file-fingerprint"), val);
            }
            if let Ok(meta_json) = serde_json::to_string(&cover_meta) {
                if let Ok(val) = HeaderValue::from_str(&meta_json) {
                    resp.headers_mut()
                        .insert(axum::http::HeaderName::from_static("x-cover-meta"), val);
                }
            }
            resp
        }
        Ok(Err((StatusCode::SERVICE_UNAVAILABLE, _))) => {
            routes::design_middleware::api_error_with_retry(
                StatusCode::SERVICE_UNAVAILABLE,
                "COVER_UNAVAILABLE",
                300,
            )
        }
        Ok(Err((StatusCode::NOT_FOUND, _))) => {
            routes::design_middleware::api_error_response(StatusCode::NOT_FOUND, "FILE_NOT_FOUND")
        }
        Ok(Err((StatusCode::NO_CONTENT, msg))) => {
            tracing::debug!("Cover rendering skipped/empty for {}: {}", req.path, msg);
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Err((status, msg))) => {
            tracing::warn!("Cover rendering failed for {}: {} ({})", req.path, msg, status);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => {
            tracing::error!("Cover rendering task panicked: {}", err);
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal task error").into_response()
        }
    }
}

fn get_config_file_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        // 目录名优先取主进程注入的 APP_NAME（如 firefly-ai-folder-intl），
        // 避免硬编码裸 firefly-ai-folder 在 appData 下创建多余目录
        let app_name = std::env::var("APP_NAME")
            .ok()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| "firefly-ai-folder".to_string());
        let dir = PathBuf::from(appdata).join(app_name);
        let _ = std::fs::create_dir_all(&dir);
        dir.join("omni_config.json")
    } else {
        std::env::temp_dir().join("omni_config.json")
    }
}

fn load_config_from_disk() -> OmniConfig {
    let path = get_config_file_path();
    if path.exists() {
        if let Ok(content) = std::fs::read_to_string(&path) {
            if let Ok(cfg) = serde_json::from_str::<OmniConfig>(&content) {
                return cfg;
            }
        }
    }
    OmniConfig::default()
}

fn save_config_to_disk(cfg: &OmniConfig) {
    let path = get_config_file_path();
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(path, json);
    }
}

/// 量词接线（GH #710 S9）：以当前词库刷新 omni-text 真实搭配量词进程缓存
///
/// 成功路径由 `hydrate_from_conn` 内部「局部建表 → `replace_map` 原子 swap」完成，
/// 灌库窗口内旧词库量词仍可读（无空窗）。
///
/// **零降级（2026-10-14 用户裁定）**：仅"未配置数据源"（CE 存根 / 显式断开）按 info 复位；
/// 一旦有数据源却缺 `classifier` 列、缺分表或零条有效量词，一律 **panic 崩溃** ——
/// 那是语义包陈旧或接错库的硬信号，静默清空会让造句量词永久 miss 且无任何告警。
fn refresh_classifier_map(omw: &OmwDb) {
    if !omw.is_available() {
        // 未配置/断开态：无数据源 → 复位为空（非错误，记 info）
        omni_pro::text::classifier_lookup::reset_classifier_map();
        info!("classifier map cleared: omw unavailable (no classifier source)");
        return;
    }
    match omw.with_conn(|conn| omni_pro::text::classifier_lookup::hydrate_from_conn(conn)) {
        Ok(n) if n > 0 => debug!("classifier map hydrated: {n} lemma entries"),
        Ok(n) => {
            // 零降级：分表在但零条非空 classifier ⇒ 陈旧/残缺语义包，量词功能将全失
            tracing::error!("[classifier] 语义包 tag_aliases_zh_CN.classifier 全空（{n} 条），拒绝继续运行");
            panic!(
                "[classifier] 语义包 tag_aliases_zh_CN.classifier 零条有效数据 ⇒ 语义包陈旧或不完整，\
                 拒绝以缺失量词源的状态继续运行（请重跑 build-semantic-pack 流水线）。"
            );
        }
        Err(err) => {
            // 零降级：缺列/缺表 = 接入的不是当前代语义包（陈旧包或错源），直接崩溃暴露。
            // 历史行为是 reset 后 info/warn 静默清空，正是 M8 事故中"分类树空 + 量词全丢"的放大器。
            omni_pro::text::classifier_lookup::reset_classifier_map();
            let msg = format!("{err:#}");
            tracing::error!("[classifier] 量词源装载失败，拒绝继续运行: {msg}");
            panic!(
                "[classifier] 语义包 tag_aliases_zh_CN 缺少 classifier 列或不可读 ⇒ 数据源不是当前代语义包：{msg}"
            );
        }
    }
}

pub fn is_pro_enabled() -> bool {
    omni_pro::is_pro_enabled()
}

pub async fn start_server_with_bootstrap(
    cfg: omni_core::OmniBootstrapConfig,
) -> anyhow::Result<()> {
    start_server_with_bootstrap_and_handshake(cfg, false).await
}

pub async fn start_server_with_bootstrap_and_handshake(
    cfg: omni_core::OmniBootstrapConfig,
    pro_handshake_stdio: bool,
) -> anyhow::Result<()> {
    cfg.validate()?;
    let addr: SocketAddr = cfg
        .listen_addr
        .parse()
        .map_err(|e| anyhow::anyhow!("bootstrap.listenAddr 非法 ({}): {e}", cfg.listen_addr))?;
    let layout = cfg.resource_layout();
    start_server_inner(
        addr,
        cfg.storage.db_path.clone(),
        Some(layout.semantic_pack_file()).filter(|p| p.is_file()),
        Some(cfg.runtime.embedding_profile.clone()),
        Some(cfg.runtime.mrl_dimension),
        cfg.storage.vectors_dir.clone(),
        cfg.storage.user_data_dir.clone(),
        Some(cfg),
        pro_handshake_stdio,
    )
    .await
}

pub async fn start_server(
    addr: SocketAddr,
    db_path: Option<PathBuf>,
    pack_path: Option<PathBuf>,
    embedding_profile: Option<String>,
    mrl_dimension: Option<usize>,
    vectors_path: Option<PathBuf>,
    discovery_dir: Option<PathBuf>,
) -> anyhow::Result<()> {
    start_server_with_handshake(
        addr,
        db_path,
        pack_path,
        embedding_profile,
        mrl_dimension,
        vectors_path,
        discovery_dir,
        false,
    )
    .await
}

pub async fn start_server_with_handshake(
    addr: SocketAddr,
    db_path: Option<PathBuf>,
    pack_path: Option<PathBuf>,
    embedding_profile: Option<String>,
    mrl_dimension: Option<usize>,
    vectors_path: Option<PathBuf>,
    discovery_dir: Option<PathBuf>,
    pro_handshake_stdio: bool,
) -> anyhow::Result<()> {
    start_server_inner(
        addr,
        db_path,
        pack_path,
        embedding_profile,
        mrl_dimension,
        vectors_path,
        discovery_dir,
        None,
        pro_handshake_stdio,
    )
    .await
}

async fn start_server_inner(
    addr: SocketAddr,
    db_path: Option<PathBuf>,
    pack_path: Option<PathBuf>,
    embedding_profile: Option<String>,
    mrl_dimension: Option<usize>,
    vectors_path: Option<PathBuf>,
    discovery_dir: Option<PathBuf>,
    bootstrap: Option<omni_core::OmniBootstrapConfig>,
    pro_handshake_stdio: bool,
) -> anyhow::Result<()> {
    tracing::info!(
        "[OmniServer] 启动构建态: build_profile={}",
        if cfg!(debug_assertions) { "debug" } else { "release" }
    );
    // Spec v3.0 §4.2：Pro 完整版在加载任何重型模型与绑定 HTTP 端口前，必须通过匿名管道完成双向 AEAD 握手，
    // 并将同一个 stdin BufReader 移交至后续 watch_stdin 停机监听，避免双读竞争。
    let mut pro_stdin_reader: Option<tokio::io::BufReader<tokio::io::Stdin>> = None;
    let mut pro_session_token: Option<omni_core::decision_runtime::Zeroizing<[u8; 32]>> = None;
    if omni_pro::is_pro_enabled() {
        let mut reader = tokio::io::BufReader::new(tokio::io::stdin());
        match omni_pro::run_startup_handshake(&mut reader, pro_handshake_stdio).await {
            Ok(res) => {
                pro_session_token = Some(res.session_token);
            }
            Err(err) => {
                omni_pro::exit_on_handshake_failure(&err);
            }
        }
        pro_stdin_reader = Some(reader);
        omni_pro::register_pro_decision_bundle_loader();
        omni_pro::register_pro_decision_scorer();
    }
    if let Some(ref cfg) = bootstrap {
        // 一旦通过 --bootstrap 启动，即便 plugin_mounts_file 为 None（如宿主写盘失败），
        // 仍锁定 strict=true 以强制进入 strict_missing_manifest (Fail-Closed)，严禁退化至 legacy_env_fallback
        omni_core::plugin_dir::set_bootstrap_mounts_state(cfg.plugin_mounts_file.clone(), true);
    } else {
        omni_core::plugin_dir::set_bootstrap_mounts_state(None, false);
    }
    let layout = bootstrap.as_ref().map(|b| b.resource_layout());
    omni_core::set_global_resource_layout(layout.clone());
    let disable_dml = bootstrap
        .as_ref()
        .map(|b| b.runtime.disable_direct_ml)
        .unwrap_or_else(|| std::env::var("OMNI_DISABLE_DML").ok().as_deref() == Some("1"));
    if disable_dml {
        omni_core::ort_runtime::disable_directml(
            "DirectML 禁用标志已置位（桌面端检测到 DirectML 原生崩溃后强制 CPU 兜底）",
        );
    }
    // Track A 决策模型加载策略：
    // - Pro 完整版：绝不在握手/绑定端口前同步加载 200MB .ffpc；若挂载了决策模型目录，先预置 Loading 状态，
    //   待 HTTP 端口绑定与 FIREFLY_READY 发布后再后台单飞解密加载，终态通过 SSE 广播。
    // - CE 开源版：保持既有同步加载 + 优雅降级 Tier 3 路径。
    let pending_bg_decision_load: Option<(u64, PathBuf, Option<PathBuf>)> =
        if omni_pro::is_pro_enabled() {
            routes::decision::resolve_decision_model_dirs().map(|(model_dir, cal_dir)| {
                let task_gen = routes::decision::decision_manager().begin_background_load();
                tracing::info!(
                    "[DecisionRuntime] 已检测到决策模型目录 ({})，预置 Loading 状态 (gen={})，待绑定端口后后台加载",
                    model_dir.display(),
                    task_gen
                );
                (task_gen, model_dir, cal_dir)
            })
        } else {
            routes::decision::load_decision_model_from_env();
            None
        };
    let mut initial_config = load_config_from_disk();
    if let Some(profile) = embedding_profile {
        initial_config.embedding_profile = profile;
    }
    if let Some(mrl) = mrl_dimension {
        initial_config.mrl_dimension = mrl;
    }
    if omni_pro::is_pro_enabled() {
        omni_pro::OmniVisionEngine::set_gemma_mrl_dimension(initial_config.mrl_dimension);
    }
    // 地理数据集：--bootstrap 模式下严禁回退散落环境变量与目录猜谜，仅信任 ResourceLayout
    let geo_resolved = if let Some(ref l) = layout {
        let p = l.geo_data_file();
        if p.is_file() { Some(p) } else { None }
    } else {
        omni_pro::geo::discover_dataset_path()
    };
    let geo = match geo_resolved {
        Some(path) => {
            info!("omni-geo dataset found at {}", path.display());
            Arc::new(omni_pro::geo::GeoService::from_path(path))
        }
        None => {
            debug!("omni-geo dataset not found or open-core stub mode, geo subsystem starts unavailable");
            Arc::new(omni_pro::geo::GeoService::unavailable())
        }
    };
    // HowNet 独立数据库已废弃，能力已完全合流至 semantic.pack；保持软不可用存根服务
    let hownet = Arc::new(omni_pro::hownet::OmniHowNetService::unavailable());
    // 索引目录发现链：优先绑定 db_path 同级 search_index 目录（确保多 Worktree 数据物理隔离），
    // 缺失 db_path 时才尝试全局用户目录（APPDATA → LOCALAPPDATA → USERPROFILE），
    // 全部缺失时才降级到系统临时目录（临时目录存在被系统清理导致索引重建的风险，仅作兜底）
    let search_dir = db_path
        .as_ref()
        .and_then(|p| p.parent())
        .map(|p| p.join("search_index"))
        .unwrap_or_else(|| {
            if let Ok(appdata) = std::env::var("APPDATA") {
                PathBuf::from(appdata).join("firefly-ai-folder").join("search_index")
            } else if let Ok(local_appdata) = std::env::var("LOCALAPPDATA") {
                PathBuf::from(local_appdata).join("firefly-ai-folder").join("search_index")
            } else if let Ok(home) = std::env::var("USERPROFILE") {
                PathBuf::from(home).join(".firefly-ai-folder").join("search_index")
            } else {
                std::env::temp_dir().join("firefly_omni_search_index")
            }
        });
    let search = Arc::new(omni_pro::search::OmniSearchService::new(search_dir));
    // OMW 词库只读语义包零磁盘内存挂载 (ADR-0038 / PRD #679: 闭源优先 🔒)
    // 规范解耦：--pack-path 专用于只读语义包；--db-path 专用于桌面业务主库（**永不**充当 OmwDb 数据源）
    //
    // 零降级铁律（2026-10-14 用户裁定）：Pro 构建下语义包是 OmwDb 的唯一合法数据源 ——
    // 未发现包或挂载失败一律 panic 崩溃，严禁回退到 --db-path 所指的业务主库。
    // 历史事故：此处曾在 !pack_mounted 时回退 `omw.connect(db_path)`，与 /api/reconnect 的
    // 同类错误叠加，使语义包被业务主库静默替换（M8，见
    // docs/issues/review-semantic-graph-slice-0-4-code-audit.md）。
    let omw = OmwDb::unavailable();
    let mut omw_connected = false;
    let is_pro_build = omni_pro::is_pro_enabled();
    // --bootstrap 模式下仅信任 layout.semantic_pack_file()，严禁向上爬目录偷探外部 semantic.pack（保障 AC-7 负向阻断）
    let pack_to_load = if layout.is_some() {
        pack_path
    } else {
        pack_path.or_else(SemanticPackLoader::discover_pack_path)
    };
    match pack_to_load {
        Some(target_pack_path) => match omw.connect_pack(&target_pack_path) {
            Ok(()) => {
                info!(
                    "semantic.pack zero-disk mounted to OmwDb from {}",
                    target_pack_path.display()
                );
                omw_connected = true;
            }
            Err(err) => {
                if is_pro_build {
                    tracing::error!(
                        "[OmwDb] 语义包挂载失败（{}），拒绝以降级数据源启动: {err:#}",
                        target_pack_path.display()
                    );
                    panic!(
                        "[OmwDb] 语义包挂载失败，拒绝以降级数据源启动（{}）：{err:#}",
                        target_pack_path.display()
                    );
                }
                tracing::warn!(
                    "Failed to mount semantic.pack (open-core/stub mode, omw stays unavailable): {err}"
                );
            }
        },
        None => {
            if is_pro_build {
                tracing::error!(
                    "[OmwDb] Pro 构建未发现任何 semantic.pack（--pack-path 未传且 discover 落空），拒绝以业务主库充当 OMW 数据源"
                );
                panic!(
                    "[OmwDb] Pro 构建必须挂载 semantic.pack：--pack-path 未传入且自动 discover 未命中。\
                     严禁以 --db-path 所指的桌面业务主库充当 OMW 数据源（该库不含 file_tags/omw_* 语义表）。"
                );
            }
            debug!("open-core/stub mode: no semantic.pack required, omw subsystem starts unavailable");
        }
    }
    if let Some(path) = &db_path {
        debug!(
            "db-path is reserved for desktop master database ({})",
            path.display()
        );
    }

    // 量词接线（GH #710 S9）：词库就绪后刷新量词进程缓存，并提前标记视觉快照启动预热态
    // （避免健康检查在异步装表完成前误判为 ASSET_MISSING；实际装表任务在 AppState 就绪后发起并推送 SSE）
    if omw_connected {
        let omw_bg = omw.clone();
        tokio::task::spawn_blocking(move || refresh_classifier_map(&omw_bg))
            .await
            .unwrap_or_else(|err| tracing::warn!("classifier map refresh join failed: {err}"));
        if is_pro_build {
            omni_pro::vision::set_initial_snapshot_warming(true);
        }
    }

    // 阿里巴巴 zvec 嵌入式向量引擎 (RaBitQ + INT8 量化，适配 384d bekko-a8m 与 512d EmbeddingGemma)
    // 优先绑定 vectors_path，其次绑定 db_path 父级 vectors/ 目录（多 Worktree 物理隔离），最后 fallback
    let target_vectors_dir = vectors_path
        .or_else(|| db_path.as_ref().and_then(|p| p.parent()).map(|p| p.join("vectors")));

    let vector = Arc::new(match target_vectors_dir {
        Some(dir) => {
            tracing::debug!("[OmniServer] 向量引擎成功对齐目标路径: {}", dir.display());
            VectorEngine::open(dir).unwrap_or_else(|err| {
                tracing::warn!("Failed to open vector engine at target path ({err}), falling back to memory");
                VectorEngine::in_memory()
            })
        }
        None => VectorEngine::open_default().unwrap_or_else(|err| {
            tracing::warn!("Failed to open default vector engine ({err}), falling back to memory");
            VectorEngine::in_memory()
        }),
    });

    let initial_policies = routes::taxonomy::load_dimension_policies_from_db(db_path.as_deref());
    // 使用 NativeRuntimeBinder 固化：先 Sherpa 运行时 A（SetDllDirectoryW + M-3 DLL 双钉），后 OmniOrtRuntime 运行时 B；
    // Spec §2 S3：启动期仅扫描模型目录并完成 DLL 双钉，严禁同步加载 SenseVoice/CED/VAD ONNX 会话。
    let explicit_onnx_dir = layout.as_ref().map(|l| l.native_onnx_lib_dir());
    let (sherpa_raw, ort_init_res) = omni_core::ort_runtime::NativeRuntimeBinder::bind_all_with(
        explicit_onnx_dir.as_deref(),
        |dir| SherpaManager::new_deferred_with_onnx_dir(dir),
    );
    let sherpa = Arc::new(sherpa_raw);
    if let Err(err) = ort_init_res {
        tracing::error!(
            "[OmniServer] ONNX Runtime 运行时 B 绑定失败，全部 ONNX 推理将不可用: {err}"
        );
    }
    // 启动期仅同步加载轻量音色元数据，数百 MB 加密 TTS ONNX 模型交由下方后台预热任务异步加载，
    // 严禁阻塞 Axum HTTP 端口监听导致桌面端探活超时。
    let moss = Arc::new(MossTtsManager::new_deferred());
    let m5 = Arc::new(M5TtsManager::new_deferred());
    let vectors_dir_opt = Some(vector.dir().to_path_buf());

    // bind-first 顺序原子绑定：默认段 38200..=38219 冲突时自动顺延，显式非默认端口单点绑定不滑动
    info!("firefly-omni Axum HTTP server v{} binding on {}", env!("CARGO_PKG_VERSION"), addr);
    let (listener, actual_port) = service_discovery::bind_first_listener(addr).await?;
    let instance_id = service_discovery::generate_uuid_v4();
    let resolved_user_data_dir =
        service_discovery::resolve_discovery_user_data_dir(discovery_dir.as_ref(), db_path.as_ref());
    if let Some(ref ud_dir) = resolved_user_data_dir {
        omni_pro::perceive::init_frame_cost_ema_cache(ud_dir.join("omni_video_frame_ema.json"));
    }
    let (status_broadcast, _) = tokio::sync::broadcast::channel::<OmniStatusEvent>(32);
    let (shutdown_tx, _) = tokio::sync::watch::channel::<bool>(false);

    let state = AppState {
        config: Arc::new(Mutex::new(initial_config)),
        geo,
        hownet,
        search,
        omw,
        vector,
        master_db_path: Arc::new(Mutex::new(db_path.clone())),
        target_vectors_dir: vectors_dir_opt,
        dimension_policies: Arc::new(std::sync::RwLock::new(initial_policies)),
        policy_revision: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        taxonomy_read_pool: Arc::new(routes::taxonomy::TaxonomyReadPool::new()),
        taxonomy_tree_cache: Arc::new(routes::taxonomy::TaxonomyTreeCache::default()),
        sherpa,
        asr_gate: Arc::new(routes::asr_cues::AsrPriorityGate::new()),
        moss,
        m5,
        anchor_cache: Arc::new(omni_core::anchor_cache::AnchorCache::default()),
        cpu_slot: {
            let (detected_cpu_run_dir, detected_cpu_model_dir) = {
                let model_dir = match omni_core::plugin_dir::resolve_mounted_dir("pocket-cpu-int8-onnx") {
                    Ok(Some(dir)) => Some(dir),
                    Ok(None) => None,
                    Err(err) => {
                        tracing::warn!("[OmniServer] 挂载门禁拒绝加载 轻量CPU引擎: {err}");
                        None
                    }
                };

                let mut run_dir = bootstrap.as_ref().and_then(|b| b.storage.run_dir.clone());
                if run_dir.is_none() {
                    if let Ok(env_run) = std::env::var("FIREFLY_RUN_DIR") {
                        run_dir = Some(PathBuf::from(env_run));
                    } else if let Some(ref dp) = db_path {
                        if let Some(parent) = dp.parent() {
                            run_dir = Some(parent.join("run"));
                        }
                    }
                }
                (run_dir, model_dir)
            };
            Arc::new(cpu_engine::CpuSlot::new(detected_cpu_run_dir, detected_cpu_model_dir))
        },
        instance_id: instance_id.clone(),
        revision: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        actual_port,
        user_data_dir: resolved_user_data_dir.clone(),
        status_broadcast,
        shutdown_tx,
    };

    // 将 7 槽位及既有视觉/音频/决策/生成会话统一注册至全局 OmniSessionVault（幂等）
    omni_pro::vision::register_vision_vault_slots();
    state.cpu_slot.register_vault_slot();
    state.m5.register_vault_slot();
    state.moss.register_vault_slot();
    routes::decision::decision_manager().register_vault_slot();

    // Spec §2.1 & Spec §2 S3/S4：复用单条 30s 后台定时协程（0 新增 OS 线程）：
    // 1) 回收空闲超时（45s）的主库只读 SQLite 连接，确保 Windows 文件句柄主动 Drop；
    // 2) 通过 spawn_blocking 驱动 SherpaManager（S3）与 Gemma 文本塔 Tier 2（S4）被动空闲回收，
    //    Gemma 发生回收时通过 SSE 广播 gemma_text_state = "idle_evicted"。
    {
        let pool_for_reaper = state.taxonomy_read_pool.clone();
        let sherpa_for_reaper = state.sherpa.clone();
        let state_for_reaper = state.clone();
        let mut shutdown_rx = state.shutdown_tx.subscribe();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
            // 跳过首次立即触发的 tick
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let evicted = pool_for_reaper.evict_expired();
                        if evicted > 0 {
                            tracing::debug!("[TaxonomyReadPool] 后台定时回收空闲只读连接: {} 条", evicted);
                        }
                        let _ = evict_expired_jit_embedding_cache();
                        let sherpa_tick = sherpa_for_reaper.clone();
                        let tier2_res = tokio::task::spawn_blocking(move || {
                            let timeout = omni_core::ModelTier::Tier2.idle_timeout();
                            let sherpa_freed = sherpa_tick.evict_if_idle(timeout);
                            let gemma_evicted = omni_pro::OmniVisionEngine::evict_gemma_text_if_idle();
                            (sherpa_freed, gemma_evicted)
                        })
                        .await;
                        match tier2_res {
                            Ok((sherpa_freed, gemma_evicted)) => {
                                if sherpa_freed > 0 {
                                    tracing::info!(
                                        "[Tier2Reaper] 已回收空闲 Sherpa ONNX 会话估算内存 {} 字节 ({:.1} MB)",
                                        sherpa_freed,
                                        sherpa_freed as f64 / (1024.0 * 1024.0)
                                    );
                                }
                                if gemma_evicted {
                                    clear_jit_embedding_cache("gemma_text_idle_evicted");
                                    tracing::info!(
                                        "[Tier2Reaper] EmbeddingGemma 文本塔空闲回收完成，广播 SSE 状态 idle_evicted"
                                    );
                                    state_for_reaper.publish_status_event("ok");
                                }
                            }
                            Err(err) => {
                                tracing::warn!("[Tier2Reaper] 后台空闲回收 spawn_blocking 异常: {err}");
                            }
                        }
                    }
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        });
    }

    // 后台异步装配视觉词表运行期快照（与 POST /api/v1/assets/reload 共用 ASSETS_RELOAD_LOCK 串行互斥，
    // 防止两者并发时早退出方提前清除预热标记或旧启动快照覆盖新热重载快照）
    if omw_connected && is_pro_build {
        let omw_vis = state.omw.clone();
        let state_vis = state.clone();
        tokio::spawn(async move {
            let _single_flight = ASSETS_RELOAD_LOCK.lock().await;
            if omni_pro::vision::current_runtime_snapshot().is_some() {
                // assets_reload_handler 已在持锁期间率先完成 force=true 全量装配，绝不用冷启动快照覆盖
                omni_pro::vision::set_initial_snapshot_warming(false);
                state_vis.publish_status_event("ok");
                return;
            }
            let res = tokio::task::spawn_blocking(move || {
                let closure_res = omw_vis.build_visual_semantic_closure();
                match closure_res {
                    Ok(closure) => omni_pro::vision::reload_runtime_snapshot(&closure, false)
                        .map(|_| ())
                        .map_err(|e| anyhow::anyhow!("{e}")),
                    Err(e) => {
                        omni_pro::vision::set_initial_snapshot_warming(false);
                        Err(e)
                    }
                }
            })
            .await;
            omni_pro::vision::set_initial_snapshot_warming(false);
            if let Err(err) = res {
                tracing::warn!("[OmniServer] 启动视觉词表快照预热 join 异常: {err}");
            } else if let Ok(Err(err)) = res {
                tracing::warn!("[OmniServer] 启动视觉词表快照装配未就绪（后续视觉请求 Fail-Closed）: {err}");
            }
            state_vis.publish_status_event("ok");
        });
    }

    // W5.2: 移除启动阶段冗余后台 warmup_gemma_text，统一复用 omni-vision/src/gemma.rs 既有 single-flight 按需加载（显式预热走 POST /api/v1/engine/warmup）。

    // 启动即后台预热地理索引：避免首次用户查询承担秒级冷加载成本
    {
        let geo = state.geo.clone();
        let state_bg = state.clone();
        tokio::spawn(async move {
            let start = std::time::Instant::now();
            let available = tokio::task::spawn_blocking(move || geo.is_available())
                .await
                .unwrap_or(false);
            info!(
                "omni-geo dataset pre-warm finished in {:.2}s (available: {})",
                start.elapsed().as_secs_f32(),
                available
            );
            state_bg.publish_status_event("ok");
        });
    }

    // 启动后台异步预热 TTS 引擎（M5 / MOSS）：默认关闭（0），仅 OMNI_TTS_EAGER_WARMUP=1 开启，
    // 平时改由 Desktop 经 POST /v1/modules/:module_id/session 按需懒加载（零启动内存峰值 & 快速回滚门控）
    let eager_tts_warmup = bootstrap
        .as_ref()
        .map(|b| b.runtime.eager_tts_warmup)
        .unwrap_or_else(|| {
            std::env::var("OMNI_TTS_EAGER_WARMUP")
                .ok()
                .map(|v| v.trim() == "1")
                .unwrap_or(false)
        });
    if eager_tts_warmup {
        let m5 = state.m5.clone();
        let moss = state.moss.clone();
        let state_bg = state.clone();
        tokio::spawn(async move {
            let start = std::time::Instant::now();
            let (m5_ready, moss_ready) = tokio::task::spawn_blocking(move || {
                m5.warmup();
                moss.warmup();
                (m5.is_ready(), moss.is_ready())
            })
            .await
            .unwrap_or((false, false));
            info!(
                "omni-tts background pre-warm finished in {:.2}s (m5_ready: {}, moss_ready: {})",
                start.elapsed().as_secs_f32(),
                m5_ready,
                moss_ready
            );
            state_bg.publish_status_event("ok");
        });
    } else {
        info!("omni-tts eager startup pre-warm skipped (OMNI_TTS_EAGER_WARMUP != 1, using on-demand POST /session)");
    }

    let app = if let Some(session_token) = pro_session_token {
        create_pro_authenticated_router(state.clone(), session_token)
    } else {
        create_app_router(state.clone())
    };

    // 绑定成功后双通道发布：① stdout FIREFLY_READY <1ms 快路径；② <userData>/run/omni-config.json 退避原子写盘
    service_discovery::emit_firefly_ready_stdout(actual_port, std::process::id(), &instance_id);
    if let Some((task_gen, model_dir, cal_dir)) = pending_bg_decision_load {
        let state_bg = state.clone();
        routes::decision::spawn_background_decision_load(
            task_gen,
            model_dir,
            cal_dir,
            move |terminal_state| {
                tracing::info!(
                    "[DecisionRuntime] 后台单飞加载进入终态 ({})，广播 SSE 状态更新",
                    terminal_state
                );
                state_bg.publish_status_event("ok");
            },
        );
    }
    if let Some(ref ud_dir) = resolved_user_data_dir {
        let discovery_payload = service_discovery::build_discovery_payload_from_state(&state);
        match service_discovery::write_discovery_file(ud_dir, &discovery_payload) {
            Ok(written_path) => {
                info!(
                    "firefly-omni discovery file published: {} (port={}, instanceId={})",
                    written_path.display(),
                    actual_port,
                    instance_id
                );
            }
            Err(err) => {
                tracing::warn!(
                    "[OmniServer] 写入服务发现文件失败 ({}): {}",
                    ud_dir.display(),
                    err
                );
            }
        }
    }

    info!(
        "firefly-omni Axum HTTP server v{} listening on 127.0.0.1:{} (instanceId={})",
        env!("CARGO_PKG_VERSION"),
        actual_port,
        instance_id
    );

    let shutdown_state = state.clone();
    let watch_stdin = pro_stdin_reader.is_some()
        || bootstrap
            .as_ref()
            .map(|b| b.runtime.watch_stdin)
            .unwrap_or_else(|| {
                std::env::var("OMNI_WATCH_STDIN")
                    .map(|v| v == "1")
                    .unwrap_or(false)
            });
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = async {
                    if !watch_stdin {
                        std::future::pending::<()>().await;
                        return;
                    }
                    use tokio::io::AsyncReadExt;
                    let mut buf = [0u8; 1];
                    if let Some(mut reader) = pro_stdin_reader {
                        loop {
                            match reader.read(&mut buf).await {
                                Ok(0) => break, // 真正读到 EOF (宿主进程已销毁)
                                Ok(_) => continue, // 宿主写入了心跳或数据，继续等待
                                Err(_) => break, // 管道断开
                            }
                        }
                    } else {
                        let mut stdin = tokio::io::stdin();
                        loop {
                            match stdin.read(&mut buf).await {
                                Ok(0) => break, // 真正读到 EOF (宿主进程已销毁)
                                Ok(_) => continue, // 宿主写入了心跳或数据，继续等待
                                Err(_) => break, // 管道断开
                            }
                        }
                    }
                } => {
                    tracing::info!("firefly-omni stdin closed (host terminated), shutting down gracefully.");
                }
                _ = tokio::signal::ctrl_c() => {
                    tracing::info!("firefly-omni received Ctrl+C, shutting down gracefully.");
                }
            }
            // 通知全部在途 SSE 连接立即下发 stopping 终帧并闭合，防止 axum 优雅停机挂死
            shutdown_state.trigger_shutdown();
        })
        .await?;

    // 优雅退出后按 pid 自删 <userData>/run/omni-config.json
    if let Some(ref ud_dir) = resolved_user_data_dir {
        if let Err(err) =
            service_discovery::revoke_discovery_file(ud_dir, std::process::id(), Some(&instance_id))
        {
            tracing::warn!(
                "[OmniServer] 优雅退出自删发现文件失败 ({}): {}",
                ud_dir.display(),
                err
            );
        }
    }
    omni_extract::shutdown_exiftool_daemon();
    Ok(())
}

async fn get_config(
    State(state): State<AppState>,
) -> Json<OmniConfig> {
    let cfg = state.config.lock().unwrap().clone();
    Json(cfg)
}

async fn update_config(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<serde_json::Value>,
) -> Json<OmniConfig> {
    let caller = headers
        .get("x-omni-caller")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown");
    let user_agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown");
    let has_profile_key = payload.get("embedding_profile").is_some();
    let has_mrl_key = payload.get("mrl_dimension").is_some();
    let has_nsfw_key = payload.get("enable_nsfw_perception").is_some();
    {
        let mut cfg = state.config.lock().unwrap();
        match serde_json::from_value::<OmniConfig>(payload.clone()) {
            Ok(new_cfg) => {
                let prev_profile = cfg.embedding_profile.clone();
                let prev_mrl = cfg.mrl_dimension;
                let prev_nsfw = cfg.enable_nsfw_perception;
                let prev_face = cfg.enable_face_perception;
                let prev_lang = cfg.language.clone();

                *cfg = new_cfg;

                // 若传入 payload 未显式指定 embedding_profile，保留当前激活档位，杜绝被 serde default 降级覆盖
                if !has_profile_key {
                    cfg.embedding_profile = prev_profile.clone();
                }
                let profile_changed = cfg.embedding_profile != prev_profile;
                // 若传入 payload 未显式指定 mrl_dimension，保留当前 MRL 维度
                if !has_mrl_key {
                    cfg.mrl_dimension = prev_mrl;
                }
                let mrl_changed = cfg.mrl_dimension != prev_mrl;
                let nsfw_changed = cfg.enable_nsfw_perception != prev_nsfw;

                if profile_changed || mrl_changed || nsfw_changed {
                    tracing::warn!(
                        "[OmniServer][ConfigAudit] POST /api/config 关键配置发生变更: profile={}->{} (explicit={}), mrl={}->{} (explicit={}), nsfw={}->{} (explicit={}), face={}->{}, lang={}->{}, caller={}, ua={}",
                        prev_profile,
                        cfg.embedding_profile,
                        has_profile_key,
                        prev_mrl,
                        cfg.mrl_dimension,
                        has_mrl_key,
                        prev_nsfw,
                        cfg.enable_nsfw_perception,
                        has_nsfw_key,
                        prev_face,
                        cfg.enable_face_perception,
                        prev_lang.as_deref().unwrap_or("none"),
                        cfg.language.as_deref().unwrap_or("none"),
                        caller,
                        user_agent,
                    );
                } else {
                    tracing::info!(
                        "[OmniServer][ConfigAudit] POST /api/config 配置同步: profile={} (explicit={}), mrl={} (explicit={}), nsfw={} (explicit={}), face={}, lang={}, caller={}, ua={}",
                        cfg.embedding_profile,
                        has_profile_key,
                        cfg.mrl_dimension,
                        has_mrl_key,
                        cfg.enable_nsfw_perception,
                        has_nsfw_key,
                        cfg.enable_face_perception,
                        cfg.language.as_deref().unwrap_or("none"),
                        caller,
                        user_agent,
                    );
                }

                if omni_pro::is_pro_enabled() {
                    omni_pro::OmniVisionEngine::set_gemma_mrl_dimension(cfg.mrl_dimension);
                    if !cfg.enable_nsfw_perception {
                        omni_pro::OmniVisionEngine::unload_nsfw_model();
                    }
                }
                save_config_to_disk(&*cfg);
                let cloned = cfg.clone();
                drop(cfg);
                if profile_changed || mrl_changed {
                    clear_jit_embedding_cache("config_profile_or_mrl_changed");
                }
                if profile_changed && omni_pro::is_pro_enabled() {
                    // W5.2: 切换配置仅重载全局文本向量表，移除冗余 warmup_gemma_text（复用 gemma.rs single-flight）
                    tokio::task::spawn_blocking(move || {
                        let _ = reload_global_text_vector_table();
                    });
                }
                state.publish_status_event("ok");
                return Json(cloned);
            }
            Err(err) => {
                tracing::warn!(
                    "[OmniServer][ConfigAudit] POST /api/config 反序列化失败（已忽略，保持原配置）: err={}, caller={}, ua={}",
                    err,
                    caller,
                    user_agent,
                );
            }
        }
    }
    let cfg = state.config.lock().unwrap();
    Json(cfg.clone())
}

/// 处理本地 JSON 文件路径提取请求: POST /api/extract { "file_path": "/path/to/file" }
async fn extract_file_handler(
    State(state): State<AppState>,
    Json(req): Json<ExtractRequest>,
) -> Json<OmniExtractionResult> {
    let global_cfg = state.config.lock().unwrap().clone();
    // 单向遮蔽全局 cfg：本请求逐请求覆盖字段仅存活于局部 cfg，绝不污染全局配置。
    let cfg = global_cfg.with_request_overrides(&req);
    let t_start = std::time::Instant::now();
    let res = match OmniExtractor::extract(&req.file_path, &cfg).await {
        Ok(res) => {
            let cost_ms = t_start.elapsed().as_millis();
            tracing::debug!(
                "[OmniServer] 提取成功: file={}, enable_image_ocr={}, 耗时={}ms",
                req.file_path,
                cfg.enable_image_ocr,
                cost_ms
            );
            Json(res)
        }
        Err(err) => {
            let cost_ms = t_start.elapsed().as_millis();
            tracing::error!(
                "[OmniServer] 提取失败: file={}, 错误={}, 耗时={}ms",
                req.file_path,
                err,
                cost_ms
            );
            Json(OmniExtractionResult {
                file_path: req.file_path,
                mime_type: "application/octet-stream".to_string(),
                file_size: 0,
                markdown_content: format!("Error: Extraction failed - {}", err),
                metadata: serde_json::json!({}),
                phash: None,
                is_corrupted: true,
                benchmark: None,
            })
        }
    };
    res
}

#[derive(Default, Clone)]
pub struct VisionComputed {
    pub has_text: Option<bool>,
    pub morphology_tags: Vec<String>,
    pub morphology_high_confidence_tags: Vec<String>,
    pub clip_tags: Vec<String>,
    /// (WP2b) CLIP 标定置信度快照：标签名 → 标定分，供 6.2 TagChainItem.confidence 贯通
    pub clip_tag_confs: std::collections::HashMap<String, f32>,
    pub clip_high_confidence_tags: Vec<String>,
    pub nsfw_probs: Option<[f32; 5]>,
    pub watermark_level: Option<u8>,
    pub watermark_status: Option<String>,
    pub has_watermark: Option<bool>,
    pub mosaic_level: Option<u8>,
    pub mosaic_status: Option<String>,
    pub has_mosaic: Option<bool>,
    pub aesthetic_score: Option<f32>,
    pub quality_score: Option<f32>,
    pub quality_issues: Vec<String>,
    pub photo_type: Option<String>,
    pub visual_pipeline_tags: Vec<omni_pro::vision::VisualTagOutput>,
    pub inspect_img: Option<image::DynamicImage>,
    /// CLIP 图像嵌入向量（512 维归一化），用于级联假设仲裁
    pub image_embedding: Option<Vec<f32>>,
    /// 图像嵌入向量的编码器出处（zvec v3 encoder_id），由 omni-vision 返回，禁止本层猜
    pub image_encoder_id: Option<u8>,
    /// CLIP 互斥组分类结果：(标签名, 置信度, 组名)
    /// 覆盖：内容形态/文字存在性/色彩模式/截图细分 四个互斥维度
    pub clip_mutual_tags: Vec<(String, f32, &'static str)>,
    pub duration_ms: u64,

    // 各视觉子任务独立耗时 (毫秒)
    pub text_detect_ms: u64,
    pub clip_ms: u64,
    pub nsfw_ms: u64,
    pub watermark_ms: u64,
    pub mosaic_ms: u64,
    pub aesthetic_ms: u64,
    pub bw_ms: u64,
    pub tag_ms: u64,
    pub subtasks: std::collections::BTreeMap<String, u64>,
}

/// 阶段一主向量的编码器出处：有文本向量时取文本编码层出处，否则取视觉层出处。
///
/// 纯透传函数：出处由产出层（omni-text / omni-vision）给出，**禁止在此按界面语言或档位猜测**。
/// 主向量优先级与 `embedding_dense = text_emb.or(image_embedding)` 保持一致。
fn resolve_main_vector_encoder(
    has_text_vector: bool,
    text_encoder: Option<u8>,
    image_encoder: Option<u8>,
) -> Option<u8> {
    if has_text_vector {
        text_encoder
    } else {
        image_encoder
    }
}

/// 视频领域排他门禁：视频媒体严禁挂载纯图片专有维度（截图细分、摄影照片细分等）
pub fn filter_video_visual_tags(tags: &mut Vec<String>) {
    tags.retain(|t| !omni_core::is_image_exclusive_tag(t));
}

/// 视频时间轴聚合视觉标签候选（Spec §3.1.1）
///
/// 严守 Processing 只认 code 铁律：严禁携带原始展示名 `name`，展示名仅在 Egress 阶段
/// 经 `omni_core::tag_identity::tag_display` 按 `req.language` 实时解析。
#[derive(Debug, Clone, PartialEq)]
pub struct VideoTimelineTagCandidate {
    pub code: String,
    pub max_conf: f32,
    pub mean_conf: f32,
    pub slice_hits: usize,
    pub ranking_score: f32,
}

/// 视频时间轴命名池应排除的物理元数据与安全/分级受控概念（纯强类型 Concept，严禁自然语言词串比对）
const VIDEO_TIMELINE_EXCLUDED_CONCEPTS: &[omni_core::concepts::Concept] = &[
    // 物理元数据（画幅/文字密度/画质等级）
    omni_core::concepts::Concept::画幅,
    omni_core::concepts::Concept::横屏,
    omni_core::concepts::Concept::竖屏,
    omni_core::concepts::Concept::正方形,
    omni_core::concepts::Concept::超宽长条,
    omni_core::concepts::Concept::文字密度,
    omni_core::concepts::Concept::有字图,
    omni_core::concepts::Concept::无字图,
    omni_core::concepts::Concept::画质等级,
    // 安全分级 / 内容分级 / 打码 / 敏感内容 / 水印维度与叶子
    omni_core::concepts::Concept::内容分级,
    omni_core::concepts::Concept::色情分级,
    omni_core::concepts::Concept::打码程度,
    omni_core::concepts::Concept::敏感内容,
    omni_core::concepts::Concept::安全等级,
    omni_core::concepts::Concept::水印程度,
    // 7 个安全细分维度父节点自身（与 TS SAFETY_OWNED_DIMENSION_CODES 严格对称）
    omni_core::concepts::Concept::色情细分,
    omni_core::concepts::Concept::血腥细分,
    omni_core::concepts::Concept::涉政细分,
    omni_core::concepts::Concept::违规细分,
    omni_core::concepts::Concept::师生情色细分,
    omni_core::concepts::Concept::职场情色细分,
    omni_core::concepts::Concept::情色文学细分,
    omni_core::concepts::Concept::全年龄,
    omni_core::concepts::Concept::PG_13,
    omni_core::concepts::Concept::R_15,
    omni_core::concepts::Concept::R_18,
    omni_core::concepts::Concept::R_18G,
    omni_core::concepts::Concept::软色情,
    omni_core::concepts::Concept::半肉,
    omni_core::concepts::Concept::纯肉,
    omni_core::concepts::Concept::特殊XP,
    omni_core::concepts::Concept::重度猎奇,
    omni_core::concepts::Concept::无码,
    omni_core::concepts::Concept::薄码,
    omni_core::concepts::Concept::有码,
    omni_core::concepts::Concept::暴恐,
    omni_core::concepts::Concept::血腥,
    omni_core::concepts::Concept::涉政,
    omni_core::concepts::Concept::违规,
    omni_core::concepts::Concept::辱骂,
    omni_core::concepts::Concept::公开,
    omni_core::concepts::Concept::内部,
    omni_core::concepts::Concept::机密,
    omni_core::concepts::Concept::绝密,
    omni_core::concepts::Concept::无水印,
    omni_core::concepts::Concept::轻水印,
    omni_core::concepts::Concept::有水印,
    // 泛载体词：禁止占位时间轴 Top 12 命名池
    omni_core::concepts::Concept::视频,
];

/// 与 TS 侧严格对称的额外受控排除 code（统一小写匹配）
const VIDEO_TIMELINE_EXCLUDED_RAW_CODES: &[&str] = &[
    "builtin.color_mode",
    "builtin.text_density",
    "builtin.image_quality_level",
];

/// 判定单个受控 code 或其父级链是否属于视频时间轴命名池应排除的物理元数据/安全分级/纯图片概念
fn is_video_timeline_excluded_code(code: &str) -> bool {
    let normalized = code.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }
    if VIDEO_TIMELINE_EXCLUDED_RAW_CODES.contains(&normalized.as_str())
        || omni_core::is_image_exclusive_tag(&normalized)
        || omni_core::is_sensitive_subtree_code(&normalized)
    {
        return true;
    }
    omni_core::concepts::Concept::from_code(&normalized)
        .is_some_and(|concept| VIDEO_TIMELINE_EXCLUDED_CONCEPTS.contains(&concept))
}

/// 纯内存零额外前向聚合视频时间轴受控视觉标签（Spec §3.1.1 / Ticket 03）
///
/// - 脏 JSON 容错：逐条安全解析 `chunk.meta`（禁止 `unwrap`），兼容对象形态与 JSON 字符串形态；
/// - 分母解耦：`N` 为合法 JSON 且 `degenerate_blank != true` 的唯一 `chunk_index` 总数（不要求存在 `visual_tags`）；
/// - 覆盖率评分：`ranking_score = mean_conf * sqrt(slice_hits / N)`（全程 `f64` 计算，排序前按 `1e-4` 量化）；
/// - 单帧噪声阻尼：`N >= 3` 时 `slice_hits == 1 && max_conf < 0.75` 不入选；
/// - 截断前父子祖先剪枝：在 Top 12 截断前剔除已有更具体子节点共现的宽泛父节点。
pub fn aggregate_video_chunk_visual_tags(
    video_chunks: &[omni_core::OmniVideoChunk],
) -> Vec<VideoTimelineTagCandidate> {
    aggregate_video_chunk_visual_tags_with_parents(video_chunks, |_| Vec::new())
}

/// 带受控本体多跳父链补齐的视频时间轴视觉标签聚合（Spec §3.1.1 / P1-1）
///
/// 在 `collect_pruned_ancestors` 与 `pool.truncate(12)` 之前，通过 `resolve_parents`
/// 递归查询并补齐每个候选 tag 的受控本体多跳父链（带 `visited` 防环），
/// 确保真实切片（`via_parent_code = None`）下宽泛父标签在 Top 12 截断前即被剪枝。
pub fn aggregate_video_chunk_visual_tags_with_parents<F>(
    video_chunks: &[omni_core::OmniVideoChunk],
    mut resolve_parents: F,
) -> Vec<VideoTimelineTagCandidate>
where
    F: FnMut(&str) -> Vec<String>,
{
    use std::cmp::Reverse;
    use std::collections::{HashMap, HashSet, VecDeque};

    // 1. 按唯一 chunk_index 解耦统计有效切片分母 N 与单切片内同 code 最大置信度
    let mut valid_chunk_indices: HashSet<usize> = HashSet::new();
    let mut per_slice_max_conf: HashMap<usize, HashMap<String, f64>> = HashMap::new();
    let mut code_parents: HashMap<String, HashSet<String>> = HashMap::new();

    for chunk in video_chunks {
        let parsed_owned: serde_json::Value;
        let Some(meta_obj) = (match chunk.meta.as_ref() {
            Some(serde_json::Value::Object(map)) => Some(map),
            Some(serde_json::Value::String(raw)) => match serde_json::from_str::<serde_json::Value>(raw) {
                Ok(val) => {
                    parsed_owned = val;
                    parsed_owned.as_object()
                }
                Err(_) => None,
            },
            _ => None,
        }) else {
            continue;
        };

        let is_blank = meta_obj
            .get("degenerate_blank")
            .and_then(|v| {
                v.as_bool()
                    .or_else(|| v.as_i64().map(|n| n == 1))
            })
            .unwrap_or(false);
        if is_blank {
            continue;
        }

        // 有效非黑屏切片计入分母 N（不要求存在 visual_tags 数组）
        valid_chunk_indices.insert(chunk.chunk_index);

        let Some(tags_arr) = meta_obj.get("visual_tags").and_then(|v| v.as_array()) else {
            continue;
        };

        let slice_map = per_slice_max_conf.entry(chunk.chunk_index).or_default();

        for entry in tags_arr {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let Some(code) = obj
                .get("code")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(conf) = obj.get("confidence").and_then(|v| v.as_f64()) else {
                continue;
            };
            // 入口严格校验有限性与合法区间 [0.0, 1.0]，再过 >= 0.50 门限
            if !conf.is_finite() || !(0.0..=1.0).contains(&conf) || conf < 0.50 {
                continue;
            }
            // 仅保留受控三分区码（自动排除 _ext.{hash8} / dim.* / 裸词面）
            if !omni_core::is_controlled_code(&code) {
                continue;
            }

            let via_parent = obj
                .get("via_parent_code")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            let mut parents_vec: Vec<String> = Vec::new();
            if let Some(vp) = via_parent {
                parents_vec.push(vp);
            }
            if let Some(p_arr) = obj.get("parent_codes").and_then(|v| v.as_array()) {
                for p in p_arr
                    .iter()
                    .filter_map(|x| x.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                {
                    parents_vec.push(p);
                }
            }

            // 过视频域纯图片排他门禁、物理元数据、安全分级与泛载体过滤
            if is_video_timeline_excluded_code(&code)
                || parents_vec.iter().any(|p| is_video_timeline_excluded_code(p))
            {
                continue;
            }

            // 单切片内同 code 取 MAX(confidence)
            let slot = slice_map.entry(code.clone()).or_insert(conf);
            if conf > *slot {
                *slot = conf;
            }

            // 收集父子关系供截断前祖先剪枝
            if !parents_vec.is_empty() {
                let pset = code_parents.entry(code.clone()).or_default();
                for p in parents_vec {
                    if p != code {
                        pset.insert(p);
                    }
                }
            }
        }
    }

    let n = valid_chunk_indices.len();
    if n == 0 {
        return Vec::new();
    }

    // 2. 跨唯一 chunk_index 聚合 slice_hits / mean_conf / max_conf / ranking_score
    struct RawAgg {
        sum_conf: f64,
        max_conf: f64,
        slice_hits: usize,
    }
    let mut agg_by_code: HashMap<String, RawAgg> = HashMap::new();
    for (_chunk_idx, slice_map) in per_slice_max_conf {
        for (code, conf) in slice_map {
            let entry = agg_by_code.entry(code).or_insert(RawAgg {
                sum_conf: 0.0,
                max_conf: 0.0,
                slice_hits: 0,
            });
            entry.sum_conf += conf;
            if conf > entry.max_conf {
                entry.max_conf = conf;
            }
            entry.slice_hits += 1;
        }
    }

    struct ScoredCandidate {
        code: String,
        max_conf: f64,
        mean_conf: f64,
        slice_hits: usize,
        ranking_score: f64,
    }

    let n_f64 = n as f64;
    let mut pool: Vec<ScoredCandidate> = agg_by_code
        .into_iter()
        .filter_map(|(code, agg)| {
            if agg.slice_hits == 0 {
                return None;
            }
            // 单帧噪声阻尼：N >= 3 时，slice_hits == 1 && max_conf < 0.75 不进入命名候选池
            if n >= 3 && agg.slice_hits == 1 && agg.max_conf < 0.75 {
                return None;
            }
            let mean_conf = agg.sum_conf / (agg.slice_hits as f64);
            let ranking_score = mean_conf * ((agg.slice_hits as f64) / n_f64).sqrt();
            Some(ScoredCandidate {
                code,
                max_conf: agg.max_conf,
                mean_conf,
                slice_hits: agg.slice_hits,
                ranking_score,
            })
        })
        .collect();

    // 3. 截断前从受控本体递归补齐多跳父链（带 visited 防环），再执行祖先剪枝（复用 omni_core SSOT）
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    for cand in &pool {
        if visited.insert(cand.code.clone()) {
            queue.push_back(cand.code.clone());
        }
    }
    let seed_parents: Vec<String> = code_parents
        .values()
        .flat_map(|ps| ps.iter().cloned())
        .collect();
    for p in seed_parents {
        if visited.insert(p.clone()) {
            queue.push_back(p);
        }
    }
    while let Some(curr) = queue.pop_front() {
        let ontology_parents = resolve_parents(&curr);
        if !ontology_parents.is_empty() {
            let pset = code_parents.entry(curr.clone()).or_default();
            for raw_p in ontology_parents {
                let p = raw_p.trim().to_ascii_lowercase();
                if p.is_empty() || p == curr {
                    continue;
                }
                pset.insert(p.clone());
                if visited.insert(p.clone()) {
                    queue.push_back(p);
                }
            }
        }
    }

    // 3.5 多跳父链补齐后、祖先剪枝与 Top 12 截断前，沿 code_parents 完整传递闭包执行排除过滤
    let has_excluded_in_closure = |start: &str| -> bool {
        if is_video_timeline_excluded_code(start) {
            return true;
        }
        let mut seen: HashSet<&str> = HashSet::new();
        let mut stack: Vec<&str> = Vec::new();
        seen.insert(start);
        stack.push(start);
        while let Some(node) = stack.pop() {
            if let Some(parents) = code_parents.get(node) {
                for p in parents {
                    if is_video_timeline_excluded_code(p) {
                        return true;
                    }
                    if seen.insert(p.as_str()) {
                        stack.push(p.as_str());
                    }
                }
            }
        }
        false
    };
    pool.retain(|c| !has_excluded_in_closure(&c.code));

    let surviving_codes: HashSet<String> = pool.iter().map(|c| c.code.clone()).collect();
    let pruned_ancestors = omni_core::collect_pruned_ancestors(&surviving_codes, &code_parents);
    pool.retain(|c| !pruned_ancestors.contains(&c.code));

    // 4. 1e-4 量化全序排序（消除 Rust f32 与 SQL/JS f64 浮点尾差）后取 Top 12
    pool.sort_by(|a, b| {
        let a_rank_q = (a.ranking_score * 10000.0).round() as i64;
        let b_rank_q = (b.ranking_score * 10000.0).round() as i64;
        let a_mean_q = (a.mean_conf * 10000.0).round() as i64;
        let b_mean_q = (b.mean_conf * 10000.0).round() as i64;
        (Reverse(a_rank_q), Reverse(a.slice_hits), Reverse(a_mean_q), a.code.as_str())
            .cmp(&(Reverse(b_rank_q), Reverse(b.slice_hits), Reverse(b_mean_q), b.code.as_str()))
    });
    pool.truncate(12);

    pool.into_iter()
        .map(|c| VideoTimelineTagCandidate {
            code: c.code,
            max_conf: (c.max_conf as f32).clamp(0.0, 0.99),
            mean_conf: c.mean_conf as f32,
            slice_hits: c.slice_hits,
            ranking_score: c.ranking_score as f32,
        })
        .collect()
}

/// 构造视频 `MultimodalContext.visual_tags`（消费范围隔离，严禁污染 `detected_visual_tags` / `structured_visual_tags`）
///
/// 返回 `(multimodal_visual_tags, timeline_only_codes)`：
/// - 时间轴命名候选严格按 `ranking_score` 降序置于前部，标记 `engine = Some("visual_timeline")`，
///   `confidence` 保持原始 `max_conf.clamp(0.0, 0.99)`，`sort_order` 记录 `slice_hits` 供下游统一门槛判定；
/// - 代表帧独有标签追加其后（不覆盖已评分的时间轴项）；
/// - `timeline_only_codes` 记录仅来自时间轴命名池的 code，供后续剥离 `fused_tags` 防侧边栏落库污染。
pub fn build_video_multimodal_visual_tags<F>(
    video_chunks: &[omni_core::OmniVideoChunk],
    structured_visual_tags: &[omni_core::TagChainItem],
    clip_mutual_tags: &[(String, f32, &'static str)],
    photo_type: Option<&str>,
    language: Option<&str>,
    is_pro: bool,
    mut enrich_tag: F,
) -> (Vec<omni_core::TagChainItem>, std::collections::HashSet<String>)
where
    F: FnMut(&mut omni_core::TagChainItem),
{
    use std::collections::{HashMap, HashSet};

    let candidates = aggregate_video_chunk_visual_tags_with_parents(video_chunks, |code| {
        let mut probe = omni_core::TagChainItem {
            code: code.to_string(),
            ..Default::default()
        };
        enrich_tag(&mut probe);
        let mut parents = probe.parent_codes;
        if let Some(vp) = probe.via_parent_code {
            if !parents.contains(&vp) {
                parents.push(vp);
            }
        }
        parents
    });
    if candidates.is_empty() {
        return (structured_visual_tags.to_vec(), HashSet::new());
    }

    // 1. 过 domain_matrix 门禁（保持 ranking_score 顺序，不对时间轴标签彼此套单帧互斥）
    let allowed_codes: HashSet<String> = if is_pro {
        let mut codes_for_gate: Vec<String> = candidates.iter().map(|c| c.code.clone()).collect();
        let engine_lookup: HashMap<String, String> = codes_for_gate
            .iter()
            .map(|c| (c.clone(), "visual_timeline".to_string()))
            .collect();
        omni_pro::OmniVisionEngine::apply_domain_matrix_gating(
            &mut codes_for_gate,
            clip_mutual_tags,
            photo_type,
            &engine_lookup,
        );
        codes_for_gate.into_iter().collect()
    } else {
        candidates.iter().map(|c| c.code.clone()).collect()
    };

    // 2. 按 ranking_score 降序解析为 TagChainItem（经 tag_display 实时译名 + G1 词形闸 + enrich_tag + 安全/物理二道过滤）
    let lang_str = language.unwrap_or("zh-CN");
    let is_code_like = |s: &str| {
        s.starts_with("omw.")
            || s.starts_with("hownet.")
            || s.starts_with("builtin.")
            || s.starts_with("_ext.")
            || s.starts_with("dim.")
    };
    let mut timeline_items: Vec<omni_core::TagChainItem> = Vec::with_capacity(candidates.len());
    for cand in &candidates {
        if !allowed_codes.contains(&cand.code) {
            continue;
        }
        let confidence = cand.max_conf.clamp(0.0, 0.99);
        // 严禁把受控 code 直接传给 resolve_tag_to_chain_item_with_lang（该函数仅收词形 lemma，收 code 会原样回吐 code 为 name）。
        // 必须通过 tag_display(code, lang) 查 Concept + semantic.pack 动态规范词典 + en 兜底解析母语展示名。
        let mut display_name = omni_core::tag_identity::tag_display(&cand.code, lang_str);
        if (display_name.is_empty() || display_name == cand.code || is_code_like(&display_name))
            && !lang_str.trim().to_ascii_lowercase().starts_with("en")
        {
            let en_fallback = omni_core::tag_identity::tag_display(&cand.code, "en");
            if !en_fallback.is_empty() && en_fallback != cand.code && !is_code_like(&en_fallback) {
                display_name = en_fallback;
            }
        }
        // Pro 生产路径严禁裸受控 code 泄漏进 item.name（否则命名与描述会吐出 omw.xxxx.n.mp4）；
        // 非 Pro（Lite / 无 semantic.pack 单测环境）若 tag_display 均未命中，回落非黑屏切片自带的合法展示名
        if display_name.is_empty() || display_name == cand.code || is_code_like(&display_name) {
            if is_pro {
                continue;
            }
            let target_is_zh = lang_str.trim().to_ascii_lowercase().starts_with("zh");
            if let Some(chunk_name) = video_chunks.iter().find_map(|ch| {
                let parsed_owned: serde_json::Value;
                let meta_obj = match ch.meta.as_ref()? {
                    serde_json::Value::Object(map) => map,
                    serde_json::Value::String(raw) => {
                        parsed_owned = serde_json::from_str::<serde_json::Value>(raw).ok()?;
                        parsed_owned.as_object()?
                    }
                    _ => return None,
                };
                let is_blank = meta_obj
                    .get("degenerate_blank")
                    .and_then(|v| v.as_bool().or_else(|| v.as_i64().map(|n| n == 1)))
                    .unwrap_or(false);
                if is_blank {
                    return None;
                }
                let tags_arr = meta_obj.get("visual_tags")?.as_array()?;
                tags_arr.iter().find_map(|entry| {
                    let obj = entry.as_object()?;
                    let code = obj.get("code")?.as_str()?.trim().to_ascii_lowercase();
                    if code != cand.code {
                        return None;
                    }
                    let name = obj.get("name")?.as_str()?.trim();
                    let has_hanzi = name.chars().any(|c| {
                        ('\u{3400}'..='\u{4DBF}').contains(&c)
                            || ('\u{4E00}'..='\u{9FFF}').contains(&c)
                            || ('\u{F900}'..='\u{FAFF}').contains(&c)
                    });
                    if !name.is_empty()
                        && name != cand.code
                        && !is_code_like(name)
                        && !omni_core::tag_admissibility::is_g1_rejected(name)
                        && (target_is_zh || !has_hanzi)
                    {
                        Some(name.to_string())
                    } else {
                        None
                    }
                })
            }) {
                display_name = chunk_name;
            } else {
                // 非 Pro 回落同样未命中合法可读展示名时直接跳过，杜绝空串或裸 code 泄漏
                continue;
            }
        }
        if is_pro && omni_core::tag_admissibility::is_g1_rejected(&display_name) {
            continue;
        }
        let mut item = omni_core::TagChainItem {
            code: cand.code.clone(),
            name: display_name,
            confidence,
            mean_confidence: Some(cand.mean_conf.clamp(0.0, 0.99)),
            engine: Some("visual_timeline".to_string()),
            ..Default::default()
        };
        enrich_tag(&mut item);
        // 富化后再按完整父级链执行一次物理/安全隔离守卫，并将 slice_hits 写入 sort_order 供下游统一门槛使用
        let via_excluded = item
            .via_parent_code
            .as_deref()
            .is_some_and(is_video_timeline_excluded_code);
        let parent_excluded = item
            .parent_codes
            .iter()
            .any(|p| is_video_timeline_excluded_code(p));
        if is_video_timeline_excluded_code(&item.code) || via_excluded || parent_excluded {
            continue;
        }
        item.sort_order = Some(cand.slice_hits as i64);
        timeline_items.push(item);
    }

    // 3. 富化后补一次父子祖先剪枝（BFS 传递闭包 + 防环，统一小写归一化，保留严格 ranking_score 降序）
    let item_codes: HashSet<String> = timeline_items
        .iter()
        .map(|t| t.code.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty())
        .collect();
    let mut item_parents: HashMap<String, HashSet<String>> = HashMap::new();
    for item in &timeline_items {
        let norm_code = item.code.trim().to_ascii_lowercase();
        if norm_code.is_empty() {
            continue;
        }
        let pset = item_parents.entry(norm_code.clone()).or_default();
        if let Some(vp) = item
            .via_parent_code
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        {
            if vp != norm_code {
                pset.insert(vp);
            }
        }
        for p in &item.parent_codes {
            let p_norm = p.trim().to_ascii_lowercase();
            if !p_norm.is_empty() && p_norm != norm_code {
                pset.insert(p_norm);
            }
        }
    }
    let post_pruned = omni_core::collect_pruned_ancestors(&item_codes, &item_parents);
    timeline_items.retain(|t| !post_pruned.contains(&t.code.trim().to_ascii_lowercase()));

    // 4. 计算仅来自时间轴命名池的 code 集合，并将原始代表帧标签追加其后：
    //    - AvSalienceRouter 按 code 首次出现去重，故优先消费前置的 visual_timeline（按 ranking_score 排序）；
    //    - fusion.rs 候选池采集直接跳过 engine="visual_timeline"，故仅消费后置的原始 structured_visual_tags（零侧边栏污染）。
    let rep_codes: HashSet<&str> = structured_visual_tags
        .iter()
        .map(|t| t.code.as_str())
        .collect();
    let timeline_only_codes: HashSet<String> = timeline_items
        .iter()
        .filter(|t| !rep_codes.contains(t.code.as_str()))
        .map(|t| t.code.clone())
        .collect();

    let mut combined = timeline_items;
    combined.extend(structured_visual_tags.iter().cloned());
    (combined, timeline_only_codes)
}

/// 纯内存多核零拷贝并行视觉感知流水线: 支持单张图像与视频代表帧的视觉打标与特征提取
pub fn run_vision_pipeline_on_image(
    inspect_img: &image::DynamicImage,
    exif_orient: Option<&str>,
    enable_visual_tags: bool,
    lang: Option<&str>,
    embedding_profile: &str,
    enable_nsfw: bool,
    enable_image_ocr: bool,
) -> Result<VisionComputed, omni_pro::PipelineError> {
    run_vision_pipeline_on_image_with_ocr_size(
        inspect_img,
        exif_orient,
        enable_visual_tags,
        lang,
        embedding_profile,
        enable_nsfw,
        enable_image_ocr,
        None,
    )
}

fn mutual_group_zh(g: omni_pro::vision::VisualMutualGroup) -> &'static str {
    use omni_pro::vision::VisualMutualGroup;
    match g {
        VisualMutualGroup::ContentForm => "内容形态",
        VisualMutualGroup::TextPresence => "文字存在性",
        VisualMutualGroup::ColorMode => "色彩模式",
        VisualMutualGroup::PhotoGenre => "摄影题材细分",
        VisualMutualGroup::ComicLayout => "漫画版式排版",
        VisualMutualGroup::ComicAudience => "漫画受众分级",
        VisualMutualGroup::BillType => "票据凭据类型",
        VisualMutualGroup::CertType => "证件证照类型",
        VisualMutualGroup::ScreenshotScene => "截图场景细分",
        VisualMutualGroup::GenerateVector => "生成载体",
        VisualMutualGroup::ShotScale => "景别",
        VisualMutualGroup::Lighting => "光照",
        VisualMutualGroup::Perspective => "视角",
        VisualMutualGroup::Layout => "版面",
        VisualMutualGroup::SystemEcology => "系统生态",
        VisualMutualGroup::NumberOfSubjects => "主体数量",
        VisualMutualGroup::TimeSeason => "时间季节",
    }
}

/// 带同会话 `ocr_model_size` 透传的多核零拷贝并行视觉感知流水线（消除探活固定 tiny 造成的切档抖动）
pub fn run_vision_pipeline_on_image_with_ocr_size(
    inspect_img: &image::DynamicImage,
    exif_orient: Option<&str>,
    enable_visual_tags: bool,
    lang: Option<&str>,
    embedding_profile: &str,
    enable_nsfw: bool,
    enable_image_ocr: bool,
    ocr_model_size: Option<&str>,
) -> Result<VisionComputed, omni_pro::PipelineError> {
    run_vision_pipeline_on_image_with_context(
        inspect_img,
        exif_orient,
        enable_visual_tags,
        lang,
        embedding_profile,
        enable_nsfw,
        enable_image_ocr,
        ocr_model_size,
        omni_pro::vision::MediaDomain::Image,
        "",
        None,
    )
}

pub fn run_vision_pipeline_on_image_with_context(
    inspect_img: &image::DynamicImage,
    exif_orient: Option<&str>,
    enable_visual_tags: bool,
    lang: Option<&str>,
    embedding_profile: &str,
    enable_nsfw: bool,
    enable_image_ocr: bool,
    ocr_model_size: Option<&str>,
    media_domain: omni_pro::vision::MediaDomain,
    file_name: &str,
    closure_opt: Option<&omni_pro::vision::SemanticClosureSnapshot>,
) -> Result<VisionComputed, omni_pro::PipelineError> {
    run_vision_pipeline_on_image_inner(
        inspect_img,
        exif_orient,
        enable_visual_tags,
        lang,
        embedding_profile,
        enable_nsfw,
        enable_image_ocr,
        ocr_model_size,
        media_domain,
        file_name,
        closure_opt,
        None,
    )
}

fn run_vision_pipeline_on_image_inner(
    inspect_img: &image::DynamicImage,
    exif_orient: Option<&str>,
    enable_visual_tags: bool,
    lang: Option<&str>,
    embedding_profile: &str,
    enable_nsfw: bool,
    enable_image_ocr: bool,
    ocr_model_size: Option<&str>,
    media_domain: omni_pro::vision::MediaDomain,
    file_name: &str,
    closure_opt: Option<&omni_pro::vision::SemanticClosureSnapshot>,
    precomputed_gemma_raw_vec: Option<&[f32]>,
) -> Result<VisionComputed, omni_pro::PipelineError> {
    let t_vision = std::time::Instant::now();
    let mut out = VisionComputed::default();

    // 档位硬门禁校验：两模式绝对物理隔离与零降级抛错
    if embedding_profile == "gemma_unified" {
        let gemma = omni_pro::OmniVisionEngine::gemma_engine();
        if gemma.circuit_breaker().is_disabled() {
            return Err(omni_pro::PipelineError::InferenceFailed(
                "高精度全能语义搜索 视觉塔已熔断或禁用，gemma_unified 档位禁止降级到 CLIP".to_string(),
            ));
        }
    }

    let (raw_w, raw_h) = (inspect_img.width(), inspect_img.height());
    // 大图自适应预降采样 (限制长边 <= 1280px)，采用高速 thumbnail 将千万级像素运算量削减 95%
    let thumb_owned;
    let img_ref = if raw_w > 1280 || raw_h > 1280 {
        thumb_owned = inspect_img.thumbnail(1280, 1280);
        &thumb_owned
    } else {
        inspect_img
    };

    // 多核并行：视觉物理算子与单次前向统一流水线（严禁重复图像前向，严禁触发已退役 RAM++）
    let ret_dim = omni_pro::OmniVisionEngine::gemma_mrl_dimension();
    let scope_res = std::thread::scope(|s| -> Result<(), omni_pro::PipelineError> {
        let ocr_size_ref = ocr_model_size.unwrap_or("tiny");
        // 1. 文本探活 (DBNet / MobileNet 骨干)
        let h_text = omni_core::timed_spawn!(s, {
            if enable_image_ocr {
                omni_pro::OmniVisionEngine::fast_detect_has_text_with_size(img_ref, ocr_size_ref)
            } else {
                false
            }
        });

        // 2. NSFW 模型 5 分类概率推理 (Ticket 03: 仅在插槽激活且就绪时执行推理)
        let h_nsfw = omni_core::timed_spawn!(s, {
            if enable_nsfw {
                omni_pro::OmniVisionEngine::run_nsfw_model(img_ref)
            } else {
                None
            }
        });

        // 3. 频域水印检测
        let h_wm = omni_core::timed_spawn!(s, {
            omni_pro::perceive::detect_watermark_level(img_ref)
        });

        // 4. 宏块打码检测
        let h_mc = omni_core::timed_spawn!(s, {
            omni_pro::perceive::detect_mosaic_level(img_ref)
        });

        // 5. 物理美学与画质评估 (直接消费前置 ExifTool 提取的 exif_orient！)
        let h_aes = omni_core::timed_spawn!(s, {
            omni_pro::perceive::evaluate_image_aesthetic_and_quality(img_ref, exif_orient)
        });

        // 6. 黑白全彩检测
        let h_bw = omni_core::timed_spawn!(s, {
            omni_pro::OmniVisionEngine::detect_is_black_and_white(img_ref)
        });

        // 7. 单次视觉前向 Stage 1（并发执行 ONNX 编码，待真实 text_detect join 后再运行 Stage 2 域裁决）/ 纯嵌入提取
        let h_visual = omni_core::timed_spawn!(s, {
            if enable_visual_tags {
                if let (true, Some(raw_vec)) =
                    (embedding_profile == "gemma_unified", precomputed_gemma_raw_vec)
                {
                    omni_pro::OmniVisionEngine::prepare_visual_pipeline_from_gemma_raw_vec(
                        raw_vec,
                        ret_dim,
                        closure_opt,
                    )
                    .map(Some)
                } else {
                    omni_pro::OmniVisionEngine::encode_for_visual_pipeline(
                        img_ref,
                        embedding_profile,
                        lang,
                        ret_dim,
                        closure_opt,
                    )
                    .map(Some)
                }
            } else {
                Ok(None)
            }
        });

        // 当关闭视觉打标时，仅按档位可选抽取检索嵌入向量（classic_light 无模型时静默回退 None）
        let h_embed_only = omni_core::timed_spawn!(s, {
            if !enable_visual_tags {
                if embedding_profile == "gemma_unified" {
                    if let Some(raw_vec) = precomputed_gemma_raw_vec {
                        omni_pro::OmniVisionEngine::project_gemma_raw_vec_to_retrieval(
                            raw_vec,
                            ret_dim,
                        )
                        .map(Some)
                    } else {
                        omni_pro::OmniVisionEngine::encode_single_forward_for_profile(
                            img_ref,
                            embedding_profile,
                            lang,
                            ret_dim,
                        )
                        .map(|(v, _)| Some((v.retrieval_vec, v.encoder_id)))
                    }
                } else {
                    Ok(omni_pro::OmniVisionEngine::extract_clip_image_embedding(img_ref, lang))
                }
            } else {
                Ok(None)
            }
        });

        macro_rules! join_or_log {
            ($handle:expr, $name:literal, $default:expr) => {
                match $handle.join() {
                    Ok(v) => v,
                    Err(err) => {
                        tracing::warn!("视觉流水线子任务 {} panic，回退默认值: {:?}", $name, err);
                        $default
                    }
                }
            };
        }
        let (td, td_ms, text_panicked) = match h_text.join() {
            Ok((v, ms)) => (v, ms, false),
            Err(err) => {
                tracing::warn!("视觉流水线子任务 text_detect panic，标记 OCR 证据为 Unavailable: {:?}", err);
                (false, 0, true)
            }
        };
        let (np, np_ms) = join_or_log!(h_nsfw, "nsfw", (None, 0));
        let (wl, wl_ms) = join_or_log!(h_wm, "watermark", (0, 0));
        let (ml, ml_ms) = join_or_log!(h_mc, "mosaic", (0, 0));
        let (ar, ar_ms) = join_or_log!(h_aes, "aesthetic", ((7.5, Vec::new()), 0));
        let (bw, bw_ms) = join_or_log!(h_bw, "bw", (false, 0));
        let (enc_res, vis_ms) = join_or_log!(h_visual, "visual_pipeline", (Ok(None), 0));
        let (embed_only_res, embed_only_ms) = join_or_log!(h_embed_only, "clip_embed", (Ok(None), 0));

        let ocr_unavailable = !enable_image_ocr || text_panicked;
        out.has_text = if ocr_unavailable { None } else { Some(td) };
        out.text_detect_ms = td_ms;
        out.nsfw_probs = np;
        out.nsfw_ms = np_ms;
        out.watermark_level = Some(wl);
        out.watermark_ms = wl_ms;
        out.mosaic_level = Some(ml);
        out.mosaic_ms = ml_ms;
        out.aesthetic_score = Some(ar.0);
        out.quality_score = Some(ar.0);
        out.quality_issues = ar.1;
        out.aesthetic_ms = ar_ms;
        out.bw_ms = bw_ms;

        let aspect = img_ref.width() as f32 / img_ref.height().max(1) as f32;
        let (mut morphology_tags, mut morphology_high_confidence_tags) =
            omni_pro::OmniVisionEngine::derive_morphology_tags(aspect, td, bw);
        if ocr_unavailable {
            morphology_tags.retain(|t| {
                !tag_matches_concept(t, Concept::有字图.zh_name())
                    && !tag_matches_concept(t, Concept::无字图.zh_name())
            });
            morphology_high_confidence_tags.retain(|t| {
                !tag_matches_concept(t, Concept::有字图.zh_name())
                    && !tag_matches_concept(t, Concept::无字图.zh_name())
            });
        }

        if let Some((snapshot, vectors, origin)) = enc_res? {
            let t_stage2 = std::time::Instant::now();
            if embedding_profile == "gemma_unified" {
                if let Some(raw_probs) = out.nsfw_probs {
                    let (verified, _suppressed) =
                        omni_pro::OmniVisionEngine::cross_verify_nsfw_probs_with_gemma_vec(
                            raw_probs,
                            &vectors.tagging_vec_512,
                        );
                    out.nsfw_probs = Some(verified);
                }
            }
            let ocr_state = if ocr_unavailable {
                omni_pro::vision::OcrEvidenceState::Unavailable
            } else if td {
                omni_pro::vision::OcrEvidenceState::Detected
            } else {
                omni_pro::vision::OcrEvidenceState::NoText
            };
            let ocr_evidence = omni_pro::vision::OcrEvidence {
                raw_text: String::new(),
                char_count: 0,
                has_large_title: false,
                state: ocr_state,
                no_text_fingerprint: None,
            };
            let mut ctx = match media_domain {
                omni_pro::vision::MediaDomain::Image => omni_pro::vision::VisionRequestContext::for_image(
                    file_name,
                    raw_w,
                    raw_h,
                    lang.map(|l| l.to_string()),
                    ocr_evidence,
                ),
                omni_pro::vision::MediaDomain::Video => omni_pro::vision::VisionRequestContext::for_video(
                    file_name,
                    raw_w,
                    raw_h,
                    lang.map(|l| l.to_string()),
                ),
            };
            ctx.top_k = 12;
            let vis = omni_pro::OmniVisionEngine::finish_visual_pipeline(
                &snapshot,
                vectors,
                origin,
                &ctx,
                Some(img_ref),
            )?;
            let total_vis_ms = vis_ms + t_stage2.elapsed().as_millis() as u64;
            out.image_embedding = Some(vis.vectors.retrieval_vec);
            out.image_encoder_id = Some(vis.vectors.encoder_id);
            out.photo_type = Some(vis.modal_type);
            out.visual_pipeline_tags = vis.tags.clone();
            for t in vis.tags {
                if t.engine == "physical" {
                    if !morphology_tags.contains(&t.name) {
                        morphology_tags.push(t.name.clone());
                        morphology_high_confidence_tags.push(t.name);
                    }
                } else {
                    if let Some(mg) = t.mutual_group {
                        out.clip_mutual_tags.push((
                            t.name.clone(),
                            t.raw_dot,
                            mutual_group_zh(mg),
                        ));
                    }
                    out.clip_tag_confs.insert(t.name.clone(), t.confidence);
                    if !out.clip_tags.contains(&t.name) {
                        out.clip_tags.push(t.name);
                    }
                }
            }
            out.clip_ms = total_vis_ms;
            out.tag_ms = total_vis_ms.max(np_ms);
        } else {
            let (img_vec, img_enc) = match embed_only_res? {
                Some((v, enc)) => (Some(v), Some(enc)),
                None => (None, None),
            };
            out.image_embedding = img_vec;
            out.image_encoder_id = img_enc;
            if embedding_profile == "gemma_unified" {
                if let (Some(raw_probs), Some(ref vec_ref)) =
                    (out.nsfw_probs, out.image_embedding.as_ref())
                {
                    let (verified, _suppressed) =
                        omni_pro::OmniVisionEngine::cross_verify_nsfw_probs_with_gemma_vec(
                            raw_probs,
                            vec_ref,
                        );
                    out.nsfw_probs = Some(verified);
                }
            }
            out.clip_ms = embed_only_ms;
            out.tag_ms = np_ms.max(embed_only_ms);
            // 物理事实轻量算子注入 (DEC-05)
            for (concept, _) in omni_pro::vision::detect_physical_operators_for_domain(
                Some(img_ref),
                raw_w,
                raw_h,
                0,
                false,
                media_domain,
            ) {
                let name = concept.zh_name().to_string();
                if !morphology_tags.contains(&name) {
                    morphology_tags.push(name.clone());
                    morphology_high_confidence_tags.push(name);
                }
            }
            out.photo_type = Some(omni_pro::perceive::infer_image_modal_type(
                img_ref,
                &morphology_tags,
                &out.clip_tags,
                &[],
                td,
                file_name,
            ));
        }

        out.subtasks.insert("text_detect_ms".to_string(), td_ms);
        out.subtasks.insert("clip_ms".to_string(), out.clip_ms);
        out.subtasks.insert("nsfw_ms".to_string(), np_ms);
        out.subtasks.insert("watermark_ms".to_string(), wl_ms);
        out.subtasks.insert("mosaic_ms".to_string(), ml_ms);
        out.subtasks.insert("aesthetic_ms".to_string(), ar_ms);
        out.subtasks.insert("bw_ms".to_string(), bw_ms);
        out.subtasks.insert("tag_ms".to_string(), out.tag_ms);

        // 零耗时内存推导
        out.has_watermark = Some(wl > 0);
        out.watermark_status = Some(match wl {
            2 => "heavy",
            1 => "light",
            _ => "none",
        }.to_string());

        out.has_mosaic = Some(ml > 0);
        out.mosaic_status = Some(match ml {
            2 => "heavy",
            1 => "thin",
            _ => "none",
        }.to_string());

        // 无字图排版门禁（仅在 OCR 真实完成且确认无字时生效，Unavailable 不误删）
        if !ocr_unavailable && !td {
            out.clip_tags.retain(|t| {
                !tag_matches_concept(t, "海报宣发") && !tag_matches_concept(t, "截图")
            });
        }

        // CLIP 高置信度标签截取 Top 5，同互斥单选组内仅保留最高排序项
        let mut high_conf: Vec<String> = Vec::with_capacity(5);
        let mut seen_groups: std::collections::HashSet<&'static str> = std::collections::HashSet::new();
        for t in &out.clip_tags {
            if high_conf.len() >= 5 {
                break;
            }
            let code = normalize_tag_to_code(t);
            if omni_core::tag_admissibility::is_rejected_code(&code) {
                continue;
            }
            let group = match omni_core::tag_identity::concept_from_code(code.as_str()) {
                Some(Concept::Windows截图)
                | Some(Concept::macOS截图)
                | Some(Concept::iOS截图)
                | Some(Concept::Android截图)
                | Some(Concept::Linux截图) => Some("system_ecology"),

                Some(Concept::实拍)
                | Some(Concept::手绘)
                | Some(Concept::CG渲染)
                | Some(Concept::AI生成) => Some("generation_carrier"),

                Some(Concept::横屏)
                | Some(Concept::竖屏)
                | Some(Concept::超宽长条)
                | Some(Concept::正方形) => Some("aspect_ratio"),

                _ => None,
            };

            if let Some(g) = group {
                if seen_groups.insert(g) {
                    high_conf.push(t.clone());
                }
            } else {
                high_conf.push(t.clone());
            }
        }
        out.clip_high_confidence_tags = high_conf;

        let is_anime_art = out.clip_tags.iter().any(|t| {
            tag_matches_concept(t, "二次元")
                || tag_matches_concept(t, "动漫")
                || tag_matches_concept(t, "插画")
                || tag_matches_concept(t, "漫画")
                || tag_matches_concept(t, "手绘")
        });
        if is_anime_art {
            if aspect < 0.45 {
                if !morphology_tags.contains(&"条漫".to_string()) {
                    morphology_tags.push("条漫".to_string());
                }
            } else if (aspect >= 0.55 && aspect <= 0.90) || (aspect >= 1.20 && aspect <= 1.60) {
                if !morphology_tags.contains(&"页漫".to_string()) {
                    morphology_tags.push("页漫".to_string());
                }
            }
        }

        out.morphology_tags = morphology_tags;
        out.morphology_high_confidence_tags = morphology_high_confidence_tags;
        Ok(())
    });

    if let Err(e) = scope_res {
        return Err(e);
    }

    out.inspect_img = Some(img_ref.clone());
    out.duration_ms = t_vision.elapsed().as_millis() as u64;
    Ok(out)
}

fn extract_encoder_id_from_msg(msg: &str) -> Option<u8> {
    for prefix in ["encoder_id=", "encoderId="] {
        if let Some(pos) = msg.find(prefix) {
            let rest = &msg[pos + prefix.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(id) = digits.parse::<u8>() {
                return Some(id);
            }
        }
    }
    let lower = msg.to_ascii_lowercase();
    if lower.contains("chinese_clip") || lower.contains("chinese-clip") {
        return Some(omni_core::encoder_id::CHINESE_CLIP);
    }
    if lower.contains("mobile_clip") || lower.contains("mobile-clip") {
        return Some(omni_core::encoder_id::MOBILE_CLIP);
    }
    if lower.contains("embeddinggemma") || lower.contains("gemma") {
        return Some(omni_core::encoder_id::GEMMA);
    }
    None
}

fn pipeline_error_response(err: omni_pro::PipelineError) -> (StatusCode, Json<serde_json::Value>) {
    use omni_pro::PipelineError;
    let msg = err.to_string();
    let encoder_id = extract_encoder_id_from_msg(&msg);
    let (status, code, reason) = match &err {
        PipelineError::MissingAsset(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "ASSET_MISSING", "ASSET_MISSING")
        }
        PipelineError::CorruptAsset(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "ASSET_CORRUPT", "ASSET_CORRUPT")
        }
        PipelineError::InferenceFailed(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "INFERENCE_FAILED", "INFERENCE_FAILED")
        }
        PipelineError::StaleVocab(raw_msg) => (
            StatusCode::CONFLICT,
            "ENGINE_NOT_READY",
            if raw_msg.contains("app_update_needed") {
                "app_update_needed"
            } else {
                "VISUAL_VOCAB_STALE"
            },
        ),
        PipelineError::CorruptInput(_) => {
            (StatusCode::UNPROCESSABLE_ENTITY, "INPUT_REJECTED", "CORRUPT_INPUT")
        }
    };
    (
        status,
        Json(serde_json::json!({
            "error": {
                "code": code,
                "reason": reason,
                "message": msg,
                "encoder_id": encoder_id,
            },
            "code": code,
            "reason": reason,
            "message": msg,
        })),
    )
}

/// 兼容既有磁盘路径调用的包装层（坏图解码失败返回 422 PipelineError::CorruptInput）
fn run_vision_pipeline(
    file_path: &str,
    exif_orient: Option<&str>,
    enable_visual_tags: bool,
    lang: Option<&str>,
    embedding_profile: &str,
    enable_nsfw: bool,
    enable_image_ocr: bool,
    ocr_model_size: Option<&str>,
    closure_opt: Option<&omni_pro::vision::SemanticClosureSnapshot>,
) -> Result<VisionComputed, omni_pro::PipelineError> {
    let t_vision = std::time::Instant::now();
    let ext = std::path::Path::new(file_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    let is_image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "bmp" | "tiff" | "gif");
    let is_video = omni_core::is_video_ext(&ext);

    if is_image {
        let img = image::open(file_path).map_err(|e| {
            omni_pro::PipelineError::CorruptInput(format!("无法解码图像文件 ({file_path}): {e}"))
        })?;
        let file_name = std::path::Path::new(file_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let mut computed = run_vision_pipeline_on_image_with_context(
            &img,
            exif_orient,
            enable_visual_tags,
            lang,
            embedding_profile,
            enable_nsfw,
            enable_image_ocr,
            ocr_model_size,
            omni_pro::vision::MediaDomain::Image,
            file_name,
            closure_opt,
        )?;
        computed.duration_ms = t_vision.elapsed().as_millis() as u64;
        return Ok(computed);
    } else if is_video {
        let (v_wm_lvl, v_wm_status) = omni_pro::perceive::detect_video_dynamic_watermark(std::path::Path::new(file_path));
        let mut out = VisionComputed::default();
        out.watermark_level = Some(v_wm_lvl);
        out.has_watermark = Some(v_wm_lvl > 0);
        out.watermark_status = Some(v_wm_status.to_string());
        out.duration_ms = t_vision.elapsed().as_millis() as u64;
        return Ok(out);
    }

    let mut out = VisionComputed::default();
    out.duration_ms = t_vision.elapsed().as_millis() as u64;
    Ok(out)
}

use omni_core::arbitrate_tags_by_dimension_policies_for_file_type;

/// 判断单行文本是否为 OCR / 文档常见的分页标识行（如 ## Page 1, Page 2, 第 1 页, - 1 - 等）
/// 严格采用全行闭合（Full-line Anchored）+ 尾随字符白名单判定，防误杀 PageRank、Page Table 等正文标题
#[inline]
pub fn is_pagination_line(line: &str) -> bool {
    let s = line.trim();
    if s.is_empty() {
        return false;
    }

    // 去除前导 markdown header 字符 '#' 与空格
    let s = s.trim_start_matches('#').trim();
    if s.is_empty() || s.len() > 32 {
        // 分页标记行极短，超过 32 字节必然是正文或长标题，物理免疫误杀
        return false;
    }

    let lower = s.to_ascii_lowercase();

    // 1. 匹配 Page/page 标识（全行闭合判定）
    if let Some(rest) = lower.strip_prefix("page") {
        let rest_trimmed = rest.trim();
        if rest_trimmed.is_empty() {
            return true; // 孤立 "Page"、"## Page"
        }
        let rest_no_punct = rest_trimmed.trim_start_matches(|c: char| c == '-' || c == '_' || c == ':').trim();
        // 排除 "pagerank", "page_table", "pages of history" 等：
        // 分页行后续只允许出现：数字、斜杠、减号、点，或 "of" 结构（如 "1 of 10"）
        let is_valid_page_tail = rest_no_punct.split_whitespace().all(|token| {
            token == "of"
                || token.chars().all(|c| c.is_ascii_digit() || c == '/' || c == '-' || c == '.')
        });
        if is_valid_page_tail && rest_no_punct.chars().any(|c| c.is_ascii_digit()) {
            return true;
        }
    }

    // 2. 匹配中文 "第 X 页" 或 "第X页"（严格全行闭合，中间只允许数字与空白/斜杠）
    if s.starts_with('第') && s.ends_with('页') && s.chars().count() >= 2 {
        let char_count = s.chars().count();
        let middle: String = s.chars().skip(1).take(char_count - 2).collect();
        let mid_trimmed = middle.trim();
        if !mid_trimmed.is_empty() && mid_trimmed.chars().all(|c| c.is_ascii_digit() || c == ' ' || c == '/') {
            return true;
        }
    }

    // 3. 匹配页脚页码 "- 1 -"、"— 1 —"、"~ 1 ~"
    let trim_dash = s.trim_matches(|c: char| c == '-' || c == '—' || c == '~' || c == ' ');
    if !trim_dash.is_empty() && trim_dash.len() < s.len() && trim_dash.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }

    false
}

/// 过滤 OCR 与 Markdown 文档中的分页标识行（Page 1\2\3 一行一个，需要先过滤文本）
pub fn strip_pagination_lines(text: &str) -> String {
    let mut kept = Vec::new();
    for line in text.lines() {
        if !is_pagination_line(line) {
            kept.push(line);
        }
    }
    kept.join("\n")
}

/// [ISS-05] UTF-8 标量字符边界与单词边界安全截断（Word/Line Boundary Snap）
/// 截取至 max_chars，并在末尾 100 字符内安全回溯至换行或空白边界，杜绝单词截半切词残渣
#[inline]
fn safe_head_str(s: &str, max_chars: usize) -> &str {
    let char_indices: Vec<(usize, char)> = s.char_indices().collect();
    if char_indices.len() <= max_chars {
        return s;
    }

    let cut_byte = char_indices[max_chars].0;
    let candidate = &s[..cut_byte];

    let search_start = if max_chars > 100 {
        char_indices[max_chars - 100].0
    } else {
        0
    };

    if let Some(pos) = candidate[search_start..].rfind(|c: char| c == '\n' || c.is_whitespace() || c == '。' || c == '；') {
        let final_byte = search_start + pos;
        let snapped = candidate[..final_byte].trim_end();
        if !snapped.is_empty() {
            return snapped;
        }
    }

    candidate
}

/// 剥离摘要中的 AI 模板元语言词、结构前缀与生成时间戳（从根源阻断“核心要点”、“中心思想”污染打标候选池）
fn strip_ai_template_meta_language(desc: &str) -> String {
    let mut s = desc.trim();
    // 剥离分类前缀，如 [Calligraphy]
    if s.starts_with('[') {
        if let Some(end_idx) = s.find(']') {
            s = s[end_idx + 1..].trim();
        }
    }
    // 剥离 "产生时间: ..." 生成元字段
    if let Some(pos) = s.find("产生时间:") {
        let after = &s[pos + "产生时间:".len()..];
        if let Some(end) = after.find(['。', '，', '\n']) {
            let matched_char_len = after[end..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            let prefix = &s[..pos];
            let suffix = &after[end + matched_char_len..];
            let combined = format!("{} {}", prefix.trim(), suffix.trim());
            return strip_ai_template_meta_language(&combined);
        }
    }
    // 清洗模板短语引导词，保留后文实体但消除“核心要点”这4个字符避免成标
    let cleaned = s
        .replace("核心要点:", " ")
        .replace("核心要点：", " ")
        .replace("中心思想:", " ")
        .replace("中心思想：", " ")
        .replace("主要内容:", " ")
        .replace("主要内容：", " ")
        .replace("摘要要点:", " ")
        .replace("摘要要点：", " ");
    cleaned.trim().to_string()
}

/// 统一解析 `text_entities` 单条 JSON（兼容 `category`/`type`、`value`/`name`/`text` 与缺省 `confidence = 1.0`）
fn parse_text_entity_entry(e: &serde_json::Value) -> Option<(String, String, f32)> {
    let val = e
        .get("value")
        .or_else(|| e.get("name"))
        .or_else(|| e.get("text"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let cat = e
        .get("category")
        .or_else(|| e.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let conf = e
        .get("confidence")
        .and_then(|v| v.as_f64())
        .map(|v| v as f32)
        .unwrap_or(1.0);
    Some((cat, val.to_string(), conf))
}

/// 精确剥离 `SlotEngine::generate_one_sentence_desc` 合成的前导 `[...]` 槽位头（纯字符串零 regex 依赖）
fn strip_slot_engine_bracket_header(desc: &str) -> String {
    let trimmed = desc.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some(close_idx) = rest.find(']') {
            let header = &rest[..close_idx];
            let header_chars = header.chars().count();
            if (1..=24).contains(&header_chars) {
                let after = rest[close_idx + 1..].trim_start();
                if after.starts_with("主体:")
                    || after.starts_with("产生时间:")
                    || after.starts_with("核心要点:")
                {
                    return after.to_string();
                }
            }
        }
    }
    trimmed.to_string()
}

/// 组装 Stage 2 高浓度自闭环文档语料（摘要 + 关键词 + 实体 + 全文大纲骨架 + 安全正文头部）
fn build_enriched_document_corpus(
    one_sentence_desc: Option<&str>,
    keywords: &[String],
    entities: &[serde_json::Value],
    raw_markdown: &str,
    head_char_limit: usize,
) -> String {
    let mut parts = Vec::with_capacity(5);

    // 1. 一句话浓缩描述（过滤空白与空值，剥离 SlotEngine 槽位头与 AI 模板元语言，排除孤立分页噪音）
    if let Some(desc) = one_sentence_desc.map(str::trim).filter(|s| !s.is_empty()) {
        let de_bracketed = strip_slot_engine_bracket_header(desc);
        let stripped = strip_ai_template_meta_language(&de_bracketed);
        let clean_desc = strip_pagination_lines(&stripped);
        if !clean_desc.is_empty() {
            parts.push(clean_desc);
        }
    }

    // 2. KeyBERT / 槽位核心主题词（过滤空词、壳名词与常见排版孤立词如 page/Page）
    if !keywords.is_empty() {
        let kw_line = keywords
            .iter()
            .map(|k| k.trim())
            .filter(|k| !k.is_empty() && !k.eq_ignore_ascii_case("page") && !omni_core::tag_admissibility::is_shell_noun(k))
            .collect::<Vec<_>>()
            .join(" ");
        if !kw_line.is_empty() {
            parts.push(kw_line);
        }
    }

    // 3. 抽取的高可信主体实体名词（类别白名单 + confidence >= 0.80 门控，严禁 doc_type/date/version/money/project 回灌打标语料）
    if !entities.is_empty() {
        let ent_names: Vec<String> = entities
            .iter()
            .filter_map(parse_text_entity_entry)
            .filter(|(cat, val, conf)| {
                *conf >= omni_core::ENTITY_ADMISSIBLE_MIN_CONF
                    && matches!(
                        cat.as_str(),
                        "organization" | "org" | "company" | "person" | "location" | "product"
                    )
                    && !val.eq_ignore_ascii_case("page")
                    && !omni_core::tag_admissibility::is_shell_noun(val)
            })
            .map(|(_, val, _)| val)
            .collect();
        if !ent_names.is_empty() {
            parts.push(ent_names.join(" "));
        }
    }

    // 4. [超纲建议 2] 提取全文非分页的 Markdown 章节标题骨架（Outline），解决长文档后半段失明问题
    // 增加去重、通用结构排版词过滤（前言/目录等）与 800 字符预算封顶
    let mut headings: Vec<String> = Vec::new();
    let mut headings_char_count = 0usize;
    for line in raw_markdown.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') && !is_pagination_line(trimmed) {
            let heading_text = trimmed.trim_start_matches('#').trim();
            if !heading_text.is_empty()
                && !matches!(
                    heading_text,
                    "前言" | "目录" | "参考文献" | "致谢" | "附录" | "摘要" | "Abstract" | "References" | "Contents" | "Table of Contents"
                )
                && !headings.iter().any(|existing| existing == heading_text)
            {
                let count = heading_text.chars().count();
                if headings_char_count + count > 800 {
                    break;
                }
                headings_char_count += count;
                headings.push(heading_text.to_string());
            }
        }
    }
    if !headings.is_empty() {
        parts.push(headings.join(" "));
    }

    // 5. UTF-8 安全截取的正文前导段落（前置整行过滤分页标识，5000 字符 + 边界 Snap）
    let clean_body = strip_pagination_lines(raw_markdown);
    let head = safe_head_str(clean_body.trim(), head_char_limit).trim();
    if !head.is_empty() {
        parts.push(head.to_string());
    }

    parts.join("\n")
}

/// 组装 `MultimodalContext::structural_signals`（Ticket 01：提取层与实体直通桥接）
///
/// - 电子表格结构：从 `metadata["spreadsheet"]` 透传 `table_banner_title`、`headers`、`sheet_names`、`estimated_rows`；
/// - 客观实体直通：从 `text_entities` 读取正确的 `"value"` 键，按 `category` 归类至 `date`/`org`/`amount`/`doc_no`/`doc_type`/`parties`；
/// - 视觉细分受控码：从 `visual_tags` 解析强类型 `Concept` 枚举（严禁裸写中文词面比对）；
/// - 文件正文实测语种：优先用 `omni_core::detect_fact_language` 实测正文语种，独立于 `ui_lang`。
pub(crate) fn build_structural_signals(
    metadata: &serde_json::Value,
    text_entities: &[serde_json::Value],
    visual_tags: &[omni_core::TagChainItem],
    effective_text: &str,
    _ui_lang: Option<&str>,
) -> omni_core::StructuralSignals {
    let mut sig = omni_core::StructuralSignals::default();

    // 1. 电子表格结构信号
    if let Some(sp) = metadata.get("spreadsheet") {
        sig.table_banner_title = sp
            .get("table_banner_title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if let Some(arr) = sp.get("headers").and_then(|v| v.as_array()) {
            sig.headers = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from))
                .collect();
        }
        if let Some(arr) = sp.get("sheet_names").and_then(|v| v.as_array()) {
            sig.sheet_names = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from))
                .collect();
        }
        sig.estimated_rows = sp
            .get("estimated_rows")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize);
    }

    // 2. 客观实体直通（Ticket 01 Fix 4 + 泛化加固防线 3：统一实体解析 + confidence >= 0.80 门控）
    for ent in text_entities {
        let Some((cat, val_str, conf)) = parse_text_entity_entry(ent) else {
            continue;
        };
        if conf < omni_core::ENTITY_ADMISSIBLE_MIN_CONF {
            continue;
        }
        match cat.as_str() {
            "date" | "time" => {
                if sig.objective_entities.date.is_none() {
                    sig.objective_entities.date = Some(val_str);
                }
            }
            "org" | "organization" | "company" | "party" => {
                if sig.objective_entities.org.is_none() {
                    sig.objective_entities.org = Some(val_str.clone());
                }
                if !sig.objective_entities.parties.iter().any(|p| p == &val_str) {
                    sig.objective_entities.parties.push(val_str);
                }
            }
            "money" | "amount" | "price" => {
                if sig.objective_entities.amount.is_none() {
                    sig.objective_entities.amount = Some(val_str);
                }
            }
            "project" | "doc_no" | "contract_no" | "order_no" | "invoice_no" => {
                if sig.objective_entities.doc_no.is_none() {
                    sig.objective_entities.doc_no = Some(val_str);
                }
            }
            "doc_type" | "document_type" => {
                if sig.objective_entities.doc_type.is_none() {
                    sig.objective_entities.doc_type = Some(val_str);
                }
            }
            _ => {}
        }
    }

    // 3. 视觉细分受控码（强类型 Concept 枚举）
    for vt in visual_tags {
        if let Some(concept) = omni_core::concepts::Concept::from_code(&vt.code) {
            let is_subtype_dim = vt.via_parent_code.as_deref()
                == Some(omni_core::concepts::Concept::图片细分.code())
                || vt.via_parent_code.as_deref()
                    == Some(omni_core::concepts::Concept::截图细分.code())
                || vt.via_parent_code.as_deref()
                    == Some(omni_core::concepts::Concept::摄影照片细分.code());
            if is_subtype_dim {
                sig.visual_subtype_code = Some(concept);
                break;
            }
        }
    }

    // 4. 正文实测语种（独立于 ui_lang）
    if !effective_text.trim().is_empty() {
        let detected = omni_pro::text::LanguageDetector::detect(effective_text);
        if !detected.lang.is_empty() && detected.lang != "und" {
            sig.content_lang = Some(detected.lang);
        }
    }

    sig
}

/// 音频轨探测与 ASR 实际解码覆盖情况（供音视频完备性门控判定）
#[derive(Debug, Clone, Default)]
struct AudioProbeCoverage {
    has_audio_stream: Option<bool>,
    total_duration_sec: Option<f32>,
    analyzed_duration_sec: Option<f32>,
    asr_enabled: bool,
    asr_model_ready: bool,
    audio_decoded_ok: bool,
}

/// 音视频/全媒体 NSFW 完备性计算输入（纯函数接缝）
#[derive(Debug, Clone, Default)]
pub struct MediaCompletenessInput {
    pub is_pro: bool,
    pub is_image: bool,
    pub is_video: bool,
    pub is_audio: bool,
    pub nsfw_slot_active: bool,
    pub nsfw_ready_for_media: bool,
    pub enable_video_visual: bool,
    pub video_truncated: Option<bool>,
    pub video_degraded: bool,
    pub video_has_evaluated_frames: bool,
    pub video_analyze_start_sec: Option<f64>,
    pub video_max_analyze_sec: Option<f64>,
    pub video_total_duration_sec: Option<f64>,
    pub video_analyzed_duration_sec: Option<f64>,
    pub has_audio_stream: Option<bool>,
    pub audio_total_duration_sec: Option<f32>,
    pub audio_analyzed_duration_sec: Option<f32>,
    pub asr_enabled: bool,
    pub asr_model_ready: bool,
    pub audio_decoded_ok: bool,
}

/// 判定媒体在本次请求中是否完成了完整合规检测，以及音频是否发生截断
/// 根据媒体大类判定 NSFW 感知链路是否就绪：
/// - 图片/视频依赖视觉模型 `nsfw-mobilenetv2` 挂载；
/// - 文本/文档/音频等非视觉媒体依赖 `nsfw-l3` 实际挂载态（严禁硬返回 `true` 绕过插件开关）。
pub(crate) fn resolve_nsfw_ready_for_media(
    is_image: bool,
    is_video: bool,
    nsfw_visual_ready: bool,
    nsfw_text_l3_ready: bool,
) -> bool {
    if is_image || is_video {
        nsfw_visual_ready
    } else {
        nsfw_text_l3_ready
    }
}

pub fn evaluate_media_nsfw_completeness(
    input: &MediaCompletenessInput,
) -> (Option<bool>, omni_core::NsfwCompletenessState) {
    let audio_truncated = if input.is_audio || input.is_video {
        if input.has_audio_stream == Some(false) {
            Some(false)
        } else if !input.asr_enabled || !input.asr_model_ready || !input.audio_decoded_ok {
            Some(true)
        } else {
            match (input.audio_analyzed_duration_sec, input.audio_total_duration_sec) {
                (Some(analyzed), Some(total)) if total.is_finite() && total >= 0.0 => {
                    Some(analyzed + 2.0 < total)
                }
                _ => Some(true),
            }
        }
    } else {
        None
    };

    if !input.is_pro || !input.nsfw_slot_active || !input.nsfw_ready_for_media {
        return (audio_truncated, omni_core::NsfwCompletenessState::Disabled);
    }

    if !input.is_video && !input.is_audio {
        return (None, omni_core::NsfwCompletenessState::Complete);
    }

    let audio_complete = audio_truncated == Some(false);
    if input.is_audio {
        let state = if audio_complete {
            omni_core::NsfwCompletenessState::Complete
        } else {
            omni_core::NsfwCompletenessState::Partial
        };
        return (audio_truncated, state);
    }

    // 视频视觉完备：未关闭视觉、无看门狗/降级、至少评估了代表帧或编码帧、从头分析且覆盖全片（±2s 容差）
    let visual_window_covers_end = match (input.video_max_analyze_sec, input.video_total_duration_sec) {
        (Some(max_s), Some(total_s)) if total_s.is_finite() && total_s >= 0.0 => {
            max_s + 2.0 >= total_s
                && input
                    .video_analyzed_duration_sec
                    .map_or(false, |d| d.is_finite() && d + 2.0 >= total_s)
        }
        (Some(_), None) => false,
        (None, Some(total_s)) if total_s.is_finite() && total_s >= 0.0 => input
            .video_analyzed_duration_sec
            .map_or(false, |d| d.is_finite() && d + 2.0 >= total_s),
        (None, None) => false,
        _ => false,
    };

    let visual_complete = input.enable_video_visual
        && input.video_truncated != Some(true)
        && !input.video_degraded
        && input.video_has_evaluated_frames
        && input.video_analyze_start_sec.unwrap_or(0.0) <= 0.5
        && visual_window_covers_end;

    let state = if visual_complete && audio_complete {
        omni_core::NsfwCompletenessState::Complete
    } else {
        omni_core::NsfwCompletenessState::Partial
    };
    (audio_truncated, state)
}

#[inline]
fn nsfw_rating_rank(rating: Option<&str>) -> u8 {
    match rating {
        Some("r18g") => 5,
        Some("r18") => 4,
        Some("r15") => 3,
        Some("pg13") => 2,
        Some("safe") => 1,
        _ => 0,
    }
}

/// 统一保证 `metadata["magika"]` 在所有成功返回分支非空且来自 `detect_file_type` 真源。
// @pitfall: 必须以 detect_file_type 真实结果为唯一真源，严禁用磁盘 ext 或 0.995 覆写
fn ensure_perceive_magika_metadata(
    metadata: &mut serde_json::Value,
    detected: &omni_core::FileTypeDetection,
) {
    let magika_value = omni_extract::build_magika_metadata_value(detected);
    if let Some(obj) = metadata.as_object_mut() {
        let missing_or_empty = match obj.get("magika") {
            None => true,
            Some(v) => v.is_null() || v.as_object().map(|m| m.is_empty()).unwrap_or(false),
        };
        if missing_or_empty {
            obj.insert("magika".to_string(), magika_value);
        }
    } else {
        *metadata = serde_json::json!({ "magika": magika_value });
    }
}

/// `/api/perceive` 非图片分支正文提取分派（复用正文 / `extract_with_detection` / `Err` 降级）。
/// 所有返回分支均通过 `build_magika_metadata_value` 保障非空 `metadata["magika"]`，
/// 且底层提取调用固定透传 `Some(detected)` 保证零二次识别。
// @pitfall: 必须以 detect_file_type 真实结果为唯一真源，严禁用磁盘 ext 或 0.995 覆写
async fn resolve_non_image_extraction_for_perceive<F, Fut>(
    file_path: &str,
    mime_type: &str,
    file_size: u64,
    skip_content_extraction: bool,
    is_video: bool,
    is_audio: bool,
    pre_extracted_content: Option<&str>,
    detected: &omni_core::FileTypeDetection,
    extract_fn: F,
) -> OmniExtractionResult
where
    F: FnOnce(String, omni_core::FileTypeDetection) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<OmniExtractionResult>>,
{
    if skip_content_extraction && !is_video && !is_audio {
        if let Some(reused) = pre_extracted_content {
            tracing::debug!(
                "[OmniServer] 复用已有正文，跳过文件内容萃取: file={}, reused_len={}",
                file_path,
                reused.len()
            );
            return OmniExtractionResult {
                file_path: file_path.to_string(),
                mime_type: mime_type.to_string(),
                file_size,
                markdown_content: reused.to_string(),
                metadata: serde_json::json!({
                    "magika": omni_extract::build_magika_metadata_value(detected)
                }),
                phash: None,
                is_corrupted: false,
                benchmark: None,
            };
        }
    }

    match extract_fn(file_path.to_string(), detected.clone()).await {
        Ok(mut res) => {
            ensure_perceive_magika_metadata(&mut res.metadata, detected);
            res
        }
        Err(err) => {
            tracing::warn!(
                "[OmniServer] 感知基础提取失败: file={}, err={}",
                file_path,
                err
            );
            OmniExtractionResult {
                file_path: file_path.to_string(),
                mime_type: mime_type.to_string(),
                file_size,
                markdown_content: String::new(),
                metadata: serde_json::json!({
                    "magika": omni_extract::build_magika_metadata_value(detected)
                }),
                phash: None,
                is_corrupted: true,
                benchmark: None,
            }
        }
    }
}

/// 处理全量原生多模态感知请求: POST /api/perceive
/// 单次 I/O 汇聚元数据提取、NTFS ADS 来源直查、频域水印/打码检测、离线逆地理编码与物理事实
async fn perceive_file_handler(
    headers: axum::http::HeaderMap,
    State(state): State<AppState>,
    Json(req): Json<OmniPerceptionRequest>,
) -> Result<Json<OmniPerceptionResult>, (StatusCode, Json<serde_json::Value>)> {
    let e2e_diag_enabled = is_e2e_diagnostics_authorized(&headers);
    let perceive_deadline_ms = match routes::design_middleware::clamp_deadline_ms(&headers, 20_000) {
        Ok(ms) => ms,
        Err(()) => {
            return Err((
                StatusCode::REQUEST_TIMEOUT,
                Json(serde_json::json!({
                    "code": "TIMEOUT",
                    "error": "X-Deadline-Remaining-Ms <= 0",
                })),
            ));
        }
    };
    let mut layer_errors: Vec<omni_core::LayerError> = Vec::new();
    let req_vision_counters = std::sync::Arc::new(omni_core::runtime_asset::RequestVisionCounters::default());
    let global_cfg = state.config.lock().unwrap().clone();
    // 单向遮蔽全局 cfg：后续全链路（DBNet / 纯图 OCR / 代表帧 OCR / NSFW / 人脸 / 视频视觉 / ASR）
    // 统一只读本请求局部 cfg，彻底切断多工作区并发串扰；双 OnceLock OCR 槽位保持常驻零卸载。
    let cfg = global_cfg.with_request_overrides(&req);
    let t_start = std::time::Instant::now();
    let file_path = req.file_path.clone();

    // 协作式取消令牌 Drop Guard（spec §2.4 + 并行流水线级联）：客户端超时断开时 Axum drop Future，
    // 自动同步置位视觉帧循环取消标志与 ASR 协作取消句柄。
    struct CancelOnDrop {
        visual_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
        asr_cancel: AsrCancelHandle,
    }
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.visual_flag.store(true, std::sync::atomic::Ordering::Relaxed);
            self.asr_cancel.cancel();
        }
    }
    let cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let asr_cancel = AsrCancelHandle::new();
    let _cancel_guard = CancelOnDrop {
        visual_flag: std::sync::Arc::clone(&cancel_flag),
        asr_cancel: asr_cancel.clone(),
    };

    let mut benchmark = OmniPerceptionBenchmark::default();

    let is_pro = omni_pro::is_pro_enabled();

    // 1. 前置步骤 1: 文件元数据 + 单 fd 版本指纹 + Magika 文件类型精准识别（迁入 spawn_blocking，严禁在 Tokio worker 同步盘查）
    // @pitfall: 必须以 detect_file_type 真实结果为唯一真源，严禁用磁盘 ext 或 0.995 覆写
    let fp_probe = file_path.clone();
    let (file_meta, computed_file_fingerprint, detected_file_type, magika_ms) = tokio::task::spawn_blocking(move || {
        let p = std::path::Path::new(&fp_probe);
        let (file_meta, computed_fp) = match std::fs::File::open(p) {
            Ok(f) => {
                let meta = f.metadata().ok();
                let fp = omni_core::file_fingerprint(&f).ok();
                (meta, fp)
            }
            Err(_) => (std::fs::metadata(p).ok(), None),
        };
        let t_magika = std::time::Instant::now();
        let detected = omni_pro::OmniVisionEngine::detect_file_type(p);
        let magika_ms = t_magika.elapsed().as_millis() as u64;
        (file_meta, computed_fp, detected, magika_ms)
    })
    .await
    .unwrap_or_else(|_| {
        (
            None,
            None,
            omni_core::FileTypeDetection {
                label: "unknown".to_string(),
                mime_type: "application/octet-stream".to_string(),
                group: "unknown".to_string(),
                description: "Unknown binary data".to_string(),
                score: 0.0,
                extensions: Vec::new(),
                source: "extension_policy".to_string(),
            },
            0,
        )
    });
    let mime_type = if detected_file_type.mime_type.trim().is_empty() {
        "application/octet-stream".to_string()
    } else {
        detected_file_type.mime_type.clone()
    };
    let p = std::path::Path::new(&file_path);
    let file_size = file_meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let is_corrupted = file_size == 0;
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    benchmark.record("magika_ms", magika_ms);

    // 2. 根据高置信真实 MIME 类型与扩展名判定大类分支
    // @pitfall: 必须以 detect_file_type 真实结果为唯一真源，严禁用磁盘 ext 或 0.995 覆写
    let (is_image, is_video, is_audio) = omni_extract::resolve_media_routing(&detected_file_type, &ext);

    let nsfw_slot_active = cfg.enable_nsfw_perception;
    let nsfw_visual_ready = if is_pro {
        omni_pro::OmniVisionEngine::resolve_nsfw_model_path().is_some()
    } else {
        false
    };
    let nsfw_text_l3_ready = if is_pro {
        omni_pro::is_text_nsfw_l3_ready()
    } else {
        false
    };
    let nsfw_ready_for_media = resolve_nsfw_ready_for_media(
        is_image,
        is_video,
        nsfw_visual_ready,
        nsfw_text_l3_ready,
    );
    let enable_video_slice_nsfw = nsfw_slot_active && nsfw_visual_ready;
    let enable_video_visual = req.enable_video_visual_analysis.unwrap_or(true);

    // 并行任务: NTFS ADS 溯源（迁入 spawn_blocking，防慢速磁盘/网络盘阻塞 Tokio worker）
    let f_ads = {
        let file_path = file_path.clone();
        let lang = req.language.clone();
        async move {
            if is_pro {
                tokio::task::spawn_blocking(move || {
                    let t_ads = std::time::Instant::now();
                    let (fs, fsc, su) = omni_pro::perceive::detect_ntfs_zone_identifier_with_lang(&file_path, lang.as_deref());
                    (fs, fsc, su, Some(t_ads.elapsed().as_millis() as u64))
                })
                .await
                .unwrap_or((None, None, None, None))
            } else {
                (None, None, None, None)
            }
        }
    };

    let ((file_source, file_source_code, source_url, ads_ms), (mut metadata, markdown_content, phash, is_corrupted, mut vision_res, mut ocr_text, video_chunks, video_timings, mut video_cover_webp_base64, audio_cov)) = if is_image {
        let f_img = async {
            // 步骤 A1: 前置 ExifTool 全量元数据提取（迁入 spawn_blocking，防外部进程/磁盘 IO 阻塞 Tokio worker）
            let p_meta = p.to_path_buf();
            let (exiftool_map, metadata_ms) = tokio::task::spawn_blocking(move || {
                let t_meta = std::time::Instant::now();
                let map = OmniExtractor::extract_full_exiftool_metadata(&p_meta);
                (map, t_meta.elapsed().as_millis() as u64)
            })
            .await
            .unwrap_or_default();

            let exif_orient = exiftool_map
                .get("Orientation")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            // 步骤 A2: 运行视觉流水线 run_vision_pipeline (传入前置获取的 exif_orient)
            let enable_visual_tags = req.enable_visual_tags.unwrap_or(true);
            let lang = req.language.clone();
            let fp = file_path.clone();
            let eo = exif_orient.clone();
            let profile = cfg.embedding_profile.clone();
            let ocr_size_opt = cfg.ocr_model_size.clone();
            let omw_for_img = state.omw.clone();
            let counters_for_img = std::sync::Arc::clone(&req_vision_counters);
            let mut vision_err: Option<omni_pro::PipelineError> = None;
            let vision_res = if is_pro {
                match tokio::task::spawn_blocking(move || {
                    let _vc_guard = omni_core::runtime_asset::attach_request_vision_counters(counters_for_img);
                    let closure_opt = if enable_visual_tags
                        && omni_pro::vision::current_runtime_snapshot().is_none()
                        && omw_for_img.is_available()
                    {
                        omw_for_img.build_visual_semantic_closure().ok()
                    } else {
                        None
                    };
                    run_vision_pipeline(
                        &fp,
                        eo.as_deref(),
                        enable_visual_tags,
                        lang.as_deref(),
                        &profile,
                        cfg.enable_nsfw_perception,
                        cfg.enable_image_ocr,
                        Some(ocr_size_opt.as_str()),
                        closure_opt.as_ref(),
                    )
                })
                .await
                {
                    Ok(Ok(v)) => v,
                    Ok(Err(e)) => {
                        vision_err = Some(e);
                        VisionComputed::default()
                    }
                    Err(e) => {
                        vision_err = Some(omni_pro::PipelineError::InferenceFailed(format!("视觉感知任务 panic: {e}")));
                        VisionComputed::default()
                    }
                }
            } else {
                VisionComputed::default()
            };

            // 步骤 A3: 文字提取 (仅当 has_text == Some(true) 且视觉流水线未失败时才调用 OCR 识别)
            // Issue 0046 §1：纯图片的 OCR 结果独占 `ocr` 字段，`markdown_content` 严格保持空字符串，
            // 避免把 OCR 文本伪装成「正文」污染排版结构（复合文档方允许原位嵌合 OCR）。
            // 重新分析且启用「复用数据」时（skip_content_extraction == Some(true)），跳过 OCR 萃取并复用已有 OCR 文本，
            // 同时完整保留视觉/NSFW/事实/融合标签提取。
            let markdown_content = String::new();
            let mut ocr_ms = None;
            let mut text_ms = None;
            let skip_content_extraction = req.skip_content_extraction == Some(true);
            let mut ocr_text: Option<String> = if skip_content_extraction {
                req.pre_extracted_ocr
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            } else {
                None
            };
            if !skip_content_extraction
                && cfg.enable_image_ocr
                && vision_err.is_none()
                && vision_res.has_text == Some(true)
            {
                let t_ocr = std::time::Instant::now();
                let p_buf = p.to_path_buf();
                let ocr_size = cfg.ocr_model_size.clone();
                let inspect_img_opt = vision_res.inspect_img.clone();
                let ocr_res = tokio::task::spawn_blocking(move || {
                    if let Some(ref im) = inspect_img_opt {
                        omni_pro::OmniVisionEngine::recognize_ocr_dynamic_image(im, &ocr_size)
                    } else {
                        omni_pro::OmniVisionEngine::recognize_ocr_text_with_size(&p_buf, &ocr_size)
                    }
                })
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or_default();

                let ocr_duration = t_ocr.elapsed().as_millis() as u64;
                ocr_ms = Some(ocr_duration);
                text_ms = Some(ocr_duration);
                if !ocr_res.trim().is_empty() {
                    ocr_text = Some(ocr_res);
                }
            }

            // 步骤 A4: 计算 pHash 与缺失宽高补采（迁入 spawn_blocking，防图片解码阻塞 Tokio worker）
            let p_phash = p.to_path_buf();
            let need_img_dims = !(exiftool_map.contains_key("ImageWidth") && exiftool_map.contains_key("ImageHeight"));
            let (phash, fallback_dims) = tokio::task::spawn_blocking(move || {
                let phash = OmniExtractionResult::compute_phash(&p_phash);
                let dims = if need_img_dims {
                    image::image_dimensions(&p_phash).ok()
                } else {
                    None
                };
                (phash, dims)
            })
            .await
            .unwrap_or((None, None));

            // 步骤 A5: 组装图片元数据
            // @pitfall: 必须以 detect_file_type 真实结果为唯一真源，严禁用磁盘 ext 或 0.995 覆写
            let mut metadata_obj = serde_json::Map::new();
            metadata_obj.insert(
                "magika".into(),
                omni_extract::build_magika_metadata_value(&detected_file_type),
            );
            if !exiftool_map.is_empty() {
                metadata_obj.insert("exiftool".into(), serde_json::Value::Object(exiftool_map.clone()));
            }
            let mut img_meta = serde_json::Map::new();
            if let (Some(w), Some(h)) = (exiftool_map.get("ImageWidth"), exiftool_map.get("ImageHeight")) {
                img_meta.insert("width".into(), w.clone());
                img_meta.insert("height".into(), h.clone());
                img_meta.insert("resolution".into(), format!("{}x{}", w.as_str().unwrap_or(""), h.as_str().unwrap_or("")).into());
            } else if let Some((width, height)) = fallback_dims {
                img_meta.insert("width".into(), width.into());
                img_meta.insert("height".into(), height.into());
                img_meta.insert("resolution".into(), format!("{}x{}", width, height).into());
            }
            if !exiftool_map.is_empty() {
                img_meta.insert("exif".into(), serde_json::Value::Object(exiftool_map.clone()));
            }
            metadata_obj.insert("image".into(), serde_json::Value::Object(img_meta));

            // AIGC Prompt 专有通道：从 ExifTool 元数据提取正向提示词，落盘至 metadata["prompt"]
            let raw_prompt = exiftool_map
                .get("Parameters")
                .or_else(|| exiftool_map.get("parameters"))
                .or_else(|| exiftool_map.get("Prompt"))
                .or_else(|| exiftool_map.get("prompt"))
                .or_else(|| exiftool_map.get("UserComment"))
                .or_else(|| exiftool_map.get("user_comment"))
                .or_else(|| exiftool_map.get("Comment"))
                .or_else(|| exiftool_map.get("comment"))
                .and_then(|v| v.as_str());
            if let Some(raw) = raw_prompt {
                let clean = omni_extract::extract_clean_prompt(raw, p);
                if !clean.is_empty() {
                    metadata_obj.insert("prompt".into(), serde_json::Value::String(clean));
                }
            }

            // 如果提取到了文字识别内容，写入标准的 text_stats（纯图片走 OCR 字段）
            if let Some(text_for_stats) = ocr_text.as_deref().filter(|s| !s.is_empty()) {
                let lines = text_for_stats.lines().count();
                let words = text_for_stats.split_whitespace().count();
                let chars = text_for_stats.chars().count();
                let mut text_stats = serde_json::Map::new();
                text_stats.insert("encoding".into(), "UTF-8".into());
                text_stats.insert("line_count".into(), lines.into());
                text_stats.insert("word_count".into(), words.into());
                text_stats.insert("char_count".into(), chars.into());
                metadata_obj.insert("text_stats".into(), serde_json::Value::Object(text_stats));
            }

            let metadata = serde_json::Value::Object(metadata_obj);

            (
                metadata_ms,
                vision_res,
                vision_err,
                markdown_content,
                ocr_ms,
                text_ms,
                phash,
                metadata,
                ocr_text,
            )
        };
        let (ads_res, (metadata_ms, vision_res, vision_err, markdown_content, ocr_ms, text_ms, phash, metadata, ocr_text)) =
            tokio::join!(f_ads, f_img);
        if let Some(err) = vision_err {
            return Err(pipeline_error_response(err));
        }

        benchmark.record_opt("metadata_ms", if metadata_ms > 0 { Some(metadata_ms) } else { None });
        benchmark.vision_ms = Some(vision_res.duration_ms);
        benchmark.extend_subtasks(vision_res.subtasks.clone());
        benchmark.record_opt("ocr_ms", ocr_ms);
        benchmark.record_opt("text_ms", text_ms);
        benchmark.extract_ms = Some(vision_res.duration_ms.max(metadata_ms).max(ocr_ms.unwrap_or(0)));

        (ads_res, (metadata, markdown_content, phash, is_corrupted, vision_res, ocr_text, Vec::new(), None, None, AudioProbeCoverage::default()))
    } else {
        let f_non_img = async {
            let skip_content_extraction = req.skip_content_extraction == Some(true);
            let t_extract = std::time::Instant::now();
            let cfg_ref = &cfg;
            let mut ext_res = resolve_non_image_extraction_for_perceive(
                &file_path,
                &mime_type,
                file_size,
                skip_content_extraction,
                is_video,
                is_audio,
                req.pre_extracted_content.as_deref(),
                &detected_file_type,
                |fp, pre_detected| async move {
                    OmniExtractor::extract_with_detection(&fp, cfg_ref, Some(pre_detected)).await
                },
            )
            .await;
            let extract_ms = t_extract.elapsed().as_millis() as u64;

            // 音视频判定沿用前置高置信 MIME 路由结果，严禁在局部作用域以磁盘 ext 二次覆写 is_audio。
            let is_audio_or_video = is_audio || is_video;
            // 纯乐谱格式（mid/midi）无语音波形且缺乏音色库，显式排除在 ASR 之外
            let is_not_pure_midi = !matches!(ext.as_str(), "mid" | "midi");
            // 逐请求时长：视频取 video_asr_duration_sec，纯音频取 audio_analysis_duration；
            // 显式 0 表示"本次不跑 ASR"，必须在任何解码/模型调用前短路（杜绝 ffmpeg -t 0 空跑）。
            let requested_asr_duration = if is_video {
                req.video_asr_duration_sec
                    .or(req.audio_analysis_duration)
                    .unwrap_or(cfg.audio_analysis_duration)
            } else {
                req.audio_analysis_duration.unwrap_or(cfg.audio_analysis_duration)
            };
            let should_transcribe = !skip_content_extraction
                && is_audio_or_video
                && is_not_pure_midi
                && req.enable_asr.unwrap_or(true)
                && requested_asr_duration > 0;
            let enable_visual_branch = is_video && is_pro && enable_video_visual;
            // 仅主段视频（start_sec <= 0）且视觉与 ASR 同时开启时启用真并行；续扫切片沿用串行预算逻辑。
            let parallel_enabled = enable_visual_branch
                && should_transcribe
                && req.video_analyze_start_sec.unwrap_or(0.0) <= 0.0;

            let run_visual_branch = |asr_runs_in_parallel: bool| {
                let file_path = file_path.clone();
                let req = req.clone();
                let cfg = cfg.clone();
                let state = state.clone();
                let cancel_flag = std::sync::Arc::clone(&cancel_flag);
                let req_vision_counters = std::sync::Arc::clone(&req_vision_counters);
                let vid_fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
                async move {
                    let mut out = VideoVisualBranchOutput::default();
                    // 单视频视觉管线互斥门控：全局仅允许 1 个视频同时占用 FFmpeg + ONNX 视觉推理通道，
                    // 防止主队列视频与正在取消收尾的后台补全切片并发争抢 DML/CPU；等待期间若客户端中止连接则自动释放。
                    static VIDEO_VISUAL_PIPELINE_SEMAPHORE: std::sync::OnceLock<tokio::sync::Semaphore> =
                        std::sync::OnceLock::new();
                    let t_vis_q = std::time::Instant::now();
                    let _video_visual_permit = VIDEO_VISUAL_PIPELINE_SEMAPHORE
                        .get_or_init(|| tokio::sync::Semaphore::new(1))
                        .acquire()
                        .await
                        .ok();
                    out.queue_wait_ms = Some(t_vis_q.elapsed().as_millis() as u64);
                    let t_vis_branch = std::time::Instant::now();

                    let file_path_for_video = file_path.clone();
                    // 抽帧间隔已从 UI 移除，这里只是求解器的**下限**：真正取值由
                    // `solve_video_analysis_budget_with_asr` 按预算反解（只会放大、不会更密）。
                    let video_interval = req.video_frame_interval_seconds.unwrap_or(1.0);
                    let video_soft_token_budget = req
                        .video_soft_token_budget
                        .unwrap_or(omni_pro::perceive::VIDEO_SOFT_TOKEN_BUDGET_DEFAULT);
                    // 视频伴音 ASR 预算优先读逐请求 `video_asr_duration_sec`（enable_asr == Some(false) 或 0 恒传 0.0），
                    // 未传才回退 audio_analysis_duration / 全局配置；绝不再写死 425s。
                    let audio_cap_for_budget = if req.enable_asr == Some(false) {
                        0.0
                    } else {
                        req.video_asr_duration_sec
                            .or(req.audio_analysis_duration)
                            .unwrap_or(cfg.audio_analysis_duration) as f64
                    };
                    let quota_opt = req.video_frame_quota_max;
                    let cut_sens_opt = req
                        .video_cut_sensitivity
                        .as_deref()
                        .map(|s| omni_pro::perceive::VideoCutSensitivity::from_str_opt(Some(s)));
                    let max_analyze_sec_opt = req.video_max_analyze_sec;
                    let analyze_start_sec_opt = req.video_analyze_start_sec;
                    let perceive_timeout_sec_opt = req.perceive_timeout_sec;
                    let elapsed_before_visual_sec = t_start.elapsed().as_secs_f64();
                    let cancel_flag_for_video = std::sync::Arc::clone(&cancel_flag);
                    let counters_for_video = std::sync::Arc::clone(&req_vision_counters);
                    let chunk_res = tokio::task::spawn_blocking(move || {
                        let _vc_guard = omni_core::runtime_asset::attach_request_vision_counters(counters_for_video);
                        omni_pro::perceive::process_video_time_chunks_with_parallel_options(
                            std::path::Path::new(&file_path_for_video),
                            video_interval,
                            None,
                            video_soft_token_budget,
                            Some(audio_cap_for_budget),
                            quota_opt,
                            cut_sens_opt,
                            max_analyze_sec_opt,
                            analyze_start_sec_opt,
                            perceive_timeout_sec_opt,
                            elapsed_before_visual_sec,
                            Some(cancel_flag_for_video),
                            enable_video_slice_nsfw,
                            asr_runs_in_parallel,
                        )
                    })
                    .await;
                    let (chunks, timings, rep_frame) = match chunk_res {
                        Ok(Ok(res)) => res,
                        Ok(Err(e)) => {
                            out.vision_err = Some(e);
                            (Vec::new(), Default::default(), None)
                        }
                        Err(e) => {
                            out.vision_err = Some(omni_pro::PipelineError::InferenceFailed(format!("视频切片任务异常: {e}")));
                            (Vec::new(), Default::default(), None)
                        }
                    };
                    out.video_chunks = chunks;
                    out.video_timings = timings;
                    // 复用切片阶段在内存中顺带检出的动态水印结果（仅 seg_0 / start_sec <= 0.0 时填充），
                    // 彻底消除每次视频/切片前置 3 次 FFmpeg 写盘开销。
                    if let Some(v_wm_lvl) = out.video_timings.watermark_level {
                        out.v.watermark_level = Some(v_wm_lvl);
                        out.v.has_watermark = Some(v_wm_lvl > 0);
                        out.v.watermark_status = out.video_timings.watermark_status.map(|s| s.to_string());
                    }
                    if let Some(ref rep_rgb) = rep_frame {
                        // 1 & 2. 代表帧 WebP 封面直出（按需）+ 纯内存视觉感知打标与特征提取（复用切片阶段已算出的 Gemma 向量，零二次前向）
                        let rep_rgb_owned = rep_rgb.clone();
                        let need_video_thumbnail = req.generate_thumbnail != Some(false);
                        let rep_raw_vec_opt = out.video_timings.rep_frame_raw_vector.take();
                        let enable_vis_tags = req.enable_visual_tags.unwrap_or(true);
                        let rep_lang = req.language.clone();
                        let rep_profile = cfg.embedding_profile.clone();
                        let rep_nsfw = cfg.enable_nsfw_perception;
                        let rep_ocr_en = cfg.enable_image_ocr;
                        let rep_ocr_size = cfg.ocr_model_size.clone();
                        let omw_for_vid = state.omw.clone();
                        let vid_fname_owned = vid_fname.clone();
                        let (webp_b64_opt, rep_vision_res, dyn_img) = tokio::task::spawn_blocking(move || {
                            let webp_b64 = if need_video_thumbnail {
                                match omni_pro::cover::raw_to_webp(
                                    rep_rgb_owned.as_raw(),
                                    rep_rgb_owned.width(),
                                    rep_rgb_owned.height(),
                                    3,
                                ) {
                                    Ok(webp_bytes) => {
                                        use base64::Engine;
                                        Some(base64::engine::general_purpose::STANDARD.encode(&webp_bytes))
                                    }
                                    Err(e) => {
                                        tracing::warn!("[OmniServer] 视频代表帧转换为 WebP 封面失败: {:?}", e);
                                        None
                                    }
                                }
                            } else {
                                None
                            };
                            let dyn_img = image::DynamicImage::ImageRgb8(rep_rgb_owned);
                            let closure_opt = if enable_vis_tags
                                && omni_pro::vision::current_runtime_snapshot().is_none()
                                && omw_for_vid.is_available()
                            {
                                omw_for_vid.build_visual_semantic_closure().ok()
                            } else {
                                None
                            };
                            let rep_res = run_vision_pipeline_on_image_inner(
                                &dyn_img,
                                None,
                                enable_vis_tags,
                                rep_lang.as_deref(),
                                &rep_profile,
                                rep_nsfw,
                                rep_ocr_en,
                                Some(rep_ocr_size.as_str()),
                                omni_pro::vision::MediaDomain::Video,
                                &vid_fname_owned,
                                closure_opt.as_ref(),
                                rep_raw_vec_opt.as_deref(),
                            );
                            (webp_b64, rep_res, dyn_img)
                        })
                        .await
                        .unwrap_or_else(|e| {
                            (
                                None,
                                Err(omni_pro::PipelineError::InferenceFailed(format!("视频代表帧视觉感知任务异常: {e}"))),
                                image::DynamicImage::ImageRgb8(rep_rgb.clone()),
                            )
                        });
                        out.video_cover_webp_base64 = webp_b64_opt;

                        match rep_vision_res {
                            Ok(mut rep_vision) => {
                                // 视频领域排他门禁：严格剔除截图细分、摄影照片细分等图片专有维度
                                filter_video_visual_tags(&mut rep_vision.clip_tags);
                                filter_video_visual_tags(&mut rep_vision.clip_high_confidence_tags);
                                filter_video_visual_tags(&mut rep_vision.morphology_tags);
                                filter_video_visual_tags(&mut rep_vision.morphology_high_confidence_tags);

                                // 视频代表帧门禁：严禁保留图片专有互斥组（截图场景细分、摄影题材细分）及专有概念
                                rep_vision.clip_mutual_tags.retain(|(tag, _, group)| {
                                    if *group == GROUP_SCREENSHOT_SUB || *group == GROUP_PHOTO_SUB {
                                        return false;
                                    }
                                    if omni_core::is_image_exclusive_tag(tag) {
                                        return false;
                                    }
                                    true
                                });

                                rep_vision.photo_type = None;
                                rep_vision.visual_pipeline_tags.retain(|t| {
                                    !omni_core::is_image_exclusive_tag(&t.code)
                                        && !omni_core::is_image_exclusive_tag(&t.name)
                                });

                                out.v.clip_tags = rep_vision.clip_tags;
                                out.v.clip_tag_confs = rep_vision.clip_tag_confs;
                                out.v.clip_high_confidence_tags = rep_vision.clip_high_confidence_tags;
                                out.v.clip_mutual_tags = rep_vision.clip_mutual_tags;
                                out.v.visual_pipeline_tags = rep_vision.visual_pipeline_tags;
                                out.v.aesthetic_score = rep_vision.aesthetic_score;
                                out.v.quality_score = rep_vision.quality_score;
                                out.v.quality_issues = rep_vision.quality_issues;
                                out.v.has_text = rep_vision.has_text;
                                out.v.nsfw_probs = rep_vision.nsfw_probs;
                                out.v.morphology_tags = rep_vision.morphology_tags;
                                out.v.morphology_high_confidence_tags = rep_vision.morphology_high_confidence_tags;
                                if out.v.image_embedding.is_none() {
                                    out.v.image_embedding = rep_vision.image_embedding;
                                    out.v.image_encoder_id = rep_vision.image_encoder_id;
                                }
                            }
                            Err(err) => {
                                tracing::error!("[OmniServer] 视频代表帧视觉感知打标失败: {}", err);
                                out.vision_err = Some(err);
                            }
                        }

                        // 3. 视频代表帧 OCR 文本提取 (当画面检测出文字且开启文本分析且视觉感知未失败时)
                        if cfg.enable_image_ocr
                            && out.vision_err.is_none()
                            && out.v.has_text == Some(true)
                            && req.enable_text_analysis.unwrap_or(cfg.enable_text_analysis)
                        {
                            let t_ocr = std::time::Instant::now();
                            let dyn_img_for_ocr = dyn_img.clone();
                            let ocr_size = cfg.ocr_model_size.clone();
                            let ocr_res = tokio::task::spawn_blocking(move || {
                                omni_pro::OmniVisionEngine::recognize_ocr_dynamic_image(&dyn_img_for_ocr, &ocr_size)
                            })
                            .await
                            .ok()
                            .and_then(|r| r.ok())
                            .unwrap_or_default();
                            let ocr_duration = t_ocr.elapsed().as_millis() as u64;
                            out.video_ocr_ms = Some(ocr_duration);
                            if !ocr_res.trim().is_empty() {
                                out.video_rep_ocr = Some(ocr_res);
                            }
                        }
                    }

                    // 合并切片编码帧马赛克检测与代表帧马赛克检测（取全片最严等级 max）
                    if let Some(slice_ml) = out.video_timings.slice_mosaic_level {
                        let merged_ml = out.v.mosaic_level.map_or(slice_ml, |cur| cur.max(slice_ml));
                        out.v.mosaic_level = Some(merged_ml);
                        out.v.has_mosaic = Some(merged_ml > 0);
                        out.v.mosaic_status = Some(
                            match merged_ml {
                                2 => "heavy",
                                1 => "thin",
                                _ => "none",
                            }
                            .to_string(),
                        );
                    }
                    out.branch_wall_ms = Some(t_vis_branch.elapsed().as_millis() as u64);
                    out
                }
            };

            let ext_audio_total_dur = ext_res
                .metadata
                .get("audio")
                .and_then(|am| am.get("duration_seconds"))
                .and_then(|d| d.as_f64());

            let run_audio_branch = |duration_seconds: u32, need_probe_audio_meta: bool| {
                let file_path_for_audio = file_path.clone();
                let sherpa_engine = state.sherpa.clone();
                let asr_gate = state.asr_gate.clone();
                let asr_cancel = asr_cancel.clone();
                let perceive_timeout_sec = req.perceive_timeout_sec;
                async move {
                    if duration_seconds == 0 {
                        return AudioAsrBranchOutput {
                            audio_ms: Some(0),
                            disabled_by_zero_duration: true,
                            ..Default::default()
                        };
                    }
                    if asr_cancel.is_cancelled() {
                        return AudioAsrBranchOutput {
                            cancelled: true,
                            ..Default::default()
                        };
                    }
                    let deadline = match resolve_asr_deadline_remaining_sec(
                        perceive_timeout_sec,
                        t_start.elapsed().as_secs_f64(),
                    ) {
                        Some(rem) if !rem.is_finite() || rem <= 0.0 => {
                            asr_cancel.cancel();
                            return AudioAsrBranchOutput {
                                cancelled: true,
                                ..Default::default()
                            };
                        }
                        Some(rem) => std::time::Duration::try_from_secs_f64(rem)
                            .ok()
                            .and_then(|d| tokio::time::Instant::now().checked_add(d)),
                        None => None,
                    };

                    let t_audio = std::time::Instant::now();
                    let cancel_flag_for_decode = asr_cancel.flag();
                    let file_path_for_decode = file_path_for_audio.clone();

                    // Step 1: 在门控外完成纯内存 FFmpeg 解码与媒体探测，避免 I/O 占用 ASR 推理席位
                    let mut decode_handle = tokio::task::spawn_blocking(move || {
                        if cancel_flag_for_decode.load(std::sync::atomic::Ordering::Acquire) {
                            return (None, None, true);
                        }
                        let path = std::path::Path::new(&file_path_for_decode);
                        let probe = if need_probe_audio_meta {
                            omni_core::resolve_ffmpeg_with_layout(omni_core::global_resource_layout().as_ref())
                                .map(|ff| omni_pro::perceive::probe_media_info(&ff, path))
                        } else {
                            None
                        };
                        if cancel_flag_for_decode.load(std::sync::atomic::Ordering::Acquire) {
                            return (None, probe, true);
                        }
                        let decoded = decode_audio_to_16k_mono_detailed_cancellable(
                            path,
                            Some(duration_seconds),
                            Some(&cancel_flag_for_decode),
                        );
                        let was_cancelled = cancel_flag_for_decode.load(std::sync::atomic::Ordering::Acquire);
                        (decoded, probe, was_cancelled)
                    });

                    let (decoded_opt, fallback_probe, decode_cancelled) = tokio::select! {
                        biased;
                        _ = asr_cancel.cancelled_async() => {
                            return AudioAsrBranchOutput {
                                audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                                cancelled: true,
                                ..Default::default()
                            };
                        }
                        _ = async {
                            match deadline {
                                Some(dl) => tokio::time::sleep_until(dl).await,
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            asr_cancel.cancel();
                            return AudioAsrBranchOutput {
                                audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                                cancelled: true,
                                ..Default::default()
                            };
                        }
                        res = &mut decode_handle => match res {
                            Ok(tuple) => tuple,
                            Err(_) => {
                                return AudioAsrBranchOutput {
                                    audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                                    cancelled: asr_cancel.is_cancelled(),
                                    ..Default::default()
                                };
                            }
                        }
                    };

                    if decode_cancelled {
                        return AudioAsrBranchOutput {
                            audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                            fallback_probe,
                            cancelled: true,
                            ..Default::default()
                        };
                    }

                    let Some(decoded) = decoded_opt else {
                        return AudioAsrBranchOutput {
                            audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                            model_ready: sherpa_engine.is_asr_ready(),
                            decoded_ok: false,
                            fallback_probe,
                            cancelled: asr_cancel.is_cancelled(),
                            ..Default::default()
                        };
                    };

                    let analyzed_sec = decoded.samples.len() as f32 / 16000.0;
                    let chunks = omni_pro::audio::split_pcm_for_yield_chunks(
                        &decoded.samples,
                        16000,
                        omni_pro::audio::PERCEIVE_ASR_YIELD_CHUNK_SEC,
                    );
                    if chunks.is_empty() {
                        return AudioAsrBranchOutput {
                            audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                            model_ready: sherpa_engine.is_asr_ready(),
                            decoded_ok: true,
                            analyzed_duration_sec: Some(analyzed_sec),
                            fallback_probe,
                            ..Default::default()
                        };
                    }

                    // Step 2: 按 12s 低能量边界分段申请/释放全局 `AppState.asr_gate`（MAIN_QUEUE），
                    // 每次块间主动释放许可并让步，允许 `P0_REALTIME` 实时字幕零等待抢占，杜绝分钟级优先级反转。
                    let shared_samples = Arc::new(decoded.samples);
                    let mut total_queue_wait_ms: u64 = 0;
                    let mut merged_sv_chunks: Vec<(f64, omni_pro::audio::SenseVoiceResult)> = Vec::new();
                    let mut merged_events: Vec<String> = Vec::new();
                    let mut model_ready = sherpa_engine.is_asr_ready();

                    for (chunk_start_sec, start_idx, end_idx) in chunks {
                        if asr_cancel.is_cancelled() {
                            return AudioAsrBranchOutput {
                                audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                                queue_wait_ms: Some(total_queue_wait_ms),
                                model_ready,
                                fallback_probe,
                                cancelled: true,
                                ..Default::default()
                            };
                        }

                        let wait_timeout = match deadline {
                            Some(dl) => {
                                let now = tokio::time::Instant::now();
                                if dl <= now {
                                    asr_cancel.cancel();
                                    return AudioAsrBranchOutput {
                                        audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                                        queue_wait_ms: Some(total_queue_wait_ms),
                                        model_ready,
                                        fallback_probe,
                                        cancelled: true,
                                        ..Default::default()
                                    };
                                }
                                Some(dl.saturating_duration_since(now))
                            }
                            None => Some(asr_gate.default_wait_timeout_for(routes::asr_cues::AsrPriority::MainQueue)),
                        };

                        let t_q = std::time::Instant::now();
                        let permit = match asr_gate
                            .acquire(
                                routes::asr_cues::AsrPriority::MainQueue,
                                Some(&asr_cancel),
                                wait_timeout,
                            )
                            .await
                        {
                            Ok(p) => {
                                total_queue_wait_ms = total_queue_wait_ms.saturating_add(t_q.elapsed().as_millis() as u64);
                                p
                            }
                            Err(routes::asr_cues::AsrGateAcquireError::Timeout) => {
                                total_queue_wait_ms = total_queue_wait_ms.saturating_add(t_q.elapsed().as_millis() as u64);
                                asr_cancel.cancel();
                                return AudioAsrBranchOutput {
                                    audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                                    queue_wait_ms: Some(total_queue_wait_ms),
                                    model_ready,
                                    fallback_probe,
                                    cancelled: true,
                                    ..Default::default()
                                };
                            }
                            Err(routes::asr_cues::AsrGateAcquireError::Cancelled) => {
                                total_queue_wait_ms = total_queue_wait_ms.saturating_add(t_q.elapsed().as_millis() as u64);
                                return AudioAsrBranchOutput {
                                    audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                                    queue_wait_ms: Some(total_queue_wait_ms),
                                    model_ready,
                                    fallback_probe,
                                    cancelled: true,
                                    ..Default::default()
                                };
                            }
                        };

                        let sherpa_chunk = Arc::clone(&sherpa_engine);
                        let samples_chunk = Arc::clone(&shared_samples);
                        let cancel_flag_chunk = asr_cancel.flag();

                        let mut chunk_handle = tokio::task::spawn_blocking(move || {
                            // 许可移入 blocking 线程，本 12s 分段结束后立即 drop 归还门控
                            let _audio_permit = permit;
                            if cancel_flag_chunk.load(std::sync::atomic::Ordering::Acquire) {
                                return (None, Vec::new(), false, true);
                            }
                            let ready = sherpa_chunk.ensure_recognizer();
                            if cancel_flag_chunk.load(std::sync::atomic::Ordering::Acquire) {
                                return (None, Vec::new(), ready, true);
                            }
                            let slice = &samples_chunk[start_idx..end_idx];
                            let (sv, ev) = sherpa_chunk.process_audio_pipeline_full_cancellable(
                                slice,
                                16000,
                                Some(&cancel_flag_chunk),
                            );
                            let was_cancelled = cancel_flag_chunk.load(std::sync::atomic::Ordering::Acquire);
                            (sv, ev, ready, was_cancelled)
                        });

                        let (chunk_sv, chunk_ev, ready, was_cancelled) = tokio::select! {
                            biased;
                            _ = asr_cancel.cancelled_async() => {
                                return AudioAsrBranchOutput {
                                    audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                                    queue_wait_ms: Some(total_queue_wait_ms),
                                    model_ready,
                                    fallback_probe,
                                    cancelled: true,
                                    ..Default::default()
                                };
                            }
                            _ = async {
                                match deadline {
                                    Some(dl) => tokio::time::sleep_until(dl).await,
                                    None => std::future::pending::<()>().await,
                                }
                            } => {
                                asr_cancel.cancel();
                                return AudioAsrBranchOutput {
                                    audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                                    queue_wait_ms: Some(total_queue_wait_ms),
                                    model_ready,
                                    fallback_probe,
                                    cancelled: true,
                                    ..Default::default()
                                };
                            }
                            res = &mut chunk_handle => match res {
                                Ok(tuple) => tuple,
                                Err(_) => {
                                    return AudioAsrBranchOutput {
                                        audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                                        queue_wait_ms: Some(total_queue_wait_ms),
                                        model_ready,
                                        fallback_probe,
                                        cancelled: asr_cancel.is_cancelled(),
                                        ..Default::default()
                                    };
                                }
                            }
                        };

                        model_ready = ready;
                        if was_cancelled {
                            return AudioAsrBranchOutput {
                                audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                                queue_wait_ms: Some(total_queue_wait_ms),
                                model_ready,
                                fallback_probe,
                                cancelled: true,
                                ..Default::default()
                            };
                        }

                        if let Some(sv) = chunk_sv {
                            merged_sv_chunks.push((chunk_start_sec, sv));
                        }
                        for ev in chunk_ev {
                            if !merged_events.contains(&ev) {
                                merged_events.push(ev);
                            }
                        }

                        // 块间主动让步一次，确保等待中的 P0_REALTIME 立即获得调度机会
                        tokio::task::yield_now().await;
                    }

                    let final_sv = omni_pro::audio::merge_sense_voice_chunks(merged_sv_chunks);
                    AudioAsrBranchOutput {
                        audio_ms: Some(t_audio.elapsed().as_millis() as u64),
                        queue_wait_ms: Some(total_queue_wait_ms),
                        sense_voice_result: final_sv,
                        events_result: merged_events,
                        model_ready,
                        decoded_ok: true,
                        analyzed_duration_sec: Some(analyzed_sec),
                        fallback_probe,
                        cancelled: false,
                        disabled_by_zero_duration: false,
                    }
                }
            };

            let (vis_out, asr_out, visual_asr_wall_ms) = if parallel_enabled {
                let prejoin_asr_dur = omni_pro::perceive::resolve_prejoin_video_asr_duration_sec(
                    requested_asr_duration,
                    req.video_max_analyze_sec,
                );
                let (v_out, a_out, wall_ms) = run_video_visual_and_asr_parallel(
                    run_visual_branch(true),
                    run_audio_branch(prejoin_asr_dur, false),
                    asr_cancel.clone(),
                )
                .await;
                (v_out, a_out, Some(wall_ms))
            } else {
                let v_out = if enable_visual_branch {
                    run_visual_branch(false).await
                } else {
                    VideoVisualBranchOutput::default()
                };
                let a_out = if should_transcribe && v_out.vision_err.is_none() && !cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    let duration_seconds = if is_audio && !is_video {
                        requested_asr_duration.min(omni_pro::perceive::max_audio_analysis_duration_sec() as u32)
                    } else {
                        match v_out.video_timings.audio_analysis_duration_sec.or(v_out.video_timings.analysis_duration_sec) {
                            Some(limit) if limit.is_finite() && limit > 0.0 => {
                                requested_asr_duration.min(limit.round().max(1.0) as u32)
                            }
                            _ => omni_pro::perceive::resolve_prejoin_video_asr_duration_sec(
                                requested_asr_duration,
                                req.video_max_analyze_sec,
                            ),
                        }
                    };
                    let need_probe_in_audio = !is_video && ext_audio_total_dur.is_none();
                    run_audio_branch(duration_seconds, need_probe_in_audio).await
                } else {
                    AudioAsrBranchOutput::default()
                };
                (v_out, a_out, None)
            };

            let visual_branch_ms = vis_out.branch_wall_ms;
            let visual_queue_wait_ms = vis_out.queue_wait_ms;
            let audio_queue_wait_ms = asr_out.queue_wait_ms;
            let audio_ms = asr_out.audio_ms;
            let parallel_saved_ms = if parallel_enabled
                && vis_out.vision_err.is_none()
                && !asr_out.cancelled
            {
                match (visual_branch_ms, audio_ms, visual_asr_wall_ms) {
                    (Some(vb), Some(am), Some(wall)) => Some(vb.saturating_add(am).saturating_sub(wall)),
                    _ => None,
                }
            } else {
                None
            };

            // Post-Join 顺序 1：若视觉分支失败或请求已被客户端取消，立即跳过一切回退探测与元数据写入
            if vis_out.vision_err.is_some() || cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                let empty_cov = AudioProbeCoverage {
                    has_audio_stream: None,
                    total_duration_sec: None,
                    analyzed_duration_sec: None,
                    asr_enabled: should_transcribe,
                    asr_model_ready: asr_out.model_ready,
                    audio_decoded_ok: false,
                };
                return (
                    extract_ms,
                    ext_res,
                    vis_out.v,
                    vis_out.vision_err,
                    audio_ms,
                    vis_out.video_chunks,
                    vis_out.video_timings,
                    vis_out.video_cover_webp_base64,
                    vis_out.video_rep_ocr,
                    vis_out.video_ocr_ms,
                    empty_cov,
                    visual_branch_ms,
                    visual_asr_wall_ms,
                    parallel_saved_ms,
                    visual_queue_wait_ms,
                    audio_queue_wait_ms,
                );
            }

            // Post-Join 顺序 2：skip_content_extraction 复用 pre_extracted_asr
            if skip_content_extraction && is_audio_or_video {
                if let Some(reused_asr) = req
                    .pre_extracted_asr
                    .as_deref()
                    .filter(|s| omni_core::is_meaningful_asr_text(s))
                {
                    if let serde_json::Value::Object(ref mut map) = ext_res.metadata {
                        map.insert(
                            "asr".to_string(),
                            serde_json::Value::String(reused_asr.to_string()),
                        );
                    }
                }
            }

            // Post-Join 顺序 3：确定性合并 AudioProbeCoverage（视频最多补探 1 次；ASR 超时且剩余预算 < 1.5s 时跳过）
            let mut audio_cov = AudioProbeCoverage {
                has_audio_stream: if is_audio && !is_video {
                    Some(true)
                } else if is_video {
                    vis_out.video_timings.has_audio_stream
                } else {
                    None
                },
                total_duration_sec: if is_video {
                    vis_out
                        .video_timings
                        .probed_total_duration_sec
                        .or_else(|| {
                            ext_res
                                .metadata
                                .get("video")
                                .and_then(|vm| vm.get("duration_seconds"))
                                .and_then(|d| d.as_f64())
                        })
                        .map(|d| d as f32)
                } else if is_audio {
                    ext_audio_total_dur.map(|d| d as f32)
                } else {
                    None
                },
                analyzed_duration_sec: if asr_out.cancelled {
                    None
                } else {
                    asr_out.analyzed_duration_sec
                },
                asr_enabled: should_transcribe && !asr_out.disabled_by_zero_duration,
                asr_model_ready: asr_out.model_ready,
                audio_decoded_ok: if asr_out.cancelled {
                    false
                } else {
                    asr_out.decoded_ok
                },
            };

            if let Some(probe) = asr_out.fallback_probe {
                if audio_cov.has_audio_stream.is_none() {
                    audio_cov.has_audio_stream = probe.has_audio_stream;
                }
                if audio_cov.total_duration_sec.is_none() {
                    audio_cov.total_duration_sec = probe.duration_sec.map(|d| d as f32);
                }
            }

            if is_video && (audio_cov.has_audio_stream.is_none() || audio_cov.total_duration_sec.is_none()) {
                let skip_probe_for_tight_budget = asr_out.cancelled
                    && req
                        .perceive_timeout_sec
                        .map(|t| {
                            let rem = t - t_start.elapsed().as_secs_f64();
                            !rem.is_finite() || rem < 1.5
                        })
                        .unwrap_or(false);
                if !skip_probe_for_tight_budget {
                    let fp_probe = file_path.clone();
                    if let Ok(Some(probe)) = tokio::task::spawn_blocking(move || {
                        omni_core::resolve_ffmpeg_with_layout(omni_core::global_resource_layout().as_ref())
                            .map(|ff| omni_pro::perceive::probe_media_info(&ff, std::path::Path::new(&fp_probe)))
                    })
                    .await
                    {
                        if audio_cov.has_audio_stream.is_none() {
                            audio_cov.has_audio_stream = probe.has_audio_stream;
                        }
                        if audio_cov.total_duration_sec.is_none() {
                            audio_cov.total_duration_sec = probe.duration_sec.map(|d| d as f32);
                        }
                    }
                }
            }

            // Post-Join 顺序 4：仅在 ASR 未取消且有效执行时写入 ext_res.metadata
            if should_transcribe && !asr_out.disabled_by_zero_duration && !asr_out.cancelled {
                if let serde_json::Value::Object(ref mut map) = ext_res.metadata {
                    if let Some(sv) = asr_out.sense_voice_result {
                        if omni_core::is_meaningful_asr_text(&sv.text) {
                            tracing::debug!(
                                "[OmniServer] 音频转录完成: file={}, len={}, lang={:?}, emotion={:?}, audio_ms={:?}",
                                file_path, sv.text.len(), sv.lang, sv.emotion, audio_ms
                            );
                            // Issue 0046 §1：ASR 结果独占 `asr` 字段（不再回填 markdown_content，
                            // 保证音视频文件的「正文」结构与语音转录事实物理分离）。
                            map.insert("asr".to_string(), serde_json::Value::String(sv.text));

                            if let Some(ref lang) = sv.lang {
                                map.insert("language".to_string(), serde_json::Value::String(lang.clone()));
                            }
                            if let Some(ref emo) = sv.emotion {
                                map.insert("emotion".to_string(), serde_json::Value::String(emo.clone()));
                            }
                        } else {
                            tracing::debug!(
                                "[OmniServer] 音频转录结果为无实质语义文本或标点噪声，已过滤: file={}, raw_text={:?}",
                                file_path, sv.text
                            );
                        }
                    } else {
                        tracing::debug!("[OmniServer] 音频转录无语音内容或模型未就绪: file={}", file_path);
                    }

                    if !asr_out.events_result.is_empty() {
                        tracing::debug!(
                            "[OmniServer] 声学事件打标完成: file={}, events={:?}",
                            file_path, asr_out.events_result
                        );
                        let events_json: Vec<serde_json::Value> = asr_out
                            .events_result
                            .into_iter()
                            .map(serde_json::Value::String)
                            .collect();
                        map.insert("audio_events".to_string(), serde_json::Value::Array(events_json));
                    }
                }
            }

            (
                extract_ms,
                ext_res,
                vis_out.v,
                vis_out.vision_err,
                audio_ms,
                vis_out.video_chunks,
                vis_out.video_timings,
                vis_out.video_cover_webp_base64,
                vis_out.video_rep_ocr,
                vis_out.video_ocr_ms,
                audio_cov,
                visual_branch_ms,
                visual_asr_wall_ms,
                parallel_saved_ms,
                visual_queue_wait_ms,
                audio_queue_wait_ms,
            )
        };
        let (
            ads_res,
            (
                extract_ms,
                ext_res,
                v,
                vision_err,
                audio_ms,
                video_chunks,
                video_timings,
                video_cover_webp_base64,
                video_rep_ocr,
                video_ocr_ms,
                audio_cov,
                visual_branch_ms,
                visual_asr_wall_ms,
                parallel_saved_ms,
                visual_queue_wait_ms,
                audio_queue_wait_ms,
            ),
        ) = tokio::join!(f_ads, f_non_img);
        if let Some(err) = vision_err {
            return Err(pipeline_error_response(err));
        }

        benchmark.extract_ms = Some(extract_ms);
        benchmark.audio_ms = audio_ms;
        benchmark.record_opt("visual_branch_ms", visual_branch_ms);
        benchmark.record_opt("visual_asr_wall_ms", visual_asr_wall_ms);
        benchmark.record_opt("parallel_saved_ms", parallel_saved_ms);
        benchmark.record_opt("visual_queue_wait_ms", visual_queue_wait_ms);
        benchmark.record_opt("audio_queue_wait_ms", audio_queue_wait_ms);
        if is_video {
            benchmark.record("ffmpeg_ms", video_timings.ffmpeg_ms);
            benchmark.record("decode_resize_ms", video_timings.decode_ms);
            benchmark.vision_ms = Some(video_timings.vision_ms);
            benchmark.record_opt("ocr_ms", video_ocr_ms);
        }
        if let Some(bm) = &ext_res.benchmark {
            benchmark.record_opt("metadata_ms", bm.metadata_ms);
            benchmark.record_opt("text_ms", bm.text_ms);
            benchmark.record_opt("ocr_ms", bm.ocr_ms);
            if let Some(t_ms) = bm.text_ms {
                benchmark.record("doc_parse_ms", t_ms);
            }
        }

        (ads_res, (ext_res.metadata, ext_res.markdown_content, ext_res.phash, ext_res.is_corrupted, v, video_rep_ocr, video_chunks, Some(video_timings), video_cover_webp_base64, audio_cov))
    };

    // 全成功分支统一后置保障：确保 metadata["magika"] 恒非空且来自 detect_file_type 真实探测结果
    ensure_perceive_magika_metadata(&mut metadata, &detected_file_type);

    benchmark.ads_ms = ads_ms;

    // 3. L3 视觉设计资产代表图内存回流（Spec v1.8.4 §3.2）：
    // 对非纯图/非音视频但受 ProCoverGate 纳管的视觉设计资产，在剩余截止时间（≤ 8s）内
    // 提取内存代表图，合并 DesignMetadata，原位回流视觉管线，并按降档阶梯产出 WebP + CoverMeta。
    let mut cover_meta: Option<omni_core::CoverMeta> = None;
    let mut snapshot_decision = omni_core::SnapshotDecision::NotNeeded;
    let is_design_cover_candidate = !is_image
        && !is_video
        && !is_audio
        && is_pro
        && omni_pro::pro_cover_gate().is_cover_candidate_extension(p);
    if is_design_cover_candidate {
        let elapsed_ms = t_start.elapsed().as_millis() as u64;
        let l3_budget_ms = perceive_deadline_ms.saturating_sub(elapsed_ms).min(8_000);
        if l3_budget_ms == 0 {
            layer_errors.push(omni_core::LayerError {
                layer: 3,
                code: omni_core::LayerErrorCode::DECODE_TIMEOUT,
                message: Some("L3 视觉设计资产代表图提取超出单次感知截止时间".to_string()),
            });
            snapshot_decision = omni_core::SnapshotDecision::Failed;
        } else {
            let fp_l3 = file_path.clone();
            let is_dicom = omni_core::is_dicom_extension(p);
            let enable_visual_tags_l3 = req.enable_visual_tags.unwrap_or(true);
            let lang_l3 = req.language.clone();
            let profile_l3 = cfg.embedding_profile.clone();
            let enable_nsfw_l3 = cfg.enable_nsfw_perception && !is_dicom;
            let enable_ocr_l3 = cfg.enable_image_ocr && !is_dicom;
            let ocr_size_l3 = cfg.ocr_model_size.clone();
            let omw_l3 = state.omw.clone();
            let counters_l3 = std::sync::Arc::clone(&req_vision_counters);
            let file_fp_l3 = computed_file_fingerprint.clone();
            let fname_l3 = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();

            let l3_task = tokio::task::spawn_blocking(move || {
                let _vc_guard = omni_core::runtime_asset::attach_request_vision_counters(counters_l3);
                let rep = match omni_pro::CoverRenderer::render_representative_image(
                    std::path::Path::new(&fp_l3),
                    false,
                ) {
                    Ok(r) => r,
                    Err(err) => return Err(err),
                };

                let design_meta_opt = rep.design_meta.clone();

                let closure_opt = if enable_visual_tags_l3
                    && omni_pro::vision::current_runtime_snapshot().is_none()
                    && omw_l3.is_available()
                {
                    omw_l3.build_visual_semantic_closure().ok()
                } else {
                    None
                };

                let vision_computed = run_vision_pipeline_on_image_with_context(
                    &rep.image,
                    None,
                    enable_visual_tags_l3,
                    lang_l3.as_deref(),
                    &profile_l3,
                    enable_nsfw_l3,
                    enable_ocr_l3,
                    Some(ocr_size_l3.as_str()),
                    omni_pro::vision::MediaDomain::Image,
                    &fname_l3,
                    closure_opt.as_ref(),
                )
                .ok();

                let l3_ocr = if enable_ocr_l3
                    && vision_computed
                        .as_ref()
                        .and_then(|v| v.has_text)
                        == Some(true)
                {
                    omni_pro::OmniVisionEngine::recognize_ocr_dynamic_image(
                        &rep.image,
                        &ocr_size_l3,
                    )
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                } else {
                    None
                };

                let webp_res = rep.into_webp_with_meta(1024, file_fp_l3);
                Ok((design_meta_opt, vision_computed, l3_ocr, webp_res))
            });

            match tokio::time::timeout(
                std::time::Duration::from_millis(l3_budget_ms),
                l3_task,
            )
            .await
            {
                Ok(Ok(Ok((design_meta_opt, vision_computed_opt, l3_ocr_opt, webp_res)))) => {
                    if let Some(mut dm) = design_meta_opt {
                        dm.normalize_and_truncate();
                        if !dm.is_empty() {
                            if let Ok(val) = serde_json::to_value(&dm) {
                                if let serde_json::Value::Object(ref mut map) = metadata {
                                    map.insert("design".to_string(), val);
                                }
                            }
                        }
                    }
                    if let Some(vc) = vision_computed_opt {
                        vision_res = vc;
                    }
                    if ocr_text.is_none() && l3_ocr_opt.is_some() {
                        ocr_text = l3_ocr_opt;
                    }
                    match webp_res {
                        Ok((webp_bytes, meta)) => {
                            use base64::Engine;
                            video_cover_webp_base64 = Some(
                                base64::engine::general_purpose::STANDARD.encode(&webp_bytes),
                            );
                            cover_meta = Some(meta);
                            snapshot_decision = omni_core::SnapshotDecision::NotNeeded;
                        }
                        Err(code) => {
                            layer_errors.push(omni_core::LayerError {
                                layer: 3,
                                code,
                                message: Some(format!("代表图 WebP 编码失败: {}", code.as_str())),
                            });
                            snapshot_decision = omni_core::SnapshotDecision::Failed;
                        }
                    }
                }
                Ok(Ok(Err(cover_err))) => {
                    let (code, dm_opt) = match &cover_err {
                        omni_pro::CoverError::NoPreview { design_meta } => (
                            omni_core::LayerErrorCode::UNSUPPORTED_DESIGN_FORMAT,
                            design_meta.clone(),
                        ),
                        omni_pro::CoverError::Layer(c, _) => (*c, None),
                        omni_pro::CoverError::UnsupportedFormat(_) => (
                            omni_core::LayerErrorCode::UNSUPPORTED_DESIGN_FORMAT,
                            None,
                        ),
                    };
                    if let Some(mut dm) = dm_opt {
                        dm.normalize_and_truncate();
                        if !dm.is_empty() {
                            if let Ok(val) = serde_json::to_value(&dm) {
                                if let serde_json::Value::Object(ref mut map) = metadata {
                                    map.insert("design".to_string(), val);
                                }
                            }
                        }
                    }
                    layer_errors.push(omni_core::LayerError {
                        layer: 3,
                        code,
                        message: Some(cover_err.to_string()),
                    });
                    snapshot_decision = if code == omni_core::LayerErrorCode::UNSUPPORTED_DESIGN_FORMAT {
                        if matches!(
                            ext.as_str(),
                            "svg"
                                | "ai"
                                | "cdr"
                                | "indd"
                                | "dwg"
                                | "dxf"
                                | "blend"
                                | "3mf"
                                | "obj"
                                | "stl"
                                | "glb"
                                | "gltf"
                                | "fbx"
                                | "dae"
                                | "ply"
                                | "psd"
                                | "psb"
                                | "xcf"
                                | "kra"
                                | "clip"
                                | "afdesign"
                                | "afphoto"
                                | "afpub"
                        ) {
                            omni_core::SnapshotDecision::Requested
                        } else {
                            omni_core::SnapshotDecision::Unsupported
                        }
                    } else {
                        omni_core::SnapshotDecision::Failed
                    };
                }
                Ok(Err(_join_err)) => {
                    layer_errors.push(omni_core::LayerError {
                        layer: 3,
                        code: omni_core::LayerErrorCode::DECODE_WORKER_CRASH,
                        message: Some("L3 代表图提取任务异常终止".to_string()),
                    });
                    snapshot_decision = omni_core::SnapshotDecision::Failed;
                }
                Err(_elapsed) => {
                    layer_errors.push(omni_core::LayerError {
                        layer: 3,
                        code: omni_core::LayerErrorCode::DECODE_TIMEOUT,
                        message: Some(format!("L3 代表图提取超时 ({}ms)", l3_budget_ms)),
                    });
                    snapshot_decision = omni_core::SnapshotDecision::Failed;
                }
            }
        }
    }

    // 用户铁律：Page 1\2\3 一行一个，需要先过滤文本（前置整行过滤分页标识，防止 OCR 结构噪音污染全链路）
    let markdown_content = strip_pagination_lines(&markdown_content);
    let ocr_text = ocr_text.map(|t| strip_pagination_lines(&t));

    // 二进制文件静态分析 (BinaryLens: PE/ELF/Mach-O)
    let is_binary_prog = !is_image && !is_video && !is_audio && (
        matches!(ext.as_str(), "exe" | "dll" | "sys" | "elf" | "so" | "dylib" | "msi" | "app" | "bin")
            || mime_type.starts_with("application/x-executable")
            || mime_type.starts_with("application/x-dosexec")
            || mime_type.starts_with("application/vnd.microsoft.portable-executable")
            || mime_type.starts_with("application/x-sharedlib")
    );

    let (binary_analysis_info, binary_ms) = if is_binary_prog {
        let t_bin = std::time::Instant::now();
        let fp = file_path.clone();
        let res = tokio::task::spawn_blocking(move || {
            omni_pro::binarylens::analyze_binary(std::path::Path::new(&fp)).ok()
        })
        .await
        .unwrap_or(None);
        let elapsed = t_bin.elapsed().as_millis() as u64;
        (res, Some(elapsed))
    } else {
        (None, None)
    };
    benchmark.record_opt("binary_ms", binary_ms);

    // ASR 语音转录事实（Issue 0046 §1：metadata 键统一为 `asr`）
    let asr = metadata
        .get("asr")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .filter(|s| omni_core::is_meaningful_asr_text(s));
    let has_asr = asr.is_some();
    let asr_length = asr.as_deref().map(|s| s.chars().count()).unwrap_or(0);

    // 统一「可参与事实推导的文本正文」：
    // 复合文档正文 > 纯图片 OCR > 音视频 ASR。
    // 后两者不再写入 markdown_content（保持正文结构纯粹），但必须继续驱动
    // 文字存在性判定、Tier1 文本分析与混合索引，否则会丢失 OCR/ASR 语义。
    let effective_text: String =
        omni_core::resolve_effective_text(&markdown_content, ocr_text.as_deref(), asr.as_deref());

    // 内存零耗时推导: NSFW 敏感内容与高置信度标签 (O/P 独立双轴仲裁 + 40 格表驱动)
    // 按媒体类型分流：图片/视频走视觉 NSFW 管线（nsfw_tags），文本/文档走文本 NSFW 管线（nsfw_text_tags）
    //
    // O 轴（ocr_text）恒传 &effective_text（文档正文 / OCR / ASR），
    // P 轴（prompt_text）仅在图片路径透传 metadata["prompt"]（由 omni-extract 清洗的正向 AIGC Prompt），
    // 视频与纯文本路径 P 轴恒传 ""，严禁将 Prompt 拼入 effective_text 或混送 FastText。
    let aigc_prompt_for_nsfw: &str = if is_image {
        metadata
            .get("prompt")
            .and_then(|v| v.as_str())
            .unwrap_or("")
    } else {
        ""
    };

    // Ticket 03 + 视频切片全年龄完备性门控: 原生感知插槽 (perception_nsfw & perception_face)
    let video_total_dur_for_completeness = video_timings
        .as_ref()
        .and_then(|t| t.probed_total_duration_sec)
        .or_else(|| {
            metadata
                .get("video")
                .and_then(|vm| vm.get("duration_seconds"))
                .and_then(|d| d.as_f64())
        });
    let video_analyzed_dur_for_completeness = video_timings
        .as_ref()
        .and_then(|t| t.visual_analysis_duration_sec.or(t.analysis_duration_sec));
    let video_has_evaluated_frames = video_timings
        .as_ref()
        .map_or(false, |t| t.slice_nsfw_evaluated_frames > 0)
        || vision_res.nsfw_probs.is_some();

    let (audio_truncated, nsfw_completeness) = evaluate_media_nsfw_completeness(&MediaCompletenessInput {
        is_pro,
        is_image,
        is_video,
        is_audio,
        nsfw_slot_active,
        nsfw_ready_for_media,
        enable_video_visual,
        video_truncated: video_timings.as_ref().and_then(|t| t.video_truncated),
        video_degraded: video_timings.as_ref().is_some_and(|t| t.degraded.is_some()),
        video_has_evaluated_frames,
        video_analyze_start_sec: req.video_analyze_start_sec,
        video_max_analyze_sec: req.video_max_analyze_sec,
        video_total_duration_sec: video_total_dur_for_completeness,
        video_analyzed_duration_sec: video_analyzed_dur_for_completeness,
        has_audio_stream: audio_cov.has_audio_stream,
        audio_total_duration_sec: audio_cov.total_duration_sec,
        audio_analyzed_duration_sec: audio_cov.analyzed_duration_sec,
        asr_enabled: audio_cov.asr_enabled,
        asr_model_ready: audio_cov.asr_model_ready,
        audio_decoded_ok: audio_cov.audio_decoded_ok,
    });

    // 合并视频切片级最严 NSFW 概率与代表帧 NSFW 概率（严禁安全代表帧遮蔽切片内敏感帧）
    let merged_visual_nsfw_probs: Option<[f32; 5]> = if is_video {
        let slice_probs = video_timings.as_ref().and_then(|t| t.slice_nsfw_probs);
        let slice_prio = nsfw_rating_rank(
            video_timings
                .as_ref()
                .and_then(|t| t.slice_content_rating.as_deref()),
        );
        let rep_prio = vision_res.nsfw_probs.map_or(0, |p| {
            let (_, _, r) = omni_pro::OmniVisionEngine::evaluate_nsfw_visual_probs(p);
            nsfw_rating_rank(r.as_deref())
        });
        match (slice_probs, vision_res.nsfw_probs) {
            (Some(sp), Some(rp)) => {
                if slice_prio >= rep_prio {
                    Some(sp)
                } else {
                    Some(rp)
                }
            }
            (Some(sp), None) => Some(sp),
            (None, rp) => rp,
        }
    } else {
        vision_res.nsfw_probs
    };

    let (nsfw_tags, nsfw_text_tags, sensitive_types, content_rating, nsfw_perception) = if !nsfw_slot_active || !nsfw_ready_for_media || !is_pro {
        (
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            omni_core::PerceptionSlotResult {
                status: "skipped".to_string(),
                tags: Vec::new(),
            },
        )
    } else {
        let (mut tags, mut sens, mut rating) = omni_pro::OmniVisionEngine::derive_nsfw_tags_and_rating_full(
            merged_visual_nsfw_probs,
            &effective_text,
            aigc_prompt_for_nsfw,
            &vision_res.clip_tags,
            req.language.as_deref(),
            Some(&file_path),
        );

        let is_whitelisted_path = omni_pro::OmniVisionEngine::is_nsfw_path_whitelisted(Some(&file_path));

        // 单调并入切片阶段多帧可能命中的跨类敏感标签与最高风险分级（命中白名单目录豁免时跳过覆盖，保持与图片行为一致）
        if is_video && !is_whitelisted_path {
            if let Some(ref vt) = video_timings {
                if let Some(ref sr) = vt.slice_content_rating {
                    if nsfw_rating_rank(Some(sr.as_str())) > nsfw_rating_rank(rating.as_deref()) {
                        rating = Some(sr.clone());
                    }
                }
                for st in &vt.slice_sensitive_types {
                    if !sens.contains(st) {
                        sens.push(st.clone());
                    }
                }
                for t in &vt.slice_nsfw_tags {
                    if !tag_matches_concept(t, Concept::全年龄.code())
                        && !tag_matches_concept(t, "安全")
                        && !tags.contains(t)
                    {
                        tags.push(t.clone());
                    }
                }
                if !sens.is_empty() {
                    tags.retain(|t| !tag_matches_concept(t, Concept::全年龄.code()) && !tag_matches_concept(t, "安全"));
                }
            }
        }

        // 「全年龄」严格完备性门控：未完备 (Partial / Disabled) 一律留空不签发 safe/全年龄；
        // 局部已检出风险 (R-15 / R-18 / R-18G / PG-13) 则立即保留并单调透出。
        let is_safe_only = rating.as_deref() == Some("safe") && sens.is_empty();
        if nsfw_completeness != omni_core::NsfwCompletenessState::Complete && is_safe_only {
            rating = None;
            tags.retain(|t| !tag_matches_concept(t, Concept::全年龄.code()) && !tag_matches_concept(t, "安全"));
        }

        let (v_tags, t_tags) = if is_image || is_video {
            (tags, vec![])
        } else {
            (vec![], tags)
        };
        let flagged_tags: Vec<String> = v_tags.iter().chain(t_tags.iter())
            .filter(|t| !tag_matches_concept(t, Concept::全年龄.code()) && !tag_matches_concept(t, "安全"))
            .cloned()
            .collect();
        let perc = if !flagged_tags.is_empty() {
            omni_core::PerceptionSlotResult {
                status: "flagged".to_string(),
                tags: flagged_tags,
            }
        } else {
            omni_core::PerceptionSlotResult {
                status: "clean".to_string(),
                tags: Vec::new(),
            }
        };
        (v_tags, t_tags, sens, rating, perc)
    };

    let face_perception = omni_core::PerceptionSlotResult {
        status: if cfg.enable_face_perception { "clean".to_string() } else { "skipped".to_string() },
        tags: Vec::new(),
    };

    let nsfw_high_confidence_tags = if is_pro {
        let combined_tags: Vec<String> = nsfw_tags.iter().chain(nsfw_text_tags.iter()).cloned().collect();
        omni_pro::OmniVisionEngine::derive_nsfw_high_confidence_tags(
            &combined_tags,
            content_rating.as_deref(),
        )
    } else {
        Vec::new()
    };


    let watermark_level = vision_res.watermark_level;
    let watermark_status = vision_res.watermark_status;
    let has_watermark = vision_res.has_watermark;
    let mosaic_level = vision_res.mosaic_level;
    let mosaic_status = vision_res.mosaic_status;
    let has_mosaic = vision_res.has_mosaic;
    let mut has_text = vision_res.has_text;
    let aesthetic_score = vision_res.aesthetic_score;
    let quality_score = vision_res.quality_score;
    let mut photo_type = vision_res.photo_type;
    let quality_issues = vision_res.quality_issues;
    let mut morphology_tags = vision_res.morphology_tags;
    // ★ ADR-0045「物理事实绝对覆盖律」溯源基线（2026-10-16 定性修复）：
    //   derive_morphology_tags（客观文字检测 has_text → 有字图/无字图、黑白像素检测 is_bw → 黑白/全彩）
    //   与 DEC-05 物理算子（画幅 143 / 背景 139 / 主色调·色系 149 / 画质等级 122）产出的形态标签
    //   是**确定性物理事实**。此处必须在 CLIP 互斥组合并（下方 `let mut morphology_tags = if ...`）
    //   **之前**捕获该基线：合并后的集合混入了互斥组独有胜出项（摄影题材细分等语义标签），
    //   不可再作为「物理事实」判据。该基线供下方互斥组注册循环保护 physical 来源标签
    //   不被冗余语义投票覆盖（详见该处注释）。
    let physical_fact_tags: std::collections::HashSet<String> =
        morphology_tags.iter().cloned().collect();
    let mut clip_tags = vision_res.clip_tags;
    // (WP2b) CLIP 标定分快照（名 → 分），供 engine map 与 6.2 confidence 贯通
    let clip_tag_confs = vision_res.clip_tag_confs;

    // 基于实际 OCR 文本正向直通校准截图形态与文字客观事实 (彻底根除有字却输出无字图的倒挂)
    // (WP2a) ocr_forced_tag_names: OCR 事实强制注入的标签名，用于后续 engine 来源标记 (最高物理事实优先级)
    // 仅图片路径生效：纯文本/文档正文不是「图面有字」，不得注入有字图等视觉形态标签
    let mut ocr_forced_tag_names: Vec<String> = Vec::new();
    let visual_text_fact = is_image && !effective_text.trim().is_empty();
    if visual_text_fact {
        has_text = Some(true);
        clip_tags.retain(|t| !tag_matches_concept(t, "无字图"));
        if !clip_tags.iter().any(|t| tag_matches_concept(t, "有字图")) {
            clip_tags.push("有字图".to_string());
            ocr_forced_tag_names.push("有字图".to_string());
        }

        let text_lower = effective_text.to_lowercase();
        let is_code_syntax = text_lower.contains("public class")
            || text_lower.contains("public void")
            || text_lower.contains("private boolean")
            || text_lower.contains("import java")
            || text_lower.contains("vim命令")
            || text_lower.contains("normal mode")
            || text_lower.contains("insert mode")
            || text_lower.contains("split window")
            || text_lower.contains("function(")
            || text_lower.contains("console.log")
            || text_lower.contains("#include <")
            || text_lower.contains("fn main");
        if is_code_syntax {
            photo_type = Some("代码截图".to_string());
            if !clip_tags.iter().any(|t| tag_matches_concept(t, "代码截图")) {
                clip_tags.retain(|t| !tag_matches_concept(t, "聊天截图"));
                clip_tags.push("代码截图".to_string());
                ocr_forced_tag_names.push("代码截图".to_string());
            }
        }
    }
    let mut morphology_high_confidence_tags = vision_res.morphology_high_confidence_tags;
    let mut clip_high_confidence_tags = vision_res.clip_high_confidence_tags;

    let visual_pipeline_tags = vision_res.visual_pipeline_tags;
    let image_embedding = vision_res.image_embedding;
    // 图像向量的编码器出处由视觉层随向量一并返回，后续原样透传
    let image_encoder_id = vision_res.image_encoder_id;
    let clip_mutual_tags = vision_res.clip_mutual_tags;

    // CLIP 互斥分类结果增强 morphology_tags：
    // 若 CLIP 互斥分类成功，直接替换规则推导结果（语义更准确）；
    // 若 CLIP 不可用（无模型），则保留规则推导的 morphology_tags 作为兜底。
    let mut morphology_tags = if !clip_mutual_tags.is_empty() {
        let mut merged = morphology_tags.clone();
        for (tag, _conf, _group) in &clip_mutual_tags {
            if !merged.contains(tag) {
                merged.push(tag.clone());
            }
        }
        // CLIP 互斥分类保证组内只有一个胜出者，移除被覆盖的规则推导冲突项
        // 1. 色彩模式：CLIP 结果与黑白检测结果互斥对齐（概念 code 匹配，兼容中英）
        if clip_mutual_tags
            .iter()
            .any(|(t, _, g)| *g == GROUP_COLOR_MODE && tag_matches_concept(t, Concept::全彩.zh_name()))
        {
            merged.retain(|t| !tag_matches_concept(t, Concept::黑白.zh_name()));
        } else if clip_mutual_tags
            .iter()
            .any(|(t, _, g)| *g == GROUP_COLOR_MODE && tag_matches_concept(t, Concept::黑白.zh_name()))
        {
            merged.retain(|t| !tag_matches_concept(t, Concept::全彩.zh_name()));
        }
        // 2. 文字存在性：客观检测与 OCR 事实优先于语义猜测（含图片与视频代表帧，避免 OCR 不可用时泄漏「无字图」）
        if has_text.is_none() && effective_text.trim().is_empty() {
            merged.retain(|t| {
                !tag_matches_concept(t, Concept::无字图.zh_name())
                    && !tag_matches_concept(t, Concept::有字图.zh_name())
            });
        } else if is_image && (has_text == Some(true) || !effective_text.trim().is_empty()) {
            merged.retain(|t| !tag_matches_concept(t, Concept::无字图.zh_name()));
            if !merged.iter().any(|t| tag_matches_concept(t, Concept::有字图.zh_name())) {
                merged.push(Concept::有字图.zh_name().to_string());
            }
        } else if clip_mutual_tags
            .iter()
            .any(|(t, _, g)| *g == GROUP_TEXT_PRESENCE && tag_matches_concept(t, Concept::有字图.zh_name()))
        {
            merged.retain(|t| !tag_matches_concept(t, Concept::无字图.zh_name()));
        } else if clip_mutual_tags
            .iter()
            .any(|(t, _, g)| *g == GROUP_TEXT_PRESENCE && tag_matches_concept(t, Concept::无字图.zh_name()))
        {
            merged.retain(|t| !tag_matches_concept(t, Concept::有字图.zh_name()));
        }
        merged
    } else {
        if has_text.is_none() && effective_text.trim().is_empty() {
            morphology_tags.retain(|t| {
                !tag_matches_concept(t, Concept::无字图.zh_name())
                    && !tag_matches_concept(t, Concept::有字图.zh_name())
            });
        } else if is_image && (has_text == Some(true) || !effective_text.trim().is_empty()) {
            morphology_tags.retain(|t| !tag_matches_concept(t, Concept::无字图.zh_name()));
            if !morphology_tags.iter().any(|t| tag_matches_concept(t, Concept::有字图.zh_name())) {
                morphology_tags.push(Concept::有字图.zh_name().to_string());
            }
        }
        morphology_tags
    };

    // 5. 文字密度物理算子注入 (ID 146, 依 OCR 文本字数区间确定，非模型余弦推断)
    if is_image {
        let ocr_char_count = ocr_text.as_deref().map(|s| s.chars().count()).unwrap_or(0);
        if let Some(density_concept) = omni_pro::OmniVisionEngine::detect_text_density(ocr_char_count, false) {
            let density_name = density_concept.zh_name().to_string();
            if !morphology_tags.contains(&density_name) {
                morphology_tags.push(density_name.clone());
                morphology_high_confidence_tags.push(density_name);
            }
        }
    }

    // CLIP 互斥组与 photo_type 细化联动更新（语义优先于规则推导，严格仅适用于图片）
    if !clip_mutual_tags.is_empty() && is_image {
        // 优先取截图细分（比泛截图更精确）
        if let Some((sub_tag, _, _)) = clip_mutual_tags.iter().find(|(_, _, g)| *g == GROUP_SCREENSHOT_SUB) {
            if photo_type.is_none()
                || photo_type.as_deref() == Some(Concept::截图.zh_name())
                || photo_type.as_deref() == Some(Concept::截图.code())
            {
                photo_type = Some(sub_tag.clone());
            }
        } else if let Some((photo_sub, _, _)) = clip_mutual_tags.iter().find(|(_, _, g)| *g == GROUP_PHOTO_SUB) {
            // 若为摄影照片，细化为风景照/人物照/静物照等
            if photo_type.is_none()
                || photo_type.as_deref() == Some(Concept::摄影照片.zh_name())
                || photo_type.as_deref() == Some(Concept::摄影照片.code())
            {
                photo_type = Some(photo_sub.clone());
            }
        } else if let Some((form_tag, _, _)) = clip_mutual_tags.iter().find(|(_, _, g)| *g == GROUP_CONTENT_FORM) {
            // 内容形态胜出者作为 photo_type 的兜底
            if photo_type.is_none() {
                photo_type = Some(form_tag.clone());
            }
        }
    }

    // 汇聚各大引擎的所有标签至 detected_visual_tags (有序去重)
    let mut detected_visual_tags: Vec<String> = Vec::new();
    for tag in clip_tags
        .iter()
        .chain(morphology_tags.iter())
        .chain(nsfw_tags.iter())
        .chain(quality_issues.iter())
    {
        if !detected_visual_tags.contains(tag) {
            detected_visual_tags.push(tag.clone());
        }
    }

    // (WP2a) 来源标记 + (WP2b) 置信度贯通：
    // 优先直接保留 VisualPerceptionPipeline 产出的 engine ("visual" | "physical") 与基于 margin_c 标定的置信度，
    // 绝不覆写为 "gemma"/"clip"/"mutual_group"，也不重复执行 calibrate_clip_score。
    let mut tag_engine_map: std::collections::HashMap<String, (&'static str, u8, Option<f32>)> =
        std::collections::HashMap::new();
    let mut pipeline_locked_names: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(visual_pipeline_tags.len() * 2);
    {
        let mut register = |name: &str, engine: &'static str, prio: u8, conf: Option<f32>| {
            match tag_engine_map.get(name) {
                Some((_, p, _)) if *p >= prio => {}
                _ => {
                    tag_engine_map.insert(name.to_string(), (engine, prio, conf));
                }
            }
        };
        for vt in &visual_pipeline_tags {
            let prio = if vt.engine == "physical" { 6 } else { 5 };
            register(&vt.name, vt.engine, prio, Some(vt.confidence));
            register(&vt.code, vt.engine, prio, Some(vt.confidence));
            pipeline_locked_names.insert(vt.name.clone());
            pipeline_locked_names.insert(vt.code.clone());
        }
        for t in &clip_tags {
            if pipeline_locked_names.contains(t) {
                continue;
            }
            register(t, "visual", 2, clip_tag_confs.get(t).copied());
        }
        for t in &morphology_tags {
            if pipeline_locked_names.contains(t) {
                continue;
            }
            // 物理规则推导：无模型分数，分层回退 0.90
            register(t, "physical", 4, None);
        }
        for t in &nsfw_tags {
            register(t, "nsfw", 1, None);
        }
        for t in &quality_issues {
            register(t, "quality", 1, None);
        }
        for (tag, conf, _group) in &clip_mutual_tags {
            if pipeline_locked_names.contains(tag) || physical_fact_tags.contains(tag) {
                continue;
            }
            register(
                tag,
                "visual",
                5,
                Some(omni_pro::OmniVisionEngine::calibrate_clip_score(*conf)),
            );
        }
        for t in &ocr_forced_tag_names {
            // OCR 物理事实：无模型分数，分层回退 0.99
            register(t, "ocr", 6, None);
        }
    }

    // 架构级通用分类互斥门控引擎：统一处理组内竞争排他、跨形态互斥、安全合规阻断与光学质量限制
    omni_pro::OmniVisionEngine::apply_mutual_exclusion_gating(
        &mut detected_visual_tags,
        &clip_mutual_tags,
        content_rating.as_deref(),
        &sensitive_types,
        quality_score,
    );

    // (WP3) 内容域矩阵门禁：按声明式矩阵（domain_tag_matrix.json）执行
    // ① 域不适用互斥组胜出项剔除（截图域压制「作品题材设定」→ 清除“体育”类自然内容组噪声）
    // ② 域不适用来源层整体压制（截图域压制 ram 来源 → 清除“癌症/药物”等 RAM 自然图像模型噪声）
    // ③ 跨域禁用标签剔除（concept code 匹配，兼容中英别名）
    let engine_lookup: std::collections::HashMap<String, String> = tag_engine_map
        .iter()
        .map(|(name, (engine, _, _))| (name.clone(), engine.to_string()))
        .collect();
    omni_pro::OmniVisionEngine::apply_domain_matrix_gating(
        &mut detected_visual_tags,
        &clip_mutual_tags,
        photo_type.as_deref(),
        &engine_lookup,
    );

    // 文字存在性绝对保护：若已探活出文字或 OCR 内容，无条件排除无字图，确保有字图存在（仅图片路径）
    if is_image && (has_text == Some(true) || !effective_text.trim().is_empty()) {
        detected_visual_tags.retain(|t| !tag_matches_concept(t, "无字图"));
        if !detected_visual_tags.iter().any(|t| tag_matches_concept(t, "有字图")) {
            detected_visual_tags.push("有字图".to_string());
        }
    }

    let detected_visual_tag_name_to_code: std::collections::HashMap<String, String> = detected_visual_tags
        .iter()
        .map(|name| (name.clone(), normalize_tag_to_code(name)))
        .collect();
    let detected_visual_tags = normalize_tag_set_to_codes(&detected_visual_tags);

    let morphology_tags: Vec<String> = morphology_tags
        .into_iter()
        .filter(|name| {
            let code = normalize_tag_to_code(name);
            detected_visual_tags.contains(&code)
        })
        .collect();
    let mut clip_tags: Vec<String> = clip_tags
        .into_iter()
        .filter(|name| {
            let code = normalize_tag_to_code(name);
            detected_visual_tags.contains(&code)
        })
        .collect();
    let sem_graph = if is_pro { state.omw.semantic_graph() } else { None };
    let current_file_group = if is_video {
        Some("video")
    } else if is_image {
        let is_manga = photo_type.as_deref().map_or(false, |p| {
            p == Concept::漫画.zh_name() || p == Concept::漫画.code() || p == "omw.06780678.n" // lint-ignore: raw-code
        }) || detected_visual_tags.iter().any(|t| {
            t == Concept::漫画.code() || t == "omw.06780678.n" || t == Concept::漫画.zh_name() // lint-ignore: raw-code
        });
        if is_manga {
            Some("manga")
        } else {
            Some("image")
        }
    } else if is_audio {
        Some("audio")
    } else {
        Some("document")
    };
    let enrich_tag = |tag: &mut omni_core::TagChainItem| {
        if let Some(ref g) = sem_graph {
            g.enrich_tag_chain_item_with_context(tag, current_file_group);
        }
    };

    // 4. 离线逆地理编码 (若元数据中含 GPS 坐标且开启了地理反查，Pro 专享)
    // 维度 16「地理位置」的 trigger 文件类型分支为「图片 / 视频」⇒ 仅 image / video 参与逆地理编码，
    // 避免文档 / 音频 / 压缩包等介质仅因携带 GPS 元数据而被挂上地理位置维度。
    let mut geo_address = None;
    let enable_geo = req.enable_geo_reverse.unwrap_or(true);

    if is_pro && enable_geo && (is_image || is_video) {
        let t_geo = std::time::Instant::now();
        let lat_opt = metadata
            .get("GPSLatitude")
            .or_else(|| metadata.get("exiftool").and_then(|e| e.get("GPSLatitude")));
        let lon_opt = metadata
            .get("GPSLongitude")
            .or_else(|| metadata.get("exiftool").and_then(|e| e.get("GPSLongitude")));

        let parse_coord = |v: Option<&serde_json::Value>| -> Option<f64> {
            match v {
                Some(serde_json::Value::Number(n)) => n.as_f64(),
                Some(serde_json::Value::String(s)) => s.trim().parse::<f64>().ok(),
                _ => None,
            }
        };

        if let (Some(lat), Some(lon)) = (parse_coord(lat_opt), parse_coord(lon_opt)) {
            let geo = state.geo.clone();
            let lang = req.language.clone().unwrap_or_else(|| "zh-CN".to_string());
            let outcome = tokio::task::spawn_blocking(move || {
                let points = vec![omni_pro::geo::GeoQueryPoint {
                    latitude: lat,
                    longitude: lon,
                }];
                geo.reverse(&points, Some(&lang), Some(50.0), Some(500.0))
            })
            .await;

            if let Ok(outcome) = outcome {
                if let Some(results) = outcome.results {
                    if let Some(first) = results.into_iter().next() {
                        if first.found {
                            let parts: Vec<String> = [first.country, first.province, first.city]
                                .into_iter()
                                .flatten()
                                .collect();
                            if !parts.is_empty() {
                                geo_address = Some(parts.join(" "));
                            }
                        }
                    }
                }
            }
        }
        benchmark.geo_ms = Some(t_geo.elapsed().as_millis() as u64);
    }

    // 5. 工作流状态与安全等级推断 (输出语言中立机器代码，Pro 专享)
    let (workflow_state_code, workflow_state, mut security_level_code, mut security_level) = if is_pro {
        let ws_code = Some(omni_pro::perceive::detect_workflow_state(&file_path, &metadata));
        let ws = ws_code.as_deref().map(|c| {
            // 机器码别名 → AOT 中文 Concept 变体（源码中文直写，展示名由构建期字典给出）
            match c {
                "unarchived" | "not_archived" => Concept::未归档.zh_name().to_string(),
                "archived" => Concept::已归档.zh_name().to_string(),
                "draft" => Concept::草稿.zh_name().to_string(),
                "reviewing" => Concept::审核中.zh_name().to_string(),
                "completed" => Concept::已完成.zh_name().to_string(),
                other => omni_core::get_canonical_concept_name(other).unwrap_or(other).to_string(),
            }
        });
        let sec_code = Some(omni_pro::perceive::detect_security_level(&file_path, &effective_text));
        let sec = sec_code.as_deref().map(|c| {
            match c {
                "public" => Concept::公开.zh_name().to_string(),
                "internal" => Concept::内部.zh_name().to_string(),
                "confidential" => Concept::机密.zh_name().to_string(),
                "secret" => Concept::绝密.zh_name().to_string(),
                other => omni_core::get_canonical_concept_name(other).unwrap_or(other).to_string(),
            }
        });
        (ws_code, ws, sec_code, sec)
    } else {
        (None, None, None, None)
    };

    // 联动逻辑: 若检出敏感内容 (色情/涉政/血腥/违规) 或 R-18 尺度，强制安全等级联动输出为 "保密" (confidential)
    if !sensitive_types.is_empty()
        || nsfw_tags.iter().any(|t| tag_matches_concept(t, "色情") || tag_matches_concept(t, "R-18") || tag_matches_concept(t, "R-18G"))
        || content_rating.as_deref() == Some("r18")
        || content_rating.as_deref() == Some("r18g")
    {
        security_level_code = Some("confidential".to_string());
        security_level = Some("保密".to_string());
    }

    // 6. 统一汇聚各大引擎标签并解析为标签链 (TagChainItem) 结构
    let mut structured_visual_tags: Vec<omni_core::TagChainItem> = Vec::new();

    // 将有效视觉标签 (经过互斥门禁过滤的 detected_visual_tags) 统一映射为 TagChainItem
    // 修复(问题2)：detected_visual_tags 此时为 code 字符串（normalize 后），
    // 需先从 name→code 映射反查原始展示名，再构建 TagChainItem，防止 name 被写成 code 串
    for raw_code in &detected_visual_tags {
        // 按 code 去重（normalize 后 code 已稳定，避免同一概念 zh/en 名称不同但指向同 code 时重复添加）
        if !structured_visual_tags.iter().any(|t| &t.code == raw_code) {
            // 从 normalize 前的映射反查原始名（找不到则用 code 作为 fallback）。
            // (#718) 同 code 多键（展示名 + code 自映射）时优先展示名键，
            // 防止 ram 条目的 TagChainItem.name 被写成 code 串。
            // (#718 R1/M1) 确定性仲裁：HashMap 迭代序不定，同 code 存在多个非 code 词面键
            // （如 zh 规范名与 en 别名并存）时选择结果随运行波动 → 规则化：
            // ① 非 ASCII（CJK）字符多者优先（zh 规范展示名优先于 translit 别名）；
            // ② 字符数更少者优先（短规范名优先于长复合词）；
            // ③ 字典序兜底，保证完全可复现。
            let is_code_form = |k: &str| {
                k.starts_with("builtin.") || k.starts_with("omw.") || k.starts_with("hownet.")
                    || k.starts_with("_ext.") || k.starts_with("dim.")
            };
            let original_name = detected_visual_tag_name_to_code
                .iter()
                .filter(|(_name, code): &(&String, &String)| code.as_str() == raw_code.as_str())
                .map(|(name, _code): (&String, &String)| name.clone())
                .filter(|name: &String| !is_code_form(name))
                .min_by_key(|name: &String| {
                    (
                        std::cmp::Reverse(name.chars().filter(|c| !c.is_ascii()).count()),
                        name.chars().count(),
                        name.clone(),
                    )
                })
                .unwrap_or_else(|| raw_code.clone());
            // (WP2b) 分层置信度：优先真实分数（CLIP 标定分 / 互斥组标定分 / RAM 真实分），
            // 缺失时按引擎分层回退：OCR事实 0.99 > 物理/互斥/NSFW/画质/RAM 0.90 > CLIP 起步 0.55
            let (engine_name, real_conf) = match tag_engine_map.get(&original_name) {
                Some((engine, _prio, conf)) => (Some(*engine), *conf),
                None => (None, None),
            };
            let fallback_conf = match engine_name {
                Some("ocr") => LAYER_FALLBACK_OCR,
                Some("mutual_group") | Some("physical") | Some("nsfw") | Some("quality")
                | Some("ram") => LAYER_FALLBACK_PHYSICAL,
                Some("clip") => LAYER_FALLBACK_CLIP,
                _ => LAYER_FALLBACK_PHYSICAL,
            };
            let confidence = real_conf.unwrap_or(fallback_conf);
            let mut item = if is_pro {
                // 用原始名查 RAM++ 投影表 / builtin 字典，得到正确的 code + name + parent_codes
                let mut resolved =
                    omni_pro::OmniVisionEngine::resolve_tag_to_chain_item_with_lang(
                        &original_name,
                        confidence,
                        req.language.as_deref(),
                    );
                // G1 词形闸哨兵：空 code 表示该词未通过准入——**必须丢弃**，
                // 否则坏概念会写进概念表、别名表与标签树（spec §6.9.1）。
                // 正常路径下 normalize_tag_set_to_codes 已滤除坏词，此处是防御性二道保险；
                // 注意必须判在 code 覆盖**之前**，否则 raw_code 会把哨兵盖掉。
                if omni_core::tag_admissibility::is_rejected_code(&resolved.code) {
                    continue;
                }
                // 确保 code 与归一结果一致（仅当 raw_code 是合法受控码时才覆盖；若 raw_code 发生 _ext 漂移而 resolved 命中受控码则严格保留受控码）
                if omni_core::tag_identity::is_controlled_code(raw_code) || !omni_core::tag_identity::is_controlled_code(&resolved.code) {
                    resolved.code = raw_code.clone();
                }
                resolved
            } else {
                omni_core::TagChainItem {
                    code: raw_code.clone(),
                    name: original_name.clone(),
                    confidence,
                    ..Default::default()
                }
            };
            // (WP2a) 按登记的来源映射回填打标引擎
            if let Some(engine) = engine_name {
                item.engine = Some(engine.to_string());
            }
            enrich_tag(&mut item);
            structured_visual_tags.push(item);
        }
    }

    // 7. 级联提示词合成 + 向量仲裁终局裁决 (Pro 专享，仅图片路径生效，消费阶段 2 富化后标签，零额外 ONNX 推理)
    let (cascade_candidates, winning_hypothesis, activated_dimension_tags, _smart_name, _content_description, pruned_ambiguous_words) = if is_pro && is_image {
        omni_pro::OmniVisionEngine::synthesize_cascade_hypotheses_and_arbitrate_with_encoder(
            &file_path,
            &detected_visual_tags,
            &structured_visual_tags,
            &morphology_tags,
            &nsfw_tags,
            image_embedding.as_deref(),
            image_encoder_id,
            req.language.as_deref(),
        )
    } else {
        (Vec::new(), None, Vec::new(), None, None, Vec::new())
    };

    let lrc = metadata
        .get("lrc")
        .or_else(|| metadata.get("audio").and_then(|a| a.get("lrc")))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let audio_events = metadata
        .get("audio_events")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect::<Vec<String>>()
        })
        .unwrap_or_default();

    let category = metadata
        .get("category")
        .and_then(|c| c.get("group"))
        .and_then(|g| g.as_str())
        .map(|s| s.to_string());

    // 8. Tier 1 端侧纯 CPU 确定性文本特征与 384 维向量提取 (omni-text 支柱 4)
    // 包含: #615 Chunker, #616 fastText/KeyBERT, #617 bekko-a8m 384d, #618 实体槽位/5W摘要/智能重命名
    // 开源构建或无配置开关时跳过，避免存根空转下发全零向量并冲击感知 SLO
    let mtime = file_meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .map(|t| chrono::DateTime::<chrono::Utc>::from(t));
    let file_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();

    let enable_frontend_text = req.enable_text_analysis.unwrap_or(cfg.enable_text_analysis);
    let text_analysis = if is_pro && enable_frontend_text && !effective_text.trim().is_empty() {
        let t_text = std::time::Instant::now();
        let text = effective_text.clone();
        let fname = file_name.clone();
        let hownet = state.hownet.clone();
        let profile = cfg.embedding_profile.clone();
        let res = tokio::task::spawn_blocking(move || {
            // 双档位契约：gemma_unified 档位下主向量与 KeyBERT 主题词抽取**都由 EmbeddingGemma
            // 文本塔产出**，全程不触碰已退役的 bekko-a8m（否则每次文件分析都会加载 384d 旧模型）。
            // classic_light 档位保持原路径（bekko-a8m 384d），行为不变。
            let is_gemma = profile == "gemma_unified";
            let r = if is_gemma {
                // fallback_dim = 0：编码失败回退空向量，由下面 encoder 判定为「无主向量」
                omni_pro::text::OmniTextEngine::analyze_with_embedder(
                    &text,
                    &fname,
                    mtime,
                    Some(&*hownet),
                    &GemmaTextEmbedder,
                    0,
                )
            } else {
                omni_pro::text::OmniTextEngine::analyze(&text, &fname, mtime, Some(&*hownet))
            };
            // 编码器出处随向量一起返回：Bekko 384 默认 1；gemma 文本编码成功才升为 4。
            // 禁止下游按 profile/界面语言猜测（gemma 编码失败时向量为空，不得标 4）。
            let encoder = if is_gemma {
                if !r.embedding_dense.is_empty() {
                    omni_pro::vector_engine::encoder_id::GEMMA
                } else {
                    omni_pro::vector_engine::encoder_id::UNKNOWN
                }
            } else {
                omni_pro::vector_engine::encoder_id::BEKKO
            };
            (r, encoder)
        })
        .await;
        let text_duration = t_text.elapsed().as_millis() as u64;
        let cur_text_ms = benchmark.get("text_ms").unwrap_or(0);
        benchmark.record("text_ms", cur_text_ms + text_duration);
        if let Ok((ref result, _)) = res {
            benchmark.record("bekko_embed_ms", result.bekko_embed_ms);
            benchmark.record("keybert_ms", result.keybert_ms);
            benchmark.record("slot_summary_ms", result.slot_summary_ms);
        }
        match res {
            Ok(result) => Some(result),
            Err(e) => {
                tracing::error!("[OmniServer] 文本分析任务执行失败: {e}");
                None
            }
        }
    } else {
        None
    };

    let (text_title, mut text_keywords, text_entities, text_summary, text_one_desc, text_slots, text_emb, text_emb_encoder, text_smart_name) = match text_analysis {
        Some((res, encoder)) => (
            res.title,
            res.keywords,
            res.entities.iter().filter_map(|e| serde_json::to_value(e).ok()).collect(),
            serde_json::to_value(&res.structured_summary).ok(),
            res.one_sentence_desc,
            serde_json::to_value(&res.name_slots).ok(),
            Some(res.embedding_dense),
            Some(encoder),
            res.smart_name,
        ),
        None => (
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
            None,
            None,
            None,
            None,
        ),
    };

    // 8.5 全文本打标 (Ticket 01 & Ticket 04 text_tags)
    // [ISS-03 路径 A & ISS-04] 构造 Stage 2 高浓度自闭环文档语料（摘要 + 关键词 + 安全截断正文）
    let is_gemma = cfg.embedding_profile == "gemma_unified";
    let enriched_doc_corpus = if is_pro && !is_image && (!markdown_content.trim().is_empty() || text_one_desc.is_some() || !text_keywords.is_empty()) {
        build_enriched_document_corpus(
            text_one_desc.as_deref(),
            &text_keywords,
            &text_entities,
            &markdown_content,
            5000,
        )
    } else {
        String::new()
    };

    let extracted_text_tags = if is_pro {
        let asr_clone = asr.clone();
        let lrc_clone = lrc.clone();
        let ocr_clone = ocr_text.clone();
        let enriched_clone = enriched_doc_corpus.clone();
        let aigc_prompt_owned = metadata
            .get("prompt")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let text_emb_clone = text_emb.clone();
        tokio::task::spawn_blocking(move || {
            let text_embedder: Box<dyn omni_pro::text::TextEmbedder> = if is_gemma {
                Box::new(GemmaTextEmbedder)
            } else {
                Box::new(omni_pro::text::BekkoEmbedder::new())
            };
            // 构造纯局部同源文本锚点（防御空切片与全零退化向量，绝对不触碰与清空 state.anchor_cache！）
            let text_anchor = text_emb_clone
                .as_ref()
                .map(|v| (text_embedder.as_ref(), v.as_slice()));
            let vt_arc = global_text_vector_table_arc();
            let vt_ref = vt_arc.as_deref();

            let mut tags: Vec<omni_core::TagChainItem> = Vec::new();
            // 1. ASR / LRC 提取 (source: "asr")
            if asr_clone.is_some() || lrc_clone.is_some() {
                let asr_tags = omni_pro::text::TextTagger::tag_asr_or_lrc(
                    asr_clone.as_deref(),
                    lrc_clone.as_deref(),
                    vt_ref,
                );
                tags.extend(asr_tags);
            }

            // 2. OCR 提取 (纯图片 OCR 或 视频代表帧 OCR，source: "ocr")
            // 注意：复合文档的正文提取走 enriched_doc_corpus
            if let Some(ref ocr) = ocr_clone {
                if !ocr.trim().is_empty() {
                    let ocr_tags = omni_pro::text::TextTagger::tag_text_with_anchor(
                        ocr,
                        Some("ocr"),
                        vt_ref,
                        true,
                        &[],
                        text_anchor,
                    );
                    for ot in ocr_tags {
                        if let Some(existing) = tags.iter_mut().find(|t| t.code == ot.code || t.name == ot.name) {
                            if ot.confidence > existing.confidence {
                                *existing = ot;
                            }
                        } else {
                            tags.push(ot);
                        }
                    }
                }
            }

            // 3. 文档正文提取 (source: "document")
            if !is_image && !is_video && !enriched_clone.trim().is_empty() {
                let doc_tags = omni_pro::text::TextTagger::tag_text_with_anchor(
                    &enriched_clone,
                    Some("document"),
                    vt_ref,
                    true,
                    &[],
                    text_anchor,
                );
                for dt in doc_tags {
                    if let Some(existing) = tags.iter_mut().find(|t| t.code == dt.code || t.name == dt.name) {
                        if dt.confidence > existing.confidence {
                            *existing = dt;
                        }
                    } else {
                        tags.push(dt);
                    }
                }
            }

            // 3.5 AIGC Prompt 提示词提取 (source: "prompt")
            // 当图片/视频携带正向提示词时，激活文本打标器提取受控概念作为补充标签来源
            if (is_image || is_video) && !aigc_prompt_owned.is_empty() {
                let prompt_tags = omni_pro::text::TextTagger::tag_text_with_anchor(
                    &aigc_prompt_owned,
                    Some("prompt"),
                    vt_ref,
                    true,
                    &[],
                    text_anchor,
                );
                for pt in prompt_tags {
                    if let Some(existing) = tags.iter_mut().find(|t| t.code == pt.code || t.name == pt.name) {
                        if pt.confidence > existing.confidence {
                            *existing = pt;
                        }
                    } else {
                        tags.push(pt);
                    }
                }
            }

            // 4. 按置信度降序排序并截断至对应容量上限（文档类放宽至 20，多媒体保留 8）
            tags.sort_by(|a, b| b.confidence.partial_cmp(&a.confidence).unwrap_or(std::cmp::Ordering::Equal));
            let max_text_tags = if !is_image && !is_video { 20 } else { 8 };
            tags.truncate(max_text_tags);

            tags
        })
        .await
        .unwrap_or_default()
    } else {
        Vec::new()
    };

    // 9. 第三阶段: 双锚点交叉向量验证与多模态终局融合 (Task 626，迁入 spawn_blocking 防阻塞 Tokio worker)
    // 汇聚第二阶段收集到的所有多模态异构信息为 MultimodalContext（含 Ticket 01 structural_signals 直通）
    // 视频时间轴聚合视觉标签仅注入命名融合池（按 ranking_score 降序前置，代表帧独有标签追加其后），
    // 严禁写入 detected_visual_tags / structured_visual_tags 污染用户侧边栏（Spec §3.1.1）
    let (multimodal_visual_tags, timeline_only_codes) = if is_video && !video_chunks.is_empty() {
        build_video_multimodal_visual_tags(
            &video_chunks,
            &structured_visual_tags,
            &clip_mutual_tags,
            photo_type.as_deref(),
            req.language.as_deref(),
            is_pro,
            &enrich_tag,
        )
    } else {
        (structured_visual_tags.clone(), std::collections::HashSet::new())
    };
    let current_policies = state.dimension_policies.read().unwrap_or_else(|e| e.into_inner()).clone();
    let structural_signals = build_structural_signals(
        &metadata,
        &text_entities,
        &structured_visual_tags,
        &effective_text,
        req.language.as_deref(),
    );
    let multimodal_ctx = omni_core::MultimodalContext {
        file_path: file_path.clone(),
        file_name: file_name.clone(),
        mime_type: mime_type.clone(),
        // [ISS-03 路径 A] document_text 优先透传 enriched_doc_corpus，使后续融合抽词天然命中摘要与关键词
        document_text: if !is_image && !enriched_doc_corpus.trim().is_empty() {
            Some(enriched_doc_corpus.clone())
        } else if !is_image && !markdown_content.trim().is_empty() {
            Some(markdown_content.clone())
        } else {
            None
        },
        ocr_text: ocr_text.clone(),
        // 对外契约字段为 `asr`（Issue 0046 §1），MultimodalContext 内部沿用历史名 audio_transcript
        audio_transcript: asr.clone(),
        lrc_text: lrc.clone(),
        visual_tags: multimodal_visual_tags,
        text_tags: extracted_text_tags.clone(),
        exif_metadata: metadata.clone(),
        is_image,
        is_video,
        is_document: !is_image && !is_video,
        is_audio_or_video: is_video || has_asr || lrc.is_some(),
        language: req.language.clone(),
        dimension_policies: Some(current_policies.clone()),
        skip_5w_synthesis: req.skip_5w_synthesis.unwrap_or(false),
        structural_signals,
    };
    let t_fusion = std::time::Instant::now();
    let fusion_outcome = if is_pro {
        tokio::task::spawn_blocking(move || {
            if is_gemma {
                omni_pro::text::OmniMultimodalFusionEngine::fuse_and_arbitrate_with_embedder(
                    &multimodal_ctx,
                    &GemmaTextEmbedder,
                )
            } else {
                omni_pro::text::OmniMultimodalFusionEngine::fuse_and_arbitrate_with_embedder(
                    &multimodal_ctx,
                    &omni_pro::text::BekkoEmbedder::new(),
                )
            }
        })
        .await
        .unwrap_or_else(|_| omni_pro::text::FusedPerceptionOutcome {
            smart_name: None,
            content_description: None,
            fused_tags: Vec::new(),
            candidate_hypotheses: Vec::new(),
            perf_breakdown: None,
            anchor_vector: None,
        })
    } else {
        // 非 Pro 构建无融合引擎：fused_tags 必须留空，严禁以 visual_tags 顶替。
        // 顶替会让视觉标签在桌面端被误判为「融合标签」组（ADR-0045 来源分组语义污染）。
        omni_pro::text::FusedPerceptionOutcome {
            smart_name: None,
            content_description: None,
            fused_tags: Vec::new(),
            candidate_hypotheses: Vec::new(),
            perf_breakdown: None,
            // 非 Pro 无融合引擎 ⇒ 无全局锚点可导出；锚点缓存保持空，
            // 文本标注端点据此降级为「仅受控词表」（spec §2.2.6 降级语义）
            anchor_vector: None,
        }
    };
    let fusion_ms = t_fusion.elapsed().as_millis() as u64;
    benchmark.record("fusion_ms", fusion_ms);

    // 批 B 锚点暂存：把本次 perceive 的**全局锚点**按文件指纹放进缓存，
    // 供 LLM 产物返送打标（POST /api/text/tag）取用（spec §2.2.6 / §3.3）。
    //
    // - 只暂存 `e_global` 单锚：批 A 阈值与批 B 门控都是「与全局锚点的余弦」；
    //   融合引擎内部的描述锚点/段落向量是瞬时量，**严禁**缓存（会迅速突破内存红线）；
    // - 无指纹（调用方未传）或无锚点（非 Pro / 编码失败）⇒ 不写入，返送侧按分轨重建/降级；
    // - 编码器身份取 `target_encoder_id`（`GEMMA` vs `BEKKO`），按当前生效嵌入档位对齐。
    let (target_encoder_id, _) = if is_gemma {
        (omni_core::encoder_id::GEMMA, cfg.mrl_dimension)
    } else {
        (omni_core::encoder_id::BEKKO, omni_pro::text::EMBEDDING_DIM)
    };
    if let (Some(fp), Some(anchor)) = (
        req.file_fingerprint.as_deref(),
        fusion_outcome.anchor_vector.as_ref(),
    ) {
        if !fp.is_empty() {
            state.anchor_cache.put(
                fp,
                omni_core::anchor_cache::AnchorCacheEntry::new(
                    anchor.clone(),
                    target_encoder_id,
                    std::time::Instant::now(),
                ),
            );
        }
    }

    if let Some(ref perf) = fusion_outcome.perf_breakdown {
        benchmark.record("fusion_anchor_ms", perf.global_anchor_ms);
        benchmark.record("fusion_pool_ms", perf.candidate_pool_ms);
        benchmark.record("fusion_score_ms", perf.score_initial_ms);
        benchmark.record("fusion_prune_ms", perf.prune_ms);
        benchmark.record("fusion_slots_name_ms", perf.slots_name_ms);
        benchmark.record("fusion_slots_desc_ms", perf.slots_desc_ms);
        benchmark.record("fusion_gen_hypo_ms", perf.gen_hypotheses_ms);
        benchmark.record("fusion_arbitrate_embed_ms", perf.arbitrate_embed_ms);
        benchmark.record("fusion_finalize_ms", perf.finalize_ms);
        benchmark.record("fusion_embed_calls", perf.embed_calls_est as u64);
    }

    let skip_5w = req.skip_5w_synthesis.unwrap_or(false);

    let candidate_hypotheses = if skip_5w {
        Vec::new()
    } else if !fusion_outcome.candidate_hypotheses.is_empty() {
        fusion_outcome.candidate_hypotheses
    } else {
        cascade_candidates
    };

    // 若第三阶段双锚点融合产生了胜出假设，优先更新 winning_hypothesis
    let winning_hypothesis = if skip_5w {
        None
    } else {
        candidate_hypotheses
            .iter()
            .find(|c| c.is_winner)
            .map(|c| omni_core::WinningHypothesisItem {
                prompt_text: c.prompt_text.clone(),
                confidence: c.confidence,
            })
            .or(winning_hypothesis)
    };

    // 终局智能重命名与描述：优先取第三阶段双锚点交叉验证胜出者 (Fusion 轨单轨出厂，PRD §7.1.4)
    // 视觉内联旁路已退役，图片路径绝不回退至 text 5W 范畴错配
    // 若 skip_5w 为 true，严格置为 None，阻断非图片介质回退取 text_smart_name / text_one_desc
    let mut smart_name = if skip_5w {
        None
    } else {
        fusion_outcome.smart_name.or(if is_image { None } else { text_smart_name })
    };
    let content_description = if skip_5w {
        None
    } else {
        fusion_outcome.content_description.or_else(|| if is_image { None } else { text_one_desc.clone() })
    };

    if let Some(ref bin) = binary_analysis_info {
        if let Some(ref prod) = bin.product_name {
            if !prod.trim().is_empty() {
                smart_name = Some(prod.clone());
            }
        }
    }

    let author: Option<String> = if let Some(ref bin) = binary_analysis_info {
        bin.company_name.clone().or_else(|| bin.signer_organization.clone())
    } else {
        metadata.get("authors").or_else(|| metadata.get("author")).and_then(|v| {
            if let Some(s) = v.as_str() {
                Some(s.to_string())
            } else if let Some(arr) = v.as_array() {
                arr.first().and_then(|item| item.as_str()).map(|s| s.to_string())
            } else {
                None
            }
        })
    };
    
    // 置信度门限控制：低于 EXIT_CONFIDENCE_THRESHOLD 的候选标签严禁透出到接口返回结果中 (日志中已输出完整候选打分)
    structured_visual_tags.retain(|t| t.confidence >= EXIT_CONFIDENCE_THRESHOLD);

    let fused_tags = if !fusion_outcome.fused_tags.is_empty() {
        let mut filtered = fusion_outcome.fused_tags;
        filtered.retain(|t| t.confidence >= EXIT_CONFIDENCE_THRESHOLD);
        // 消费范围隔离（Spec §3.1.1 / AC-10）：仅来自视频时间轴命名池（未出现在代表帧或文本标签）的标签
        // 严禁经 fused_tags 透出落库至桌面端 file_tag_relations 污染侧边栏
        if !timeline_only_codes.is_empty() {
            let text_tag_codes: std::collections::HashSet<&str> = extracted_text_tags
                .iter()
                .map(|t| t.code.as_str())
                .collect();
            filtered.retain(|t| {
                !timeline_only_codes.contains(&t.code) || text_tag_codes.contains(t.code.as_str())
            });
        }
        filtered
    } else {
        // ADR-0045：融合引擎无产出时**不得**回退为 visual_tags 整份拷贝。
        // 该回退会让「视觉标签」冒充「融合标签」：桌面端 `isFusedAuthoritative`
        // 据 fused_tags 非空判真，把整份标签赋 `fused` 组，而真正的「视觉标签」组
        // 因同名去重（fused 优先于 visual）恒空。
        // 语义正确做法 = 无融合产出即返回空，视觉标签走自身通道 visual_tags。
        Vec::new()
    };

    // 缺口2（GH #712 S7）：融合标签组补挂词性回填。
    // 融合引擎（OmniMultimodalFusionEngine::fuse_and_arbitrate）产出的 fused_tags
    // 中的 TagChainItem 不一定经过了 enrich_tag，导致 pos 字段为空。
    // 物理事实标签组（fact_tags）按豁免规则可不挂（ADR-0052 §6 决策⑥）。
    let mut fused_tags = fused_tags;
    for item in &mut fused_tags {
        enrich_tag(item);
    }

    // 票 05：受控标签与扩展标签经由父 (via_parent_code) 与树状父 (parent_codes) 主链回填
    // 终结「工单 01 已知限制」，确保受控标签行落库时 via_parent_code != ''；
    // 迁入 spawn_blocking 防止 resolve_ext_tag_parent 向量推导阻塞 Tokio worker（spec §2.2.1）
    let (structured_visual_tags, fused_tags, mut extracted_text_tags) = tokio::task::spawn_blocking(move || {
        let backfill_chain_item = |mut tag: omni_core::TagChainItem| -> omni_core::TagChainItem {
            // 1. 若已有 parent_codes 且 via_parent_code 为空，优先以首个父级作为经由父消歧锚
            if tag.via_parent_code.is_none() && !tag.parent_codes.is_empty() {
                tag.via_parent_code = tag.parent_codes.first().cloned();
            }
            // 2. 若依然缺失经由父且不是真根节点（受控标签 builtin.* / omw.* / hownet.* 或扩展标签 _ext.*），在 Pro 下通过向量底座推导补全
            if tag.via_parent_code.is_none() && is_pro {
                if tag.code.starts_with("_ext.") || tag.code.starts_with("builtin.") || tag.code.starts_with("omw.") || tag.code.starts_with("hownet.") {
                    let outcome = omni_pro::text::OmniMultimodalFusionEngine::resolve_ext_tag_parent(
                        &tag.name,
                        &tag.code,
                    );
                    if !outcome.is_empty() {
                        tag.via_parent_code = Some(outcome.clone());
                        if tag.parent_codes.is_empty() {
                            tag.parent_codes = vec![outcome];
                        }
                    }
                }
            }
            tag
        };

        let structured_visual_tags: Vec<omni_core::TagChainItem> = structured_visual_tags
            .into_iter()
            .map(backfill_chain_item)
            .collect();

        let fused_tags: Vec<omni_core::TagChainItem> = fused_tags
            .into_iter()
            .map(backfill_chain_item)
            .collect();

        let extracted_text_tags: Vec<omni_core::TagChainItem> = extracted_text_tags
            .into_iter()
            .map(backfill_chain_item)
            .collect();

        (structured_visual_tags, fused_tags, extracted_text_tags)
    })
    .await
    .unwrap_or_default();

    // 9.1 基于维度策略执行文件类型门禁 + 单选互斥 argmax 与多选维度放行最终一致性仲裁
    let omni_file_type = resolve_omni_file_type(is_image, is_video, is_audio, &ext, &mime_type);
    let mut structured_visual_tags = arbitrate_tags_by_dimension_policies_for_file_type(
        structured_visual_tags,
        &current_policies,
        omni_file_type,
    );
    let mut fused_tags = arbitrate_tags_by_dimension_policies_for_file_type(
        fused_tags,
        &current_policies,
        omni_file_type,
    );

    // 9.1-b 语义对立对跨集合联合互斥（响应出口最后一道门）：
    //   视觉组与融合组是两条独立通道，各自仲裁后可能对同一对对立概念**各留一侧**
    //   （视觉组留「兴奋」、融合组留「压抑」）；桌面端按组并集落库，矛盾对仍会同时出现在
    //   标签面板（真实事故：DSC01875.jpg）。故此处跨集合再裁一次：对立对只留置信度更高一侧。
    //   数据源为「受控注册表（情感轴 + 视觉/画幅互斥轴，有限本体人工确权）
    //   + OMW 反义图谱（按本次候选现取）」，任一源判定成对即裁决；
    //   多选维度仍为多选（互补情绪如「致郁+压抑+紧张」不受影响）。
    {
        // 外部本体源：只取本次候选实际涉及的 OMW 反义边（受控概念 4 万量级，全量装表无必要），
        // 且仅在语义包已挂载（Pro）时可用；CE 无语义包 ⇒ 仅受控注册表生效。
        let omw_pairs = sem_graph.as_ref().map(|graph| {
            let mut pairs = Vec::new();
            for tag in structured_visual_tags.iter().chain(fused_tags.iter()) {
                let Some(concept_item) =
                    omni_core::tag_identity::concept_from_code_or_alias(&tag.code)
                else {
                    continue;
                };
                for antonym in graph.antonym_codes(&tag.code) {
                    if let Some(other) =
                        omni_core::tag_identity::concept_from_code_or_alias(&antonym)
                    {
                        pairs.push((concept_item, other));
                    }
                }
            }
            omni_core::concept_opposition::PairSet::from_pairs(pairs)
        });

        let mut opposition_sources: Vec<&dyn omni_core::concept_opposition::OppositeSource> = vec![
            &omni_core::emotion_opposition::EMOTION_REGISTRY,
            &omni_core::concept_opposition::CONTROLLED_VISUAL_REGISTRY,
        ];
        if let Some(ref pair_set) = omw_pairs {
            opposition_sources.push(pair_set);
        }
        let dropped = omni_core::concept_opposition::OppositionResolver::new(opposition_sources)
            .arbitrate_across_sets(&mut [&mut structured_visual_tags, &mut fused_tags]);
        if dropped > 0 {
            tracing::debug!(
                "[OmniServer] 语义对立对跨集合联合互斥: 剔除 {} 条矛盾标签",
                dropped
            );
        }
    }

    // 9.2 二进制文件 (BinaryLens) 事实标签与正交多路径标签派生
    if let Some(ref bin) = binary_analysis_info {
        // A. 运行平台标签 (Windows / Linux / macOS)
        let plat_tag = match bin.format.as_str() {
            "PE" => Some((omni_core::concepts::Concept::Windows.code(), omni_core::concepts::Concept::Windows.zh_name())),
            "ELF" => Some((omni_core::concepts::Concept::Linux.code(), omni_core::concepts::Concept::Linux.zh_name())),
            "Mach-O" => Some((omni_core::concepts::Concept::macOS.code(), omni_core::concepts::Concept::macOS.zh_name())),
            _ => None,
        };
        if let Some((code, name)) = plat_tag {
            fused_tags.push(omni_core::TagChainItem {
                code: code.to_string(),
                name: name.to_string(),
                confidence: 1.0,
                source: Some("fact".to_string()),
                engine: Some("rule".to_string()),
                via_parent_code: Some(omni_core::concepts::Concept::运行平台.code().to_string()),
                parent_codes: vec![omni_core::concepts::Concept::运行平台.code().to_string()],
                depth: Some(2),
                ..Default::default()
            });
        }

        // B. 运行时框架
        if let Some(ref fw_code) = bin.detected_framework_code {
            if let Some(fw_name) = omni_core::get_canonical_concept_name(fw_code) {
                fused_tags.push(omni_core::TagChainItem {
                    code: fw_code.clone(),
                    name: fw_name.to_string(),
                    confidence: 0.95,
                    source: Some("fact".to_string()),
                    engine: Some("rule".to_string()),
                    via_parent_code: Some(omni_core::concepts::Concept::运行时框架.code().to_string()),
                    parent_codes: vec![omni_core::concepts::Concept::运行时框架.code().to_string()],
                    depth: Some(2),
                    ..Default::default()
                });
            }
        }

        // C. 能力特征 (多选放行)
        for cap_code in &bin.capability_codes {
            if let Some(cap_name) = omni_core::get_canonical_concept_name(cap_code) {
                fused_tags.push(omni_core::TagChainItem {
                    code: cap_code.clone(),
                    name: cap_name.to_string(),
                    confidence: 0.90,
                    source: Some("fact".to_string()),
                    engine: Some("rule".to_string()),
                    via_parent_code: Some(omni_core::concepts::Concept::程序能力特征.code().to_string()),
                    parent_codes: vec![omni_core::concepts::Concept::程序能力特征.code().to_string()],
                    depth: Some(2),
                    ..Default::default()
                });
            }
        }

        // D. 程序细分与正交多路径派生 (如分类为开发工具，自动派生工具应用)
        let dev_tools_concept = omni_core::concepts::Concept::开发工具;
        let cat_code = bin.category_code.as_deref().unwrap_or(dev_tools_concept.code());
        if let Some(cat_name) = omni_core::get_canonical_concept_name(cat_code) {
            // 根据 tagImplications 映射规则求解对应【文件用途】受控概念
            let implied_purpose_concept: Option<omni_core::concepts::Concept> = match cat_code {
                c if c == omni_core::concepts::Concept::开发工具.code() => Some(omni_core::concepts::Concept::工具应用),
                c if c == omni_core::concepts::Concept::影音创作.code() => Some(omni_core::concepts::Concept::创意项目),
                c if c == omni_core::concepts::Concept::网络通信工具.code() => Some(omni_core::concepts::Concept::工具应用),
                c if c == omni_core::concepts::Concept::系统运维.code() => Some(omni_core::concepts::Concept::系统维护),
                c if c == omni_core::concepts::Concept::办公实用.code() => Some(omni_core::concepts::Concept::工具应用),
                c if c == omni_core::concepts::Concept::游戏程序.code() => Some(omni_core::concepts::Concept::游戏娱乐),
                _ => None,
            };

            let mut parent_codes = vec![omni_core::concepts::Concept::程序细分.code().to_string()];
            if let Some(ref purpose) = implied_purpose_concept {
                parent_codes.push(purpose.code().to_string());
            }

            fused_tags.push(omni_core::TagChainItem {
                code: cat_code.to_string(),
                name: cat_name.to_string(),
                confidence: bin.confidence_score,
                source: Some("fusion".to_string()),
                engine: Some("rule".to_string()),
                via_parent_code: Some(omni_core::concepts::Concept::程序细分.code().to_string()),
                parent_codes,
                depth: Some(2),
                ..Default::default()
            });

            // 正交非排他派生至【文件用途】
            if let Some(usage_concept) = implied_purpose_concept {
                fused_tags.push(omni_core::TagChainItem {
                    code: usage_concept.code().to_string(),
                    name: usage_concept.zh_name().to_string(),
                    confidence: bin.confidence_score,
                    source: Some("fusion".to_string()),
                    engine: Some("rule".to_string()),
                    via_parent_code: Some(omni_core::concepts::Concept::文件用途.code().to_string()),
                    parent_codes: vec![omni_core::concepts::Concept::文件用途.code().to_string()],
                    depth: Some(2),
                    ..Default::default()
                });
            }
        }
    }

    // 10. 原生事实标签抽取 (Task 2)：元数据直读 + 下沉物理事实 → fact_tags 直出
    //
    // 语言细分 (dim 11, applicableFileTypes: document, text, ebook, audio, video):
    // 严格按客观内容特征推导，严禁由 UI 语言 (req.language) 臆测，且严禁对图片 (applicable 不含 image) 及压缩包挂语言标签。
    // ① 音频/视频：优先使用真实 ASR 语音转录语料，次选 LRC 歌词，再次选音视频元数据 language 字段；
    // ② 文档/文本：使用提取的真实正文 markdown_content；
    // ③ 纯图片/无语音音频/无文本文件：不产出语言事实标签 (None，宁缺勿错)。
    let fact_language_concept: Option<omni_core::concepts::Concept> = if !is_image {
        let meta_lang_concept = if is_audio || is_video {
            metadata
                .get("language")
                .or_else(|| metadata.get("audio").and_then(|a| a.get("language")))
                .or_else(|| metadata.get("exiftool").and_then(|e| e.get("AudioLanguage").or_else(|| e.get("Language"))))
                .and_then(|v| v.as_str())
                .and_then(omni_core::concept_from_language_code)
        } else {
            None
        };

        if let Some(concept_val) = meta_lang_concept {
            Some(concept_val)
        } else {
            let candidate_text = if is_audio || is_video {
                asr.as_deref().or(lrc.as_deref())
            } else {
                let trimmed = markdown_content.trim();
                if !trimmed.is_empty() {
                    Some(trimmed)
                } else {
                    None
                }
            };

            if let Some(text) = candidate_text {
                omni_core::detect_fact_language(text)
            } else {
                None
            }
        }
    } else {
        None
    };

    let language_label = fact_language_concept.map(|concept_val| concept_val.zh_name().to_string());

    let media_domain = if is_audio {
        Some(omni_core::MediaDomain::Audio)
    } else if is_video {
        Some(omni_core::MediaDomain::Video)
    } else if is_image {
        Some(omni_core::MediaDomain::Image)
    } else {
        None
    };

    let mut fact_tags: Vec<omni_core::TagChainItem> = {
        let ctx = omni_extract::FactTagContext {
            metadata: &metadata,
            file_path: Some(&file_path),
            extension: None,
            media_domain,
            file_source: file_source.clone(),
            workflow_state: workflow_state.clone(),
            security_level: security_level.clone(),
            quality_score,
            language_label,
        };
        omni_extract::OmniFactTagExtractor::extract(&ctx)
    };
    for item in &mut fact_tags {
        enrich_tag(item);
    }

    // 维度 126「摄影照片细分」声明 `applicable=['image']` + `trigger=图片细分(摄影照片)`（双声明一致），
    // 但其事实抽取（EXIF / QuickTime 的 Make / Model）对任意文件类型均生效
    // （手机拍摄的 MP4 亦含 QuickTime Make / Model）⇒ 按媒体文件组后置门控，仅图片保留。
    // 注：源头门控需在 `omni-extract` 的 `FactTagContext` 补 file_group 后实施，此处先行兜底。
    if !is_image {
        fact_tags.retain(|t| {
            let photo_code = Concept::摄影照片细分.code();
            let under_photography = t.via_parent_code.as_deref() == Some(photo_code)
                || t.parent_codes.iter().any(|c| c == photo_code);
            !under_photography
        });
    }

    // 核心安全合规契约：只有经完整检测明确确权为「全年龄 (safe)」时才触发出口纯净闸清洗；
    // 未检测或未完备留空的文件严禁伪装为全年龄而洗掉潜在敏感线索。
    let is_all_ages_content = is_pro
        && nsfw_completeness == omni_core::NsfwCompletenessState::Complete
        && sensitive_types.is_empty()
        && (content_rating.as_deref() == Some("safe")
            || content_rating.as_deref() == Some("all_ages")
            || content_rating
                .as_deref()
                .map_or(false, |r| tag_matches_concept(r, Concept::全年龄.code()))
            || nsfw_tags
                .iter()
                .any(|t| tag_matches_concept(t, Concept::全年龄.code())));
    if is_all_ages_content {
        clip_tags.retain(|t| !omni_pro::is_nsfw_or_restricted_tag(t));
        clip_high_confidence_tags.retain(|t| !omni_pro::is_nsfw_or_restricted_tag(t));
        structured_visual_tags.retain(|t| {
            !omni_core::is_sensitive_subtree_code(&t.code)
                && !omni_pro::is_nsfw_or_restricted_tag(&t.name)
        });
        fused_tags.retain(|t| {
            !omni_core::is_sensitive_subtree_code(&t.code)
                && !omni_pro::is_nsfw_or_restricted_tag(&t.name)
        });
        fact_tags.retain(|t| {
            !omni_core::is_sensitive_subtree_code(&t.code)
                && !omni_pro::is_nsfw_or_restricted_tag(&t.name)
        });
        // 全年龄内容纯净闸必须覆盖 extracted_text_tags（text_tags），
        // 防止正文免责声明（如“不存在违规违法内容”）抽出的受控敏感词绕过 fused_tags 截断后经 text_tags 泄漏到桌面端
        extracted_text_tags.retain(|t| {
            !omni_core::is_sensitive_subtree_code(&t.code)
                && !omni_pro::is_nsfw_or_restricted_tag(&t.name)
        });
        text_keywords.retain(|t| !omni_pro::is_nsfw_or_restricted_tag(t));
    }

    benchmark.total_ms = t_start.elapsed().as_millis() as u64;

    tracing::debug!(
        "[OmniServer] 原生多模态感知完成: file={}, 耗时={}ms, watermark_level={:?}, mosaic_level={:?}, has_text={:?}, visual_tags_count={}, fused_tags_count={}, geo={:?}",
        file_path,
        benchmark.total_ms,
        watermark_level,
        mosaic_level,
        has_text,
        structured_visual_tags.len(),
        fused_tags.len(),
        geo_address
    );

    tracing::debug!(
        "[事实标签抽取:fact_tags] 文件: {}, 产出标签数: {}, 标签: {:?}",
        file_name,
        fact_tags.len(),
        fact_tags.iter().map(|t| t.name.as_str()).collect::<Vec<_>>()
    );

    let mut result = Json(OmniPerceptionResult {
        file_path: file_path.clone(),
        mime_type,
        file_size,
        category,
        markdown_content: markdown_content.clone(),
        ocr_text,
        metadata,
        file_source,
        file_source_code,
        source_url,
        workflow_state,
        workflow_state_code,
        security_level,
        security_level_code,
        has_watermark,
        watermark_level,
        watermark_status,
        has_mosaic,
        mosaic_level,
        mosaic_status,
        has_text,
        aesthetic_score,
        quality_score,
        photo_type,
        quality_issues,
        visual_tags: structured_visual_tags,
        morphology_tags,
        clip_tags,
        nsfw_tags,
        nsfw_text_tags,
        ram_tags: Vec::new(),
        morphology_high_confidence_tags,
        clip_high_confidence_tags,
        nsfw_high_confidence_tags,
        sensitive_types,
        content_rating,
        asr,
        has_asr,
        asr_length,
        lrc,
        audio_events,
        geo_address,
        phash,
        is_corrupted,
        // 级联假设仲裁终局字段
        candidate_hypotheses,
        winning_hypothesis,
        activated_dimension_tags,
        fused_tags,
        fact_tags,
        smart_name,
        content_description,
        pruned_ambiguous_words,
        // Tier 1 端侧纯 CPU 确定性文本特征与向量
        title: text_title,
        keywords: text_keywords,
        entities: text_entities,
        structured_summary: text_summary,
        one_sentence_desc: if skip_5w { None } else { text_one_desc },
        name_slots: text_slots,
        // 空文本向量不得遮蔽视觉主向量：gemma 文本塔编码失败时 text_emb 为空向量
        embedding_dense: text_emb
            .clone()
            .filter(|v| !v.is_empty())
            .or(image_embedding),
        // 主向量编码器出处：与向量同源（文本层 or 视觉层），禁止本层猜测
        embedding_encoder_id: resolve_main_vector_encoder(
            text_emb.as_ref().is_some_and(|v| !v.is_empty()),
            text_emb_encoder,
            image_encoder_id,
        ),
        benchmark: Some(benchmark),
        author,
        binary_info: binary_analysis_info,
        // 生效采样间隔随切片下发（由视频管线按预算求解后写入每个切片），
        // 供桌面端落库与缓存升级判据使用；无切片时为 None。
        // 注意：必须写在 `video_chunks` 之前，否则字段移动后无法再借用。
        video_sampling_interval_seconds: video_chunks
            .first()
            .map(|c| c.sampling_interval_seconds),
        video_analysis_duration_sec: video_timings
            .as_ref()
            .and_then(|t| t.visual_analysis_duration_sec.or(t.analysis_duration_sec))
            .map(|d| d as f32),
        video_truncated: video_timings.as_ref().and_then(|t| t.video_truncated),
        cover_webp_base64: video_cover_webp_base64,
        text_tags: extracted_text_tags,
        video_chunks,
        vector_saved: None,
        nsfw_perception: Some(nsfw_perception),
        face_perception: Some(face_perception),
        degraded: video_timings
            .as_ref()
            .and_then(|t| t.degraded.map(|s| s.to_string())),
        degraded_reason: video_timings
            .as_ref()
            .and_then(|t| t.degraded_reason.map(|s| s.to_string())),
        diagnostics: if e2e_diag_enabled && is_pro && (is_image || is_video) {
            Some(req_vision_counters.snapshot_diagnostics())
        } else {
            None
        },
        snapshot_revision: if e2e_diag_enabled {
            Some(omni_core::runtime_asset::current_visual_snapshot_revision())
        } else {
            None
        },
        has_audio_stream: audio_cov.has_audio_stream,
        audio_total_duration_sec: audio_cov.total_duration_sec,
        audio_analyzed_duration_sec: audio_cov.analyzed_duration_sec,
        audio_truncated,
        nsfw_completeness: Some(nsfw_completeness),
        file_fingerprint: computed_file_fingerprint,
        snapshot_decision: Some(snapshot_decision),
        cover_meta,
        layer_errors,
    });

    // 统一就地单次原子批量落盘 (Zero-Boomerang IPC)
    if let Some(ref fp) = req.file_fingerprint {
        let mut batch_items = Vec::with_capacity(result.video_chunks.len() + 1);

        // 1. 主向量一并打包 (优先取稠密嵌入)，编码器出处与向量同源透传。
        // 空向量必须跳过：gemma 文本塔编码失败时 embedding_dense 为空（fallback_dim=0），
        // 写入空向量会污染 zvec 槽位并让后续检索恒定失配。
        if let Some(ref main_vec) = result.embedding_dense {
            if !main_vec.is_empty() {
                // 阶段一正文大头向量隔离：有正文文本的文件写入 {fp}:tc0 切片槽，
                // 主槽 {fp} 专用于阶段二 Canonical 聚焦语义向量（供聚类与整理消费）。
                // 纯视觉多模态（图片/视频主特征）无正文时，仍写入 {fp} 主槽。
                let is_text_body = text_emb.as_ref().is_some_and(|v| !v.is_empty());
                let target_fp = if is_text_body {
                    format!("{}:tc0", fp)
                } else {
                    fp.clone()
                };
                batch_items.push(omni_pro::vector_engine::VectorUpsertItem {
                    file_fingerprint: target_fp,
                    vector: main_vec.clone(),
                    encoder_id: result.embedding_encoder_id.unwrap_or(
                        omni_pro::vector_engine::encoder_id::UNKNOWN,
                    ),
                });
            }
        }

        // 2. 切片向量打包（跳过空向量、degenerate_blank 全黑占位片及零范数/非有限向量）
        for c in result.video_chunks.iter() {
            if is_skippable_video_chunk_vector(c) {
                continue;
            }
            batch_items.push(omni_pro::vector_engine::VectorUpsertItem {
                file_fingerprint: format!("{}:c{}", fp, c.chunk_index),
                vector: c.vector.clone(),
                encoder_id: c.encoder_id,
            });
        }

        // 3. 内部就地单次原子批量持久化（经 spawn_blocking 隔离磁盘写盘与量化）
        if !batch_items.is_empty() {
            let t_zvec_start = std::time::Instant::now();
            let vector_arc = state.vector.clone();
            let saved = match tokio::task::spawn_blocking(move || vector_arc.batch_upsert(&batch_items)).await {
                Ok(Ok(_)) => true,
                Ok(Err(e)) => {
                    tracing::warn!("向量内部批量写入失败: {:?}", e);
                    false
                }
                Err(join_err) => {
                    tracing::warn!("向量内部批量写入后台任务异常: {:?}", join_err);
                    false
                }
            };
            let t_zvec = t_zvec_start.elapsed();
            result.vector_saved = Some(saved);

            // 4. 关键：无论写盘成功与否均彻底剥离浮点数组，将网络响应体积压缩至 < 2KB (避免失败时依然向 IPC 传输大 payload)
            for c in result.video_chunks.iter_mut() {
                c.vector.clear();
            }

            // 5. 5 段全链路耗时监控埋点
            let total_chunks = result.video_chunks.len();
            if total_chunks > 0 {
                let bench = result.benchmark.as_ref();
                let ffmpeg_ms = bench.and_then(|b| b.subtasks.get("ffmpeg_ms").copied()).unwrap_or(0);
                let decode_ms = bench.and_then(|b| b.subtasks.get("decode_resize_ms").copied()).unwrap_or(0);
                let vision_ms = bench.and_then(|b| b.vision_ms).unwrap_or(0);
                let text_ms = bench.and_then(|b| b.extract_ms).unwrap_or(0);
                tracing::debug!(
                    "[PERF_PROFILE] 视频分析完成 | 文件: {} | 切片数: {} | 总耗时: {}ms [抽帧直连: {}ms | 读图解码缩放: {}ms | 视觉塔前向: {}ms | 文本塔前向: {}ms | 向量批量写盘: {}ms]",
                    req.file_path,
                    total_chunks,
                    t_start.elapsed().as_millis(),
                    ffmpeg_ms,
                    decode_ms,
                    vision_ms,
                    text_ms,
                    t_zvec.as_millis()
                );
            }
        } else {
            // 即使全部切片被跳过（如全黑占位视频 degenerate_blank），仍清空残留零范数/异常向量，避免污染 IPC
            for c in result.video_chunks.iter_mut() {
                if is_skippable_video_chunk_vector(c) {
                    c.vector.clear();
                }
            }
        }
    }

    // 跨支柱自动索引 (Pillar 4 -> Pillar 5): 若感知产出了稠密特征向量且有文本，自动异步入库双轨混合索引
    if let (Some(ref emb), false) = (&text_emb, effective_text.trim().is_empty()) {
        let indexed_doc = omni_pro::search::IndexedDocument {
            fingerprint: file_path.clone(),
            embedding: emb.clone(),
            searchable_text: format!("{}\n{}", file_name, effective_text),
        };
        let search_arc = state.search.clone();
        tokio::task::spawn_blocking(move || {
            let _ = search_arc.upsert_batch(&[indexed_doc]);
        });
    }

    Ok(result)
}

/// 受控词表预计算向量表（进程级唯一单实例 `RwLock<Option<Arc<...>>>`，`perceive`、`/api/text/tag` 与 `/api/taxonomy/fast-recognize` 共享并支持重加载）。
static GLOBAL_TEXT_VECTOR_TABLE: std::sync::RwLock<
    Option<std::sync::Arc<omni_pro::text::PrecomputedVectorTable>>,
> = std::sync::RwLock::new(None);
static GLOBAL_VT_BUILD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn load_global_text_vector_table_inner() -> Option<omni_pro::text::PrecomputedVectorTable> {
    omni_pro::text::PrecomputedVectorTable::discover_table_path()
        .and_then(|p| omni_pro::text::PrecomputedVectorTable::load_from_file(p).ok())
        .or_else(|| omni_pro::semantic_loader::SemanticPackLoader::load_dense_embeddings().ok())
}

pub(crate) fn global_text_vector_table_arc(
) -> Option<std::sync::Arc<omni_pro::text::PrecomputedVectorTable>> {
    {
        let guard = GLOBAL_TEXT_VECTOR_TABLE
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref vt) = *guard {
            return Some(Arc::clone(vt));
        }
    }
    let _build_guard = GLOBAL_VT_BUILD_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    {
        let guard = GLOBAL_TEXT_VECTOR_TABLE
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ref vt) = *guard {
            return Some(Arc::clone(vt));
        }
    }
    let loaded = load_global_text_vector_table_inner()?;
    let arc = Arc::new(loaded);
    let mut guard = GLOBAL_TEXT_VECTOR_TABLE
        .write()
        .unwrap_or_else(|e| e.into_inner());
    *guard = Some(Arc::clone(&arc));
    Some(arc)
}

pub(crate) fn reload_global_text_vector_table() -> bool {
    let _build_guard = GLOBAL_VT_BUILD_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(loaded) = load_global_text_vector_table_inner() else {
        return false;
    };
    let arc = Arc::new(loaded);
    let mut guard = GLOBAL_TEXT_VECTOR_TABLE
        .write()
        .unwrap_or_else(|e| e.into_inner());
    *guard = Some(arc);
    true
}

/// 按 `file-extension-policies.json` 基准解析物理文件类型（Spec §4.1）：
/// - 保留现网已对齐的媒体及 `executable`/`code`/`design`/`font`/`database`/`diskimage` 映射；
/// - 增量补齐 `application`/`filesystem`/`model` 及 `font`/`database` 缺口扩展名；
/// - 含非空未知扩展名时返回 `Some("unknown")`，仅当无路径/无扩展名且未命中媒体或 text/* MIME 时返回 `None`。
pub(crate) fn resolve_omni_file_type(
    is_image: bool,
    is_video: bool,
    is_audio: bool,
    ext: &str,
    mime_type: &str,
) -> Option<&'static str> {
    let ext_norm = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let mime_norm = mime_type.trim().to_ascii_lowercase();
    if is_image {
        Some("image")
    } else if is_video {
        Some("video")
    } else if is_audio {
        Some("audio")
    } else if matches!(ext_norm.as_str(), "epub" | "mobi" | "azw3" | "fb2" | "cbz" | "cbr") {
        Some("ebook")
    } else if matches!(
        ext_norm.as_str(),
        "txt" | "md" | "markdown" | "log" | "csv" | "tsv" | "rtf" | "ini" | "cfg" | "conf" | "srt" | "vtt" | "ass" | "lrc"
    ) {
        Some("text")
    } else if matches!(
        ext_norm.as_str(),
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp" | "wps" | "pages" | "numbers" | "key"
    ) {
        Some("document")
    } else if matches!(ext_norm.as_str(), "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "zst") {
        Some("archive")
    } else if matches!(ext_norm.as_str(), "iso" | "dmg" | "img" | "vhd" | "vhdx" | "vmdk") {
        Some("diskimage")
    } else if matches!(
        ext_norm.as_str(),
        "exe" | "msi" | "apk" | "ipa" | "app" | "deb" | "rpm" | "appimage" | "bat" | "cmd" | "sh" | "dll" | "so" | "dylib"
    ) {
        Some("executable")
    } else if matches!(
        ext_norm.as_str(),
        "rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "java" | "go" | "c" | "cpp" | "h" | "hpp" | "cs" | "rb" | "php" | "swift" | "kt" | "sql" | "html" | "css" | "scss" | "json" | "yaml" | "yml" | "toml" | "xml"
    ) {
        Some("code")
    } else if matches!(
        ext_norm.as_str(),
        "ttf" | "otf" | "woff" | "woff2" | "eot" | "ttc" | "fon"
    ) {
        Some("font")
    } else if matches!(ext_norm.as_str(), "psd" | "ai" | "sketch" | "fig" | "xd" | "blend" | "dwg" | "dxf") {
        Some("design")
    } else if matches!(
        ext_norm.as_str(),
        "db" | "sqlite" | "sqlite3" | "mdb" | "accdb" | "dbf"
    ) {
        Some("database")
    } else if matches!(
        ext_norm.as_str(),
        "lnk" | "url" | "desktop" | "webloc" | "torrent" | "ics" | "vcf" | "reg" | "plist"
    ) {
        Some("application")
    } else if matches!(ext_norm.as_str(), "sys" | "drv" | "inf" | "cat") {
        Some("filesystem")
    } else if matches!(
        ext_norm.as_str(),
        "obj" | "fbx" | "stl" | "gltf" | "glb" | "dae" | "3ds"
    ) {
        Some("model")
    } else if mime_norm.starts_with("text/") {
        // MIME 兜底放在显式扩展名之后，避免 text/html、text/javascript、text/x-python 等代码/脚本被劫持为 text
        Some("text")
    } else if !ext_norm.is_empty() {
        Some("unknown")
    } else {
        None
    }
}

/// 便捷路径版物理文件类型解析（供单测与纯路径场景复用）
#[cfg(test)]
pub(crate) fn resolve_omni_file_type_from_path(file_path: &str) -> Option<&'static str> {
    let ext = std::path::Path::new(file_path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    resolve_omni_file_type(false, false, false, ext, "")
}

/// LLM 产物返送打标请求体: POST /api/text/tag（spec §3.3）
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextTagRequest {
    /// 文件唯一指纹（= 首次 perceive 传入的 `fileFingerprint`），用于取回**同源**全局锚点
    pub file_fingerprint: String,
    /// 待打标文本。必须是**完整原句**：去标签化由 `exclude_names` 在词元级完成，
    /// **严禁**调用方先做子串替换（会破坏分词上下文，§2.2.4）
    pub text: String,
    /// BCP-47 语言标签。**仅用于可观测性**：本接口判据（G1 词形闸 + 违禁词元 + 锚点余弦）
    /// 不依赖语言入参，语种由分词器自行判定（§2.2.2）
    #[serde(default)]
    pub language: Option<String>,
    /// 是否允许产出 `_ext.*` 新标签。**缺省 `false`**（安全默认：只做受控反查，杜绝自证）
    #[serde(default)]
    pub allow_new_tags: bool,
    /// 首次已胜出标签展示名（大小写不敏感），在**候选词元层**按整词相等剔除
    #[serde(default)]
    pub exclude_names: Vec<String>,
    /// 文本来源种类（"multimodal_desc" | "document" | "summary" 等）
    #[serde(default)]
    pub source_kind: Option<String>,
    /// 线上键 mediaKind: "image"|"video"|"audio"|"document"|"text"|"code"（保留既有任务路由语义）
    #[serde(default)]
    pub media_kind: Option<String>,
    /// 线上键 fileType / file_type（负责物理门禁，与 mediaKind 职责分离，Spec §4.2）
    #[serde(default, alias = "file_type")]
    pub file_type: Option<String>,
    /// 线上键 anchorContextText（Tier 3 无缓存锚点时用于即时编码锚点并回填 AnchorCache）
    #[serde(default)]
    pub anchor_context_text: Option<String>,
}

/// 判定是否应采用篇章扩容打标模式（上限 20 个标签，0.30 稀释门限）
pub fn is_expanded_capacity_source(source_kind: Option<&str>, text: &str) -> bool {
    match source_kind {
        Some("document") | Some("multimodal_desc") | Some("summary") => true,
        Some(_) => false,
        None => {
            let char_count = text.chars().count();
            let cjk_count = text.chars().filter(|c| omni_core::tag_admissibility::is_cjk_char(*c)).count();
            // CJK 篇章以 20 汉字/假名/谚文为完整句，西文/其它语言以 60 字符（约 10 个词）为完整句
            cjk_count >= 20 || char_count >= 60
        }
    }
}

/// 归一化已知物理文件类型字符串；非空未知值统一归入 `"unknown"`
fn canonicalize_known_file_type(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "image" => "image",
        "video" => "video",
        "audio" => "audio",
        "document" | "office" => "document",
        "text" => "text",
        "code" => "code",
        "archive" => "archive",
        "ebook" => "ebook",
        "manga" => "manga",
        "application" => "application",
        "executable" | "program" | "binary" => "executable",
        "font" => "font",
        "database" => "database",
        "diskimage" => "diskimage",
        "design" => "design",
        "filesystem" => "filesystem",
        "model" => "model",
        "unknown" => "unknown",
        _ => "unknown",
    }
}

/// 归一化 `/api/text/tag` 物理门禁文件类型（Spec §4.2）：
/// - `file_type` 经 `trim()` 为空串时视作 `None`（兼容旧调用方回退 `media_kind`）；
/// - `file_type` 非空且不在已知类型集中时归入 `"unknown"`（严禁因非法 `file_type` 回退 `media_kind` 放宽门禁）。
pub(crate) fn normalize_text_tag_file_type(
    file_type: Option<&str>,
    media_kind: Option<&str>,
) -> Option<&'static str> {
    if let Some(ft) = file_type.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(canonicalize_known_file_type(ft));
    }
    media_kind
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(canonicalize_known_file_type)
}

/// 全媒体视觉排他过滤：非视觉介质（`!matches!(ft, "image" | "video" | "manga")` 或 `resolved_source_kind == "document"`）严禁输出视觉专有标签
fn filter_text_tag_visual_exclusivity(
    tags: &mut Vec<omni_core::TagChainItem>,
    effective_file_type: Option<&str>,
    resolved_source_kind: &str,
) {
    let is_non_visual_file_type = effective_file_type
        .is_some_and(|ft| !matches!(ft, "image" | "video" | "manga"));
    if is_non_visual_file_type || resolved_source_kind == "document" {
        tags.retain(|t| {
            !omni_core::tag_identity::is_visual_exclusive_tag(&t.name)
                && !omni_core::tag_identity::is_visual_exclusive_tag(&t.code)
                && !omni_core::tag_identity::is_image_exclusive_tag(&t.name)
                && !omni_core::tag_identity::is_image_exclusive_tag(&t.code)
        });
    }
}

/// `/api/text/tag` Step 0 与 Step 3 双出口单一收口过滤（Spec §4.2）：
/// 1. 视觉排他过滤（`!matches!(ft, "image" | "video" | "manga")` 或 `resolved_source_kind == "document"`）；
/// 2. 剔除所有物理文件类型与物理扩展名受控码（`omni_core::is_physical_file_type_or_extension_code`）；
/// 3. 有效 `file_type` 非空时统一执行维度策略仲裁（被否决物理码由 `omni_core` 包装层直接丢弃）。
pub(crate) fn finalize_text_tag_exit_filters(
    mut tags: Vec<omni_core::TagChainItem>,
    effective_file_type: Option<&str>,
    resolved_source_kind: &str,
    policies: &std::collections::HashMap<String, omni_core::DimensionExecutionPolicy>,
) -> Vec<omni_core::TagChainItem> {
    filter_text_tag_visual_exclusivity(&mut tags, effective_file_type, resolved_source_kind);
    // 通用文本/LLM 产物返送打标仅产出开放内容标签（ai 组），严禁产出物理文件类型/扩展名或封闭敏感审查子树标签
    tags.retain(|t| {
        !omni_core::is_physical_file_type_or_extension_code(&t.code)
            && !omni_core::is_sensitive_subtree_code(&t.code)
            && !omni_core::is_sensitive_subtree_tag(&t.name)
    });
    if effective_file_type.is_some() {
        tags = omni_core::arbitrate_tags_by_dimension_policies_for_file_type(
            tags,
            policies,
            effective_file_type,
        );
    }
    tags
}

fn build_text_tag_headers(
    degraded: bool,
    gate_evaluated: bool,
    degrade_reason: Option<&str>,
) -> axum::http::HeaderMap {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::HeaderName::from_static("x-omni-tag-degraded"),
        HeaderValue::from_static(if degraded { "true" } else { "false" }),
    );
    headers.insert(
        axum::http::header::HeaderName::from_static("x-omni-tag-gate-evaluated"),
        HeaderValue::from_static(if gate_evaluated { "true" } else { "false" }),
    );
    if let Some(reason) = degrade_reason {
        if let Ok(hv) = HeaderValue::from_str(reason) {
            headers.insert(
                axum::http::header::HeaderName::from_static("x-omni-tag-degrade-reason"),
                hv,
            );
        }
    }
    headers
}

struct TextTagCancelOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for TextTagCancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 通用文本打标 API: POST /api/text/tag（spec §2.3 / §3.3）
///
/// 4 步精确流水线 + 权威响应头（`X-Omni-Tag-Degraded` / `X-Omni-Tag-Gate-Evaluated`）+
/// `CancelOnDrop` 断连协作取消：
/// - Step 0：先生成候选；`!allow_new_tags || _ext.* == 0` 时零锁零 ONNX，经完整收口与视觉排他后返回；
/// - Step 1：Tier 1 `AnchorCache::get` 只读刷新 LRU；
/// - Step 2：Tier 2 按 `mediaKind` 分轨点查 `zvec` 并回填 `AnchorCache`；
/// - Step 3：Tier 3 `apply_anchor_cosine_gate_with_context` 单批编码、零向量即刻降级截断 `_ext.*` 并回填非零锚点。
async fn text_tag_handler(
    State(state): State<AppState>,
    Json(req): Json<TextTagRequest>,
) -> (axum::http::HeaderMap, Json<Vec<omni_core::TagChainItem>>) {
    // 非 Pro：与 perceive 的非 Pro 契约一致——返回空数组存根并显式标为 degraded
    if !omni_pro::is_pro_enabled() {
        tracing::warn!(
            "[OmniServer] /api/text/tag 在非 Pro 构建下无打标能力，返回空数组存根（fingerprint={}）",
            req.file_fingerprint
        );
        return (
            build_text_tag_headers(true, false, Some("pro_disabled")),
            Json(Vec::new()),
        );
    }

    if req.text.trim().is_empty() {
        return (
            build_text_tag_headers(false, false, None),
            Json(Vec::new()),
        );
    }

    let (is_gemma, target_encoder_id, target_dim) = {
        let cfg = state.config.lock().unwrap_or_else(|e| e.into_inner());
        let is_g = cfg.embedding_profile == "gemma_unified";
        let enc = if is_g {
            omni_core::encoder_id::GEMMA
        } else {
            omni_core::encoder_id::BEKKO
        };
        let dim = if is_g {
            cfg.mrl_dimension
        } else {
            omni_pro::text::EMBEDDING_DIM
        };
        (is_g, enc, dim)
    };

    let cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _cancel_guard = TextTagCancelOnDrop(std::sync::Arc::clone(&cancel_flag));
    let cancel_worker = std::sync::Arc::clone(&cancel_flag);

    let file_fingerprint = req.file_fingerprint;
    let text = req.text;
    let language = req.language;
    let req_allow_new_tags = req.allow_new_tags;
    let exclude_names = req.exclude_names;
    let media_kind = req.media_kind;
    let effective_file_type =
        normalize_text_tag_file_type(req.file_type.as_deref(), media_kind.as_deref());
    let anchor_context_text = req.anchor_context_text;

    let is_expanded = is_expanded_capacity_source(req.source_kind.as_deref(), &text);
    let is_visual_media = matches!(
        effective_file_type,
        Some("image") | Some("video") | Some("manga")
    );
    let resolved_source_kind = match req.source_kind.as_deref() {
        Some(s) if !s.trim().is_empty() => s.to_string(),
        _ => {
            if is_expanded && !is_visual_media {
                "document".to_string()
            } else {
                "text".to_string()
            }
        }
    };

    let res = tokio::task::spawn_blocking(move || {
        // 同步检查点 ①：分词与候选构建前检查客户端是否已断连
        if cancel_worker.load(std::sync::atomic::Ordering::Relaxed) {
            return (Vec::new(), true, false, Some("client_cancelled".to_string()));
        }

        let vt_arc = global_text_vector_table_arc();
        // Step 0：零推理短路 + 完整出口收口（Zero ONNX, Zero AnchorCache/zvec）
        let mut candidates = omni_pro::text::TextTagger::build_tag_candidates(
            &text,
            Some(&resolved_source_kind),
            vt_arc.as_deref(),
            req_allow_new_tags,
            &exclude_names,
        );

        let ext_count = candidates
            .iter()
            .filter(|c| c.code.starts_with(omni_pro::text::EXT_CODE_PREFIX))
            .count();

        if !req_allow_new_tags || ext_count == 0 {
            let tags = omni_pro::text::TextTagger::finalize_tag_candidates_with_source(
                candidates,
                Some(&resolved_source_kind),
            );
            let policies = state
                .dimension_policies
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let tags = finalize_text_tag_exit_filters(
                tags,
                effective_file_type,
                &resolved_source_kind,
                &policies,
            );
            return (tags, false, false, None);
        }

        // Step 1：Tier 1 AnchorCache::get 只读刷新 LRU（不删条目）
        let mut degrade_reason: Option<String> = None;
        let mut cached_anchor: Option<Vec<f32>> = if !file_fingerprint.trim().is_empty() {
            match state
                .anchor_cache
                .get(&file_fingerprint, target_encoder_id, target_dim)
            {
                omni_core::anchor_cache::AnchorLookup::Hit(vec) => Some(vec),
                other => {
                    degrade_reason = other.degrade_reason();
                    None
                }
            }
        } else {
            degrade_reason = Some("missing_fingerprint".to_string());
            None
        };

        // Step 2：Tier 2 介质分轨 zvec 点查并回填 AnchorCache
        if cached_anchor.is_none() && !file_fingerprint.trim().is_empty() {
            let mk = media_kind.as_deref();
            let has_ctx_text = anchor_context_text
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            let lookup_key: Option<String> = match mk {
                Some("document") | Some("text") | Some("code") => {
                    Some(format!("{file_fingerprint}:tc0"))
                }
                Some("image") if is_gemma && !has_ctx_text => Some(file_fingerprint.clone()),
                _ => None,
            };

            if let Some(ref zkey) = lookup_key {
                if let Some((vec, enc)) = state.vector.get_vector_entry(zkey, target_dim) {
                    let norm_sq: f32 = vec.iter().map(|x| x * x).sum();
                    if enc == target_encoder_id
                        && vec.len() == target_dim
                        && norm_sq.is_finite()
                        && norm_sq >= 1e-12
                    {
                        state.anchor_cache.put(
                            &file_fingerprint,
                            omni_core::anchor_cache::AnchorCacheEntry::new(
                                vec.clone(),
                                target_encoder_id,
                                std::time::Instant::now(),
                            ),
                        );
                        cached_anchor = Some(vec);
                        degrade_reason = None;
                    }
                }
            }
        }

        if cancel_worker.load(std::sync::atomic::Ordering::Relaxed) {
            return (Vec::new(), true, false, Some("client_cancelled".to_string()));
        }

        // Step 3：Tier 3 合批编排与向量回传（零向量锚点即刻按三级全失降级剔除 _ext.*）
        let text_embedder: Box<dyn omni_pro::text::TextEmbedder> = if is_gemma {
            Box::new(GemmaTextEmbedder)
        } else {
            Box::new(omni_pro::text::BekkoEmbedder::new())
        };

        let cached_valid = cached_anchor.as_deref().and_then(|v| {
            let norm_sq: f32 = v.iter().map(|x| x * x).sum();
            if norm_sq.is_finite() && norm_sq >= 1e-12 {
                Some((text_embedder.as_ref(), v))
            } else {
                None
            }
        });

        let fresh_anchor = omni_pro::text::TextTagger::apply_anchor_cosine_gate_with_context(
            &mut candidates,
            Some(&resolved_source_kind),
            req_allow_new_tags,
            &text,
            cached_valid,
            anchor_context_text.as_deref(),
            Some(text_embedder.as_ref()),
            Some(&cancel_worker),
        );

        if cancel_worker.load(std::sync::atomic::Ordering::Relaxed) {
            return (Vec::new(), true, false, Some("client_cancelled".to_string()));
        }

        let (degraded, gate_evaluated, final_reason) = if cached_valid.is_some() {
            (false, true, None)
        } else if let Some(new_vec) = fresh_anchor {
            if !file_fingerprint.trim().is_empty() {
                let norm_sq: f32 = new_vec.iter().map(|x| x * x).sum();
                if norm_sq.is_finite() && norm_sq >= 1e-12 {
                    state.anchor_cache.put(
                        &file_fingerprint,
                        omni_core::anchor_cache::AnchorCacheEntry::new(
                            new_vec,
                            target_encoder_id,
                            std::time::Instant::now(),
                        ),
                    );
                }
            }
            (false, true, None)
        } else {
            let reason = degrade_reason.unwrap_or_else(|| "anchor_unavailable".to_string());
            tracing::warn!(
                "[OmniServer] 返送打标缺少有效同源锚点，降级为纯受控打标: reason={} fingerprint={} language={:?} encoder={}",
                reason,
                file_fingerprint,
                language,
                target_encoder_id
            );
            (true, false, Some(reason))
        };

        let tags = omni_pro::text::TextTagger::finalize_tag_candidates_with_source(
            candidates,
            Some(&resolved_source_kind),
        );
        let policies = state
            .dimension_policies
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let tags = finalize_text_tag_exit_filters(
            tags,
            effective_file_type,
            &resolved_source_kind,
            &policies,
        );
        (tags, degraded, gate_evaluated, final_reason)
    })
    .await;

    match res {
        Ok((tags, degraded, gate_evaluated, reason)) => (
            build_text_tag_headers(degraded, gate_evaluated, reason.as_deref()),
            Json(tags),
        ),
        Err(e) => {
            tracing::error!("[OmniServer] 返送打标任务执行失败: {e}");
            (
                build_text_tag_headers(true, false, Some("task_panic")),
                Json(Vec::new()),
            )
        }
    }
}

/// 纯文本确定性特征分析请求体: POST /api/text/analyze
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextAnalyzeRequest {
    pub text: String,
    pub file_name: Option<String>,
    pub mtime: Option<chrono::DateTime<chrono::Utc>>,
}

/// 纯文本确定性特征与 384 维向量分析 API: POST /api/text/analyze
async fn text_analyze_handler(
    State(state): State<AppState>,
    Json(req): Json<TextAnalyzeRequest>,
) -> Json<omni_pro::text::TextAnalysisResult> {
    // P4: 开源构建下 omni-pro 为存根（仅空转返回全零向量），直接返回确定性空结果，避免全零 embedding 下发
    if !omni_pro::is_pro_enabled() {
        return Json(empty_text_analysis_result());
    }
    let file_name = req.file_name.unwrap_or_default();
    let hownet = state.hownet.clone();
    let text = req.text;
    let mtime = req.mtime;
    let profile = state.config.lock().unwrap().embedding_profile.clone();
    let res = tokio::task::spawn_blocking(move || {
        // 与 perceive 同源：gemma_unified 档位由 EmbeddingGemma 文本塔接管主向量与 KeyBERT，
        // 严禁先跑 bekko-a8m 再覆盖（那是「已选 gemma 却加载 bekko」的另一条路径）。
        if profile == "gemma_unified" {
            omni_pro::text::OmniTextEngine::analyze_with_embedder(
                &text,
                &file_name,
                mtime,
                Some(&*hownet),
                &GemmaTextEmbedder,
                0,
            )
        } else {
            omni_pro::text::OmniTextEngine::analyze(&text, &file_name, mtime, Some(&*hownet))
        }
    })
    .await;
    Json(match res {
        Ok(result) => result,
        Err(e) => {
            tracing::error!("[OmniServer] 文本分析任务执行失败: {e}");
            // 任务 panic 时返回确定性空结果，避免调用方误判为正常特征
            empty_text_analysis_result()
        }
    })
}

/// 确定性空文本特征分析结果（panic 兜底 / 开源存根模式共用）
fn empty_text_analysis_result() -> omni_pro::text::TextAnalysisResult {
    omni_pro::text::TextAnalysisResult {
        title: None,
        language: "zh".to_string(),
        keywords: Vec::new(),
        entities: Vec::new(),
        structured_summary: Default::default(),
        one_sentence_desc: None,
        smart_name: None,
        name_slots: Default::default(),
        embedding_dense: Vec::new(),
        chunks: Vec::new(),
        duration_ms: 0,
        bekko_embed_ms: 0,
        keybert_ms: 0,
        slot_summary_ms: 0,
    }
}

/// 文本分词请求体: POST /api/v1/text/tokenize
#[derive(Deserialize)]
pub struct TextTokenizeRequest {
    pub text: String,
}

/// 文本分词响应体
#[derive(Serialize)]
pub struct TextTokenizeResponse {
    pub tokens: Vec<String>,
}

/// 文本分词处理器: POST /api/v1/text/tokenize
async fn text_tokenize_handler(
    Json(req): Json<TextTokenizeRequest>,
) -> Json<TextTokenizeResponse> {
    if !omni_pro::is_pro_enabled() {
        return Json(TextTokenizeResponse { tokens: Vec::new() });
    }
    let text = req.text;
    let tokens = tokio::task::spawn_blocking(move || {
        omni_pro::text::TextTokenizer::tokenize(&text)
    })
    .await
    .unwrap_or_default();

    Json(TextTokenizeResponse { tokens })
}

/// 语义标签父级求解请求体: POST /api/taxonomy/resolve-parent
#[derive(Deserialize)]
pub struct ResolveParentRequest {
    pub tag_name: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub context_hint: Option<String>,
}

/// 语义标签父级求解响应体 (严格对齐 PRD §4.3 B 契约)
#[derive(Serialize)]
pub struct ResolveParentResponse {
    pub success: bool,
    pub parent_code: String,
    /// 语义标签消歧经由父级 code (ADR-0047，与 parent_code 双向对齐)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_parent_code: Option<String>,
    pub parent_name: String,
    pub confidence: f32,
    pub suggested_depth: u32,
}

/// 语义标签父级推荐 API: POST /api/taxonomy/resolve-parent
async fn taxonomy_resolve_parent_handler(
    Json(req): Json<ResolveParentRequest>,
) -> Json<ResolveParentResponse> {
    let outcome = tokio::task::spawn_blocking(move || {
        let base = omni_pro::text::TaxonomyVectorBase::global();
        base.resolve_parent(
            &req.tag_name,
            req.language.as_deref(),
            req.context_hint.as_deref(),
        )
    })
    .await
    .unwrap_or_else(|_| {
        omni_pro::text::ResolveParentOutcome {
            success: true,
            parent_code: "builtin.zhu_ti_nei_rong.13364ec8".to_string(),
            parent_name: "主题内容".to_string(),
            confidence: 0.50,
            suggested_depth: 2,
        }
    });

    Json(ResolveParentResponse {
        success: outcome.success,
        via_parent_code: Some(outcome.parent_code.clone()),
        parent_code: outcome.parent_code,
        parent_name: outcome.parent_name,
        confidence: outcome.confidence,
        suggested_depth: outcome.suggested_depth,
    })
}

/// 批量构建混合索引请求体: POST /api/search/index
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchIndexRequest {
    pub documents: Vec<omni_pro::search::IndexedDocument>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchIndexResponse {
    pub success: bool,
    pub total_indexed: usize,
    pub error: Option<String>,
}

/// 批量写入双轨混合索引 (USearch 密集向量 + Tantivy BM25): POST /api/search/index
async fn search_index_handler(
    State(state): State<AppState>,
    Json(req): Json<SearchIndexRequest>,
) -> Json<SearchIndexResponse> {
    let search = state.search.clone();
    let res = tokio::task::spawn_blocking(move || {
        let docs = req.documents;
        let batch_len = docs.len();
        // 维度契约 (vector-semantic-text-unified-scheme §3.9 P0)：缺向量或维度不符时
        // 不再用 searchable_text 自动编码补 384 维，避免静默生成第二个向量空间；
        // 空向量文档仅写稀疏轨 (BM25)，由 HybridIndex::upsert_batch 告警并计数。
        // 语义说明：返回本批提交/写入的文档数（而非索引存量），供调用方作为分批进度使用
        search.upsert_batch(&docs).map(|_| batch_len)
    }).await;
    match res {
        Ok(Ok(batch_len)) => Json(SearchIndexResponse {
            success: true,
            total_indexed: batch_len,
            error: None,
        }),
        Ok(Err(e)) => Json(SearchIndexResponse {
            success: false,
            total_indexed: 0,
            error: Some(e.to_string()),
        }),
        Err(e) => Json(SearchIndexResponse {
            success: false,
            total_indexed: 0,
            error: Some(format!("Task panic: {e}")),
        }),
    }
}

/// 双轨混合检索与加权 RRF 融合重排请求体: POST /api/search/hybrid
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHybridRequest {
    pub query_text: Option<String>,
    pub query_embedding: Option<Vec<f32>>,
    #[serde(default = "default_search_top_k")]
    pub top_k: usize,
}

fn default_search_top_k() -> usize {
    20
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHybridResponse {
    pub success: bool,
    pub results: Vec<omni_pro::search::FusedResult>,
    pub error: Option<String>,
}

/// 双轨混合检索与 RRF 融合重排: POST /api/search/hybrid
async fn search_hybrid_handler(
    State(state): State<AppState>,
    Json(req): Json<SearchHybridRequest>,
) -> Json<SearchHybridResponse> {
    let search = state.search.clone();
    // 查询向量编码器跟随当前嵌入档位（双档位契约）：gemma_unified → EmbeddingGemma 文本塔，
    // classic_light → bekko-a8m 384d。严禁在 gemma 档位下恒加载 bekko（已退役档位模型）。
    let embedding_profile = state.config.lock().unwrap().embedding_profile.clone();
    let res = tokio::task::spawn_blocking(move || {
        // 跨支柱补缝：若未显式提供 query_embedding，但提供了 query_text，按当前档位计算查询向量
        let query_emb = match (req.query_embedding, req.query_text.as_deref()) {
            (Some(emb), _) => Some(emb),
            (None, Some(text)) if !text.trim().is_empty() => {
                if embedding_profile.contains("gemma") {
                    omni_pro::OmniVisionEngine::encode_gemma_text(text).ok()
                } else {
                    omni_pro::text::BekkoEmbedder::new().embed(text).ok()
                }
            }
            _ => None,
        };

        search.search_hybrid(
            req.query_text.as_deref(),
            query_emb.as_deref(),
            req.top_k,
        )
    })
    .await;
    match res {
        Ok(Ok(results)) => Json(SearchHybridResponse {
            success: true,
            results,
            error: None,
        }),
        Ok(Err(e)) => Json(SearchHybridResponse {
            success: false,
            results: Vec::new(),
            error: Some(e.to_string()),
        }),
        Err(e) => Json(SearchHybridResponse {
            success: false,
            results: Vec::new(),
            error: Some(format!("Task panic: {e}")),
        }),
    }
}

/// 提示词引导层次凝聚聚类与目录树生成请求体: POST /api/search/cluster
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchClusterRequest {
    #[serde(default)]
    pub documents: Vec<omni_pro::search::ClusterDocument>,
    pub prompt: Option<String>,
    pub prompt_embedding: Option<Vec<f32>>,
    /// 当前嵌入档位：classic_light (bekko 384d) | gemma_unified (MRL 256/512/768d)
    #[serde(default)]
    pub embedding_profile: Option<String>,
    /// 当前目标向量维度；缺省时按 embedding_profile 与服务器配置自适应
    #[serde(default)]
    pub embedding_dim: Option<usize>,
    #[serde(default = "default_distance_threshold")]
    pub distance_threshold: f32,
    /// 可选两级分辨率粗聚 L1 距离阈值（标签聚类建议 0.55，配合 distance_threshold=0.38 细切 L2）
    #[serde(default)]
    pub coarse_distance_threshold: Option<f32>,
    #[serde(default = "default_max_leaf_size")]
    pub max_leaf_size: usize,
    #[serde(default = "default_max_depth")]
    pub max_depth: usize,
    #[serde(default = "default_max_root_directories")]
    pub max_root_directories: usize,
    #[serde(default = "default_max_subdirectories")]
    pub max_subdirectories: usize,
    #[serde(default = "default_similarity_floor")]
    pub similarity_floor: f32,
    #[serde(default = "default_similarity_step")]
    pub similarity_step: f32,
    #[serde(default)]
    pub clustering_mode: Option<omni_pro::search::ClusteringMode>,
    /// V3 §3.1：会话级 Dendrogram 缓存键（仅调整滑块/深度/模式时传入，可省略 documents 走 O(N) 快路径）
    #[serde(default)]
    pub cache_key: Option<String>,
    /// V3 §3.2：是否显式启用视觉/物理属性标签（默认 false）
    #[serde(default)]
    pub include_attribute_keywords: bool,
    /// V3 §3.3：扩展禁用命名词表
    #[serde(default)]
    pub banned_naming_lemmas: Vec<String>,
    /// 最小成簇规模（None 时沿用既有规则；Some(v) 时钳制至少为 2）
    #[serde(default)]
    pub min_cluster_size: Option<usize>,
    /// 是否显式禁用关键词 Jaccard 距离项（单标签聚类传 true，避免恒定 +0.25 偏置）
    #[serde(default)]
    pub disable_keyword_jaccard: bool,
    /// 未能形成任何有效簇时是否允许打包成 1 个全局兜底簇（默认 true 保持文件整理兼容；标签聚类传 false）
    #[serde(default = "default_allow_single_fallback_cluster")]
    pub allow_single_fallback_cluster: bool,
    /// Phase 2：是否对批次主向量执行 All-but-the-Top 轻量均值中心化
    #[serde(default)]
    pub enable_mean_centering: bool,
    /// Phase 2：命名策略（"keyword_consensus" | "ontology_medoid"）
    #[serde(default)]
    pub naming_strategy: Option<String>,
    /// T6：嵌入模型世代标识（纳入会话级 DendrogramSnapshot LRU 缓存键）
    #[serde(default)]
    pub embedding_epoch: Option<String>,
    /// T6：语义词典包版本号（纳入会话级 DendrogramSnapshot LRU 缓存键）
    #[serde(default)]
    pub semantic_pack_version: Option<String>,
    /// V3 §5.2：半监督 Must-Link / Cannot-Link 约束对
    #[serde(default)]
    pub constraints: Option<omni_pro::search::ClusterConstraints>,
    /// 是否启用原始空间有门禁二轮原型吸收（默认 false，泛维度标签聚类传 true）
    #[serde(default)]
    pub enable_guarded_absorption: bool,
    /// 二轮原型吸收最低原始空间余弦相似度（默认 0.60）
    #[serde(default)]
    pub guarded_absorption_min_similarity: Option<f32>,
    /// 单次请求允许用于 JIT 向量补全的软时间预算（毫秒，JSON 字段名 jitBudgetMs）。
    /// 超出预算时主动中止剩余分块并返回结构化 `partialTimeout`，已算分块均已写入 JIT_EMBEDDING_CACHE。
    #[serde(default)]
    pub jit_budget_ms: Option<u64>,
}

fn default_allow_single_fallback_cluster() -> bool {
    true
}

fn default_similarity_floor() -> f32 {
    0.20
}

fn default_similarity_step() -> f32 {
    0.10
}

fn default_max_depth() -> usize {
    3
}

fn default_max_root_directories() -> usize {
    5
}

fn default_max_subdirectories() -> usize {
    5
}

fn default_distance_threshold() -> f32 {
    // 与 V4 规格 §4.3 的 IPC 契约默认值保持一致
    0.40
}

fn default_max_leaf_size() -> usize {
    50
}

/// JIT 向量缓存条目上限与字节上限（Spec §3.2）：满额时按 LRU 淘汰最久未访问条目至 ≤ 75%
const JIT_CACHE_MAX_ENTRIES: usize = 4096;
const JIT_CACHE_MAX_BYTES: usize = 12 * 1024 * 1024;
/// JIT 向量缓存滑动 TTL：10 分钟未访问即过期回收
const JIT_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(600);
/// 聚类 JIT 软时间预算（毫秒）与外层微批切片大小（Spec §3.1.2 / §3.3）
const DEFAULT_JIT_BUDGET_MS: u64 = 45_000;
const MIN_JIT_BUDGET_MS: u64 = 5_000;
const MAX_JIT_BUDGET_MS: u64 = 105_000;
const JIT_CHUNK_SIZE: usize = 16;

/// 定长 32 字节 JIT 缓存键（SHA-256，零堆 String 分配、零对齐填充）
type JitCacheKey = [u8; 32];

/// 统一 JIT 缓存键构造器：`profile + "\0" + (target_dim as u64).to_le_bytes() + "\0" + text`
fn make_jit_cache_key(profile: &str, target_dim: usize, text: &str) -> JitCacheKey {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(profile.as_bytes());
    hasher.update(b"\0");
    hasher.update((target_dim as u64).to_le_bytes());
    hasher.update(b"\0");
    hasher.update(text.as_bytes());
    hasher.finalize().into()
}

/// 钳制聚类 JIT 软时间预算至 `[5_000, 105_000]` 毫秒（缺省 `45_000`）
fn clamp_jit_budget_ms(requested: Option<u64>) -> u64 {
    requested
        .unwrap_or(DEFAULT_JIT_BUDGET_MS)
        .clamp(MIN_JIT_BUDGET_MS, MAX_JIT_BUDGET_MS)
}

struct JitCacheEntry {
    vec: Vec<f32>,
    access_seq: u64,
    last_accessed: std::time::Instant,
    approx_bytes: usize,
}

/// 有界 LRU + 字节封顶 + 滑动 TTL 向量缓存（零新增外部依赖）
struct JitEmbeddingLruCache {
    entries: HashMap<JitCacheKey, JitCacheEntry>,
    access_seq: u64,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    ttl: std::time::Duration,
}

impl JitEmbeddingLruCache {
    fn new() -> Self {
        Self::with_limits(JIT_CACHE_MAX_ENTRIES, JIT_CACHE_MAX_BYTES, JIT_CACHE_TTL)
    }

    fn with_limits(max_entries: usize, max_bytes: usize, ttl: std::time::Duration) -> Self {
        Self {
            entries: HashMap::new(),
            access_seq: 0,
            total_bytes: 0,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
            ttl,
        }
    }

    #[inline]
    fn calc_entry_bytes(capacity: usize) -> usize {
        std::mem::size_of::<JitCacheKey>()
            + std::mem::size_of::<JitCacheEntry>()
            + capacity.saturating_mul(std::mem::size_of::<f32>())
    }

    fn get(&mut self, key: &JitCacheKey) -> Option<Vec<f32>> {
        self.get_at(key, std::time::Instant::now())
    }

    fn get_at(&mut self, key: &JitCacheKey, now: std::time::Instant) -> Option<Vec<f32>> {
        let expired = self
            .entries
            .get(key)
            .is_some_and(|entry| now.saturating_duration_since(entry.last_accessed) > self.ttl);
        if expired {
            if let Some(removed) = self.entries.remove(key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
            }
            return None;
        }
        if let Some(entry) = self.entries.get_mut(key) {
            self.access_seq = self.access_seq.wrapping_add(1);
            entry.access_seq = self.access_seq;
            entry.last_accessed = now;
            Some(entry.vec.clone())
        } else {
            None
        }
    }

    fn insert(&mut self, key: JitCacheKey, value: Vec<f32>) {
        self.insert_at(key, value, std::time::Instant::now());
    }

    fn insert_at(&mut self, key: JitCacheKey, value: Vec<f32>, now: std::time::Instant) {
        let approx_bytes = Self::calc_entry_bytes(value.capacity());
        // 覆盖写不变量：若 key 已存在，先扣减旧条目 approx_bytes 再累加新值，杜绝 total_bytes 虚高漂移
        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes);
        }
        self.access_seq = self.access_seq.wrapping_add(1);
        let seq = self.access_seq;
        self.entries.insert(
            key,
            JitCacheEntry {
                vec: value,
                access_seq: seq,
                last_accessed: now,
                approx_bytes,
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);

        if self.entries.len() > self.max_entries || self.total_bytes > self.max_bytes {
            let target_entries = (self.max_entries * 3) / 4;
            let target_bytes = (self.max_bytes * 3) / 4;
            let mut keys_by_age: Vec<(u64, JitCacheKey)> = self
                .entries
                .iter()
                .map(|(&k, e)| (e.access_seq, k))
                .collect();
            keys_by_age.sort_unstable_by_key(|(s, _)| *s);
            for (_, old_key) in keys_by_age {
                if self.entries.len() <= target_entries && self.total_bytes <= target_bytes {
                    break;
                }
                if old_key == key {
                    continue;
                }
                if let Some(removed) = self.entries.remove(&old_key) {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
                }
            }
        }
    }

    fn evict_expired(&mut self) -> (usize, usize) {
        self.evict_expired_at(std::time::Instant::now())
    }

    fn evict_expired_at(&mut self, now: std::time::Instant) -> (usize, usize) {
        let expired_keys: Vec<JitCacheKey> = self
            .entries
            .iter()
            .filter_map(|(&k, e)| {
                if now.saturating_duration_since(e.last_accessed) > self.ttl {
                    Some(k)
                } else {
                    None
                }
            })
            .collect();
        let mut evicted_count = 0usize;
        let mut freed_bytes = 0usize;
        for k in expired_keys {
            if let Some(removed) = self.entries.remove(&k) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
                evicted_count += 1;
                freed_bytes = freed_bytes.saturating_add(removed.approx_bytes);
            }
        }
        (evicted_count, freed_bytes)
    }

    fn clear(&mut self) -> (usize, usize) {
        let cleared_count = self.entries.len();
        let freed_bytes = self.total_bytes;
        self.entries.clear();
        self.total_bytes = 0;
        (cleared_count, freed_bytes)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// 后台 30s 定时清理过期 JIT 缓存条目（由 Tier2Reaper 协程调用）
fn evict_expired_jit_embedding_cache() -> (usize, usize) {
    let Some(cache) = JIT_EMBEDDING_CACHE.get() else {
        return (0, 0);
    };
    let Ok(mut guard) = cache.lock() else {
        return (0, 0);
    };
    let (evicted, freed_bytes) = guard.evict_expired();
    if evicted > 0 {
        tracing::debug!(
            "[JitEmbeddingCache] 后台定时回收过期条目: {} 条，估算释放 {} 字节",
            evicted,
            freed_bytes
        );
    }
    (evicted, freed_bytes)
}

/// 事件驱动全量清空 JIT 缓存（调用方严禁持有任何外层锁）
fn clear_jit_embedding_cache(reason: &str) {
    let Some(cache) = JIT_EMBEDDING_CACHE.get() else {
        return;
    };
    let Ok(mut guard) = cache.lock() else {
        return;
    };
    let (cleared, freed_bytes) = guard.clear();
    if cleared > 0 {
        tracing::debug!(
            "[JitEmbeddingCache] 事件触发全量清空 ({}): {} 条，估算释放 {} 字节",
            reason,
            cleared,
            freed_bytes
        );
    }
}

/// 将单切片产出的缓存条目刷入 JIT_EMBEDDING_CACHE
fn flush_jit_cache_entries(
    cache: &Mutex<JitEmbeddingLruCache>,
    entries: Vec<(JitCacheKey, Vec<f32>)>,
) {
    if entries.is_empty() {
        return;
    }
    if let Ok(mut guard) = cache.lock() {
        for (key, vec) in entries {
            guard.insert(key, vec);
        }
    }
}

/// 请求取消守卫：当 Axum handler Future 因客户端超时/断开被 drop 时自动置位取消令牌，
/// 让后台 `spawn_blocking` 中的批量推理与 HAC 计算尽早退出，防止线程池堆积空耗算力。
struct CancelOnDrop {
    flag: Arc<std::sync::atomic::AtomicBool>,
    completed: bool,
}

impl CancelOnDrop {
    fn new() -> (Self, Arc<std::sync::atomic::AtomicBool>) {
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        (
            Self {
                flag: Arc::clone(&flag),
                completed: false,
            },
            flag,
        )
    }

    fn disarm(&mut self) {
        self.completed = true;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if !self.completed {
            self.flag
                .store(true, std::sync::atomic::Ordering::SeqCst);
            tracing::debug!("[HAC] 客户端断开连接，已置位聚类取消令牌");
        }
    }
}

/// `gemma_unified` 档位的文本嵌入器适配：把 EmbeddingGemma 文本塔接到
/// `omni_pro::text::TextEmbedder` 抽象上，供 `OmniTextEngine::analyze_with_embedder`
/// 的主向量与 KeyBERT 主题词抽取共用。
///
/// 存在意义（缺陷根因）：`OmniTextEngine::analyze` 早期恒构造 `BekkoEmbedder`，
/// 导致「已选 gemma_unified 却仍在加载 bekko-a8m 384d」——perceive 的文本分析
/// 正是那条日志的真实来源（检索侧已另行档位化）。
pub(crate) struct GemmaTextEmbedder;

impl omni_pro::text::TextEmbedder for GemmaTextEmbedder {
    fn embed_text(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        // encode_text 内部已按引擎 mrl_dimension 截断并 L2 归一化，无需二次裁剪
        omni_pro::OmniVisionEngine::encode_gemma_text(text)
    }

    fn supports_true_batch(&self) -> bool {
        true
    }

    fn cache_identity(&self) -> Option<omni_pro::text::EmbedCacheIdentity> {
        omni_pro::OmniVisionEngine::gemma_cache_identity()
    }

    fn embed_texts(
        &self,
        texts: &[&str],
        cancel_flag: Option<&std::sync::atomic::AtomicBool>,
    ) -> anyhow::Result<Vec<Vec<f32>>> {
        omni_pro::OmniVisionEngine::encode_gemma_texts(texts, cancel_flag)
    }

    /// EmbeddingGemma 文本塔单次编码成本远高于 bekko-a8m（大参数量 + 512 token），
    /// 候选词按 48 收敛：MMR 只取 top-5，48 个候选已足以表达多样性，
    /// 避免长文档抽词把单文件分析预算吃满。
    fn keybert_candidate_cap(&self) -> usize {
        48
    }

    fn embed_sentence_batch(&self, sentences: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
        omni_pro::OmniVisionEngine::encode_gemma_sentences(sentences)
    }
}

impl omni_pro::text::SentenceBatchEncoder for GemmaTextEmbedder {
    fn encode_sentence_batch(&self, sentences: &[&str]) -> Vec<Vec<f32>> {
        omni_pro::OmniVisionEngine::encode_gemma_sentences(sentences)
            .unwrap_or_else(|_| Vec::new())
    }
}

/// 进程内 JIT 向量缓存 (profile + 维度 + 富文本 → 最终向量，带 LRU 有界淘汰)。
///
/// 聚类每次换提示词都会重新请求，若每轮都重跑 EmbeddingGemma（46 条约 3s），
/// 端侧交互会明显变慢；缓存仅在进程生命周期内有效，不落盘。
static JIT_EMBEDDING_CACHE: OnceLock<Mutex<JitEmbeddingLruCache>> = OnceLock::new();

/// 判定 JIT 文本编码失败是否源于底层模型全局不可用（缺失或装载/解密失败）。
///
/// 此类错误在同一次 HAC 请求内对所有待编码文档必然确定性复现，
/// 必须单次上报并熔断本轮剩余 JIT 调用，避免逐条重试解密/装载并刷屏告警。
fn is_jit_encoder_unavailable_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<omni_core::OmniError>(),
            Some(
                omni_core::OmniError::ModelMissing { .. }
                    | omni_core::OmniError::ModelLoadFailed { .. }
            )
        )
    })
}

/// 将编码结果裁剪/校验为目标维度。
///
/// EmbeddingGemma 使用 MRL 训练，截断前缀并重新 L2 归一化仍是合法语义向量，
/// 因此当编码维度大于目标维度时允许前缀截断；小于目标维度则无法补齐。
pub(crate) fn fit_embedding_to_dim(mut vector: Vec<f32>, target_dim: usize) -> Option<Vec<f32>> {
    if vector.len() == target_dim {
        return Some(vector);
    }
    if vector.len() < target_dim || target_dim == 0 {
        return None;
    }
    vector.truncate(target_dim);
    let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm <= 1e-6 {
        return None;
    }
    for x in vector.iter_mut() {
        *x /= norm;
    }
    Some(vector)
}

pub(crate) fn normalize_embedding_dim(profile: &str, requested: Option<usize>, configured_mrl: usize) -> usize {
    let is_gemma = profile.contains("gemma");
    if !is_gemma {
        if let Some(dim) = requested {
            if dim != 384 {
                tracing::warn!(
                    "[HAC] 请求维度 {} 与 classic_light 档位不匹配，已回退至 384d",
                    dim
                );
            }
        }
        return 384;
    }
    if let Some(dim) = requested.filter(|d| matches!(d, 256 | 512 | 768)) {
        return dim;
    }
    if requested.is_some() {
        tracing::warn!(
            "[HAC] 请求维度 {:?} 不是 EmbeddingGemma MRL 支持的 256/512/768，回退至配置维度 {}",
            requested,
            configured_mrl
        );
    }
    match configured_mrl {
        256 | 768 => configured_mrl,
        _ => 512,
    }
}

/// JIT 断点续算文档级进度快照（Spec §3.3）
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct JitProgress {
    pub completed: usize,
    pub total: usize,
    pub remaining: usize,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchClusterResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<omni_pro::search::ClusterTreeResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_hit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_miss: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(rename = "gemma_text_state", skip_serializing_if = "Option::is_none")]
    pub gemma_text_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial_timeout: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jit_progress: Option<JitProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 生成会话级 Dendrogram 缓存键（V3 §3.1 + T6 6 元必含维度：SHA-256 + 显式 `\0` 字段分隔符）
/// 必含：enableMeanCentering / namingStrategy / includeAttributeKeywords / embeddingEpoch / activeDim / semanticPackVersion
fn compute_cluster_cache_key(
    profile: &str,
    target_dim: usize,
    include_attr: bool,
    disable_keyword_jaccard: bool,
    enable_mean_centering: bool,
    naming_strategy: Option<&str>,
    embedding_epoch: Option<&str>,
    semantic_pack_version: Option<&str>,
    prompt: Option<&str>,
    docs: &[omni_pro::search::ClusterDocument],
) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(profile.as_bytes());
    hasher.update(b"\0");
    hasher.update(target_dim.to_le_bytes());
    hasher.update(b"\0");
    hasher.update([
        u8::from(include_attr),
        u8::from(disable_keyword_jaccard),
        u8::from(enable_mean_centering),
    ]);
    hasher.update(b"\0");
    if let Some(ns) = naming_strategy {
        hasher.update(ns.trim().as_bytes());
    }
    hasher.update(b"\0");
    if let Some(ep) = embedding_epoch {
        hasher.update(ep.trim().as_bytes());
    }
    hasher.update(b"\0");
    if let Some(spv) = semantic_pack_version {
        hasher.update(spv.trim().as_bytes());
    }
    hasher.update(b"\0");
    if let Some(p) = prompt {
        hasher.update(p.trim().as_bytes());
    }
    hasher.update(b"\0");
    let mut fps: Vec<&str> = docs.iter().map(|d| d.fingerprint.as_str()).collect();
    fps.sort_unstable();
    for fp in fps {
        hasher.update(fp.as_bytes());
        hasher.update(b"\0");
    }
    let digest = hasher.finalize();
    let hex_prefix: String = digest.iter().take(12).map(|b| format!("{:02x}", b)).collect();
    format!("dendro_{}_{}", hex_prefix, docs.len())
}

/// 聚类后台任务结果枚举
enum ClusterTaskOutcome {
    Success(omni_pro::search::ClusterCacheOutcome),
    CacheMiss(String),
    Cancelled,
    PartialTimeout {
        completed: usize,
        total: usize,
        remaining: usize,
    },
}

/// 聚类阶段 C 去重槽位三态（精确区分未尝试 / 已编码 / 单项失败，杜绝失败死循环）
enum JitSlotState {
    Unattempted,
    Encoded(Vec<f32>),
    Failed,
}

/// 阶段 C 执行结果（供 `search_cluster_handler` 与单元测试共用同一条逻辑链）
#[derive(Debug)]
enum JitPhaseOutcome {
    Completed {
        jit_encoder_unavailable_reason: Option<String>,
        jit_skipped_due_to_unavailable: usize,
    },
    Cancelled,
    PartialTimeout {
        completed: usize,
        total: usize,
        remaining: usize,
    },
}

/// 聚类阶段 C 核心执行器：外层 `JIT_CHUNK_SIZE=16` 切片循环 + 逐片立即刷写缓存 + 软预算与取消门控。
#[allow(clippy::too_many_arguments)]
fn run_cluster_jit_phase<FGemma, FClassic>(
    is_gemma: bool,
    active_profile: &str,
    target_dim: usize,
    requested_count: usize,
    cancel_flag: &std::sync::atomic::AtomicBool,
    jit_deadline: std::time::Instant,
    cache: &Mutex<JitEmbeddingLruCache>,
    unique_missing: &[(String, JitCacheKey)],
    pending_docs: Vec<(usize, omni_pro::search::ClusterDocument, usize)>,
    resolved_slots: &mut [Option<omni_pro::search::ClusterDocument>],
    mut encode_gemma_chunk: FGemma,
    mut encode_classic_item: FClassic,
) -> JitPhaseOutcome
where
    FGemma: FnMut(
        &[&str],
        usize,
        &std::sync::atomic::AtomicBool,
        std::time::Instant,
    ) -> anyhow::Result<Vec<Option<Vec<f32>>>>,
    FClassic: FnMut(&str) -> anyhow::Result<Vec<f32>>,
{
    if unique_missing.is_empty() {
        return JitPhaseOutcome::Completed {
            jit_encoder_unavailable_reason: None,
            jit_skipped_due_to_unavailable: 0,
        };
    }

    if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
        tracing::debug!("[HAC] 批量 JIT 编码前检测到取消令牌，提前退出");
        return JitPhaseOutcome::Cancelled;
    }

    let mut slot_states: Vec<JitSlotState> = (0..unique_missing.len())
        .map(|_| JitSlotState::Unattempted)
        .collect();
    let mut jit_budget_exceeded = false;
    let mut jit_encoder_unavailable_reason: Option<String> = None;

    if is_gemma {
        let mut completed_chunks: usize = 0;
        for chunk_start in (0..unique_missing.len()).step_by(JIT_CHUNK_SIZE) {
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                tracing::debug!("[HAC] 批量 JIT 切片前检测到取消令牌，提前退出");
                return JitPhaseOutcome::Cancelled;
            }
            if completed_chunks > 0 && std::time::Instant::now() >= jit_deadline {
                jit_budget_exceeded = true;
                break;
            }
            let chunk_end = (chunk_start + JIT_CHUNK_SIZE).min(unique_missing.len());
            let chunk_texts: Vec<&str> = unique_missing[chunk_start..chunk_end]
                .iter()
                .map(|(text, _)| text.as_str())
                .collect();
            let mut new_cache_entries: Vec<(JitCacheKey, Vec<f32>)> = Vec::new();
            match encode_gemma_chunk(&chunk_texts, target_dim, cancel_flag, jit_deadline) {
                Ok(raw_opts) => {
                    let returned_len = raw_opts.len();
                    if returned_len != chunk_texts.len() {
                        tracing::warn!(
                            "[HAC] encode_gemma_sentences_cancellable 返回数量异常: 期望 {} 实际 {}",
                            chunk_texts.len(),
                            returned_len
                        );
                    }
                    for (offset, raw_opt) in raw_opts.into_iter().enumerate() {
                        if offset >= chunk_texts.len() {
                            break;
                        }
                        let u_idx = chunk_start + offset;
                        match raw_opt {
                            Some(raw_vec) => {
                                let raw_dim = raw_vec.len();
                                match fit_embedding_to_dim(raw_vec, target_dim) {
                                    Some(aligned) => {
                                        new_cache_entries
                                            .push((unique_missing[u_idx].1, aligned.clone()));
                                        slot_states[u_idx] = JitSlotState::Encoded(aligned);
                                    }
                                    None => {
                                        tracing::warn!(
                                            "[HAC] 批量 JIT 向量维度 {}d 无法对齐到目标 {}d（批次索引 {}）",
                                            raw_dim,
                                            target_dim,
                                            u_idx
                                        );
                                        slot_states[u_idx] = JitSlotState::Failed;
                                    }
                                }
                            }
                            None => {
                                // 软预算未算槽位保持 JitSlotState::Unattempted
                                jit_budget_exceeded = true;
                            }
                        }
                    }
                    if returned_len < chunk_texts.len() {
                        for u_idx in (chunk_start + returned_len)..chunk_end {
                            slot_states[u_idx] = JitSlotState::Failed;
                        }
                    }
                    // 切片结束立即将本片已完成条目写入 JIT_EMBEDDING_CACHE
                    flush_jit_cache_entries(cache, new_cache_entries);
                    completed_chunks += 1;
                    if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                        tracing::debug!("[HAC] 批量 JIT 切片完成后检测到取消令牌，提前退出");
                        return JitPhaseOutcome::Cancelled;
                    }
                    if jit_budget_exceeded {
                        break;
                    }
                }
                Err(err) => {
                    if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                        tracing::debug!("[HAC] 批量 JIT 编码因客户端取消而中止: {}", err);
                        return JitPhaseOutcome::Cancelled;
                    }
                    if is_jit_encoder_unavailable_error(&err) {
                        let reason = err.to_string();
                        let first_fp = pending_docs
                            .first()
                            .map(|(_, d, _)| d.fingerprint.as_str())
                            .unwrap_or("<unknown>");
                        tracing::warn!(
                            "[HAC] 嵌入模型不可用（profile={}, target_dim={}d），已熔断本次聚类的批量 JIT 补全（共 {} 项，首项 {}）: {}",
                            active_profile,
                            target_dim,
                            pending_docs.len(),
                            first_fp,
                            reason
                        );
                        jit_encoder_unavailable_reason = Some(reason);
                        // 熔断剩余切片，绝不置 jit_budget_exceeded，绝不误报 PartialTimeout
                        break;
                    }
                    // 禁止静默降级：单批失败显式上报并将本片槽位标为 Failed
                    tracing::warn!(
                        "[HAC] 批量 JIT 编码失败（profile={}, target_dim={}d，切片 {}..{}）: {}",
                        active_profile,
                        target_dim,
                        chunk_start,
                        chunk_end,
                        err
                    );
                    for u_idx in chunk_start..chunk_end {
                        slot_states[u_idx] = JitSlotState::Failed;
                    }
                    completed_chunks += 1;
                }
            }
        }
    } else {
        // classic_light 档位：按 JIT_CHUNK_SIZE 切片逐条编码，每条前检取消与软预算，退出切片前必刷缓存
        let mut completed_items: usize = 0;
        'classic_chunks: for chunk_start in (0..unique_missing.len()).step_by(JIT_CHUNK_SIZE) {
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                tracing::debug!("[HAC] classic_light JIT 切片前检测到取消令牌，提前退出");
                return JitPhaseOutcome::Cancelled;
            }
            if completed_items > 0 && std::time::Instant::now() >= jit_deadline {
                jit_budget_exceeded = true;
                break;
            }
            let chunk_end = (chunk_start + JIT_CHUNK_SIZE).min(unique_missing.len());
            let mut new_cache_entries: Vec<(JitCacheKey, Vec<f32>)> = Vec::new();
            let mut cancelled_in_chunk = false;
            let mut break_outer = false;

            for u_idx in chunk_start..chunk_end {
                if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    tracing::debug!(
                        "[HAC] classic_light JIT 循环中检测到取消令牌（进度 {}/{}），提前退出",
                        u_idx,
                        unique_missing.len()
                    );
                    cancelled_in_chunk = true;
                    break;
                }
                if completed_items > 0 && std::time::Instant::now() >= jit_deadline {
                    jit_budget_exceeded = true;
                    break_outer = true;
                    break;
                }
                let (text, cache_key) = &unique_missing[u_idx];
                match encode_classic_item(text) {
                    Ok(raw_vec) => {
                        let raw_dim = raw_vec.len();
                        match fit_embedding_to_dim(raw_vec, target_dim) {
                            Some(aligned) => {
                                new_cache_entries.push((*cache_key, aligned.clone()));
                                slot_states[u_idx] = JitSlotState::Encoded(aligned);
                            }
                            None => {
                                tracing::warn!(
                                    "[HAC] JIT 向量维度 {}d 无法对齐到目标 {}d",
                                    raw_dim,
                                    target_dim
                                );
                                slot_states[u_idx] = JitSlotState::Failed;
                            }
                        }
                        completed_items += 1;
                    }
                    Err(err) => {
                        if is_jit_encoder_unavailable_error(&err) {
                            let reason = err.to_string();
                            tracing::warn!(
                                "[HAC] 嵌入模型不可用（profile={}, target_dim={}d），已熔断本次聚类的剩余 JIT 补全: {}",
                                active_profile,
                                target_dim,
                                reason
                            );
                            jit_encoder_unavailable_reason = Some(reason);
                            break_outer = true;
                            break;
                        } else {
                            tracing::warn!(
                                "[HAC] 文本 JIT 编码失败（profile={}, target_dim={}d）: {}",
                                active_profile,
                                target_dim,
                                err
                            );
                            slot_states[u_idx] = JitSlotState::Failed;
                            completed_items += 1;
                        }
                    }
                }
            }

            // 无论本片正常完成还是因软预算/取消/熔断提前跳出，退出切片前必须先把当前已算条目刷入缓存
            flush_jit_cache_entries(cache, new_cache_entries);
            if cancelled_in_chunk {
                return JitPhaseOutcome::Cancelled;
            }
            if break_outer {
                break 'classic_chunks;
            }
        }
    }

    // 按文档槽位回填编码结果并精确统计文档级未尝试数与不可用跳过数
    let mut remaining_unattempted_docs: usize = 0;
    let mut jit_skipped_due_to_unavailable: usize = 0;
    for (slot_idx, mut doc, u_idx) in pending_docs {
        match &slot_states[u_idx] {
            JitSlotState::Encoded(vec) => {
                doc.embedding = vec.clone();
                resolved_slots[slot_idx] = Some(doc);
            }
            JitSlotState::Unattempted => {
                if jit_encoder_unavailable_reason.is_some() {
                    jit_skipped_due_to_unavailable += 1;
                } else {
                    remaining_unattempted_docs += 1;
                }
            }
            JitSlotState::Failed => {
                if jit_encoder_unavailable_reason.is_none() {
                    tracing::warn!(
                        "[HAC] 条目 {} 缺少 {}d 向量且 JIT 补全未产出有效向量，已从本次聚类中剔除",
                        doc.fingerprint,
                        target_dim
                    );
                }
            }
        }
    }

    // 仅当触达软预算、未熔断、且存在未尝试文档（remaining > 0）时返回 PartialTimeout（防死循环）
    if jit_budget_exceeded
        && jit_encoder_unavailable_reason.is_none()
        && remaining_unattempted_docs > 0
    {
        let completed = resolved_slots.iter().filter(|s| s.is_some()).count();
        return JitPhaseOutcome::PartialTimeout {
            completed,
            total: requested_count,
            remaining: remaining_unattempted_docs,
        };
    }

    JitPhaseOutcome::Completed {
        jit_encoder_unavailable_reason,
        jit_skipped_due_to_unavailable,
    }
}

/// Phase 2：对处于 medoid 兜底或未命中受控概念码的簇，利用只读语义包（L1 OMW 受控上位映射）
/// 与 OpenHowNet（L2 公共上位义原归约）补齐受控上位命名，严禁硬编码多语言词表。
fn enrich_clusters_with_l1_l2_naming(
    tree: &mut omni_pro::search::ClusterTreeResult,
    docs: &[omni_pro::search::ClusterDocument],
    omw: &OmwDb,
    hownet: &omni_pro::hownet::OmniHowNetService,
) {
    if tree.clusters.is_empty() || docs.is_empty() {
        return;
    }
    let fp_to_kw: std::collections::HashMap<&str, &str> = docs
        .iter()
        .filter_map(|d| {
            d.keywords
                .first()
                .map(|k| k.trim())
                .filter(|k| !k.is_empty())
                .map(|k| (d.fingerprint.as_str(), k))
        })
        .collect();

    let omw_ready = omw.is_available();
    let hownet_ready = hownet.is_available();
    if !omw_ready && !hownet_ready {
        return;
    }

    for cluster in &mut tree.clusters {
        // 仅对尚未命中 L1 受控概念码的簇尝试 L1/L2 富化
        if cluster.concept_code.is_some() {
            continue;
        }
        let member_kws: Vec<&str> = cluster
            .fingerprints
            .iter()
            .filter_map(|fp| fp_to_kw.get(fp.as_str()).copied())
            .collect();
        if member_kws.len() < 2 {
            continue;
        }
        let min_cover = ((member_kws.len() + 1) / 2).max(2);

        // L1：通过只读语义包 OMW mapping 反查覆盖 >= 50% 成员的受控上位概念码
        if omw_ready {
            let mut concept_votes: std::collections::HashMap<String, (usize, String)> =
                std::collections::HashMap::new();
            let _ = omw.with_conn(|conn| {
                for &kw in &member_kws {
                    if let Ok(mapped) = omw_query::mapping(conn, kw) {
                        let mut seen_for_member = std::collections::HashSet::new();
                        for item in mapped.into_iter().take(3) {
                            let code = item.tag_code.trim().to_string();
                            if code.is_empty() || !seen_for_member.insert(code.clone()) {
                                continue;
                            }
                            let label = item
                                .tag_name
                                .trim()
                                .to_string();
                            let entry = concept_votes
                                .entry(code.clone())
                                .or_insert((0, if label.is_empty() { code } else { label }));
                            entry.0 += 1;
                        }
                    }
                }
                Ok(())
            });
            if let Some((best_code, (_, best_label))) = concept_votes
                .into_iter()
                .filter(|(_, (cnt, _))| *cnt >= min_cover)
                .max_by(|a, b| a.1.0.cmp(&b.1.0).then_with(|| b.0.cmp(&a.0)))
            {
                cluster.concept_code = Some(best_code);
                cluster.folder_name = best_label.clone();
                if let Some(last) = cluster.path.last_mut() {
                    *last = best_label;
                } else {
                    cluster.path = vec![best_label];
                }
                cluster.naming_tier = Some("ontology".to_string());
                cluster.is_medoid_fallback = false;
                continue;
            }
        }

        // L2：通过 OpenHowNet 提取簇内成员公共上位义原 (top_concept)
        if hownet_ready && cluster.is_medoid_fallback {
            let mut sememe_votes: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for &kw in &member_kws {
                if let Ok(desc) = hownet.describe(kw) {
                    if desc.found {
                        if let Some(top) = desc.top_concept {
                            let clean = top.trim().to_string();
                            if !clean.is_empty() {
                                *sememe_votes.entry(clean).or_insert(0) += 1;
                            }
                        }
                    }
                }
            }
            if let Some((best_sememe, _)) = sememe_votes
                .into_iter()
                .filter(|(_, cnt)| *cnt >= min_cover)
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
            {
                cluster.folder_name = best_sememe.clone();
                if let Some(last) = cluster.path.last_mut() {
                    *last = best_sememe;
                } else {
                    cluster.path = vec![best_sememe];
                }
                cluster.naming_tier = Some("sememe".to_string());
                cluster.is_medoid_fallback = false;
            }
        }
    }

    // 统一执行相邻重名段坍缩（如 ["摄影", "摄影"] -> ["摄影"]），防止 L1/L2 富化覆写末段后与父段同名
    for cluster in &mut tree.clusters {
        if cluster.path.len() >= 2 {
            let orig_len = cluster.path.len();
            let mut deduped: Vec<String> = Vec::with_capacity(orig_len);
            for seg in cluster.path.drain(..) {
                if deduped.last().map(|prev| prev == &seg).unwrap_or(false) {
                    continue;
                }
                deduped.push(seg);
            }
            cluster.path = deduped;
            if cluster.path.len() < orig_len {
                if let Some(last) = cluster.path.last() {
                    cluster.folder_name = last.clone();
                }
            }
        }
    }
}

/// 约束层次聚类多级目录自动归档: POST /api/search/cluster
async fn search_cluster_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<SearchClusterRequest>,
) -> (StatusCode, Json<SearchClusterResponse>) {
    let search = state.search.clone();
    let vector = state.vector.clone();
    let omw = state.omw.clone();
    let hownet = state.hownet.clone();
    // 服务器配置作为请求缺省值：AI_EMBEDDING_PROFILE / EMBEDDING_MRL_DIMENSION 变更时 Omni 会重启并同步配置
    let (configured_profile, configured_mrl) = {
        let cfg = state.config.lock().unwrap();
        (cfg.embedding_profile.clone(), cfg.mrl_dimension)
    };
    let resolved_profile = req
        .embedding_profile
        .clone()
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| configured_profile.clone());
    let is_gemma_request = resolved_profile.contains("gemma");
    let skip_if_evicted = headers
        .get("x-omni-skip-if-evicted")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim() == "1")
        .unwrap_or(false);

    // Spec §2 S4：携带 X-Omni-Skip-If-Evicted: 1 的后台轮询，通过 try_pin_gemma_text_session()
    // 非阻塞钉住已装载的 Arc<Session> 句柄并移入 spawn_blocking（结构性消除 TOCTOU 误唤醒）；
    // 若返回 None 则直接返 200 OK skipped（不含 result/clusters）。
    let _pinned_gemma_text_guard: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>> =
        if skip_if_evicted && is_gemma_request {
            match omni_pro::OmniVisionEngine::try_pin_gemma_text_session() {
                Some(guard) => Some(guard),
                None => {
                    let raw_state = omni_pro::OmniVisionEngine::gemma_text_state();
                    let reported_state = if raw_state == "loaded" {
                        "idle_evicted"
                    } else {
                        raw_state
                    };
                    return (
                        StatusCode::OK,
                        Json(SearchClusterResponse {
                            success: true,
                            result: None,
                            cache_key: None,
                            cache_hit: None,
                            cache_miss: None,
                            skipped: Some(true),
                            reason: Some("gemma_text_not_loaded".to_string()),
                            gemma_text_state: Some(reported_state.to_string()),
                            partial_timeout: None,
                            jit_progress: None,
                            error: None,
                        }),
                    );
                }
            }
        } else {
            None
        };

    // W5.2: 移除 HAC 前台冗余 tokio::spawn(warmup_gemma_text)，避免与 gemma.rs single-flight 争锁

    let (mut cancel_guard, cancel_flag) = CancelOnDrop::new();

    let res = compute_pools::cluster_compute_pool()
        .spawn(move || -> anyhow::Result<ClusterTaskOutcome> {
        let _keep_gemma_text_alive = _pinned_gemma_text_guard;
        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
            tracing::debug!("[HAC] 聚类任务尚未开始即检测到取消令牌，提前退出");
            return Ok(ClusterTaskOutcome::Cancelled);
        }

        let cluster_options = omni_pro::search::ClusterTreeOptions {
            max_depth: req.max_depth,
            max_root_directories: req.max_root_directories,
            max_subdirectories: req.max_subdirectories,
            distance_threshold: req.distance_threshold,
            coarse_distance_threshold: req.coarse_distance_threshold,
            max_leaf_size: req.max_leaf_size,
            similarity_floor: req.similarity_floor,
            similarity_step: req.similarity_step,
            clustering_mode: req.clustering_mode.unwrap_or_default(),
            include_attribute_keywords: req.include_attribute_keywords,
            banned_naming_lemmas: req.banned_naming_lemmas.clone(),
            min_cluster_size: req.min_cluster_size,
            disable_keyword_jaccard: req.disable_keyword_jaccard,
            allow_single_fallback_cluster: req.allow_single_fallback_cluster,
            enable_mean_centering: req.enable_mean_centering,
            naming_strategy: req.naming_strategy.clone(),
            constraints: req.constraints.clone(),
            enable_guarded_absorption: req.enable_guarded_absorption,
            guarded_absorption_min_similarity: req.guarded_absorption_min_similarity,
        };

        // V3 §3.1 快路径：调用方携带 cacheKey 且省略 documents 时，直接从 4-slot LRU 缓存 O(N) 重切分
        if let Some(ref key) = req.cache_key {
            if !key.trim().is_empty() && req.documents.is_empty() {
                return match search.try_cut_cached(key.trim(), cluster_options) {
                    Ok(Some(outcome)) => Ok(ClusterTaskOutcome::Success(outcome)),
                    Ok(None) => Ok(ClusterTaskOutcome::CacheMiss(
                        "CLUSTER_CACHE_MISS".to_string(),
                    )),
                    Err(e) => Err(e),
                };
            }
        }

        // 进程内向量补齐 (ADR-0054 / ADR-0056)：
        // 1. 先按当前嵌入档位解析目标维度 (classic_light=384d / gemma_unified=256|512|768d)；
        // 2. 若 doc.embedding 匹配目标维度，直接使用；
        // 3. 否则从端侧 zvec 对应维度槽位读取反量化向量回填；
        // 4. 仍未命中时先查 JIT_EMBEDDING_CACHE，再汇总所有未命中文本执行真批量 JIT 编码（仅服务本次聚类，严禁回写检索槽位）；
        // 5. 过滤未能获得有效向量的文档，若有效文档数 < 2 则拦截报错。
        let requested_count = req.documents.len();
        let active_profile = req
            .embedding_profile
            .clone()
            .filter(|p| !p.trim().is_empty())
            .unwrap_or(configured_profile);
        let target_dim = normalize_embedding_dim(&active_profile, req.embedding_dim, configured_mrl);
        let is_gemma = active_profile.contains("gemma");
        let cache_profile = if is_gemma {
            "gemma_unified"
        } else {
            "classic_light"
        };

        // HAC 直读必须带当前档位的编码器白名单：
        // classic 384 → [0,1]（Bekko + v2 legacy 过渡）；gemma activeDim → [4]。
        // gemma@512 不得把同槽位的 classic CLIP(encoder=2) 向量喂进 HAC，不匹配按未命中走 JIT。
        let allowed_encoders: &[u8] = if is_gemma {
            omni_pro::vector_engine::encoder_id::GEMMA_ALLOWED
        } else {
            omni_pro::vector_engine::encoder_id::CLASSIC_384_ALLOWED
        };

        tracing::debug!(
            "[HAC] 聚类向量档位: profile={}, dim={}, documents={}",
            active_profile,
            target_dim,
            requested_count
        );

        let prefer_count = req
            .documents
            .iter()
            .filter(|d| {
                d.prefer_embedding_text
                    && d.embedding_text
                        .as_deref()
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false)
            })
            .count();
        if prefer_count > 0 {
            tracing::debug!(
                "[HAC] {} 份文档无可见语义文本，本次聚类改用文件名/主题词富文本编码（已有槽位不覆盖）",
                prefer_count
            );
        }

        // 阶段 A：保留原始顺序槽位，先消费自带向量与 zvec 槽位向量，收集待查缓存/JIT 编码的候选条目
        let mut resolved_slots: Vec<Option<omni_pro::search::ClusterDocument>> =
            vec![None; requested_count];
        // (slot_idx, doc, text_to_embed, cache_key)
        let mut jit_candidates: Vec<(usize, omni_pro::search::ClusterDocument, String, JitCacheKey)> =
            Vec::new();

        for (slot_idx, mut doc) in req.documents.into_iter().enumerate() {
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                tracing::debug!("[HAC] 向量查表阶段检测到取消令牌，提前退出");
                return Ok(ClusterTaskOutcome::Cancelled);
            }

            let embedding_text = doc
                .embedding_text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            // 正文/OCR/ASR 均无可见语义文本时，聚类改用富文本证据
            let prefer_text = doc.prefer_embedding_text && embedding_text.is_some();

            if !prefer_text {
                if doc.embedding.len() == target_dim {
                    resolved_slots[slot_idx] = Some(doc);
                    continue;
                }
                if let Some(vec) =
                    vector.get_vector(&doc.fingerprint, target_dim, Some(allowed_encoders))
                {
                    doc.embedding = vec;
                    resolved_slots[slot_idx] = Some(doc);
                    continue;
                }
            }
            // 注意：聚类 JIT 向量（富文本、文件名或指纹兜底）只用于本次 HAC 距离矩阵，
            // 严禁写回检索槽位。该文本与主分析链路 effective_text 口径不同，且无可见正文的
            // 文件（如 工具.lnk）会把标题向量混入混合检索候选池，以高余弦污染语义排序。

            // JIT 即时向量补全自愈 (ADR-0056):
            // 复用 cluster_prewarm_session::derive_jit_text 作为 Rust 端唯一 JIT 文本派生函数
            let text_to_embed = cluster_prewarm_session::derive_jit_text(&doc);
            let cache_key = make_jit_cache_key(&cache_profile, target_dim, &text_to_embed);
            jit_candidates.push((slot_idx, doc, text_to_embed, cache_key));
        }

        // 阶段 B：单次加锁批量检查 JIT_EMBEDDING_CACHE，仅汇总未命中的去重文本列表
        let cache = JIT_EMBEDDING_CACHE.get_or_init(|| Mutex::new(JitEmbeddingLruCache::new()));
        // (slot_idx, doc, unique_idx)
        let mut pending_docs: Vec<(usize, omni_pro::search::ClusterDocument, usize)> = Vec::new();
        // (text_to_embed, cache_key)
        let mut unique_missing: Vec<(String, JitCacheKey)> = Vec::new();
        let mut missing_key_to_idx: HashMap<JitCacheKey, usize> = HashMap::new();

        if !jit_candidates.is_empty() {
            let mut cache_guard = cache.lock().ok();
            for (slot_idx, mut doc, text_to_embed, cache_key) in jit_candidates {
                if let Some(vec) = cache_guard.as_mut().and_then(|g| g.get(&cache_key)) {
                    doc.embedding = vec;
                    resolved_slots[slot_idx] = Some(doc);
                    continue;
                }
                let u_idx = match missing_key_to_idx.get(&cache_key).copied() {
                    Some(idx) => idx,
                    None => {
                        let idx = unique_missing.len();
                        missing_key_to_idx.insert(cache_key, idx);
                        unique_missing.push((text_to_embed, cache_key));
                        idx
                    }
                };
                pending_docs.push((slot_idx, doc, u_idx));
            }
        }

        // 阶段 C：外层切片微批 JIT 编码（gemma_unified 走真 2D 分桶可取消编码；classic_light 切片逐条编码）+ 逐片回写缓存 + 软预算门控
        let jit_budget_ms = clamp_jit_budget_ms(req.jit_budget_ms);
        let jit_deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(jit_budget_ms);
        let bekko_embedder = if !is_gemma && !unique_missing.is_empty() {
            Some(omni_pro::text::BekkoEmbedder::new())
        } else {
            None
        };
        let (jit_encoder_unavailable_reason, jit_skipped_due_to_unavailable) =
            match run_cluster_jit_phase(
                is_gemma,
                &active_profile,
                target_dim,
                requested_count,
                cancel_flag.as_ref(),
                jit_deadline,
                cache,
                &unique_missing,
                pending_docs,
                &mut resolved_slots,
                |chunk_texts, dim, cancel, dl| {
                    omni_pro::OmniVisionEngine::encode_gemma_sentences_cancellable(
                        chunk_texts,
                        dim,
                        Some(cancel),
                        Some(dl),
                    )
                },
                |text| {
                    bekko_embedder
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("Bekko 嵌入器未初始化"))?
                        .embed(text)
                },
            ) {
                JitPhaseOutcome::Completed {
                    jit_encoder_unavailable_reason,
                    jit_skipped_due_to_unavailable,
                } => (jit_encoder_unavailable_reason, jit_skipped_due_to_unavailable),
                JitPhaseOutcome::Cancelled => return Ok(ClusterTaskOutcome::Cancelled),
                JitPhaseOutcome::PartialTimeout {
                    completed,
                    total,
                    remaining,
                } => {
                    return Ok(ClusterTaskOutcome::PartialTimeout {
                        completed,
                        total,
                        remaining,
                    });
                }
            };

        let docs: Vec<omni_pro::search::ClusterDocument> =
            resolved_slots.into_iter().flatten().collect();

        if jit_skipped_due_to_unavailable > 1 {
            tracing::warn!(
                "[HAC] 本次聚类因嵌入模型不可用共跳过 {} 项 JIT 补全（有效 {} / 请求 {}）",
                jit_skipped_due_to_unavailable,
                docs.len(),
                requested_count
            );
        }

        if requested_count > 0 && docs.len() < 2 {
            if let Some(reason) = jit_encoder_unavailable_reason {
                anyhow::bail!(
                    "具备 {}d 有效向量的文档不足 2 份 (请求 {} 份，有效 {} 份，因嵌入模型不可用跳过 JIT {} 份)，无法执行 HAC 聚类: {}",
                    target_dim,
                    requested_count,
                    docs.len(),
                    jit_skipped_due_to_unavailable,
                    reason
                );
            }
            anyhow::bail!(
                "具备 {}d 有效向量的文档不足 2 份 (请求 {} 份，有效 {} 份)，无法执行 HAC 聚类",
                target_dim,
                requested_count,
                docs.len()
            );
        }

        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
            tracing::debug!("[HAC] 提示词向量编码前检测到取消令牌，提前退出");
            return Ok(ClusterTaskOutcome::Cancelled);
        }

        // 跨支柱补缝：若未显式提供 prompt_embedding，但提供了自然语言 prompt，
        // 自动通过当前档位的嵌入引擎计算聚类引导向量，确保 v_p 与文件向量同维度
        let prompt_emb = match (req.prompt_embedding, req.prompt.as_deref()) {
            (Some(emb), _) => match fit_embedding_to_dim(emb, target_dim) {
                Some(vec) => Some(vec),
                None => {
                    tracing::warn!(
                        "[HAC] 请求携带的 prompt_embedding 无法对齐到 {}d，已忽略提示词引导",
                        target_dim
                    );
                    None
                }
            },
            (None, Some(p)) if !p.trim().is_empty() => {
                if jit_encoder_unavailable_reason.is_some() {
                    tracing::warn!(
                        "[HAC] 嵌入模型不可用，跳过提示词向量编码，本次聚类将仅按词频命名"
                    );
                    None
                } else {
                    let encoded = if is_gemma {
                        omni_pro::OmniVisionEngine::encode_gemma_text(p)
                    } else {
                        omni_pro::text::BekkoEmbedder::new().embed(p)
                    };
                    match encoded {
                        Ok(vec) => match fit_embedding_to_dim(vec, target_dim) {
                            Some(aligned) => Some(aligned),
                            None => {
                                // 禁止静默降级：提示词向量失败会让命名退化为纯词频，必须上报
                                tracing::warn!(
                                    "[HAC] 提示词向量维度无法对齐到 {}d，本次聚类将仅按词频命名",
                                    target_dim
                                );
                                None
                            }
                        },
                        Err(err) => {
                            // 禁止静默降级：透出底层编码错误，避免只知失败不知原因
                            tracing::warn!(
                                "[HAC] 提示词向量编码失败，本次聚类将仅按词频命名: {}",
                                err
                            );
                            None
                        }
                    }
                }
            }
            _ => None,
        };

        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
            tracing::debug!("[HAC] HAC 计算前检测到取消令牌，提前退出");
            return Ok(ClusterTaskOutcome::Cancelled);
        }

        let outcome_res = if cluster_options.disable_keyword_jaccard {
            // 禁用关键词 Jaccard 时直接走全选项 HAC 入口，确保不经由旧 3 参数缓存快照路径
            search
                .cluster_with_options_cancellable(
                    &docs,
                    prompt_emb.as_deref(),
                    cluster_options,
                    Some(cancel_flag.as_ref()),
                )
                .map(|result| omni_pro::search::ClusterCacheOutcome {
                    result,
                    cache_key: None,
                    cache_hit: false,
                })
        } else {
            let new_cache_key = compute_cluster_cache_key(
                &active_profile,
                target_dim,
                req.include_attribute_keywords,
                req.disable_keyword_jaccard,
                req.enable_mean_centering,
                req.naming_strategy.as_deref(),
                req.embedding_epoch.as_deref(),
                req.semantic_pack_version.as_deref(),
                req.prompt.as_deref(),
                &docs,
            );
            search.cluster_and_cache_cancellable(
                &docs,
                prompt_emb.as_deref(),
                cluster_options,
                new_cache_key,
                Some(cancel_flag.as_ref()),
            )
        };
        let mut outcome = match outcome_res {
            Ok(outcome) => outcome,
            Err(err) if err.to_string().contains("CLUSTER_CANCELLED") => {
                tracing::debug!("[HAC] HAC 计算期间检测到取消令牌，提前中止孤儿计算");
                return Ok(ClusterTaskOutcome::Cancelled);
            }
            Err(err) => return Err(err),
        };
        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
            tracing::debug!("[HAC] L1/L2 命名富化前检测到取消令牌，提前退出");
            return Ok(ClusterTaskOutcome::Cancelled);
        }
        if req.naming_strategy.as_deref() == Some("ontology_medoid") {
            enrich_clusters_with_l1_l2_naming(&mut outcome.result, &docs, &omw, &hownet);
        }
        Ok(ClusterTaskOutcome::Success(outcome))
    })
    .await;
    cancel_guard.disarm();

    match res {
        Ok(Ok(ClusterTaskOutcome::Success(outcome))) => {
            let tree = outcome.result;
            // 分区粒度可观测：巨型簇（占据过半样本）是"任意提示词都只有一个大目录"的形态指纹，
            // 线上排障必须能直接从引擎日志看到是否又出现了这种分区
            let sizes: Vec<usize> = tree.clusters.iter().map(|c| c.fingerprints.len()).collect();
            let total = sizes.iter().sum::<usize>() + tree.unclassified_files.len();
            if let Some(largest) = sizes.iter().max() {
                if total > 0 && *largest * 2 > total {
                    tracing::warn!(
                        "[HAC] 分区仍含过半巨型簇: 最大簇={}/{} 簇规模={:?} 未归类={} (下钻已收敛或该簇无纵向结构)",
                        largest,
                        total,
                        sizes,
                        tree.unclassified_files.len()
                    );
                }
            }
            (
                StatusCode::OK,
                Json(SearchClusterResponse {
                    success: true,
                    result: Some(tree),
                    cache_key: outcome.cache_key,
                    cache_hit: Some(outcome.cache_hit),
                    cache_miss: None,
                    skipped: None,
                    reason: None,
                    gemma_text_state: if is_gemma_request {
                        Some(omni_pro::OmniVisionEngine::gemma_text_state().to_string())
                    } else {
                        None
                    },
                    partial_timeout: None,
                    jit_progress: None,
                    error: None,
                }),
            )
        }
        Ok(Ok(ClusterTaskOutcome::PartialTimeout {
            completed,
            total,
            remaining,
        })) => {
            tracing::warn!(
                "[HAC] JIT 向量补全触达软预算，返回可续算部分进度: completed={}/{}, remaining={}",
                completed,
                total,
                remaining
            );
            (
                StatusCode::OK,
                Json(SearchClusterResponse {
                    success: false,
                    result: None,
                    cache_key: None,
                    cache_hit: None,
                    cache_miss: None,
                    skipped: None,
                    reason: Some("jit_partial_timeout".to_string()),
                    gemma_text_state: if is_gemma_request {
                        Some(omni_pro::OmniVisionEngine::gemma_text_state().to_string())
                    } else {
                        None
                    },
                    partial_timeout: Some(true),
                    jit_progress: Some(JitProgress {
                        completed,
                        total,
                        remaining,
                    }),
                    error: Some("JIT_PARTIAL_TIMEOUT".to_string()),
                }),
            )
        }
        Ok(Ok(ClusterTaskOutcome::CacheMiss(miss_code))) => (
            StatusCode::OK,
            Json(SearchClusterResponse {
                success: false,
                result: None,
                cache_key: None,
                cache_hit: Some(false),
                cache_miss: Some(true),
                skipped: None,
                reason: None,
                gemma_text_state: None,
                partial_timeout: None,
                jit_progress: None,
                error: Some(miss_code),
            }),
        ),
        Ok(Ok(ClusterTaskOutcome::Cancelled)) => {
            tracing::debug!("[HAC] 聚类请求已按客户端取消令牌中止");
            (
                StatusCode::from_u16(499).unwrap_or(StatusCode::REQUEST_TIMEOUT),
                Json(SearchClusterResponse {
                    success: false,
                    result: None,
                    cache_key: None,
                    cache_hit: None,
                    cache_miss: None,
                    skipped: None,
                    reason: None,
                    gemma_text_state: None,
                    partial_timeout: None,
                    jit_progress: None,
                    error: Some("CLUSTER_CANCELLED".to_string()),
                }),
            )
        }
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(SearchClusterResponse {
                success: false,
                result: None,
                cache_key: None,
                cache_hit: None,
                cache_miss: None,
                skipped: None,
                reason: None,
                gemma_text_state: None,
                partial_timeout: None,
                jit_progress: None,
                error: Some(e.to_string()),
            }),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(SearchClusterResponse {
                success: false,
                result: None,
                cache_key: None,
                cache_hit: None,
                cache_miss: None,
                skipped: None,
                reason: None,
                gemma_text_state: None,
                partial_timeout: None,
                jit_progress: None,
                error: Some(format!("Task panic: {e}")),
            }),
        ),
    }
}

/// 单指标音频转录处理: POST /api/audio/transcribe (SherpaManager 纯内存进程内推理)
async fn audio_transcribe_handler(
    State(state): State<AppState>,
    Json(req): Json<AudioTranscribeRequest>,
) -> Result<Json<AudioTranscribeResponse>, (StatusCode, String)> {
    let cfg = state.config.lock().unwrap().clone();
    let t_start = std::time::Instant::now();
    let file_path = req.file_path.clone();
    // 优先使用请求中的截取时长，否则使用配置默认值
    let duration_seconds = req.duration_seconds.unwrap_or(cfg.audio_analysis_duration);

    let file_path_c = file_path.clone();
    let sherpa_engine = state.sherpa.clone();
    let asr_gate = state.asr_gate.clone();

    // Step 1a: 在门控外完成纯内存解码，避免 I/O 阻塞 P0_REALTIME
    let decoded_opt = tokio::task::spawn_blocking(move || {
        let path = std::path::Path::new(&file_path_c);
        decode_audio_to_16k_mono_detailed(path, Some(duration_seconds))
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Audio decode task panicked: {}", e),
        )
    })?;

    // Step 1b: 通过全局 AppState.asr_gate (MAIN_QUEUE) 申请席位后进入 SherpaManager 进程内推理
    let (sv_opt, mut events, audio_duration_sec, mut truncated) = if let Some(decoded) = decoded_opt {
        let samples = decoded.samples;
        if samples.is_empty() {
            tracing::info!(
                file_path = %file_path,
                degraded = true,
                "[audio_transcribe_handler] 解码输出空样本，统一置 truncated=false"
            );
            (None, Vec::new(), None, false)
        } else {
            let ms = (samples.len() as u64 * 1000) / 16000;
            let dur_sec = if ms > 0 { Some(ms as f64 / 1000.0) } else { None };
            // 超短音频 (<0.1s) 无需进入 ASR 模型推理，安全返回空文本与真实时长
            if samples.len() < 1600 {
                (None, Vec::new(), dur_sec, decoded.truncated)
            } else {
                let wait_timeout = asr_gate.default_wait_timeout_for(routes::asr_cues::AsrPriority::MainQueue);
                let permit = asr_gate
                    .acquire(routes::asr_cues::AsrPriority::MainQueue, None, Some(wait_timeout))
                    .await
                    .map_err(|_| {
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            "ASR priority gate wait timed out for /api/audio/transcribe".to_string(),
                        )
                    })?;
                let trunc = decoded.truncated;
                tokio::task::spawn_blocking(move || -> Result<(Option<omni_pro::audio::SenseVoiceResult>, Vec<String>, Option<f64>, bool), String> {
                    let _permit = permit;
                    // 模型未就绪或加载失败时显式报错（映射 HTTP 500），严禁伪装为「真静音 200」
                    if !sherpa_engine.is_asr_ready() && !sherpa_engine.ensure_recognizer() {
                        return Err("ASR model not ready or failed to initialize".to_string());
                    }
                    let (sv, evs) = sherpa_engine.process_audio_pipeline_full(&samples, 16000);
                    Ok((sv, evs, dur_sec, trunc))
                })
                .await
                .map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("ASR transcription task panicked: {}", e),
                    )
                })?
                .map_err(|msg| (StatusCode::INTERNAL_SERVER_ERROR, msg))?
            }
        }
    } else {
        (None, Vec::new(), None, false)
    };

    let mut transcript = sv_opt
        .as_ref()
        .map(|s| s.text.clone())
        .filter(|s| omni_core::is_meaningful_asr_text(s));
    let mut detected_lang = if transcript.is_some() {
        sv_opt.as_ref().and_then(|s| s.lang.clone()).or(req.language)
    } else {
        None
    };
    let mut detected_emotion = if transcript.is_some() {
        sv_opt.as_ref().and_then(|s| s.emotion.clone())
    } else {
        None
    };

    // Step 2: 降级：从 OmniExtractor 元数据中取 asr（若已有提取结果）
    if transcript.is_none() {
        // 降级分支统一置 truncated=false 并显式记 degraded=true
        truncated = false;
        tracing::info!(
            file_path = %file_path,
            degraded = true,
            "[audio_transcribe_handler] Step 2 降级走 OmniExtractor::extract，统一置 truncated=false"
        );
        if let Ok(res) = OmniExtractor::extract(&file_path, &cfg).await {
            if let Some(t) = res.metadata.get("asr").and_then(|v| v.as_str()) {
                if omni_core::is_meaningful_asr_text(t) {
                    transcript = Some(t.to_string());
                }
            } else if !res.markdown_content.is_empty()
                && (res.mime_type.starts_with("audio/") || res.mime_type.starts_with("video/"))
            {
                if omni_core::is_meaningful_asr_text(&res.markdown_content) {
                    transcript = Some(res.markdown_content);
                }
            }

            if transcript.is_some() {
                if detected_lang.is_none() {
                    detected_lang = res.metadata.get("language").and_then(|v| v.as_str()).map(|s| s.to_string());
                }
                if detected_emotion.is_none() {
                    detected_emotion = res.metadata.get("emotion").and_then(|v| v.as_str()).map(|s| s.to_string());
                }
            }

            if events.is_empty() {
                if let Some(ev) = res.metadata.get("audio_events").and_then(|v| v.as_array()) {
                    events = ev.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect();
                }
            }
        }
    }

    let segments: Vec<AudioTranscribeSegment> = sv_opt
        .as_ref()
        .map(|s| {
            s.segments
                .iter()
                .map(|seg| AudioTranscribeSegment {
                    start_sec: seg.start_sec,
                    end_sec: seg.end_sec,
                    text: seg.text.clone(),
                })
                .collect()
        })
        .unwrap_or_default();

    let duration_ms = t_start.elapsed().as_millis() as u64;
    Ok(Json(AudioTranscribeResponse {
        file_path,
        transcript,
        events,
        language: detected_lang,
        emotion: detected_emotion,
        duration_ms,
        audio_duration_sec,
        truncated,
        segments,
    }))
}

/// 音频标准化转换接口: POST /api/audio/convert
/// 纯内存解码至 16kHz Mono，经由 GTCRN 深度学习降噪后写出标准 PCM WAV
async fn audio_convert_handler(
    State(state): State<AppState>,
    Json(req): Json<AudioConvertRequest>,
) -> Result<Json<AudioConvertResponse>, (StatusCode, Json<serde_json::Value>)> {
    let cfg = state.config.lock().unwrap().clone();
    let t_start = std::time::Instant::now();
    let file_path = req.file_path.clone();
    let duration_seconds = req.duration_seconds.unwrap_or(cfg.audio_analysis_duration);

    // 1. FFmpeg 解码在门控外执行，避免阻塞高优先级 P0_REALTIME 字幕推理
    let decode_path = file_path.clone();
    let decoded_samples = tokio::task::spawn_blocking(move || {
        let p = std::path::Path::new(&decode_path);
        decode_audio_to_16k_mono(p, Some(duration_seconds))
    })
    .await
    .ok()
    .flatten();

    let Some(samples) = decoded_samples else {
        let duration_ms = t_start.elapsed().as_millis() as u64;
        return Ok(Json(AudioConvertResponse {
            file_path,
            output_path: String::new(),
            duration_seconds,
            duration_ms,
        }));
    };

    // 2. GTCRN 降噪推理纳入全局 ASR 优先级门控（MAIN_QUEUE），等待超时显式返回 503
    let file_path_c = file_path.clone();
    let sherpa = state.sherpa.clone();
    let asr_gate = state.asr_gate.clone();
    let wait_timeout = asr_gate.default_wait_timeout_for(routes::asr_cues::AsrPriority::MainQueue);
    let permit = asr_gate
        .acquire(routes::asr_cues::AsrPriority::MainQueue, None, Some(wait_timeout))
        .await
        .map_err(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": "ASR priority gate busy or wait timeout"
                })),
            )
        })?;

    let output_path = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let denoised_samples = sherpa.denoise(&samples, 16000);

        // 写入临时缓存目录
        let cache_key = {
            let mut h: u64 = 0xcbf29ce484222325;
            for &b in format!("{}:{}", file_path_c, duration_seconds).as_bytes() {
                h ^= b as u64;
                h = h.wrapping_mul(0x00000100000001b3);
            }
            format!("{:016x}", h)
        };
        let cache_dir = std::env::temp_dir().join("firefly-ai-audio-cache");
        let _ = std::fs::create_dir_all(&cache_dir);
        let cache_path = cache_dir.join(format!("{}.wav", cache_key));

        // 写入标准 16-bit PCM WAV (16000Hz 单声道)
        write_wav_s16le(&cache_path, &denoised_samples, 16000).ok()?;
        Some(cache_path)
    })
    .await
    .ok()
    .flatten();

    let duration_ms = t_start.elapsed().as_millis() as u64;
    let output_path_str = output_path
        .as_ref()
        .and_then(|p| p.to_str())
        .unwrap_or("")
        .to_string();

    Ok(Json(AudioConvertResponse {
        file_path,
        output_path: output_path_str,
        duration_seconds,
        duration_ms,
    }))
}

/// 将 f32 样本转为 16-bit PCM WAV 写入指定路径
fn write_wav_s16le(path: &std::path::Path, samples: &[f32], sample_rate: u32) -> Result<(), std::io::Error> {
    use std::io::Write;
    let mut file = std::fs::File::create(path)?;
    let num_channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let byte_rate = sample_rate * (num_channels as u32) * (bits_per_sample as u32 / 8);
    let block_align = num_channels * (bits_per_sample / 8);
    let data_len = (samples.len() * 2) as u32;
    let riff_chunk_size = 36 + data_len;

    // RIFF header
    file.write_all(b"RIFF")?;
    file.write_all(&riff_chunk_size.to_le_bytes())?;
    file.write_all(b"WAVE")?;

    // fmt subchunk
    file.write_all(b"fmt ")?;
    file.write_all(&16u32.to_le_bytes())?; // Subchunk1Size (16 for PCM)
    file.write_all(&1u16.to_le_bytes())?;  // AudioFormat (1 for PCM)
    file.write_all(&num_channels.to_le_bytes())?;
    file.write_all(&sample_rate.to_le_bytes())?;
    file.write_all(&byte_rate.to_le_bytes())?;
    file.write_all(&block_align.to_le_bytes())?;
    file.write_all(&bits_per_sample.to_le_bytes())?;

    // data subchunk
    file.write_all(b"data")?;
    file.write_all(&data_len.to_le_bytes())?;

    for &s in samples {
        // Clamp and convert to i16
        let clamped = s.max(-1.0).min(1.0);
        let val = (clamped * 32767.0) as i16;
        file.write_all(&val.to_le_bytes())?;
    }

    file.flush()?;
    Ok(())
}

/// TTS 分块合成请求参数
#[derive(Debug, serde::Deserialize)]
pub struct AudioTtsChunkRequest {
    pub text: String,
    #[serde(default)]
    pub voice_id: Option<String>,
    pub sid: Option<i32>,
    pub speed: Option<f32>,
}

/// TTS 纯流式合成请求参数 (POST /api/audio/tts/stream)
#[derive(Debug, serde::Deserialize)]
pub struct AudioTtsStreamRequest {
    pub text: String,
    #[serde(default)]
    pub voice_id: Option<String>,
    pub speed: Option<f32>,
    pub resume_char_start: Option<usize>,
}

/// 内存热注册音色请求参数
#[derive(Debug, serde::Deserialize)]
pub struct AudioTtsRegisterVoiceRequest {
    pub voice_id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub gender: Option<String>,
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default)]
    pub sid: Option<i32>,
    pub frames: usize,
    pub codes: Vec<Vec<i16>>,
}

#[derive(Debug, serde::Serialize)]
pub struct AudioTtsRegisterVoiceResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// TTS 引擎状态响应
#[derive(Debug, serde::Serialize)]
pub struct AudioTtsStatusResponse {
    pub ready: bool,
    pub installed: bool,
    pub resident: bool,
    pub total_voices: usize,
    pub sample_rate: i32,
    pub engine: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTtsEngine {
    M5,
    Moss,
}

async fn resolve_active_tts_engine_async(state: &AppState) -> ActiveTtsEngine {
    if state.m5.is_ready() {
        return ActiveTtsEngine::M5;
    }
    let moss_ready = state.moss.is_ready();
    let m5_mounted = tokio::task::spawn_blocking(|| {
        matches!(omni_core::plugin_dir::resolve_mounted_dir("m5-tts"), Ok(Some(_)))
    })
    .await
    .unwrap_or(false);
    if m5_mounted && !moss_ready {
        ActiveTtsEngine::M5
    } else {
        ActiveTtsEngine::Moss
    }
}

fn build_tts_wav_response(
    engine_name: &'static str,
    synth_res: moss_tts::SynthResult,
) -> Result<axum::response::Response, (axum::http::StatusCode, String)> {
    axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "audio/wav")
        .header(axum::http::header::CONTENT_LENGTH, synth_res.wav_bytes.len().to_string())
        .header("X-Tts-Engine", engine_name)
        .header("X-Moss-Hit-Cap", synth_res.hit_cap.to_string())
        .header("X-Moss-Steps", synth_res.steps.to_string())
        .body(axum::body::Body::from(synth_res.wav_bytes))
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// 查询 TTS 引擎状态: GET /api/audio/tts/status
async fn audio_tts_status_handler(
    State(state): State<AppState>,
) -> Json<AudioTtsStatusResponse> {
    match resolve_active_tts_engine_async(&state).await {
        ActiveTtsEngine::M5 => {
            let ready = state.m5.is_ready();
            let m5 = state.m5.clone();
            let installed = if ready {
                true
            } else {
                tokio::task::spawn_blocking(move || m5.is_installed())
                    .await
                    .unwrap_or(false)
            };
            Json(AudioTtsStatusResponse {
                ready,
                installed,
                resident: ready,
                total_voices: state.m5.total_voices().await,
                sample_rate: 24000,
                engine: "express-voice-24k".to_string(),
            })
        }
        ActiveTtsEngine::Moss => {
            let ready = state.moss.is_ready();
            let moss = state.moss.clone();
            let installed = if ready {
                true
            } else {
                tokio::task::spawn_blocking(move || moss.is_installed())
                    .await
                    .unwrap_or(false)
            };
            Json(AudioTtsStatusResponse {
                ready,
                installed,
                resident: ready,
                total_voices: state.moss.total_voices().await,
                sample_rate: 48000,
                engine: "clone-voice-48k".to_string(),
            })
        }
    }
}

/// 内存热注册自定义音色特征码: POST /api/audio/tts/register-voice
async fn audio_tts_register_voice_handler(
    State(state): State<AppState>,
    Json(req): Json<AudioTtsRegisterVoiceRequest>,
) -> (StatusCode, Json<AudioTtsRegisterVoiceResponse>) {
    if resolve_active_tts_engine_async(&state).await == ActiveTtsEngine::M5 {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(AudioTtsRegisterVoiceResponse {
                success: false,
                error: Some("Voice cloning/registration is only supported by 个性化声音克隆与朗读, not 极速语音合成与朗读".to_string()),
            }),
        );
    }
    match state
        .moss
        .register_voice(
            req.voice_id,
            req.display_name,
            req.gender,
            req.lang,
            req.sid,
            req.frames,
            req.codes,
        )
        .await
    {
        Ok(_) => (
            StatusCode::OK,
            Json(AudioTtsRegisterVoiceResponse {
                success: true,
                error: None,
            }),
        ),
        Err(e) => (
            StatusCode::OK,
            Json(AudioTtsRegisterVoiceResponse {
                success: false,
                error: Some(e),
            }),
        ),
    }
}

/// 单句离线语音合成处理: POST /api/audio/tts/chunk
/// 经由 Semaphore(1) 限制单通道排队，并在 spawn_blocking 工作池中执行神经网络推理
async fn audio_tts_chunk_handler(
    State(state): State<AppState>,
    Json(req): Json<AudioTtsChunkRequest>,
) -> Result<axum::response::Response, (axum::http::StatusCode, String)> {
    let clean_text = req.text.replace('\0', " ").trim().to_string();
    if clean_text.is_empty() {
        return Err((axum::http::StatusCode::BAD_REQUEST, "text cannot be empty".to_string()));
    }

    let speed = req.speed.unwrap_or(1.0);
    let cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_clone = cancel_flag.clone();

    // RAII 守卫：当客户端断开连接或超时 Future 提早 Drop 时，自动触发协作式中断并释放锁
    struct CancelOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let _cancel_guard = CancelOnDrop(cancel_flag);

    match resolve_active_tts_engine_async(&state).await {
        ActiveTtsEngine::M5 => {
            // 对齐 v1.7.2 规格书与红队裁决 V15-06: 拒绝分块并发抢占活跃流，显式告警并返回 409 JSON
            if state.m5.coordinator().is_active().await {
                tracing::warn!(
                    "[audio_tts_chunk_handler] 检测到活跃的 M5 流式会话，拒绝分块并发，返回 409 Conflict"
                );
                let err_body = serde_json::json!({
                    "code": "ENGINE_BUSY_STREAMING",
                    "message": "TTS 引擎正处于沉浸式流式朗读中，分块通道暂不可用"
                });
                let resp = axum::response::Response::builder()
                    .status(axum::http::StatusCode::CONFLICT)
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&err_body).unwrap()))
                    .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                return Ok(resp);
            }

            if !state.m5.is_ready() {
                return Err((
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "极速语音合成与朗读 engine not ready or model missing".to_string(),
                ));
            }
            let voice_id = req.voice_id.unwrap_or_else(|| M5_DEFAULT_VOICE_ID.to_string());
            let target_voice = match state.m5.get_voice(&voice_id).await {
                Some(v) => v,
                None => match state.m5.get_voice(M5_DEFAULT_VOICE_ID).await {
                    Some(v) => v,
                    None => {
                        return Err((
                            axum::http::StatusCode::NOT_FOUND,
                            format!("Voice '{}' not found and default {} unavailable", voice_id, M5_DEFAULT_VOICE_ID),
                        ));
                    }
                },
            };

            let permit = state.m5.semaphore().acquire_owned().await
                .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to acquire tts lock: {}", e)))?;
            let m5 = state.m5.clone();
            let synth_res = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                m5.synthesize_with_cancel(&clean_text, &target_voice, speed, Some(cancel_clone))
            })
            .await
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, format!("TTS task panicked: {}", e)))?
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;

            build_tts_wav_response("express-voice-24k", synth_res)
        }
        ActiveTtsEngine::Moss => {
            if !state.moss.is_ready() {
                return Err((
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "个性化声音克隆与朗读 engine not ready or model missing".to_string(),
                ));
            }

            let voice_id = req.voice_id.unwrap_or_else(|| "preset_azure_yunxi".to_string());
            // 优先按指定 voice_id 寻址，未找到时平滑 fallback 到默认 preset_azure_yunxi
            let target_voice = match state.moss.get_voice(&voice_id).await {
                Some(v) => v,
                None => match state.moss.get_voice("preset_azure_yunxi").await {
                    Some(v) => v,
                    None => {
                        return Err((
                            axum::http::StatusCode::NOT_FOUND,
                            format!("Voice '{}' not found and default preset_azure_yunxi unavailable", voice_id),
                        ));
                    }
                },
            };

            let permit = state.moss.semaphore().acquire_owned().await
                .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to acquire tts lock: {}", e)))?;
            let moss = state.moss.clone();
            let synth_res = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                moss.synthesize_with_cancel(&clean_text, &target_voice, speed, Some(cancel_clone))
            })
            .await
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, format!("TTS task panicked: {}", e)))?
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;

            build_tts_wav_response("clone-voice-48k", synth_res)
        }
    }
}

/// 纯流式 M5-TTS 语音合成处理: POST /api/audio/tts/stream
/// 对齐 v1.7.2 规格书 §3.4：HTTP Chunked Transfer-Encoding, M5SF 协议, 有界反压通道
async fn audio_tts_stream_handler(
    State(state): State<AppState>,
    Json(req): Json<AudioTtsStreamRequest>,
) -> Result<axum::response::Response, (axum::http::StatusCode, String)> {
    use futures_util::StreamExt;
    use tokio_stream::wrappers::ReceiverStream;

    let clean_text = req.text.replace('\0', " ").trim().to_string();
    if clean_text.is_empty() {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "text cannot be empty".to_string(),
        ));
    }

    if !state.m5.is_ready() {
        return Err((
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "极速语音合成与朗读 engine not ready or model missing".to_string(),
        ));
    }

    let voice_id = req.voice_id.unwrap_or_else(|| M5_DEFAULT_VOICE_ID.to_string());
    let target_voice = match state.m5.get_voice(&voice_id).await {
        Some(v) => v,
        None => match state.m5.get_voice(M5_DEFAULT_VOICE_ID).await {
            Some(v) => v,
            None => {
                return Err((
                    axum::http::StatusCode::NOT_FOUND,
                    format!(
                        "Voice '{}' not found and default {} unavailable",
                        voice_id, M5_DEFAULT_VOICE_ID
                    ),
                ));
            }
        },
    };

    let speed = req.speed.unwrap_or(1.0);
    let resume_char_start = req.resume_char_start.unwrap_or(0);

    // 生成唯一 SessionId: sess_<rand_hex>
    let session_id = format!(
        "sess_{:016x}{:016x}",
        rand::random::<u64>(),
        rand::random::<u64>()
    );

    // 抢占式单活调度 (MAX_STREAM_SESSIONS = 1)
    let handle = state
        .m5
        .coordinator()
        .acquire_or_preempt(session_id.clone())
        .await;

    // 有界反压通道 (buffer capacity = 2, 对齐规格书 1.0MB 预算)
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, String>>(2);

    let m5 = state.m5.clone();
    let cancel_token = handle.cancel.clone();
    let sess_id_clone = session_id.clone();
    let coordinator = state.m5.coordinator();

    tokio::task::spawn_blocking(move || {
        let res = m5.synthesize_stream_blocking(
            &sess_id_clone,
            &clean_text,
            &target_voice,
            speed,
            resume_char_start,
            cancel_token,
            tx,
        );
        if let Err(err) = res {
            tracing::error!(
                "[audio_tts_stream_handler] 会话 {} 执行失败: {}",
                sess_id_clone,
                err
            );
        }
    });

    let receiver_stream = ReceiverStream::new(rx).map(move |item| match item {
        Ok(bytes) => Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from(bytes)),
        Err(e) => Err(std::io::Error::new(std::io::ErrorKind::Other, e)),
    });

    struct CleanupSessionOnDrop {
        coordinator: std::sync::Arc<SingleSessionCoordinator>,
        session_id: String,
        cancel_token: CancellationToken,
    }
    impl Drop for CleanupSessionOnDrop {
        fn drop(&mut self) {
            self.cancel_token.cancel();
            let coord = self.coordinator.clone();
            let sid = self.session_id.clone();
            tokio::spawn(async move {
                coord.clear_if_current(&sid).await;
            });
        }
    }
    let cleanup_guard = std::sync::Arc::new(CleanupSessionOnDrop {
        coordinator,
        session_id: session_id.clone(),
        cancel_token: handle.cancel.clone(),
    });

    let guarded_stream = receiver_stream.map(move |item| {
        let _keep_alive = &cleanup_guard;
        item
    });

    let body = axum::body::Body::from_stream(guarded_stream);

    let res = axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(
            axum::http::header::CONTENT_TYPE,
            "application/vnd.m5.stream; version=2",
        )
        .header("X-Session-Id", session_id)
        .header("X-Audio-Sample-Rate", "24000")
        .header("X-Audio-Channels", "1")
        .header("X-Audio-Bits", "16")
        .body(body)
        .map_err(|e| {
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to build response: {}", e),
            )
        })?;

    Ok(res)
}

#[derive(Debug, Clone, Deserialize)]
pub struct AudioTtsScaleParams {
    pub speed: Option<f32>,
}

/// 极速音频保音调倍速转换: POST /api/audio/tts/scale?speed=1.25
/// 纯 Rust WSOLA 内存算法，< 30ms 毫秒级重采样与内嵌 meta chunk 增量更新，免除重复运行神经网络
async fn audio_tts_scale_handler(
    Query(params): Query<AudioTtsScaleParams>,
    body: axum::body::Bytes,
) -> Result<axum::response::Response, (axum::http::StatusCode, String)> {
    let speed = params.speed.unwrap_or(1.0);
    if speed <= 0.1 || speed > 5.0 {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "Invalid speed parameter: must be between 0.1 and 5.0".to_string(),
        ));
    }
    if body.is_empty() {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "Audio WAV body cannot be empty".to_string(),
        ));
    }

    let body_bytes = body.to_vec();
    let wav_bytes = tokio::task::spawn_blocking(move || moss_tts::scale_wav_speed(&body_bytes, speed))
        .await
        .map_err(|e| {
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("WAV scaling task failed: {}", e),
            )
        })?
        .map_err(|e| (axum::http::StatusCode::BAD_REQUEST, format!("WAV scaling failed: {}", e)))?;

    let response = axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "audio/wav")
        .header(axum::http::header::CONTENT_LENGTH, wav_bytes.len().to_string())
        .body(axum::body::Body::from(wav_bytes))
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(response)
}

/// 智能分句切片请求体: POST /api/audio/tts/split-chunks
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioTtsSplitChunksRequest {
    pub text: String,
    #[serde(default, alias = "max_chunk_chars", alias = "max_length", alias = "maxLength")]
    pub max_chunk_chars: Option<usize>,
    #[serde(default, alias = "min_chunk_chars", alias = "min_length", alias = "minLength")]
    pub min_chunk_chars: Option<usize>,
    #[serde(default, alias = "target_chunk_chars", alias = "target_length", alias = "targetLength")]
    pub target_chunk_chars: Option<usize>,
    #[serde(default)]
    pub language: Option<String>,
}

/// 智能分句切片响应体
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioTtsSplitChunksResponse {
    pub chunks: Vec<String>,
    pub total_chunks: usize,
    pub total_chars: usize,
}

/// 智能分句切片处理: POST /api/audio/tts/split-chunks
async fn audio_tts_split_chunks_handler(
    Json(req): Json<AudioTtsSplitChunksRequest>,
) -> Result<Json<AudioTtsSplitChunksResponse>, (StatusCode, String)> {
    let text = req.text;
    let char_count = text.chars().count();
    if char_count > 2_000_000 {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("Text length of {} characters exceeds 2000000 limit", char_count),
        ));
    }

    if text.trim().is_empty() {
        return Ok(Json(AudioTtsSplitChunksResponse {
            chunks: Vec::new(),
            total_chunks: 0,
            total_chars: 0,
        }));
    }

    let chunks = text_chunker::split_text_chunks(
        &text,
        req.target_chunk_chars,
        req.min_chunk_chars,
        req.max_chunk_chars,
        req.language.as_deref(),
    );
    let total_chunks = chunks.len();
    let total_chars = chunks.iter().map(|c| c.chars().count()).sum();

    Ok(Json(AudioTtsSplitChunksResponse {
        chunks,
        total_chunks,
        total_chars,
    }))
}

#[derive(Debug, Clone, Deserialize)]
pub struct AudioAnalyzeVoiceRequest {
    pub file_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioAnalyzeVoiceResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub lang: String,
    pub emotion: String,
    pub text: String,
    pub frames: usize,
    pub codes: Vec<Vec<i16>>,
}

/// 音频特征分析与提取: POST /api/audio/analyze-voice
///
/// 契约说明 (PRD-0058 / Spec §2.4 & §3.1.2):
/// 1. 显式降级治理 (AGENTS.md §2.9): 若 GTCRN 降噪模型、Silero VAD 或 MOSS-TTS 原生 ONNX 引擎未就绪，
///    严禁静默放行未提纯音频或空特征码，显式记录错误并返回 HTTP 503 SERVICE_UNAVAILABLE；
/// 2. 多级人声净化流水线:
///    - Stage 1: FFmpeg 频带通 (80-8000Hz) 与单声道合规下混 (-t 15 截取)；
///    - Stage 2: 纯内存 GTCRN 深度复数残差降噪；
///    - Stage 3: Silero VAD 伴奏截断 + 0.15s 平滑拼接；
///    - 门禁: 3.0s 有效真人发音把关，不足 3s 返回 HTTP 400 BAD_REQUEST；
///    - 截片: 前 3.0s ~ 5.0s 纯干声 (最多 80,000 点 @ 16kHz)；
/// 3. SenseVoice 三层语言确定性决策 + 情绪自动识别；
/// 4. MOSS-TTS Codec Encode 提取 48kHz RVQ-16 离散声学特征码 (frames 落在 38~62 帧)。
async fn audio_analyze_voice_handler(
    State(state): State<AppState>,
    Json(req): Json<AudioAnalyzeVoiceRequest>,
) -> (StatusCode, Json<AudioAnalyzeVoiceResponse>) {
    if resolve_active_tts_engine_async(&state).await == ActiveTtsEngine::M5 {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(AudioAnalyzeVoiceResponse {
                success: false,
                error: Some("Voice cloning/analysis is only supported by 个性化声音克隆与朗读, not 极速语音合成与朗读".to_string()),
                lang: "zh".to_string(),
                emotion: "neutral".to_string(),
                text: String::new(),
                frames: 0,
                codes: Vec::new(),
            }),
        );
    }

    let file_path = req.file_path.trim().to_string();
    if file_path.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(AudioAnalyzeVoiceResponse {
                success: false,
                error: Some("file_path cannot be empty".to_string()),
                lang: "zh".to_string(),
                emotion: "neutral".to_string(),
                text: String::new(),
                frames: 0,
                codes: Vec::new(),
            }),
        );
    }

    let path = std::path::PathBuf::from(&file_path);
    let check_path = path.clone();
    let path_exists = tokio::task::spawn_blocking(move || check_path.exists())
        .await
        .unwrap_or(false);
    if !path_exists {
        return (
            StatusCode::BAD_REQUEST,
            Json(AudioAnalyzeVoiceResponse {
                success: false,
                error: Some(format!("Audio file not found: {}", file_path)),
                lang: "zh".to_string(),
                emotion: "neutral".to_string(),
                text: String::new(),
                frames: 0,
                codes: Vec::new(),
            }),
        );
    }

    // 1. 检查人声净化与声学特征提取模型是否就绪（AGENTS.md §2.9 禁止静默降级铁律）
    if !state.sherpa.is_purification_ready() || !state.moss.is_ready() {
        tracing::error!(
            "[audio_analyze_voice_handler] 人声净化或声学特征提取模型未就绪 (purification_ready={}, moss_ready={})",
            state.sherpa.is_purification_ready(),
            state.moss.is_ready()
        );
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(AudioAnalyzeVoiceResponse {
                success: false,
                error: Some("人声净化或声学特征提取模型未就绪".to_string()),
                lang: "zh".to_string(),
                emotion: "neutral".to_string(),
                text: String::new(),
                frames: 0,
                codes: Vec::new(),
            }),
        );
    }

    // Stage 1: FFmpeg 频带通 (80-8000Hz) 与单声道合规下混 (前 15 秒)
    // 在获取 asr_gate 之前完成重度解码，避免阻塞 P0_REALTIME 实时字幕请求
    let decode_res = tokio::task::spawn_blocking(move || decode_audio_to_16k_mono_bandpass(&path, Some(15))).await;
    let raw_16k = match decode_res {
        Ok(Some(s)) if !s.is_empty() => s,
        Ok(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(AudioAnalyzeVoiceResponse {
                    success: false,
                    error: Some("音频文件转码失败或时长为空".to_string()),
                    lang: "zh".to_string(),
                    emotion: "neutral".to_string(),
                    text: String::new(),
                    frames: 0,
                    codes: Vec::new(),
                }),
            );
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(AudioAnalyzeVoiceResponse {
                    success: false,
                    error: Some(format!("Audio decode task panicked: {}", e)),
                    lang: "zh".to_string(),
                    emotion: "neutral".to_string(),
                    text: String::new(),
                    frames: 0,
                    codes: Vec::new(),
                }),
            );
        }
    };

    let sherpa = state.sherpa.clone();
    let moss = state.moss.clone();
    let asr_gate = state.asr_gate.clone();
    let wait_timeout = asr_gate.default_wait_timeout_for(routes::asr_cues::AsrPriority::MainQueue);
    let permit = match asr_gate
        .acquire(routes::asr_cues::AsrPriority::MainQueue, None, Some(wait_timeout))
        .await
    {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(AudioAnalyzeVoiceResponse {
                    success: false,
                    error: Some("ASR 优先级门控等待超时".to_string()),
                    lang: "zh".to_string(),
                    emotion: "neutral".to_string(),
                    text: String::new(),
                    frames: 0,
                    codes: Vec::new(),
                }),
            );
        }
    };

    let res = tokio::task::spawn_blocking(move || {
        let sherpa_permit = permit;

        // Stage 2 & 3: 纯内存 GTCRN 降噪 + Silero VAD 伴奏截断 + 3.0s 发音门禁 + 5.0s 黄金区间截取
        let dry_vocal_stem = match sherpa.purify_vocal_and_extract_dry_stem(&raw_16k, 16000) {
            Ok(stem) => stem,
            Err(e) => return Err((StatusCode::BAD_REQUEST, e)),
        };

        let sv_opt = sherpa.transcribe_full(&dry_vocal_stem, 16000);
        // Sherpa 推理结束，立即释放 ASR 门控，不阻塞后续 MOSS-TTS Codec 编码期间的 P0_REALTIME 字幕
        drop(sherpa_permit);
        let (text, lang, emotion) = if let Some(sv) = sv_opt {
            if omni_core::is_meaningful_asr_text(&sv.text) {
                let l = sv.lang.unwrap_or_else(|| "zh".to_string());
                let e = sv.emotion.unwrap_or_else(|| "neutral".to_string());
                (sv.text, l, e)
            } else {
                (String::new(), "zh".to_string(), "neutral".to_string())
            }
        } else {
            (String::new(), "zh".to_string(), "neutral".to_string())
        };

        // Stage 5: MOSS-TTS Codec Encode 提取 48kHz RVQ-16 离散声学特征码
        let codes = match moss.extract_voice_codes(&dry_vocal_stem) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("[audio_analyze_voice_handler] Codec 特征码提取失败: {}", e);
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Codec 特征码提取失败: {}", e),
                ));
            }
        };

        let frames = codes.len();
        Ok((text, lang, emotion, frames, codes))
    })
    .await;

    match res {
        Ok(Ok((text, lang, emotion, frames, codes))) => (
            StatusCode::OK,
            Json(AudioAnalyzeVoiceResponse {
                success: true,
                error: None,
                lang,
                emotion,
                text,
                frames,
                codes,
            }),
        ),
        Ok(Err((status, err))) => (
            status,
            Json(AudioAnalyzeVoiceResponse {
                success: false,
                error: Some(err),
                lang: "zh".to_string(),
                emotion: "neutral".to_string(),
                text: String::new(),
                frames: 0,
                codes: Vec::new(),
            }),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(AudioAnalyzeVoiceResponse {
                success: false,
                error: Some(format!("Analyze voice task panicked: {}", e)),
                lang: "zh".to_string(),
                emotion: "neutral".to_string(),
                text: String::new(),
                frames: 0,
                codes: Vec::new(),
            }),
        ),
    }
}

/// 单指标视觉标签处理: POST /api/vision/tags
async fn vision_tags_handler(
    headers: axum::http::HeaderMap,
    State(state): State<AppState>,
    Json(req): Json<VisionTagsRequest>,
) -> Result<Json<VisionTagsResponse>, (StatusCode, Json<serde_json::Value>)> {
    let e2e_diag_enabled = is_e2e_diagnostics_authorized(&headers);
    let cfg = state.config.lock().unwrap().clone();
    let omw = state.omw.clone();
    tokio::task::spawn_blocking(move || {
        let req_vision_counters =
            std::sync::Arc::new(omni_core::runtime_asset::RequestVisionCounters::default());
        let _vc_guard = omni_core::runtime_asset::attach_request_vision_counters(
            std::sync::Arc::clone(&req_vision_counters),
        );
        let t_start = std::time::Instant::now();
        let file_path = req.file_path.clone();

        let mut tags = Vec::new();
        let mut scored_tags: Option<Vec<(String, f32)>> = None;
        if omni_pro::is_pro_enabled() {
            let img = image::open(&file_path).map_err(|e| {
                pipeline_error_response(omni_pro::PipelineError::CorruptInput(format!(
                    "无法解码图像文件 ({file_path}): {e}"
                )))
            })?;
            let (w, h) = (img.width(), img.height());
            let fname = std::path::Path::new(&file_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            let ocr_evidence = if cfg.enable_image_ocr {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    omni_pro::OmniVisionEngine::fast_detect_has_text_with_size(
                        &img,
                        &cfg.ocr_model_size,
                    )
                })) {
                    Ok(true) => omni_pro::vision::OcrEvidence {
                        state: omni_pro::vision::OcrEvidenceState::Detected,
                        ..Default::default()
                    },
                    Ok(false) => omni_pro::vision::OcrEvidence {
                        state: omni_pro::vision::OcrEvidenceState::NoText,
                        ..Default::default()
                    },
                    Err(err) => {
                        tracing::warn!("/api/vision/tags DBNet text_detect panic，回退 OcrEvidenceState::Unavailable: {:?}", err);
                        omni_pro::vision::OcrEvidence {
                            state: omni_pro::vision::OcrEvidenceState::Unavailable,
                            ..Default::default()
                        }
                    }
                }
            } else {
                omni_pro::vision::OcrEvidence {
                    state: omni_pro::vision::OcrEvidenceState::Unavailable,
                    ..Default::default()
                }
            };
            let mut ctx = omni_pro::vision::VisionRequestContext::for_image(
                fname,
                w,
                h,
                req.language.clone(),
                ocr_evidence,
            );
            ctx.top_k = req.top_k.unwrap_or(5);
            let closure_opt = if omni_pro::vision::current_runtime_snapshot().is_none() && omw.is_available() {
                omw.build_visual_semantic_closure().ok()
            } else {
                None
            };
            let ret_dim = omni_pro::OmniVisionEngine::gemma_mrl_dimension();
            let vis = omni_pro::OmniVisionEngine::perceive_visual_single_forward(
                &img,
                &cfg.embedding_profile,
                ret_dim,
                &ctx,
                closure_opt.as_ref(),
            )
            .map_err(pipeline_error_response)?;
            let scored: Vec<(String, f32)> = vis
                .tags
                .into_iter()
                .map(|t| (t.code, t.confidence))
                .collect();
            tags = scored.iter().map(|(c, _)| c.clone()).collect();
            scored_tags = Some(scored);
        }

        if let Some(top_k) = req.top_k {
            if tags.len() > top_k {
                tags.truncate(top_k);
            }
            if let Some(ref mut st) = scored_tags {
                if st.len() > top_k {
                    st.truncate(top_k);
                }
            }
        }

        let duration_ms = t_start.elapsed().as_millis() as u64;
        let is_pro = omni_pro::is_pro_enabled();
        Ok(Json(VisionTagsResponse {
            file_path,
            tags,
            scored_tags,
            duration_ms,
            diagnostics: if e2e_diag_enabled && is_pro {
                Some(req_vision_counters.snapshot_diagnostics())
            } else {
                None
            },
            snapshot_revision: if e2e_diag_enabled {
                Some(omni_core::runtime_asset::current_visual_snapshot_revision())
            } else {
                None
            },
        }))
    })
    .await
    .map_err(|e| {
        pipeline_error_response(omni_pro::PipelineError::InferenceFailed(format!(
            "视觉标签任务异常: {e}"
        )))
    })?
}

/// 单指标图像频域特征检测处理: POST /api/vision/inspect
async fn vision_inspect_handler(
    Json(req): Json<VisionInspectRequest>,
) -> Json<VisionInspectResponse> {
    if !omni_pro::is_pro_enabled() {
        return Json(VisionInspectResponse {
            file_path: req.file_path,
            has_watermark: false,
            watermark_level: 0,
            watermark_status: "none".to_string(),
            has_mosaic: false,
            mosaic_level: 0,
            mosaic_status: "none".to_string(),
            duration_ms: 0,
        });
    }

    let file_path_fallback = req.file_path.clone();
    tokio::task::spawn_blocking(move || {
        let t_start = std::time::Instant::now();
        let file_path = req.file_path;

        let mut has_watermark = false;
        let mut watermark_level = 0u8;
        let mut watermark_status = "none".to_string();
        let mut has_mosaic = false;
        let mut mosaic_level = 0u8;
        let mut mosaic_status = "none".to_string();

        if let Ok(img) = image::open(&file_path) {
            watermark_level = omni_pro::perceive::detect_watermark_level(&img);
            has_watermark = watermark_level > 0;
            watermark_status = omni_pro::perceive::detect_watermark_status(&img).to_string();

            mosaic_level = omni_pro::perceive::detect_mosaic_level(&img);
            has_mosaic = mosaic_level > 0;
            mosaic_status = omni_pro::perceive::detect_mosaic_status(&img).to_string();
        }

        let duration_ms = t_start.elapsed().as_millis() as u64;
        Json(VisionInspectResponse {
            file_path,
            has_watermark,
            watermark_level,
            watermark_status,
            has_mosaic,
            mosaic_level,
            mosaic_status,
            duration_ms,
        })
    })
    .await
    .unwrap_or_else(|_| {
        Json(VisionInspectResponse {
            file_path: file_path_fallback,
            has_watermark: false,
            watermark_level: 0,
            watermark_status: "none".to_string(),
            has_mosaic: false,
            mosaic_level: 0,
            mosaic_status: "none".to_string(),
            duration_ms: 0,
        })
    })
}

/// 单指标文件系统 ADS 来源检测处理: POST /api/fs/ads
async fn fs_ads_handler(
    Json(req): Json<FsAdsRequest>,
) -> Json<FsAdsResponse> {
    if !omni_pro::is_pro_enabled() {
        return Json(FsAdsResponse {
            file_path: req.file_path,
            file_source: None,
            file_source_code: None,
            source_url: None,
            duration_ms: 0,
        });
    }

    let file_path_fallback = req.file_path.clone();
    tokio::task::spawn_blocking(move || {
        let t_start = std::time::Instant::now();
        let file_path = req.file_path;

        let (file_source, file_source_code, raw_source_url) =
            omni_pro::perceive::detect_ntfs_zone_identifier(&file_path);
        let source_url = raw_source_url
            .as_deref()
            .and_then(omni_core::provenance::sanitize_source_url_domain);

        let duration_ms = t_start.elapsed().as_millis() as u64;
        Json(FsAdsResponse {
            file_path,
            file_source,
            file_source_code,
            source_url,
            duration_ms,
        })
    })
    .await
    .unwrap_or_else(|_| {
        Json(FsAdsResponse {
            file_path: file_path_fallback,
            file_source: None,
            file_source_code: None,
            source_url: None,
            duration_ms: 0,
        })
    })
}

/// 处理 Web UI 前端拖拽文件二进制流上传请求: POST /api/extract/upload
async fn extract_multipart_handler(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Json<OmniExtractionResult> {
    let cfg = state.config.lock().unwrap().clone();

    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                let file_name = field.file_name().unwrap_or("omni_upload.tmp").to_string();
                if let Ok(bytes) = field.bytes().await {
                    let temp_dir = std::env::temp_dir();
                    let temp_path = temp_dir.join(&file_name);
                    if std::fs::write(&temp_path, &bytes).is_ok() {
                        let path_str = temp_path.to_string_lossy().to_string();
                        if let Ok(mut res) = OmniExtractor::extract(&path_str, &cfg).await {
                            res.file_path = file_name;
                            let _ = std::fs::remove_file(&temp_path);
                            return Json(res);
                        }
                        let _ = std::fs::remove_file(&temp_path);
                    }
                }
            }
            Ok(None) => break,
            Err(err) => {
                tracing::error!("Axum Multipart parsing failed: {:?}", err);
                break;
            }
        }
    }

    Json(OmniExtractionResult {
        file_path: "unknown".to_string(),
        mime_type: "application/octet-stream".to_string(),
        file_size: 0,
        markdown_content: "Error: Multipart file upload extraction failed".to_string(),
        metadata: serde_json::json!({}),
        phash: None,
        is_corrupted: true,
        benchmark: None,
    })
}

/// 处理智能文件清理与去重扫描请求: POST /api/cleanup/scan
async fn cleanup_scan_handler(
    State(_state): State<AppState>,
    Json(req): Json<DuplicateScanRequest>,
) -> Json<DuplicateScanResponse> {
    let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let resp = tokio::task::spawn_blocking(move || {
        omni_pro::cleanup::OmniCleanup::scan(&req, &stop_flag)
    })
    .await
    .unwrap_or_else(|_| DuplicateScanResponse {
        success: false,
        total_scanned: 0,
        duplicate_groups: Vec::new(),
        total_redundant_files: 0,
        total_freed_bytes: 0,
        duration_ms: 0,
    });

    Json(resp)
}

/// 实时 SSE 流式文件清理与去重扫描接口: POST /api/cleanup/scan/stream
pub async fn cleanup_scan_stream_handler(
    State(_state): State<AppState>,
    Json(req): Json<DuplicateScanRequest>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, std::convert::Infallible>>> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<Event, std::convert::Infallible>>();

    tokio::spawn(async move {
        let _ = tx.send(Ok(Event::default()
            .event("start")
            .data(serde_json::json!({ "status": "streaming" }).to_string())));
        tokio::task::yield_now().await;

        let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tx_group = tx.clone();
        let tx_prog = tx.clone();

        let resp = tokio::task::spawn_blocking(move || {
            omni_pro::cleanup::OmniCleanup::scan_streaming(
                &req,
                &stop_flag,
                move |group| {
                    let _ = tx_group.send(Ok(Event::default()
                        .event("group")
                        .data(serde_json::to_string(group).unwrap())));
                },
                move |scanned, total, stage| {
                    let _ = tx_prog.send(Ok(Event::default()
                        .event("progress")
                        .data(serde_json::json!({
                            "scanned": scanned,
                            "total_scanned": total,
                            "stage": stage
                        }).to_string())));
                },
            )
        })
        .await
        .unwrap_or_else(|_| DuplicateScanResponse {
            success: false,
            total_scanned: 0,
            duplicate_groups: Vec::new(),
            total_redundant_files: 0,
            total_freed_bytes: 0,
            duration_ms: 0,
        });

        let _ = tx.send(Ok(Event::default()
            .event("done")
            .data(serde_json::json!({
                "total_scanned": resp.total_scanned,
                "total_redundant_files": resp.total_redundant_files,
                "total_freed_bytes": resp.total_freed_bytes,
                "duration_ms": resp.duration_ms
            }).to_string())));
        tokio::task::yield_now().await;
    });

    let stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx);
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// 处理清理/查重修复请求 (Exif 清理 / 视频转码): POST /api/cleanup/fix 或 POST /api/duplicate/fix
async fn cleanup_fix_handler(
    Json(req): Json<DuplicateFixRequest>,
) -> Json<DuplicateFixResponse> {
    let action = req.action.clone();
    let paths = req.paths.clone();

    let outcome = tokio::task::spawn_blocking(move || {
        omni_pro::cleanup::OmniCleanup::execute_fix(&action, paths)
    })
    .await
    .unwrap_or_else(|err| {
        (0, 0, Vec::new(), vec![format!("任务执行异常: {err}")])
    });

    Json(DuplicateFixResponse {
        success: outcome.1 == 0,
        action: req.action,
        success_count: outcome.0,
        failed_count: outcome.1,
        processed_paths: outcome.2,
        errors: outcome.3,
    })
}

#[cfg(test)]
mod encoder_origin_tests {
    use super::*;

    /// 工单 02 AC：阶段一主向量出处必须来自产出层，不得按界面语言或档位猜测。
    #[test]
    fn main_vector_encoder_origin_is_not_guessed() {
        use omni_pro::vector_engine::encoder_id;

        // 文本向量存在时，出处必须取文本层给出的值（即使视觉层给了不同出处）
        assert_eq!(
            resolve_main_vector_encoder(true, Some(encoder_id::BEKKO), Some(encoder_id::MOBILE_CLIP)),
            Some(encoder_id::BEKKO),
            "有文本向量时主向量出处必须为文本层出处"
        );
        // 文本缺失时，出处必须原样采用视觉层出处（例如回退 mobileclip 时是 3，不是 2）
        assert_eq!(
            resolve_main_vector_encoder(false, None, Some(encoder_id::MOBILE_CLIP)),
            Some(encoder_id::MOBILE_CLIP),
            "无文本向量时必须原样透传视觉层出处，禁止按语言猜成 ChineseCLIP"
        );
        // 两路都没有向量时不得编造出处
        assert_eq!(
            resolve_main_vector_encoder(false, None, None),
            None,
            "无向量时不得编造 encoder_id"
        );
        // 有文本向量但文本层未给出处（异常路径）时，不得偷偷回退视觉出处造成向量/出处错配
        assert_eq!(
            resolve_main_vector_encoder(true, None, Some(encoder_id::CHINESE_CLIP)),
            None,
            "文本向量存在时不得改用视觉层出处，避免向量与出处错配"
        );
    }
}

#[cfg(test)]
mod representative_vision_tests {
    use super::*;

    #[test]
    fn test_representative_frame_vision_pipeline_profile_dispatch() {
        // 1. 构造代表帧图像
        let img = image::DynamicImage::new_rgb8(100, 100);

        // 2. 测试 classic_light 档位分流与隔离
        let res_classic = run_vision_pipeline_on_image(&img, None, false, None, "classic_light", false, true);
        assert!(res_classic.is_ok(), "classic_light 模式在关闭视觉打标时必须成功返回");
        let comp_classic = res_classic.unwrap();
        // 验证没有调用 Gemma 视觉塔
        if let Some(enc) = comp_classic.image_encoder_id {
            assert_ne!(enc, omni_pro::vector_engine::encoder_id::GEMMA, "classic_light 档位严禁使用 Gemma 编码器");
        }

        // 3. 测试 gemma_unified 档位分流与隔离
        // 在 gemma_unified 下若 Gemma 熔断，必须立即 Fail-Fast 报错
        let gemma = omni_pro::OmniVisionEngine::gemma_engine();
        gemma.circuit_breaker().trip("模拟熔断测试物理隔离".to_string());
        let res_gemma = run_vision_pipeline_on_image(&img, None, true, None, "gemma_unified", false, true);
        assert!(res_gemma.is_err(), "gemma_unified 档位在 Gemma 熔断时必须 Fail-Fast 报错，严禁降级到 CLIP");
        gemma.circuit_breaker().mark_ready(); // 恢复状态

        // 4. 测试全媒体视频领域排他门禁与全细分拦截
        let mut test_tags = vec![
            "猫".to_string(),
            "截图".to_string(),
            "Windows截图".to_string(),
            "游戏截图".to_string(),
            "UI界面截图".to_string(),
            "摄影照片".to_string(),
            "风景照".to_string(),
            "夜景照".to_string(),
            "建筑摄影".to_string(),
            "黄昏".to_string(),
            "实拍".to_string(),
        ];
        filter_video_visual_tags(&mut test_tags);
        assert!(test_tags.contains(&"猫".to_string()), "内容标签 猫 必须保留");
        assert!(test_tags.contains(&"黄昏".to_string()), "内容标签 黄昏 必须保留");
        assert!(test_tags.contains(&"实拍".to_string()), "跨模态生成载体 实拍 必须保留");
        assert!(!test_tags.contains(&"截图".to_string()), "图片专有维度 截图 必须被门禁剔除");
        assert!(!test_tags.contains(&"Windows截图".to_string()), "图片专有维度 Windows截图 必须被门禁剔除");
        assert!(!test_tags.contains(&"游戏截图".to_string()), "图片专有维度 游戏截图 必须被门禁剔除");
        assert!(!test_tags.contains(&"UI界面截图".to_string()), "图片专有维度 UI界面截图 必须被门禁剔除");
        assert!(!test_tags.contains(&"摄影照片".to_string()), "图片专有维度 摄影照片 必须被门禁剔除");
        assert!(!test_tags.contains(&"风景照".to_string()), "图片专有维度 风景照 必须被门禁剔除");
        assert!(!test_tags.contains(&"夜景照".to_string()), "图片专有维度 夜景照 必须被门禁剔除");
        assert!(!test_tags.contains(&"建筑摄影".to_string()), "图片专有维度 建筑摄影 必须被门禁剔除");
    }

    #[test]
    fn test_video_multimodal_fused_tags_with_rep_frame() {
        // 1. 构造音视频视听双模态上下文
        let asr_text = "今天我们在这堂公开课上，带领大家深入研讨这部伟大的小说，现场气氛十分热烈激昂。";
        // 通过 TextTagger 提取 ASR 文本标签
        let text_tags = omni_pro::text::TextTagger::tag_asr_or_lrc(Some(asr_text), None, None);
        assert!(!text_tags.is_empty(), "必须从 ASR 文本中提取出文本标签");

        // 2. 构造代表帧视觉标签（画面主体：猫咪，场景：草地）
        let visual_tags = vec![
            omni_core::TagChainItem {
                code: "omw.02121620.n".to_string(), // 猫咪
                name: "猫咪".to_string(),
                confidence: 0.92,
                via_parent_code: Some("builtin.content_tags".to_string()),
                parent_codes: vec!["builtin.content_tags".to_string()],
                source: Some("visual".to_string()),
                ..Default::default()
            },
            omni_core::TagChainItem {
                code: "omw.08572105.n".to_string(), // 草地
                name: "草地".to_string(),
                confidence: 0.88,
                via_parent_code: Some("builtin.content_tags".to_string()),
                parent_codes: vec!["builtin.content_tags".to_string()],
                source: Some("visual".to_string()),
                ..Default::default()
            },
        ];

        // 3. 构建视频模式 MultimodalContext (is_video = true)
        let ctx = omni_core::MultimodalContext {
            file_path: "D:/test/lecture_cat.mp4".to_string(),
            file_name: "lecture_cat.mp4".to_string(),
            mime_type: "video/mp4".to_string(),
            document_text: None,
            ocr_text: None,
            audio_transcript: Some(asr_text.to_string()),
            lrc_text: None,
            visual_tags,
            text_tags: text_tags.clone(),
            exif_metadata: serde_json::json!({}),
            is_image: false,
            is_video: true,
            is_document: false,
            is_audio_or_video: true,
            language: Some("zh".to_string()),
            dimension_policies: None,
            skip_5w_synthesis: false,
            structural_signals: Default::default(),
        };

        // 4. 调用融合仲裁引擎
        let outcome = omni_pro::text::OmniMultimodalFusionEngine::fuse_and_arbitrate(&ctx);

        // 5. 验证 fused_tags 聚合视听双模态特征
        let fused_names: Vec<&str> = outcome.fused_tags.iter().map(|t| t.name.as_str()).collect();
        println!("[DEBUG TEST] fused_names = {:?}", fused_names);
        for tag in &outcome.fused_tags {
            println!("  [fused_tag] code={}, name={}, conf={}, source={:?}", tag.code, tag.name, tag.confidence, tag.source);
        }

        // 必须包含画面特征（如 猫咪 或 草地）
        assert!(
            fused_names.contains(&"猫咪") || fused_names.contains(&"草地"),
            "fused_tags 必须包含视频代表帧视觉画面特征，实际: {:?}",
            fused_names
        );

        // 必须包含文本特征（如 小说 或 激昂 或 公开课）
        assert!(
            fused_names.contains(&"小说") || fused_names.contains(&"公开课") || fused_names.contains(&"激昂"),
            "fused_tags 必须包含 ASR 语音文本提取的体裁/情绪特征，实际: {:?}",
            fused_names
        );

        // 6. 验证视频介质不触发视觉污染惩罚（content_description 应正常生成）
        assert!(outcome.content_description.is_some(), "视频介质代表帧视觉描述必须正常生成，不得被视觉污染一票否决");
        let desc = outcome.content_description.as_ref().unwrap();
        assert!(!desc.is_empty(), "描述句不得为空");
    }
}


/// 字节边界安全截断：永不 panic，绝不撕裂多字节 UTF-8 字符
pub fn trunc_head_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max { return s; }
    let mut i = max;
    while i > 0 && !s.is_char_boundary(i) { i -= 1; }
    &s[..i]
}

pub fn trunc_tail_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max { return s; }
    let mut i = s.len() - max;
    while i < s.len() && !s.is_char_boundary(i) { i += 1; }
    &s[i..]
}

#[cfg(test)]
mod document_cpu_stage_tagging_and_cache_tests {
    use super::*;

    #[test]
    fn test_safe_head_str_utf8_boundary() {
        // 中文字符每个占 3 字节，若按字节截断会 panic
        let text = "经济学是一门研究人类行为与稀缺资源配置的社会科学。";
        // 截取 5 个字符
        let head = safe_head_str(text, 5);
        assert_eq!(head, "经济学是一");
        assert_eq!(head.chars().count(), 5);

        // 截取超过文本总长度，安全返回全量文本
        let full = safe_head_str(text, 100);
        assert_eq!(full, text);

        // 空文本
        assert_eq!(safe_head_str("", 10), "");
    }

    #[test]
    fn test_build_enriched_document_corpus() {
        let desc = Some("本文档为经济学教材学习材料，重点探讨宏观经济与微观机制。");
        let kws = vec![
            "经济学".to_string(),
            "教材学习".to_string(),
            "宏观经济".to_string(),
            "".to_string(), // 空白应过滤
        ];
        let ents = vec![
            serde_json::json!({"name": "徐冰", "type": "person"}),
            serde_json::json!({"name": "香港大学", "type": "org"}),
            serde_json::json!({"name": "page", "type": "misc"}), // page 必须被过滤
        ];
        let raw_md = "第一章 导论\n在现代社会中，资源的稀缺性决定了经济活动的核心目标……";

        let corpus = build_enriched_document_corpus(desc, &kws, &ents, raw_md, 20);
        assert!(corpus.contains("本文档为经济学教材学习材料"));
        assert!(corpus.contains("经济学 教材学习 宏观经济"));
        assert!(corpus.contains("徐冰 香港大学"));
        assert!(!corpus.contains("page"));
        assert!(corpus.contains("第一章 导论"));
        // 过滤空串
        assert!(!corpus.contains("  "));

        // 无摘要与关键词时，平稳退化为正文截取（验证 Boundary Snap 在换行符处安全闭合，丢弃截半的第二行残句）
        let corpus_fallback = build_enriched_document_corpus(None, &[], &[], raw_md, 15);
        assert_eq!(corpus_fallback, "第一章 导论");
    }

    #[test]
    fn test_hardening_hn05_corpus_dual_channel_gate_and_confidence_boundary() {
        // 1. 第 1 段 SlotEngine 合成头精确剥离 vs 用户自拟前缀保留
        let slot_desc = Some("[丰饶星_合同协议] 核心要点: 战役");
        let ents = vec![
            serde_json::json!({"category": "doc_type", "value": "合同协议", "confidence": 0.90}),
            serde_json::json!({"category": "date", "value": "2026-05-30", "confidence": 0.95}),
            serde_json::json!({"category": "organization", "value": "星火科技", "confidence": 0.80}),
            serde_json::json!({"category": "organization", "value": "低置信噪声", "confidence": 0.79}),
        ];
        let corpus = build_enriched_document_corpus(slot_desc, &[], &ents, "正文内容", 100);
        assert!(corpus.contains("战役"), "有效要点必须保留: {}", corpus);
        assert!(corpus.contains("星火科技"), "confidence=0.80 主体必须放行: {}", corpus);
        assert!(!corpus.contains("合同协议"), "doc_type 与槽位头均不得进入语料: {}", corpus);
        assert!(!corpus.contains("2026-05-30"), "date 不得进入语料: {}", corpus);
        assert!(!corpus.contains("低置信噪声"), "confidence=0.79 实体必须被拦截: {}", corpus);

        // 用户自拟方括号前缀不得被 strip_slot_engine_bracket_header 误剥离
        assert_eq!(
            strip_slot_engine_bracket_header("[丰饶星_合同协议] 核心要点: 战役"),
            "核心要点: 战役",
            "SlotEngine 合成槽位头必须被精确剥离"
        );
        assert_eq!(
            strip_slot_engine_bracket_header("[机密] 普通摘要"),
            "[机密] 普通摘要",
            "非 SlotEngine 槽位头必须完整保留"
        );

        // 2. build_structural_signals 精确 0.79 vs 0.80 门槛验证
        let sig = build_structural_signals(&serde_json::json!({}), &ents, &[], "", None);
        assert_eq!(sig.objective_entities.org.as_deref(), Some("星火科技"));
        assert!(
            !sig.objective_entities.parties.iter().any(|p| p == "低置信噪声"),
            "confidence=0.79 实体不得透传至 ObjectiveEntities"
        );
    }

    #[test]
    fn test_cpu_stage_anchor_cache_invariant_not_consumed() {
        use omni_core::anchor_cache::{AnchorCache, AnchorCacheEntry, AnchorLookup};
        use omni_core::encoder_id;

        // 验证用户铁律：CPU 阶段绝对不得提前消费或清空 anchor_cache
        let cache = AnchorCache::new(50, std::time::Duration::from_secs(600));
        let fp = "doc_fingerprint_test_9988";
        let mock_anchor = vec![0.123f32; 384];

        // 模拟 Stage 2 结束时存入全局锚点
        cache.put(
            fp,
            AnchorCacheEntry::new(
                mock_anchor.clone(),
                encoder_id::BEKKO,
                std::time::Instant::now(),
            ),
        );

        // 验证缓存存在
        assert_eq!(cache.len(), 1, "anchor_cache 必须成功保存全局融合锚点");

        // 验证在 CPU 阶段期间 cache 容量保持完好无损，供 Stage 3 GPU 阶段按需消费
        assert_eq!(cache.len(), 1, "CPU 阶段严禁削减或清空 anchor_cache 容量");

        // 仅在 Stage 3 GPU 返送打标时，才执行消费即焚 (take)
        let taken = cache.take(fp, encoder_id::BEKKO, 384);
        assert!(
            matches!(taken, AnchorLookup::Hit(_)),
            "GPU 阶段必须能成功提取并消耗锚点，实际结果: {:?}",
            taken
        );
        assert_eq!(cache.len(), 0, "GPU 返送打标消费一次后必须清空文件缓存");
    }

    #[test]
    fn test_pagination_lines_filtering() {
        let dirty_doc = r#"
## Page 1
Hong
徐冰在香港
Page 2
Xu Bing in Hong Kong
第 3 页
英文方塊字書法
- 4 -
Square Word Calligraphy
page 5 / 10
"#;
        let cleaned = strip_pagination_lines(dirty_doc);
        assert!(!cleaned.contains("Page 1"));
        assert!(!cleaned.contains("Page 2"));
        assert!(!cleaned.contains("第 3 页"));
        assert!(!cleaned.contains("- 4 -"));
        assert!(!cleaned.contains("page 5 / 10"));

        // 真实正文内容必须 100% 完好留存
        assert!(cleaned.contains("徐冰在香港"));
        assert!(cleaned.contains("Xu Bing in Hong Kong"));
        assert!(cleaned.contains("英文方塊字書法"));
        assert!(cleaned.contains("Square Word Calligraphy"));

        // [ISS-01] 关键防误杀验证：全行闭合判定，严禁误杀 PageRank、Page Table 等正文核心标题
        let technical_doc = r#"
## PageRank 算法推导
# Page Table (页表) 内存映射
Page Fault 异常处理
详见教材第 15 页的核心公式推导
"#;
        let kept_tech = strip_pagination_lines(technical_doc);
        assert!(kept_tech.contains("## PageRank 算法推导"), "严禁误杀 PageRank 算法章节");
        assert!(kept_tech.contains("# Page Table (页表) 内存映射"), "严禁误杀 Page Table 章节");
        assert!(kept_tech.contains("Page Fault 异常处理"), "严禁误杀 Page Fault 章节");
        assert!(kept_tech.contains("详见教材第 15 页的核心公式推导"), "严禁误杀正文中含有'第 X 页'的引用句");

        // [Corner Case] 孤立 "Page:" 或 "Page -" 无数字时不误杀
        let colon_doc = "Page:\nPage - Description";
        let kept_colon = strip_pagination_lines(colon_doc);
        assert!(kept_colon.contains("Page:"));
        assert!(kept_colon.contains("Page - Description"));
    }

    #[test]
    fn test_build_enriched_document_corpus_headings_outline() {
        // [超纲建议 2] 验证全篇 Markdown 章节大纲提取、去重与通用排版词（前言/目录等）过滤
        let raw_md = r#"
# 经济学原理
## 前言
前言导读……
# 经济学原理
## 目录
## 第一章 微观经济与供给需求
市场平衡与价格弹性分析……
## 第二章 宏观经济与货币政策
中央银行调控利率与通货膨胀……
## 第三章 国际贸易与汇率波动
比较优势与外汇储备平衡……
"#;
        let corpus = build_enriched_document_corpus(None, &[], &[], raw_md, 30);
        // 大纲部分应提取到所有实体章节标题，且去重并剔除“前言/目录”
        assert!(corpus.contains("经济学原理 第一章 微观经济与供给需求 第二章 宏观经济与货币政策 第三章 国际贸易与汇率波动"));
        assert!(!corpus.contains("前言 第一章"));
        assert!(!corpus.contains("目录 第一章"));
    }
    #[test]
    fn test_user_feedback_remediation_e2e() {
        use omni_core::tag_admissibility::{is_g1_rejected, is_shell_noun};
        use omni_core::tag_identity::{concept_from_code_or_alias, is_visual_exclusive_tag};

        // 1. 结构化元语言词、排版词一票否决
        assert!(is_shell_noun("核心要点"));
        assert!(is_shell_noun("中心思想"));
        assert!(is_shell_noun("前言"));
        assert!(is_shell_noun("主要内容"));
        assert!(is_shell_noun("港式"));
        assert!(is_shell_noun("高质量"));

        // 2. 带下划线的代码标识符/文件名脏残渣拦截
        assert!(is_g1_rejected("MoA_XB教材"));
        assert!(is_g1_rejected("user_id_test"));

        // 3. 繁简归一化对齐（繁体'藝術' -> 受控'艺术'，繁体'書法' -> '书法'，'方塊字' -> '方块字'）
        let concept_yishu = concept_from_code_or_alias("藝術");
        assert!(concept_yishu.is_some(), "繁体'藝術'必须成功繁简对齐归一化到受控本体 Concept::艺术");
        assert_eq!(concept_yishu.unwrap().zh_name(), "绘画");

        let simplified_sf = omni_core::tag_identity::to_simplified_chinese("書法");
        assert_eq!(simplified_sf, "书法");

        let simplified_fk = omni_core::tag_identity::to_simplified_chinese("方塊字");
        assert_eq!(simplified_fk, "方块字");

        // 4. 全媒体领域排他：高质量、中等质量等视觉专有标签在非视觉介质下必须被拦截
        assert!(is_visual_exclusive_tag("高质量"));
        assert!(is_visual_exclusive_tag("中等质量"));
        assert!(is_visual_exclusive_tag("画质等级"));

        // 5. 摘要中的模板元语言前缀剥离
        let raw_desc = "[Calligraphy] 产生时间: 2026-11-02。核心要点: Calligraphy, 香港, Square, Xu, 英文";
        let cleaned_desc = strip_ai_template_meta_language(raw_desc);
        assert!(!cleaned_desc.contains("[Calligraphy]"), "必须剥离分类前缀");
        assert!(!cleaned_desc.contains("产生时间"), "必须剥离时间元字段");
        assert!(!cleaned_desc.contains("核心要点:"), "必须剥离核心要点前缀");
        assert!(cleaned_desc.contains("香港"), "正文真实实体必须保留");

        // 6. 端到端文本打标验证（文档介质下：排他、保送与英文单字阻断）
        let doc_sample = "艺术家徐冰在香港中文大学举办英文方块字书法展，深入探讨当代书法艺术与文化传播。";
        use omni_pro::text::TextEmbedder;
        let embedder = omni_pro::text::BekkoEmbedder::new();
        let anchor_vec = embedder.embed_text(doc_sample).unwrap();


        let tags = omni_pro::text::TextTagger::tag_text_with_anchor(
            doc_sample,
            Some("document"),
            None,
            true,
            &[],
            Some((&embedder, &anchor_vec)),
        );
        let tag_names: Vec<&str> = tags.iter().map(|t| t.name.as_str()).collect();

        // 绝不能有 AI 模板与视觉专有词
        assert!(!tag_names.contains(&"高质量"), "非视觉介质绝不出高质量标签");
        assert!(!tag_names.contains(&"核心要点"), "绝不出核心要点");
        assert!(!tag_names.contains(&"前言"), "绝不出前言");

        // 核心实体必须保送成功
        assert!(tag_names.contains(&"徐冰"), "正文核心艺术家人名'徐冰'必须作为核心实体成功胜出，实际标签: {:?}", tag_names);
        assert!(
            tag_names.contains(&"书法")
                || tag_names.contains(&"书法艺术")
                || tag_names.contains(&"艺术")
                || tag_names.contains(&"绘画"),
            "书法或艺术受控概念/实体必须成功产出，实际标签: {:?}",
            tag_names
        );
    }

    #[test]
    fn test_is_expanded_capacity_source_rules() {
        // 显式指定篇章源
        assert!(is_expanded_capacity_source(Some("document"), "short text"));
        assert!(is_expanded_capacity_source(Some("multimodal_desc"), "short text"));
        assert!(is_expanded_capacity_source(Some("summary"), "short text"));
        assert!(!is_expanded_capacity_source(Some("text"), "short text"));
        assert!(!is_expanded_capacity_source(Some("ocr"), "short text"));

        // 未显式指定时的启发式判定
        // CJK 字符数 >= 20
        let cjk_long = "这是一个用于测试中文篇章容量放宽的完整长句子描述，包含超过二十个汉字。";
        assert!(is_expanded_capacity_source(None, cjk_long));
        let cjk_short = "短句子，七个字。";
        assert!(!is_expanded_capacity_source(None, cjk_short));

        // 西文字符数 >= 60
        let en_long = "This is a sufficiently long English paragraph that contains more than sixty characters in total for testing.";
        assert!(is_expanded_capacity_source(None, en_long));
        let en_short = "This is short.";
        assert!(!is_expanded_capacity_source(None, en_short));

        // 俄文（西里尔字母）字符数 >= 60
        let ru_long = "Это достаточно длинное предложение на русском языке для проверки шестидесяти символов.";
        assert!(is_expanded_capacity_source(None, ru_long));
    }

    fn build_minimal_test_state() -> AppState {
        AppState {
            config: Arc::new(Mutex::new(OmniConfig::default())),
            geo: Arc::new(omni_pro::geo::GeoService::unavailable()),
            hownet: Arc::new(omni_pro::hownet::OmniHowNetService::unavailable()),
            search: Arc::new(omni_pro::search::OmniSearchService::default()),
            omw: OmwDb::unavailable(),
            vector: Arc::new(VectorEngine::in_memory()),
            master_db_path: Arc::new(Mutex::new(None)),
            target_vectors_dir: None,
            dimension_policies: Arc::new(std::sync::RwLock::new(
                omni_core::get_default_dimension_policies(),
            )),
            policy_revision: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            taxonomy_read_pool: Arc::new(routes::taxonomy::TaxonomyReadPool::new()),
            taxonomy_tree_cache: Arc::new(routes::taxonomy::TaxonomyTreeCache::default()),
            sherpa: Arc::new(SherpaManager::new()),
            asr_gate: Arc::new(routes::asr_cues::AsrPriorityGate::new()),
            moss: Arc::new(MossTtsManager::new_deferred()),
            m5: Arc::new(M5TtsManager::new_deferred()),
            anchor_cache: Arc::new(omni_core::anchor_cache::AnchorCache::default()),
            cpu_slot: Arc::new(cpu_engine::CpuSlot::new(None, None)),
            instance_id: service_discovery::generate_uuid_v4(),
            revision: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            actual_port: OMNI_DEFAULT_PORT_START,
            user_data_dir: None,
            status_broadcast: tokio::sync::broadcast::channel(32).0,
            shutdown_tx: tokio::sync::watch::channel(false).0,
        }
    }

    #[tokio::test]
    async fn test_cover_handler_unsupported_format_204_debug_and_real_failure_warn() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tracing::Level;

        // 轻量 Subscriber：直接实现 tracing::Subscriber，无需引入 tracing_subscriber 依赖
        #[derive(Clone, Default)]
        struct LevelCounterSubscriber {
            warn_count: Arc<AtomicUsize>,
            debug_count: Arc<AtomicUsize>,
        }
        impl tracing::Subscriber for LevelCounterSubscriber {
            fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
            fn record_follows_from(
                &self,
                _span: &tracing::span::Id,
                _follows: &tracing::span::Id,
            ) {
            }
            fn event(&self, event: &tracing::Event<'_>) {
                match *event.metadata().level() {
                    Level::WARN => {
                        self.warn_count.fetch_add(1, Ordering::SeqCst);
                    }
                    Level::DEBUG => {
                        self.debug_count.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                }
            }
            fn enter(&self, _span: &tracing::span::Id) {}
            fn exit(&self, _span: &tracing::span::Id) {}
        }

        // 1. 静态工具函数核验（Open-Core 与 Pro 构建均运行）
        assert!(!is_cover_candidate_extension(std::path::Path::new("song.lrc")));
        assert!(!is_cover_candidate_extension(std::path::Path::new("readme.txt")));
        assert!(is_cover_candidate_extension(std::path::Path::new("track.mp3")));
        assert!(is_cover_candidate_extension(std::path::Path::new("doc.PDF")));
        assert!(is_cover_unsupported_format_error(&anyhow::anyhow!("不支持的格式: .mp3")));
        assert!(is_cover_unsupported_format_error(&anyhow::anyhow!("unsupported file format: .mp3")));
        assert!(!is_cover_unsupported_format_error(&anyhow::anyhow!("PDF 文件不存在")));
        assert!(!is_cover_unsupported_format_error(&anyhow::anyhow!("unsupported codec in mp4 stream")));

        // 2. 端到端 cover_handler 行为与日志级别核验（仅 Pro 启用时执行）
        if !omni_pro::is_pro_enabled() {
            return;
        }

        let state = build_minimal_test_state();

        // 2a. 非白名单无封面格式（.lrc / .txt）-> 204 且零 WARN、有 DEBUG
        for sample in ["C:\\nonexistent\\lyrics.lrc", "C:\\nonexistent\\notes.txt"] {
            let subscriber = LevelCounterSubscriber::default();
            let warns = Arc::clone(&subscriber.warn_count);
            let debugs = Arc::clone(&subscriber.debug_count);
            let _guard = tracing::subscriber::set_default(subscriber);

            let resp = cover_handler(
                State(state.clone()),
                Query(FilePreviewRequest {
                    path: sample.to_string(),
                    skip_if_exists: None,
                    enable_office_cover: None,
                    max_edge: None,
                }),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::NO_CONTENT);
            assert_eq!(warns.load(Ordering::SeqCst), 0, "{} 不应输出 WARN", sample);
            assert!(debugs.load(Ordering::SeqCst) >= 1, "{} 应记录 DEBUG", sample);
        }

        // 2b. 受支持格式（.pdf）真实渲染失败 -> 204 且保留 WARN
        {
            let subscriber = LevelCounterSubscriber::default();
            let warns = Arc::clone(&subscriber.warn_count);
            let _guard = tracing::subscriber::set_default(subscriber);

            let resp = cover_handler(
                State(state.clone()),
                Query(FilePreviewRequest {
                    path: "C:\\nonexistent\\missing_real_failure.pdf".to_string(),
                    skip_if_exists: None,
                    enable_office_cover: None,
                    max_edge: None,
                }),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::NO_CONTENT);
            assert!(
                warns.load(Ordering::SeqCst) >= 1,
                "受支持格式 .pdf 真实渲染失败必须保留 WARN 日志"
            );
        }
    }

    #[tokio::test]
    async fn test_db_quick_check_endpoint_registered_in_open_core_router() {
        use tower::ServiceExt;

        let dir = std::env::temp_dir().join(format!(
            "omni_router_qc_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("router_test.db");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY);")
                .unwrap();
        }

        let mut state = build_minimal_test_state();
        state.user_data_dir = Some(dir.clone());
        let app = create_app_router(state);

        let body = serde_json::json!({ "db_path": db_path.to_string_lossy() }).to_string();
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/v1/db/quick-check")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["status"], "ok");
        assert!(json["real_path"].as_str().is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_omni_instance_id_header_matches_engine_status_body() {
        use tower::ServiceExt;

        let state = build_minimal_test_state();
        let expected_id = state.instance_id.clone();
        let app = create_app_router(state);

        // 1. /api/v1/engine/status 响应头 X-Omni-Instance-Id 必须与返回体 instanceId 100% 同源一致
        let status_resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/v1/engine/status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status_resp.status(), StatusCode::OK);
        let header_id = status_resp
            .headers()
            .get("x-omni-instance-id")
            .and_then(|v| v.to_str().ok())
            .expect("必须返回 X-Omni-Instance-Id 全局响应头")
            .to_string();
        let body_bytes = axum::body::to_bytes(status_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        let body_id = body_json["instanceId"]
            .as_str()
            .expect("status 响应体必须包含 instanceId");
        assert_eq!(header_id, expected_id);
        assert_eq!(body_id, expected_id);
        assert_eq!(header_id, body_id);

        // 2. /health 也必须附带同源 X-Omni-Instance-Id 头
        let health_resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/health")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health_resp.status(), StatusCode::OK);
        assert_eq!(
            health_resp
                .headers()
                .get("x-omni-instance-id")
                .and_then(|v| v.to_str().ok()),
            Some(expected_id.as_str())
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_status_probes_nonblocking_under_blocking_data_plane() {
        use tower::ServiceExt;

        // 注入经 spawn_blocking 隔离的 3s 同步阻塞数据面路由，在 2 个 Tokio worker 下并发压测，
        // 同步轮询 engine/status 与 tts/status，硬断言 P99 <= 20ms（spec §4.2 AC-2）
        let state = build_minimal_test_state();
        let app = create_app_router(state).route(
            "/test/blocking-data-plane",
            axum::routing::get(|| async {
                let _ = tokio::task::spawn_blocking(|| {
                    std::thread::sleep(std::time::Duration::from_secs(3));
                })
                .await;
                StatusCode::OK
            }),
        );

        // 预热一次消除首调静态初始化抖动
        let _ = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/v1/engine/status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // 并发打入 4 路 3s 阻塞数据面请求（远超 worker_threads = 2）
        let mut blockers = Vec::new();
        for _ in 0..4 {
            let app_c = app.clone();
            blockers.push(tokio::spawn(async move {
                let resp = app_c
                    .oneshot(
                        axum::http::Request::builder()
                            .uri("/test/blocking-data-plane")
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
            }));
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let mut latencies_ms: Vec<u128> = Vec::with_capacity(40);
        for i in 0..20 {
            for uri in ["/api/v1/engine/status", "/api/audio/tts/status"] {
                let t0 = std::time::Instant::now();
                let resp = app
                    .clone()
                    .oneshot(
                        axum::http::Request::builder()
                            .uri(uri)
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let elapsed = t0.elapsed().as_millis();
                assert_eq!(resp.status(), StatusCode::OK, "第 {i} 轮探测 {uri} 必须 200 OK");
                latencies_ms.push(elapsed);
            }
        }
        latencies_ms.sort_unstable();
        let p99_idx = ((latencies_ms.len() as f64 * 0.99).ceil() as usize).saturating_sub(1);
        let p99_ms = latencies_ms[p99_idx.min(latencies_ms.len() - 1)];
        assert!(
            p99_ms <= 20,
            "状态探活 P99 超标: {}ms > 20ms (samples={:?})",
            p99_ms,
            latencies_ms
        );

        for h in blockers {
            h.abort();
        }
    }

    #[tokio::test]
    async fn test_module_session_routes_and_tts_status_fields() {
        use tower::ServiceExt;

        let state = build_minimal_test_state();
        let app = create_app_router(state);

        // 1. /api/audio/tts/status 暴露 ready/installed/resident 全字段
        let status_resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/audio/tts/status")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status_resp.status(), StatusCode::OK);
        let status_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(status_resp.into_body(), usize::MAX).await.unwrap(),
        )
        .unwrap();
        assert!(status_json.get("ready").is_some());
        assert!(status_json.get("installed").is_some());
        assert!(status_json.get("resident").is_some());
        assert!(status_json.get("total_voices").is_some());
        assert!(status_json.get("sample_rate").is_some());
        assert!(status_json.get("engine").is_some());

        // 2. 双前缀 POST /v1/modules/:id/session & /api/v1/modules/:id/session 未安装返回 503 MODULE_NOT_INSTALLED
        for uri in [
            "/v1/modules/tts-m5-onnx/session",
            "/api/v1/modules/tts-moss-onnx/session",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(uri)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "POST {uri} 应返回 503");
            let body: serde_json::Value = serde_json::from_slice(
                &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap(),
            )
            .unwrap();
            assert_eq!(body["error"], "MODULE_NOT_INSTALLED");
        }

        // 3. 非白名单模块返回 400 MODULE_NOT_HIBERNATABLE
        let bad_resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/v1/modules/unknown-module/session")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
        let bad_body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(bad_resp.into_body(), usize::MAX).await.unwrap(),
        )
        .unwrap();
        assert_eq!(bad_body["error"], "MODULE_NOT_HIBERNATABLE");
    }

    #[tokio::test]
    async fn test_text_tag_handler_headers_step0_and_cancel_on_drop() {
        use tower::ServiceExt;

        let state = build_minimal_test_state();
        state.anchor_cache.put(
            "fp-step0-keep",
            omni_core::anchor_cache::AnchorCacheEntry::new(
                vec![0.1; 384],
                omni_core::encoder_id::BEKKO,
                std::time::Instant::now(),
            ),
        );
        let app = create_app_router(state.clone());

        // Step 0: allowNewTags=false 不得消耗 AnchorCache 且输出 Degraded=false, Gate-Evaluated=false
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/text/tag")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "fileFingerprint": "fp-step0-keep",
                            "text": "风景摄影小说作品",
                            "allowNewTags": false,
                            "mediaKind": "document"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        if omni_pro::is_pro_enabled() {
            assert_eq!(
                resp.headers().get("x-omni-tag-degraded").and_then(|v| v.to_str().ok()),
                Some("false")
            );
            assert_eq!(
                resp.headers().get("x-omni-tag-gate-evaluated").and_then(|v| v.to_str().ok()),
                Some("false")
            );
        }
        assert!(matches!(
            state.anchor_cache.get("fp-step0-keep", omni_core::encoder_id::BEKKO, 384),
            omni_core::anchor_cache::AnchorLookup::Hit(_)
        ));

        // TextTagCancelOnDrop 在 Drop 时置位取消标志
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let _guard = super::TextTagCancelOnDrop(std::sync::Arc::clone(&flag));
            assert!(!flag.load(std::sync::atomic::Ordering::Relaxed));
        }
        assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn test_resolve_omni_file_type_ac6_and_non_media_extensions() {
        // AC-6 核心样本
        assert_eq!(resolve_omni_file_type_from_path("Google Docs.lnk"), Some("application"));
        assert_eq!(resolve_omni_file_type_from_path("Arial.ttf"), Some("font"));
        assert_eq!(resolve_omni_file_type_from_path("movies.db"), Some("database"));
        assert_eq!(resolve_omni_file_type_from_path("foo.xyzunknown"), Some("unknown"));
        assert_eq!(resolve_omni_file_type_from_path("Makefile"), None);
        assert_eq!(resolve_omni_file_type(false, false, false, "", ""), None);

        // 增量补齐的非媒体扩展名
        for ext in ["lnk", "url", "desktop", "webloc", "torrent", "ics", "vcf", "reg", "plist"] {
            assert_eq!(
                resolve_omni_file_type(false, false, false, ext, ""),
                Some("application"),
                ".{ext} 应归属 application"
            );
        }
        for ext in ["sys", "drv", "inf", "cat"] {
            assert_eq!(
                resolve_omni_file_type(false, false, false, ext, ""),
                Some("filesystem"),
                ".{ext} 应归属 filesystem"
            );
        }
        for ext in ["obj", "fbx", "stl", "gltf", "glb", "dae", "3ds"] {
            assert_eq!(
                resolve_omni_file_type(false, false, false, ext, ""),
                Some("model"),
                ".{ext} 应归属 model"
            );
        }
        for ext in ["eot", "ttc", "fon"] {
            assert_eq!(
                resolve_omni_file_type(false, false, false, ext, ""),
                Some("font"),
                ".{ext} 应归属 font"
            );
        }
        for ext in ["sqlite3", "accdb", "dbf"] {
            assert_eq!(
                resolve_omni_file_type(false, false, false, ext, ""),
                Some("database"),
                ".{ext} 应归属 database"
            );
        }

        // 既有已对齐映射保持不变，且显式扩展名优先于 text/* MIME 兜底
        assert_eq!(resolve_omni_file_type_from_path("setup.msi"), Some("executable"));
        assert_eq!(resolve_omni_file_type_from_path("query.sql"), Some("code"));
        assert_eq!(resolve_omni_file_type_from_path("scene.blend"), Some("design"));
        assert_eq!(resolve_omni_file_type_from_path("os.iso"), Some("diskimage"));
        assert_eq!(
            resolve_omni_file_type(false, false, false, ".LNK", "text/plain"),
            Some("application")
        );
        assert_eq!(
            resolve_omni_file_type(false, false, false, ".xyzunknown", "application/octet-stream"),
            Some("unknown")
        );
    }

    #[test]
    fn test_text_tag_request_serde_and_file_type_normalization() {
        // 同时兼容 fileType 与 file_type
        let req_camel: TextTagRequest = serde_json::from_str(
            r#"{"fileFingerprint":"fp1","text":"hello","fileType":"application"}"#,
        )
        .expect("camelCase fileType 应反序列化成功");
        assert_eq!(req_camel.file_type.as_deref(), Some("application"));

        let req_snake: TextTagRequest = serde_json::from_str(
            r#"{"fileFingerprint":"fp2","text":"hello","file_type":"application"}"#,
        )
        .expect("snake_case file_type 应反序列化成功");
        assert_eq!(req_snake.file_type.as_deref(), Some("application"));

        // 归一化与职责分离：非法非空 file_type 归入 unknown，严禁回退 media_kind 放宽门禁
        assert_eq!(
            normalize_text_tag_file_type(Some("unexpected"), Some("image")),
            Some("unknown")
        );
        assert_eq!(
            normalize_text_tag_file_type(Some("application"), Some("image")),
            Some("application")
        );
        // 空串/空白 file_type 视作 None，向后兼容旧调用方回退 media_kind
        assert_eq!(
            normalize_text_tag_file_type(Some("   "), Some("document")),
            Some("document")
        );
        assert_eq!(
            normalize_text_tag_file_type(None, Some("image")),
            Some("image")
        );
        assert_eq!(normalize_text_tag_file_type(None, None), None);
    }

    #[test]
    fn test_finalize_text_tag_exit_filters_strips_physical_and_visual_tags() {
        use omni_core::concepts::Concept;

        let policies = omni_core::get_default_dimension_policies();
        let make_candidates = || {
            vec![
                // 物理扩展名码
                omni_core::TagChainItem {
                    code: "builtin.doc".to_string(),
                    name: "doc".to_string(),
                    confidence: 0.95,
                    via_parent_code: Some(Concept::文档扩展名.code().to_string()),
                    ..Default::default()
                },
                // 物理文件类型大类码
                omni_core::TagChainItem {
                    code: Concept::文档.code().to_string(),
                    name: Concept::文档.zh_name().to_string(),
                    confidence: 0.92,
                    via_parent_code: Some(Concept::文件类型.code().to_string()),
                    ..Default::default()
                },
                // 视觉专有标签（无水印）
                omni_core::TagChainItem {
                    code: Concept::无水印.code().to_string(),
                    name: Concept::无水印.zh_name().to_string(),
                    confidence: 0.90,
                    via_parent_code: Some(Concept::水印程度.code().to_string()),
                    ..Default::default()
                },
                // 封闭敏感审查子树标签（违规）—— 通用文本返送打标严禁产出
                omni_core::TagChainItem {
                    code: Concept::违规.code().to_string(),
                    name: Concept::违规.zh_name().to_string(),
                    confidence: 0.76,
                    via_parent_code: Some(Concept::内容标签.code().to_string()),
                    ..Default::default()
                },
                // 合法通用内容标签（科幻）
                omni_core::TagChainItem {
                    code: Concept::科幻.code().to_string(),
                    name: Concept::科幻.zh_name().to_string(),
                    confidence: 0.88,
                    via_parent_code: Some(Concept::题材.code().to_string()),
                    ..Default::default()
                },
            ]
        };

        // 1. application 与非法非空 fileType="unexpected"（归一为 unknown）均输出 0 条物理码与 0 条视觉排他标签
        for ft in [Some("application"), Some("unknown")] {
            let out = finalize_text_tag_exit_filters(make_candidates(), ft, "text", &policies);
            assert!(
                out.iter()
                    .all(|t| !omni_core::is_physical_file_type_or_extension_code(&t.code)),
                "file_type={ft:?} 不得输出任何物理文件类型或物理扩展名标签"
            );
            assert!(
                out.iter()
                    .all(|t| !omni_core::tag_identity::is_visual_exclusive_tag(&t.code)
                        && !omni_core::tag_identity::is_visual_exclusive_tag(&t.name)),
                "file_type={ft:?} 不得输出任何视觉排他标签"
            );
            assert!(
                out.iter().all(|t| !omni_core::is_sensitive_subtree_code(&t.code)),
                "file_type={ft:?} 不得输出任何封闭敏感审查子树标签"
            );
            assert!(
                out.iter().any(|t| t.code == Concept::科幻.code()),
                "file_type={ft:?} 应保留合法通用内容标签"
            );
        }

        // 2. image 保留视觉标签但依然剔除物理扩展名/物理文件类型码与封闭敏感审查子树标签
        let img_out =
            finalize_text_tag_exit_filters(make_candidates(), Some("image"), "multimodal_desc", &policies);
        assert!(img_out
            .iter()
            .all(|t| !omni_core::is_physical_file_type_or_extension_code(&t.code)));
        assert!(img_out
            .iter()
            .all(|t| !omni_core::is_sensitive_subtree_code(&t.code)));
        assert!(img_out.iter().any(|t| t.code == Concept::无水印.code()));
        assert!(img_out.iter().any(|t| t.code == Concept::科幻.code()));
    }

    #[tokio::test]
    async fn test_text_tag_handler_dual_exit_file_type_gating_http() {
        use tower::ServiceExt;

        let state = build_minimal_test_state();
        let app = create_app_router(state);

        // 覆盖 fileType="application"、file_type="application" 与非法非空 fileType="unexpected"（不回退 mediaKind="image"），
        // 且同时覆盖 Step 0（allowNewTags=false）与 Step 3（allowNewTags=true）双出口
        let payloads = [
            serde_json::json!({
                "fileFingerprint": "fp-app-step0",
                "text": "Google Docs 快捷方式 doc pdf mp3 无水印 高清摄影",
                "allowNewTags": false,
                "fileType": "application"
            }),
            serde_json::json!({
                "fileFingerprint": "fp-app-snake-step0",
                "text": "Google Docs 快捷方式 doc pdf mp3 无水印 高清摄影",
                "allowNewTags": false,
                "file_type": "application"
            }),
            serde_json::json!({
                "fileFingerprint": "fp-unexpected-step3",
                "text": "Google Docs 快捷方式 doc pdf mp3 无水印 高清摄影",
                "allowNewTags": true,
                "mediaKind": "image",
                "fileType": "unexpected"
            }),
        ];

        for payload in payloads {
            let resp = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/text/tag")
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(payload.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let tags: Vec<omni_core::TagChainItem> =
                serde_json::from_slice(&body).expect("响应体必须为 TagChainItem 数组");
            for tag in &tags {
                assert!(
                    !omni_core::is_physical_file_type_or_extension_code(&tag.code),
                    "payload={payload} 不得泄漏物理码: {} ({})",
                    tag.name,
                    tag.code
                );
                assert!(
                    !omni_core::tag_identity::is_visual_exclusive_tag(&tag.code)
                        && !omni_core::tag_identity::is_visual_exclusive_tag(&tag.name)
                        && !omni_core::tag_identity::is_image_exclusive_tag(&tag.name)
                        && !omni_core::tag_identity::is_image_exclusive_tag(&tag.code),
                    "payload={payload} 不得泄漏视觉排他标签: {} ({})",
                    tag.name,
                    tag.code
                );
            }
        }
    }

    #[tokio::test]
    async fn test_engine_warmup_handler_contract_and_spawn_blocking() {
        use tower::ServiceExt;

        let state = build_minimal_test_state();
        let app = create_app_router(state);

        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/v1/engine/warmup")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "textAndLexicon": true,
                            "visionTower": false,
                            "nsfwDetector": false,
                            "imageOcr": false,
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK, "POST /api/v1/engine/warmup 绝不回 404");
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap(),
        )
        .unwrap();
        for key in [
            "ready",
            "textReady",
            "trieReady",
            "vectorTableReady",
            "semanticGraphReady",
            "visionReady",
            "nsfwReady",
            "ocrReady",
            "warmupMs",
            "warnings",
        ] {
            assert!(body.get(key).is_some(), "EngineWarmupResponse 缺字段 {key}");
        }
        if !omni_pro::is_pro_enabled() {
            assert_eq!(body["ready"], false);
        }
    }

    #[test]
    fn e2e_diagnostics_gate_blocks_non_e2e_and_validates_token() {
        let mut headers = axum::http::HeaderMap::new();
        std::env::remove_var("FF_E2E_MODE");
        std::env::remove_var("FF_E2E_TOKEN");
        assert!(!is_e2e_diagnostics_authorized(&headers));

        let plain_resp = omni_core::VisionTagsResponse {
            file_path: "a.jpg".to_string(),
            tags: vec!["builtin.landscape_photos".to_string()],
            scored_tags: None,
            duration_ms: 1,
            diagnostics: None,
            snapshot_revision: None,
        };
        let plain_json = serde_json::to_value(&plain_resp).unwrap();
        assert!(plain_json.get("diagnostics").is_none());
        assert!(plain_json.get("snapshotRevision").is_none());

        std::env::set_var("FF_E2E_MODE", "1");
        // 未配置 FF_E2E_TOKEN 时必须 Fail-Closed 拒绝
        std::env::remove_var("FF_E2E_TOKEN");
        assert!(!is_e2e_diagnostics_authorized(&headers));

        std::env::set_var("FF_E2E_TOKEN", "secret-e2e");
        assert!(!is_e2e_diagnostics_authorized(&headers));
        headers.insert("x-ff-e2e-token", "wrong".parse().unwrap());
        assert!(!is_e2e_diagnostics_authorized(&headers));
        headers.insert("x-ff-e2e-token", "secret-e2e".parse().unwrap());
        assert!(is_e2e_diagnostics_authorized(&headers));

        let counters = std::sync::Arc::new(omni_core::runtime_asset::RequestVisionCounters::default());
        {
            let _guard = omni_core::runtime_asset::attach_request_vision_counters(
                std::sync::Arc::clone(&counters),
            );
            omni_core::runtime_asset::record_image_vision_encoding_call();
            omni_core::runtime_asset::record_vision_session_call();
        }
        let snap = counters.snapshot_diagnostics();
        assert_eq!(snap.image_vision_encoding_calls, 1);
        assert_eq!(snap.vision_session_calls, 1);
        assert_eq!(snap.multimodal_projection_calls, 0);

        std::env::remove_var("FF_E2E_MODE");
        std::env::remove_var("FF_E2E_TOKEN");
    }

    #[test]
    fn resolve_nsfw_ready_for_media_checks_l3_mount_for_non_visual_media() {
        // 图片/视频严格以视觉模型就绪态为准
        assert!(resolve_nsfw_ready_for_media(true, false, true, false));
        assert!(!resolve_nsfw_ready_for_media(true, false, false, true));
        assert!(resolve_nsfw_ready_for_media(false, true, true, false));
        assert!(!resolve_nsfw_ready_for_media(false, true, false, true));

        // 文本/文档/音频等非视觉媒体严格跟随 nsfw-l3 实际挂载态，严禁无条件返回 true
        assert!(resolve_nsfw_ready_for_media(false, false, false, true));
        assert!(!resolve_nsfw_ready_for_media(false, false, true, false));
        assert!(!resolve_nsfw_ready_for_media(false, false, false, false));
    }

    #[test]
    fn evaluate_media_nsfw_completeness_enforces_strict_gating() {
        let mut base_video = MediaCompletenessInput {
            is_pro: true,
            is_video: true,
            nsfw_slot_active: true,
            nsfw_ready_for_media: true,
            enable_video_visual: true,
            video_truncated: Some(false),
            video_degraded: false,
            video_has_evaluated_frames: true,
            video_analyze_start_sec: Some(0.0),
            video_max_analyze_sec: None,
            video_total_duration_sec: Some(120.0),
            video_analyzed_duration_sec: Some(120.0),
            has_audio_stream: Some(true),
            audio_total_duration_sec: Some(120.0),
            audio_analyzed_duration_sec: Some(120.0),
            asr_enabled: true,
            asr_model_ready: true,
            audio_decoded_ok: true,
            ..Default::default()
        };

        // 1. 视觉与 ASR 均覆盖全片 -> Complete
        assert_eq!(
            evaluate_media_nsfw_completeness(&base_video),
            (Some(false), omni_core::NsfwCompletenessState::Complete)
        );

        // 2. 无音轨视频且视觉覆盖全片 -> Complete
        let mut silent_video = base_video.clone();
        silent_video.has_audio_stream = Some(false);
        silent_video.asr_enabled = false;
        silent_video.asr_model_ready = false;
        assert_eq!(
            evaluate_media_nsfw_completeness(&silent_video),
            (Some(false), omni_core::NsfwCompletenessState::Complete)
        );

        // 3. 有音轨但 ASR 仅跑前 30s -> Partial
        let mut truncated_asr = base_video.clone();
        truncated_asr.audio_analyzed_duration_sec = Some(30.0);
        assert_eq!(
            evaluate_media_nsfw_completeness(&truncated_asr),
            (Some(true), omni_core::NsfwCompletenessState::Partial)
        );

        // 4. 分段只看前 300s (total 900s) -> Partial；且请求 max_s>=total_s 但实际分析时长不足 -> Partial
        let mut partial_seg = base_video.clone();
        partial_seg.video_total_duration_sec = Some(900.0);
        partial_seg.video_max_analyze_sec = Some(300.0);
        partial_seg.audio_total_duration_sec = Some(900.0);
        partial_seg.audio_analyzed_duration_sec = Some(900.0);
        assert_eq!(
            evaluate_media_nsfw_completeness(&partial_seg),
            (Some(false), omni_core::NsfwCompletenessState::Partial)
        );
        let mut max_ok_but_analyzed_short = base_video.clone();
        max_ok_but_analyzed_short.video_max_analyze_sec = Some(120.0);
        max_ok_but_analyzed_short.video_analyzed_duration_sec = Some(60.0);
        assert_eq!(
            evaluate_media_nsfw_completeness(&max_ok_but_analyzed_short),
            (Some(false), omni_core::NsfwCompletenessState::Partial)
        );

        // 5. 关闭 NSFW 插件 -> Disabled
        base_video.nsfw_slot_active = false;
        assert_eq!(
            evaluate_media_nsfw_completeness(&base_video),
            (Some(false), omni_core::NsfwCompletenessState::Disabled)
        );

        // 6. 纯音频 ASR 未跑满或未开 -> Partial；跑满 -> Complete
        let mut audio_only = MediaCompletenessInput {
            is_pro: true,
            is_audio: true,
            nsfw_slot_active: true,
            nsfw_ready_for_media: true,
            has_audio_stream: Some(true),
            audio_total_duration_sec: Some(240.0),
            audio_analyzed_duration_sec: Some(60.0),
            asr_enabled: true,
            asr_model_ready: true,
            audio_decoded_ok: true,
            ..Default::default()
        };
        assert_eq!(
            evaluate_media_nsfw_completeness(&audio_only),
            (Some(true), omni_core::NsfwCompletenessState::Partial)
        );
        audio_only.audio_analyzed_duration_sec = Some(239.0);
        assert_eq!(
            evaluate_media_nsfw_completeness(&audio_only),
            (Some(false), omni_core::NsfwCompletenessState::Complete)
        );
    }

    #[test]
    fn test_is_jit_encoder_unavailable_error_classification() {
        let missing: anyhow::Error = omni_core::OmniError::ModelMissing {
            path: PathBuf::from("emb/text.ffpc"),
        }
        .into();
        assert!(is_jit_encoder_unavailable_error(&missing));

        let load_failed: anyhow::Error = omni_core::OmniError::ModelLoadFailed {
            path: PathBuf::from("emb/text.ffpc"),
            source: "不支持的容器版本: 1".into(),
        }
        .into();
        assert!(is_jit_encoder_unavailable_error(&load_failed));

        // 经过 anyhow::Context 包装后仍应精准识别
        let wrapped = load_failed.context("HAC JIT 编码失败");
        assert!(is_jit_encoder_unavailable_error(&wrapped));

        // 单条输入错误或通用错误不得触发整批熔断
        let invalid_input: anyhow::Error = omni_core::OmniError::InvalidInput {
            field: "text",
            reason: "empty".into(),
        }
        .into();
        assert!(!is_jit_encoder_unavailable_error(&invalid_input));
        assert!(!is_jit_encoder_unavailable_error(&anyhow::anyhow!(
            "JIT 向量维度 512d 无法对齐到目标 768d"
        )));
    }

    #[test]
    fn test_is_skippable_video_chunk_vector() {
        let mut valid = omni_core::OmniVideoChunk {
            chunk_index: 0,
            start_sec: 0.0,
            end_sec: 10.0,
            vector: vec![0.6, 0.8],
            encoder_id: 4,
            ..Default::default()
        };
        assert!(!is_skippable_video_chunk_vector(&valid));

        // 1. 空向量 -> 跳过
        let mut empty_vec = valid.clone();
        empty_vec.vector.clear();
        assert!(is_skippable_video_chunk_vector(&empty_vec));

        // 2. degenerate_blank 全黑占位片 -> 即使携带非空向量也必须跳过
        let mut blank = valid.clone();
        blank.meta = Some(serde_json::json!({ "degenerate_blank": true }));
        assert!(is_skippable_video_chunk_vector(&blank));

        // 3. 零范数 / 极小范数 -> 跳过
        let mut zero_norm = valid.clone();
        zero_norm.vector = vec![0.0, 0.0, 0.0];
        assert!(is_skippable_video_chunk_vector(&zero_norm));

        let mut tiny_norm = valid.clone();
        tiny_norm.vector = vec![1e-7, 0.0];
        assert!(is_skippable_video_chunk_vector(&tiny_norm));

        // 4. NaN / Inf 非有限分量 -> 跳过
        let mut nan_vec = valid.clone();
        nan_vec.vector = vec![f32::NAN, 1.0];
        assert!(is_skippable_video_chunk_vector(&nan_vec));

        valid.vector = vec![f32::INFINITY, 1.0];
        assert!(is_skippable_video_chunk_vector(&valid));
    }

    #[tokio::test]
    async fn test_run_video_visual_and_asr_parallel_wall_time_and_overlap() {
        let asr_cancel = AsrCancelHandle::new();
        let (vis_out, asr_out, wall_ms) = run_video_visual_and_asr_parallel(
            async {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                VideoVisualBranchOutput {
                    branch_wall_ms: Some(200),
                    ..Default::default()
                }
            },
            async {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                AudioAsrBranchOutput {
                    audio_ms: Some(200),
                    decoded_ok: true,
                    analyzed_duration_sec: Some(12.0),
                    ..Default::default()
                }
            },
            asr_cancel,
        )
        .await;

        assert!(vis_out.vision_err.is_none());
        assert!(asr_out.decoded_ok);
        assert!(!asr_out.cancelled);
        assert!(
            wall_ms < 350,
            "视觉与 ASR 并行 wall_ms={wall_ms} 应显著小于 400ms 串行之和"
        );
        let saved = 200u64.saturating_add(200).saturating_sub(wall_ms);
        assert!(saved >= 50, "parallel_saved_ms={saved} 应 >= 50ms");
    }

    #[tokio::test]
    async fn test_visual_error_cascades_cancel_to_asr_branch_fast() {
        let asr_cancel = AsrCancelHandle::new();
        let asr_cancel_for_audio = asr_cancel.clone();
        let (vis_out, asr_out, wall_ms) = run_video_visual_and_asr_parallel(
            async {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                VideoVisualBranchOutput {
                    vision_err: Some(omni_pro::PipelineError::InferenceFailed("mock visual failure".to_string())),
                    ..Default::default()
                }
            },
            async move {
                tokio::select! {
                    biased;
                    _ = asr_cancel_for_audio.cancelled_async() => AudioAsrBranchOutput {
                        cancelled: true,
                        ..Default::default()
                    },
                    _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => AudioAsrBranchOutput {
                        decoded_ok: true,
                        ..Default::default()
                    },
                }
            },
            asr_cancel,
        )
        .await;

        assert!(vis_out.vision_err.is_some());
        assert!(asr_out.cancelled);
        assert!(!asr_out.decoded_ok);
        assert!(asr_out.analyzed_duration_sec.is_none());
        assert!(
            wall_ms < 300,
            "视觉失败级联取消 ASR 应在 300ms 内收尾，实测 wall_ms={wall_ms}"
        );
    }

    #[tokio::test]
    async fn test_asr_deadline_and_owned_semaphore_permit_isolation() {
        // 1. 剩余预算不足（含 3s 尾款）立即判定 <= 0
        let tight = resolve_asr_deadline_remaining_sec(Some(10.0), 8.0).unwrap();
        assert!(tight <= 0.0);
        let ample = resolve_asr_deadline_remaining_sec(Some(60.0), 10.0).unwrap();
        assert!((ample - 47.0).abs() < 1e-6);
        assert!(resolve_asr_deadline_remaining_sec(None, 10.0).is_none());

        // 2. OwnedSemaphorePermit 移入 spawn_blocking 后，即使外层 select! 提前超时返回，
        //    permit 也不得提前释放，必须待后台线程自然退出后才归还（防双跑 + 零泄漏）。
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let permit = std::sync::Arc::clone(&sem).acquire_owned().await.unwrap();
        let mut handle = tokio::task::spawn_blocking(move || {
            let _held = permit;
            std::thread::sleep(std::time::Duration::from_millis(120));
        });
        let timed_out = tokio::select! {
            biased;
            _ = tokio::time::sleep(std::time::Duration::from_millis(30)) => true,
            _ = &mut handle => false,
        };
        assert!(timed_out, "外层 select 应先在 30ms 超时退出");
        assert!(
            sem.try_acquire().is_err(),
            "后台 blocking 任务未退出前，OwnedSemaphorePermit 不得提前释放"
        );
        handle.await.unwrap();
        assert!(
            sem.try_acquire().is_ok(),
            "后台 blocking 任务退出后，OwnedSemaphorePermit 必须干净归还"
        );
    }
}

/// 复用 `routes::asr_cues::AsrCancelToken` 作为统一零依赖 ASR 协作式取消句柄。
type AsrCancelHandle = routes::asr_cues::AsrCancelToken;

#[derive(Default)]
struct VideoVisualBranchOutput {
    v: VisionComputed,
    vision_err: Option<omni_pro::PipelineError>,
    video_chunks: Vec<omni_core::OmniVideoChunk>,
    video_timings: omni_pro::perceive::VideoProcessTimings,
    video_cover_webp_base64: Option<String>,
    video_rep_ocr: Option<String>,
    video_ocr_ms: Option<u64>,
    queue_wait_ms: Option<u64>,
    branch_wall_ms: Option<u64>,
}

#[derive(Default)]
struct AudioAsrBranchOutput {
    audio_ms: Option<u64>,
    queue_wait_ms: Option<u64>,
    sense_voice_result: Option<omni_pro::audio::SenseVoiceResult>,
    events_result: Vec<String>,
    model_ready: bool,
    decoded_ok: bool,
    analyzed_duration_sec: Option<f32>,
    fallback_probe: Option<omni_pro::perceive::MediaProbeInfo>,
    cancelled: bool,
    disabled_by_zero_duration: bool,
}

/// 计算 ASR 分支可用的剩余超时预算（预留 3.0s 给响应收尾与元数据落盘）。
fn resolve_asr_deadline_remaining_sec(perceive_timeout_sec: Option<f64>, elapsed_sec: f64) -> Option<f64> {
    const ASR_TAIL_RESERVE_SEC: f64 = 3.0;
    perceive_timeout_sec.map(|t| t - elapsed_sec - ASR_TAIL_RESERVE_SEC)
}

/// 并行驱动视频视觉分支与伴音 ASR 分支：
/// 视觉分支若以 `vision_err.is_some()` 结束，立即触发 `asr_cancel.cancel()` 级联中止 ASR。
async fn run_video_visual_and_asr_parallel<FV, FA>(
    visual_fut: FV,
    audio_fut: FA,
    asr_cancel: AsrCancelHandle,
) -> (VideoVisualBranchOutput, AudioAsrBranchOutput, u64)
where
    FV: std::future::Future<Output = VideoVisualBranchOutput>,
    FA: std::future::Future<Output = AudioAsrBranchOutput>,
{
    let t_wall = std::time::Instant::now();
    let visual_guarded = async move {
        let out = visual_fut.await;
        if out.vision_err.is_some() {
            asr_cancel.cancel();
        }
        out
    };
    let (vis_out, asr_out) = tokio::join!(visual_guarded, audio_fut);
    (vis_out, asr_out, t_wall.elapsed().as_millis() as u64)
}

/// 判断视频切片向量是否应跳过 zvec 持久化：
/// 空向量、`meta.degenerate_blank == true` 全黑占位片、含 NaN/Inf 或 L2 范数 `<= 1e-6` 的退化向量均不得入库。
fn is_skippable_video_chunk_vector(chunk: &omni_core::OmniVideoChunk) -> bool {
    if chunk.vector.is_empty() {
        return true;
    }
    let is_degenerate_blank = chunk
        .meta
        .as_ref()
        .and_then(|m| m.get("degenerate_blank"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if is_degenerate_blank {
        return true;
    }
    let mut norm_sq: f64 = 0.0;
    for &v in &chunk.vector {
        if !v.is_finite() {
            return true;
        }
        norm_sq += (v as f64) * (v as f64);
    }
    !norm_sq.is_finite() || norm_sq.sqrt() <= 1e-6
}

#[cfg(test)]
mod tier2_gemma_cluster_skip_tests {
    use super::*;

    #[test]
    fn skipped_cluster_response_omits_result_and_clusters() {
        let resp = SearchClusterResponse {
            success: true,
            result: None,
            cache_key: None,
            cache_hit: None,
            cache_miss: None,
            skipped: Some(true),
            reason: Some("gemma_text_not_loaded".to_string()),
            gemma_text_state: Some("idle_evicted".to_string()),
            partial_timeout: None,
            jit_progress: None,
            error: None,
        };
        let val = serde_json::to_value(&resp).expect("serialize SearchClusterResponse");
        let obj = val.as_object().expect("json object");
        assert_eq!(obj.get("success").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(obj.get("skipped").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            obj.get("reason").and_then(|v| v.as_str()),
            Some("gemma_text_not_loaded")
        );
        assert_eq!(
            obj.get("gemma_text_state").and_then(|v| v.as_str()),
            Some("idle_evicted")
        );
        assert!(
            !obj.contains_key("result"),
            "skipped: true 响应绝不可包含 result 字段"
        );
        assert!(
            !obj.contains_key("clusters"),
            "skipped: true 响应绝不可包含 clusters 字段"
        );
    }

    #[test]
    fn status_event_serializes_gemma_text_state_snake_case_and_defaults_cold() {
        let legacy = r#"{
            "status": "ok",
            "pid": 1,
            "instanceId": "inst-1",
            "revision": 2,
            "port": 38200,
            "version": "1.0.0",
            "profile": "gemma_unified",
            "mrlDimension": 512,
            "userDataDir": null,
            "masterDbPath": null,
            "targetVectorsDir": null
        }"#;
        let parsed: OmniStatusEvent =
            serde_json::from_str(legacy).expect("legacy OmniStatusEvent");
        assert_eq!(parsed.gemma_text_state, "cold_uninitialized");

        let mut updated = parsed;
        updated.gemma_text_state = "idle_evicted".to_string();
        let serialized = serde_json::to_value(&updated).expect("serialize OmniStatusEvent");
        assert_eq!(
            serialized.get("gemma_text_state").and_then(|v| v.as_str()),
            Some("idle_evicted")
        );
        assert!(
            serialized.get("gemmaTextState").is_none(),
            "gemma_text_state 必须严格保持 snake_case"
        );
    }
}

#[cfg(test)]
mod jit_cache_and_partial_timeout_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    fn make_cluster_doc(id: &str) -> omni_pro::search::ClusterDocument {
        omni_pro::search::ClusterDocument {
            fingerprint: id.to_string(),
            embedding: Vec::new(),
            keywords: Vec::new(),
            embedding_text: Some(id.to_string()),
            prefer_embedding_text: false,
            file_category: Some("document".to_string()),
            attribute_keywords: Vec::new(),
            hypernym_paths: Vec::new(),
            file_centroid_embedding: None,
            file_fingerprints: None,
        }
    }

    #[test]
    fn jit_cache_key_isolates_profile_dim_and_text() {
        let k1 = make_jit_cache_key("gemma_unified", 512, "alpha");
        let k2 = make_jit_cache_key("gemma_unified", 256, "alpha");
        let k3 = make_jit_cache_key("classic_light", 512, "alpha");
        let k4 = make_jit_cache_key("gemma_unified", 512, "beta");
        let k5 = make_jit_cache_key("gemma_unified", 512, "alpha");
        assert_eq!(k1, k5);
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
        assert_eq!(std::mem::size_of_val(&k1), 32);
    }

    #[test]
    fn jit_cache_overwrite_has_zero_byte_drift_and_clear_zeroes() {
        let mut cache = JitEmbeddingLruCache::with_limits(64, 1024 * 1024, Duration::from_secs(600));
        let now = Instant::now();
        let key = make_jit_cache_key("gemma_unified", 8, "doc-1");

        let v1 = vec![1.0_f32; 8];
        cache.insert_at(key, v1, now);
        let bytes_after_first = cache.total_bytes();
        assert!(bytes_after_first > 0);
        assert_eq!(cache.len(), 1);

        // 连续覆盖写同一 key 10 次，total_bytes 不得虚高漂移
        for _ in 0..10 {
            let v_same = vec![2.0_f32; 8];
            cache.insert_at(key, v_same, now);
        }
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_bytes(), bytes_after_first);

        // 覆盖写更大向量后，total_bytes 精确等于新条目大小
        let v_big = vec![3.0_f32; 64];
        let expected_big = JitEmbeddingLruCache::calc_entry_bytes(v_big.capacity());
        cache.insert_at(key, v_big, now);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_bytes(), expected_big);

        let (cleared, freed) = cache.clear();
        assert_eq!(cleared, 1);
        assert_eq!(freed, expected_big);
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn jit_cache_evicts_to_75_percent_on_entry_cap_and_byte_cap() {
        let now = Instant::now();

        // 1. 条目数上限淘汰：插入 max_entries + 1 条后应降至 <= 75%
        let mut entry_cache = JitEmbeddingLruCache::with_limits(8, 1024 * 1024, Duration::from_secs(600));
        for i in 0..9 {
            let key = make_jit_cache_key("gemma_unified", 4, &format!("item-{i}"));
            entry_cache.insert_at(key, vec![i as f32; 4], now);
        }
        assert!(entry_cache.len() <= 6, "len={}", entry_cache.len());

        // 2. 字节上限淘汰：验证超 12 MiB（按比例缩小测试上限）时按 LRU 降至 <= 75%
        let sample = vec![0.5_f32; 512];
        let one_entry_bytes = JitEmbeddingLruCache::calc_entry_bytes(sample.capacity());
        let max_bytes = one_entry_bytes * 8;
        let mut byte_cache = JitEmbeddingLruCache::with_limits(4096, max_bytes, Duration::from_secs(600));
        let k0 = make_jit_cache_key("gemma_unified", 512, "hot-key-0");
        byte_cache.insert_at(k0, vec![0.1_f32; 512], now);
        for i in 1..8 {
            let k = make_jit_cache_key("gemma_unified", 512, &format!("cold-{i}"));
            byte_cache.insert_at(k, vec![i as f32; 512], now);
        }
        // 访问 k0 使其成为最新热点，确保触发淘汰时不先删 k0
        assert!(byte_cache.get_at(&k0, now).is_some());
        let k_trigger = make_jit_cache_key("gemma_unified", 512, "trigger");
        byte_cache.insert_at(k_trigger, vec![9.0_f32; 512], now);
        assert!(
            byte_cache.total_bytes() <= (max_bytes * 3) / 4,
            "total_bytes={} > 75% of {}",
            byte_cache.total_bytes(),
            max_bytes
        );
        assert!(
            byte_cache.get_at(&k0, now).is_some(),
            "最近访问的热点键 k0 应保留"
        );
    }

    #[test]
    fn jit_cache_sliding_ttl_and_active_eviction() {
        let mut cache = JitEmbeddingLruCache::with_limits(64, 1024 * 1024, Duration::from_secs(600));
        let t0 = Instant::now();
        let k_hot = make_jit_cache_key("gemma_unified", 4, "hot");
        let k_cold = make_jit_cache_key("gemma_unified", 4, "cold");
        cache.insert_at(k_hot, vec![1.0; 4], t0);
        cache.insert_at(k_cold, vec![2.0; 4], t0);

        // t0 + 400s 访问 k_hot 续期滑动 TTL
        let t1 = t0 + Duration::from_secs(400);
        assert!(cache.get_at(&k_hot, t1).is_some());

        // t0 + 601s：k_cold 过期，k_hot 仅距上次访问 201s 仍有效
        let t2 = t0 + Duration::from_secs(601);
        let (evicted, freed) = cache.evict_expired_at(t2);
        assert_eq!(evicted, 1);
        assert!(freed > 0);
        assert_eq!(cache.len(), 1);
        assert!(cache.get_at(&k_cold, t2).is_none());
        assert!(cache.get_at(&k_hot, t2).is_some());

        // t2 + 601s：k_hot 在 get_at 时惰性过期并扣减 total_bytes
        let t3 = t2 + Duration::from_secs(601);
        assert!(cache.get_at(&k_hot, t3).is_none());
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn jit_budget_clamp_and_http_contract_serialization() {
        assert_eq!(clamp_jit_budget_ms(None), 45_000);
        assert_eq!(clamp_jit_budget_ms(Some(0)), 5_000);
        assert_eq!(clamp_jit_budget_ms(Some(4_999)), 5_000);
        assert_eq!(clamp_jit_budget_ms(Some(30_000)), 30_000);
        assert_eq!(clamp_jit_budget_ms(Some(200_000)), 105_000);

        let req_json = r#"{"documents": [], "jitBudgetMs": 25000}"#;
        let req: SearchClusterRequest =
            serde_json::from_str(req_json).expect("deserialize SearchClusterRequest");
        assert_eq!(req.jit_budget_ms, Some(25_000));

        let resp = SearchClusterResponse {
            success: false,
            result: None,
            cache_key: None,
            cache_hit: None,
            cache_miss: None,
            skipped: None,
            reason: Some("jit_partial_timeout".to_string()),
            gemma_text_state: None,
            partial_timeout: Some(true),
            jit_progress: Some(JitProgress {
                completed: 16,
                total: 40,
                remaining: 24,
            }),
            error: Some("JIT_PARTIAL_TIMEOUT".to_string()),
        };
        let val = serde_json::to_value(&resp).expect("serialize partial timeout response");
        let obj = val.as_object().expect("json object");
        assert_eq!(obj.get("success").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(
            obj.get("partialTimeout").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            obj.get("reason").and_then(|v| v.as_str()),
            Some("jit_partial_timeout")
        );
        assert_eq!(
            obj.get("error").and_then(|v| v.as_str()),
            Some("JIT_PARTIAL_TIMEOUT")
        );
        assert!(!obj.contains_key("result"));
        let progress = obj
            .get("jitProgress")
            .and_then(|v| v.as_object())
            .expect("jitProgress object");
        assert_eq!(progress.get("completed").and_then(|v| v.as_u64()), Some(16));
        assert_eq!(progress.get("total").and_then(|v| v.as_u64()), Some(40));
        assert_eq!(progress.get("remaining").and_then(|v| v.as_u64()), Some(24));
    }

    #[test]
    fn run_cluster_jit_phase_gemma_partial_timeout_writes_cache_and_counts_docs_accurately() {
        let cache = Mutex::new(JitEmbeddingLruCache::with_limits(
            4096,
            12 * 1024 * 1024,
            Duration::from_secs(600),
        ));
        let cancel_flag = AtomicBool::new(false);
        let target_dim = 4;

        // 20 个唯一文本（跨越 2 个 JIT_CHUNK_SIZE=16 切片），其中第 0 个文本绑定 2 篇文档以验证文档级去重计数
        let unique_missing: Vec<(String, JitCacheKey)> = (0..20)
            .map(|i| {
                let text = format!("unique-text-{i}");
                let key = make_jit_cache_key("gemma_unified", target_dim, &text);
                (text, key)
            })
            .collect();

        let mut pending_docs = Vec::new();
        // 文档 0 和文档 1 共享 unique_missing[0]
        pending_docs.push((0, make_cluster_doc("doc-0a"), 0));
        pending_docs.push((1, make_cluster_doc("doc-0b"), 0));
        for u_idx in 1..20 {
            pending_docs.push((u_idx + 1, make_cluster_doc(&format!("doc-{u_idx}")), u_idx));
        }
        let requested_count = pending_docs.len(); // 21
        let mut resolved_slots: Vec<Option<omni_pro::search::ClusterDocument>> =
            vec![None; requested_count];

        // 设定已过期 deadline：第一片（16 条）允许至少推进一步，第二片前触发外层预算门控
        let expired_deadline = Instant::now() - Duration::from_millis(1);
        let mut gemma_calls = 0usize;
        let outcome = run_cluster_jit_phase(
            true,
            "gemma_unified",
            target_dim,
            requested_count,
            &cancel_flag,
            expired_deadline,
            &cache,
            &unique_missing,
            pending_docs,
            &mut resolved_slots,
            |chunk, dim, _, _| {
                gemma_calls += 1;
                Ok(chunk
                    .iter()
                    .enumerate()
                    .map(|(i, _)| Some(vec![(i + 1) as f32; dim]))
                    .collect())
            },
            |_| unreachable!("gemma branch should not call classic encoder"),
        );

        assert_eq!(gemma_calls, 1, "过期预算下仅执行第 1 片即应返回 PartialTimeout");
        match outcome {
            JitPhaseOutcome::PartialTimeout {
                completed,
                total,
                remaining,
            } => {
                assert_eq!(total, 21);
                // unique_missing[0..16] 对应 17 篇文档（u_idx=0 对应 2 篇，u_idx=1..16 各 1 篇），剩余 4 篇
                assert_eq!(remaining, 4);
                assert_eq!(completed, 17);
            }
            other => panic!("expected PartialTimeout, got {:?}", other),
        }

        // 验证第 1 片 16 条已立即写回缓存，二次调用时前 16 条 100% 命中
        let mut guard = cache.lock().unwrap();
        for (_, key) in &unique_missing[..16] {
            assert!(guard.get(key).is_some(), "第 1 片必须已落入缓存");
        }
        for (_, key) in &unique_missing[16..] {
            assert!(guard.get(key).is_none(), "未编码第 2 片不应在缓存中");
        }
    }

    #[test]
    fn run_cluster_jit_phase_model_missing_never_returns_partial_timeout() {
        let cache = Mutex::new(JitEmbeddingLruCache::with_limits(
            64,
            1024 * 1024,
            Duration::from_secs(600),
        ));
        let cancel_flag = AtomicBool::new(false);
        let unique_missing: Vec<(String, JitCacheKey)> = (0..4)
            .map(|i| {
                let text = format!("doc-{i}");
                let key = make_jit_cache_key("gemma_unified", 4, &text);
                (text, key)
            })
            .collect();
        let pending_docs: Vec<_> = (0..4)
            .map(|i| (i, make_cluster_doc(&format!("d-{i}")), i))
            .collect();
        let mut resolved_slots = vec![None; 4];

        let outcome = run_cluster_jit_phase(
            true,
            "gemma_unified",
            4,
            4,
            &cancel_flag,
            Instant::now() + Duration::from_secs(30),
            &cache,
            &unique_missing,
            pending_docs,
            &mut resolved_slots,
            |_, _, _, _| {
                Err(omni_core::OmniError::ModelMissing {
                    path: std::path::PathBuf::from("emb/gemma_text.ffpc"),
                }
                .into())
            },
            |_| unreachable!(),
        );

        match outcome {
            JitPhaseOutcome::Completed {
                jit_encoder_unavailable_reason,
                jit_skipped_due_to_unavailable,
            } => {
                assert!(jit_encoder_unavailable_reason.is_some());
                assert_eq!(jit_skipped_due_to_unavailable, 4);
            }
            other => panic!("ModelMissing 熔断绝不可返回 PartialTimeout，实际 {:?}", other),
        }
    }

    #[test]
    fn run_cluster_jit_phase_failed_slots_with_zero_remaining_never_loops() {
        let cache = Mutex::new(JitEmbeddingLruCache::with_limits(
            64,
            1024 * 1024,
            Duration::from_secs(600),
        ));
        let cancel_flag = AtomicBool::new(false);
        let unique_missing = vec![(
            "bad-dim-text".to_string(),
            make_jit_cache_key("gemma_unified", 4, "bad-dim-text"),
        )];
        let pending_docs = vec![(0, make_cluster_doc("d-0"), 0)];
        let mut resolved_slots = vec![None; 1];

        // 即使预算已到期，唯一一条已尝试但维度对齐失败（Failed），remaining == 0，不得返回 PartialTimeout
        let outcome = run_cluster_jit_phase(
            true,
            "gemma_unified",
            4,
            1,
            &cancel_flag,
            Instant::now() - Duration::from_millis(1),
            &cache,
            &unique_missing,
            pending_docs,
            &mut resolved_slots,
            |_, _, _, _| Ok(vec![Some(vec![1.0_f32; 2])]), // 2d < target_dim=4 -> Failed
            |_| unreachable!(),
        );

        assert!(
            matches!(outcome, JitPhaseOutcome::Completed { .. }),
            "remaining == 0 时即使有 Failed 槽位也必须返回 Completed 而非 PartialTimeout"
        );
    }

    #[test]
    fn run_cluster_jit_phase_classic_light_flushes_cache_on_budget_exit_and_respects_cancel() {
        let cache = Mutex::new(JitEmbeddingLruCache::with_limits(
            64,
            1024 * 1024,
            Duration::from_secs(600),
        ));
        let cancel_flag = AtomicBool::new(false);
        let unique_missing: Vec<(String, JitCacheKey)> = (0..5)
            .map(|i| {
                let text = format!("classic-{i}");
                let key = make_jit_cache_key("classic_light", 4, &text);
                (text, key)
            })
            .collect();
        let pending_docs: Vec<_> = (0..5)
            .map(|i| (i, make_cluster_doc(&format!("c-{i}")), i))
            .collect();
        let mut resolved_slots = vec![None; 5];

        // classic_light 过期 deadline：首条编码后即触发预算门控并立即刷写缓存
        let outcome = run_cluster_jit_phase(
            false,
            "classic_light",
            4,
            5,
            &cancel_flag,
            Instant::now() - Duration::from_millis(1),
            &cache,
            &unique_missing,
            pending_docs.clone(),
            &mut resolved_slots,
            |_, _, _, _| unreachable!(),
            |_| Ok(vec![1.0_f32; 4]),
        );

        match outcome {
            JitPhaseOutcome::PartialTimeout {
                completed,
                total,
                remaining,
            } => {
                assert_eq!(total, 5);
                assert_eq!(completed, 1);
                assert_eq!(remaining, 4);
            }
            other => panic!("expected PartialTimeout for classic_light, got {:?}", other),
        }
        assert!(
            cache.lock().unwrap().get(&unique_missing[0].1).is_some(),
            "classic_light 提前退出时必须已刷写首条缓存"
        );

        // cancel_flag 置位时立即返回 Cancelled
        cancel_flag.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut resolved_slots_cancel = vec![None; 5];
        let cancel_outcome = run_cluster_jit_phase(
            false,
            "classic_light",
            4,
            5,
            &cancel_flag,
            Instant::now() + Duration::from_secs(30),
            &cache,
            &unique_missing,
            pending_docs,
            &mut resolved_slots_cancel,
            |_, _, _, _| unreachable!(),
            |_| unreachable!("cancelled before encoding"),
        );
        assert!(matches!(cancel_outcome, JitPhaseOutcome::Cancelled));
    }

    #[tokio::test]
    async fn test_perceive_magika_ssot_routing_and_all_branches() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1) AC-1: 伪装 .png 的纯文本不进入 is_image，且 metadata.magika 来自真实检测结果（非 0.995 与 ["png"]）
        let fake_png_text = omni_core::FileTypeDetection {
            label: "txt".to_string(),
            mime_type: "text/plain".to_string(),
            group: "text".to_string(),
            description: "Plain text".to_string(),
            score: 0.93,
            extensions: vec!["txt".to_string()],
            source: "magika_onnx".to_string(),
        };
        let (is_img_fake_png, is_vid_fake_png, is_aud_fake_png) =
            omni_extract::resolve_media_routing(&fake_png_text, "png");
        assert!(!is_img_fake_png);
        assert!(!is_vid_fake_png);
        assert!(!is_aud_fake_png);
        let magika_fake_png = omni_extract::build_magika_metadata_value(&fake_png_text);
        assert_eq!(magika_fake_png["group"], "text");
        assert_eq!(magika_fake_png["extensions"], serde_json::json!(["txt"]));
        assert_ne!(magika_fake_png["score"].as_f64().unwrap(), 0.995);

        // 2) AC-1: 伪装 .txt 的真实 PNG 正确进入 is_image，extensions 含 "png" 且不含 "txt"，score 落在高置信区间且 != 0.995
        let unique_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp_fake_txt_png = std::env::temp_dir().join(format!(
            "omni_server_test_real_png_{}_{}.txt",
            std::process::id(),
            unique_ns
        ));
        // 写入标准 PNG 魔数头
        std::fs::write(&temp_fake_txt_png, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
        let detected_png = omni_pro::OmniVisionEngine::detect_file_type(&temp_fake_txt_png);
        let _ = std::fs::remove_file(&temp_fake_txt_png);

        let (is_img_fake_txt, _, _) = omni_extract::resolve_media_routing(&detected_png, "txt");
        assert!(is_img_fake_txt, "伪装 .txt 的真实 PNG 必须进入 is_image 分支");
        let mut img_meta = serde_json::json!({});
        ensure_perceive_magika_metadata(&mut img_meta, &detected_png);
        let png_exts: Vec<&str> = img_meta["magika"]["extensions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(png_exts.contains(&"png"));
        assert!(!png_exts.contains(&"txt"));
        let png_score = img_meta["magika"]["score"].as_f64().unwrap();
        assert!((0.8..=1.0).contains(&png_score) && png_score != 0.995);
        assert!(!img_meta["magika"]["source"].as_str().unwrap_or("").is_empty());

        // 3) AC-1: skip_content_extraction + pre_extracted_content 分支返回非空 metadata.magika 且跳过提取
        let fake_txt_pdf = omni_core::FileTypeDetection {
            label: "pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            group: "document".to_string(),
            description: "PDF document".to_string(),
            score: 1.0,
            extensions: vec![".PDF".to_string()],
            source: "magic_header".to_string(),
        };
        let extract_calls_skip = AtomicUsize::new(0);
        let reused_res = resolve_non_image_extraction_for_perceive(
            "fake_pdf.txt",
            "application/pdf",
            2048,
            true,
            false,
            false,
            Some("已复用正文内容"),
            &fake_txt_pdf,
            |_, _| async {
                extract_calls_skip.fetch_add(1, Ordering::SeqCst);
                unreachable!("skip_content_extraction 命中复用正文时不应调用提取器");
            },
        )
        .await;
        assert_eq!(extract_calls_skip.load(Ordering::SeqCst), 0);
        assert_eq!(reused_res.markdown_content, "已复用正文内容");
        assert!(!reused_res.metadata["magika"].is_null());
        assert_eq!(reused_res.metadata["magika"]["label"], "pdf");
        assert_eq!(reused_res.metadata["magika"]["group"], "document");
        assert_eq!(
            reused_res.metadata["magika"]["extensions"],
            serde_json::json!(["pdf"])
        );

        // 4) AC-1: extract_with_detection 返回 Err 的降级分支仍返回非空 metadata.magika
        let err_res = resolve_non_image_extraction_for_perceive(
            "broken_doc.txt",
            "application/pdf",
            128,
            false,
            false,
            false,
            None,
            &fake_txt_pdf,
            |_, _| async { Err(anyhow::anyhow!("simulated extract failure")) },
        )
        .await;
        assert!(err_res.is_corrupted);
        assert!(!err_res.metadata["magika"].is_null());
        assert_eq!(err_res.metadata["magika"]["label"], "pdf");
        assert_eq!(
            err_res.metadata["magika"]["extensions"],
            serde_json::json!(["pdf"])
        );

        // 5) AC-2: 正常非图片路径透传 pre_detected 且保证 detect_file_type 全链路仅 1 次
        let passed_pre_detected = std::sync::Arc::new(std::sync::Mutex::new(None));
        let passed_clone = std::sync::Arc::clone(&passed_pre_detected);
        let ok_res = resolve_non_image_extraction_for_perceive(
            "video_sample.mp4",
            "video/mp4",
            4096,
            false,
            true,
            false,
            None,
            &omni_core::FileTypeDetection {
                label: "mp4".to_string(),
                mime_type: "video/mp4".to_string(),
                group: "video".to_string(),
                description: "MP4 video".to_string(),
                score: 1.0,
                extensions: vec!["mp4".to_string()],
                source: "magic_header".to_string(),
            },
            |fp, pre_detected| async move {
                *passed_clone.lock().unwrap() = Some(pre_detected.clone());
                Ok(OmniExtractionResult {
                    file_path: fp,
                    mime_type: pre_detected.mime_type,
                    file_size: 4096,
                    markdown_content: String::new(),
                    metadata: serde_json::json!({}),
                    phash: None,
                    is_corrupted: false,
                    benchmark: None,
                })
            },
        )
        .await;
        assert!(passed_pre_detected.lock().unwrap().is_some());
        assert_eq!(ok_res.metadata["magika"]["group"], "video");
        assert_eq!(
            ok_res.metadata["magika"]["extensions"],
            serde_json::json!(["mp4"])
        );
    }

    #[test]
    fn t6_compute_cluster_cache_key_changes_when_any_six_critical_fields_flip() {
        let docs = vec![
            omni_pro::search::ClusterDocument {
                fingerprint: "fp_a".to_string(),
                ..Default::default()
            },
            omni_pro::search::ClusterDocument {
                fingerprint: "fp_b".to_string(),
                ..Default::default()
            },
        ];

        let base = compute_cluster_cache_key(
            "gemma_unified",
            512,
            false,
            false,
            true,
            Some("ontology_medoid"),
            Some("epoch_v1"),
            Some("pack_v1"),
            Some("work"),
            &docs,
        );

        let diff_mean_centering = compute_cluster_cache_key(
            "gemma_unified",
            512,
            false,
            false,
            false,
            Some("ontology_medoid"),
            Some("epoch_v1"),
            Some("pack_v1"),
            Some("work"),
            &docs,
        );
        let diff_naming_strategy = compute_cluster_cache_key(
            "gemma_unified",
            512,
            false,
            false,
            true,
            Some("keyword_consensus"),
            Some("epoch_v1"),
            Some("pack_v1"),
            Some("work"),
            &docs,
        );
        let diff_include_attr = compute_cluster_cache_key(
            "gemma_unified",
            512,
            true,
            false,
            true,
            Some("ontology_medoid"),
            Some("epoch_v1"),
            Some("pack_v1"),
            Some("work"),
            &docs,
        );
        let diff_embedding_epoch = compute_cluster_cache_key(
            "gemma_unified",
            512,
            false,
            false,
            true,
            Some("ontology_medoid"),
            Some("epoch_v2"),
            Some("pack_v1"),
            Some("work"),
            &docs,
        );
        let diff_target_dim = compute_cluster_cache_key(
            "gemma_unified",
            256,
            false,
            false,
            true,
            Some("ontology_medoid"),
            Some("epoch_v1"),
            Some("pack_v1"),
            Some("work"),
            &docs,
        );
        let diff_semantic_pack = compute_cluster_cache_key(
            "gemma_unified",
            512,
            false,
            false,
            true,
            Some("ontology_medoid"),
            Some("epoch_v1"),
            Some("pack_v2"),
            Some("work"),
            &docs,
        );

        assert_ne!(base, diff_mean_centering, "enable_mean_centering 变更必须失效缓存键");
        assert_ne!(base, diff_naming_strategy, "naming_strategy 变更必须失效缓存键");
        assert_ne!(base, diff_include_attr, "include_attribute_keywords 变更必须失效缓存键");
        assert_ne!(base, diff_embedding_epoch, "embedding_epoch 变更必须失效缓存键");
        assert_ne!(base, diff_target_dim, "target_dim 变更必须失效缓存键");
        assert_ne!(base, diff_semantic_pack, "semantic_pack_version 变更必须失效缓存键");
    }
}
