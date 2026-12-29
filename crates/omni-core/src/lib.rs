use serde::{Deserialize, Serialize};

/// Ticket 02 (`T11`): OS Provenance 收敛、Win32 单句柄安全只读打开器与出口域名脱敏
pub mod provenance;
pub use provenance::{
    detect_is_likely_screenshot, extract_pe_version_info_from_reader,
    extract_where_froms_domain_from_bplist, parse_lnk_bytes, parse_zone_identifier_content,
    provenance_io_timeout_count, safe_extract_pe_version_info, safe_read_file_bounded,
    safe_read_zone_identifier, sanitize_source_url_domain, FileProvenanceMeta, SafeReadOutcome,
};

/// SQLite 数据库工具
///
/// 连接级 PRAGMA 的跨 crate 唯一权威实现（工单09 · 单一收口），
/// 被 omni-server（taxonomy/connection.rs）与 omni-hownet（db.rs）共用。
pub mod db_sqlite;
pub use db_sqlite::{apply_deserialized_memdb_pragmas, apply_readonly_pragmas};

/// Win11 分层线性化 EcoQoS 调度（Spec §2.4.3 / Ticket 03）
pub mod qos;
pub use qos::{
    is_win11_eco_qos_supported, BackfillThreadEcoGuard, EcoQosController, ProcessQosBackend,
    QosMode, Win32ProcessQosBackend, DEFAULT_ECO_HYSTERESIS_MS, WIN11_22H2_MIN_BUILD,
};

/// 受控标签跨语言身份（别名 → code）
pub mod tag_identity;
pub use tag_identity::is_controlled_code;

/// 标签别名热载的紧凑索引表示（PRD 07：Arena + 全局/按语言双索引 + 进程级 code intern）
pub mod tag_alias_index;

/// PRD 07 Slice 4/5：双索引 vs 现网仲裁的全量等价性基线与内存/延迟实测。
///
/// 仅测试构建，读真实 `semantic.raw.db`；放在 `src/` 下是为了走 `--lib` 单测目标
/// （testing-guide 铁律 3：独立集成测试二进制要完整链接数十兆依赖，慢 5~10 倍）。
#[cfg(test)]
mod alias_equivalence;

/// AOT 受控概念强类型枚举（PRD-0050）
pub mod concepts;

/// Ticket 08: 16-bit 词法微类/五维定语掩码与 32×32 视觉超类簇搭配矩阵
pub mod syntax_traits;

/// 情绪维度（builtin.emotion_tags）对立对互斥：多选维度内语义对立情绪严禁共现
pub mod concept_opposition;
pub mod emotion_opposition;

/// 受控「敏感内容」子树封闭清单（130 / 123 / 134 叶子全集，视觉零样本与全年龄纯净闸唯一判据）
pub mod sensitive_subtree;
pub use sensitive_subtree::{
    is_sensitive_subtree_code, is_sensitive_subtree_concept, is_sensitive_subtree_tag,
    SENSITIVE_SUBTREE_CONCEPTS,
};

/// AOT 自动生成的受控标签别名常量表（SSOT 来自 file-dimension-source.ts）
pub mod builtin_aliases_generated;

/// 纯静态扩展名与大类受控拓扑解析器 (PRD-0058 / Fact Tags Migration)
pub mod extension_topology;
pub use extension_topology::{ExtensionResolution, ExtensionTopologyResolver};

/// (WP5) 图片标签链路阈值集中定义（CLIP/RAM/互斥组 margin/出口 conf），单点可调
pub mod tag_thresholds;

/// 标签准入闸门 · G1 词形层（取码前，零本体依赖；单一数据源 `taxonomy/tag-admissibility.json`）
pub mod tag_admissibility;

/// 运行期规则资产统一加载（fail-closed）：四类失败语义 + 严格解码 + 只缓存成功值的有界负缓存。
/// 规格见 `docs/specs/omni-failure-path-fail-closed-spec.md` §2.3 / §3.1。
pub mod runtime_asset;

/// 批 B 锚点缓存：最近分析文件的**全局语义锚点**进程内中转（spec §2.2.6 / §3.3）
///
/// 住在 omni-core 而非 omni-text：该类型被 `omni-server` 的 `AppState` 持有，
/// 而 `omni-server` 需同时支持 Open-Core 与 Pro 两种构建（非 Pro 下 `omni_pro` 为存根），
/// 落在 Pro 侧会迫使存根复制一份平行实现。
pub mod anchor_cache;

/// (DEC-03) 维度执行策略与多选/互斥裁决保底定义
pub mod dimension_policies_generated;
pub use dimension_policies_generated::*;

/// 强类型错误枚举与跨层降级判定契约 (Ticket 07)
pub mod error;
pub use error::OmniError;

/// 专业设计资产解析与多模态感知管线核心契约 (Spec v1.8.4)
pub mod design;
pub use design::*;

/// ONNX Runtime 统一动态底座、EP 两阶段路由与分级看门狗 (Ticket 2)
pub mod ort_runtime;
pub use ort_runtime::*;
pub use ort;

/// 跨平台主机内存与多适配器 VRAM/UMA 探测模块（Post-v1.8 Ticket 01）
pub mod memory;
pub use memory::{
    invalidate_gpu_topology_cache, probe_host_system_memory, AdapterVramSnapshot,
    HostSystemMemorySnapshot, UmaStatus,
};

/// Deep Module 2: 跨槽位会话托管仓库与真实 OS 物理内存采样/驱逐底座 (Slice 3)
pub mod session_vault;
pub use session_vault::{
    global_session_vault, measure_process_memory_bytes, monotonic_anchor_now_ms,
    reclaim_os_memory, ClosureVaultSlot, EvictSlotResult, EvictSlotStatus, OmniSessionVault,
    ProcessMemorySnapshot, RuntimeMemorySnapshot, VaultSlot, VaultSlotAdapter, VaultSlotSnapshot,
    VaultSlotState, WatchdogArcVaultBridge, WatchdogVaultBridge, NEVER_TOPOLOGY_EVICT_SLOTS,
};

/// Track A 轻量决策模型运行时（编译期 CpuOnly、资产校验、分段编码、联合校准与卸载管理）
pub mod decision_runtime;
pub use ffp_crypto;

/// 全系统模型目录解析与激活挂载清单单轨门禁 (SSOT Mount Guard)
pub mod plugin_dir;

/// 跨版本确定性文件类型探测与魔数头快判 (Ticket 08)
pub mod file_type;
pub use file_type::{
    detect_file_type_deterministic, detect_magic_header, probe_file_magic_header,
    FileTypeDetection, MagicMatch,
};

/// 静态资源只读布局、引导配置信封与二进制自描述契约 (Ticket 01)
pub mod resource_layout;
pub use resource_layout::{
    global_resource_layout, prepend_media_tools_to_path_single_threaded,
    resolve_ffmpeg_with_layout, resolve_ffprobe_with_layout, resolve_media_tool_dirs,
    resolve_media_tool_with_layout, set_global_resource_layout, BinaryContract,
    BootstrapRuntimeConfig, BootstrapStorageConfig, OmniBootstrapConfig, ResourceLayout,
    BOOTSTRAP_SCHEMA_VERSION, CONTRACT_SCHEMA_VERSION,
};

/// 本地二进制智能分析与分类引擎 (BinaryLens)
pub mod binarylens;
pub use binarylens::{analyze_binary, BinaryAnalysisInfo, BinaryLensError};

/// 编译/运行期受控标签宏：开发时书写中文或英文直观名称，自动解析为系统标准 tag_code
///
/// 示例：`tag_code!("截图")` → `"builtin.screenshot"`
#[macro_export]
macro_rules! tag_code {
    ($name:expr) => {{
        // 受控反查：动态别名（omw.* 优先）→ 静态 builtin
        $crate::tag_identity::resolve_controlled_tag_code($name)
            .or_else(|| $crate::tag_identity::builtin_tag_code($name))
            .unwrap_or($crate::tag_identity::UNKNOWN_TAG_CODE)
    }};
}

/// 运行时受控标签多语言展示宏：将 tag_code 转化为指定母语的自然展示词
///
/// 示例：`tag_display!("builtin.screenshot", "en")` → `"Screenshot"`
#[macro_export]
macro_rules! tag_display {
    ($code:expr, $lang:expr) => {{
        $crate::tag_identity::tag_display($code, $lang)
    }};
}

/// Omni 核心引擎版本号
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// zvec v3 编码器身份契约（单字节 `encoder_id`，**不加 modality 位**）
///
/// 取值固定：`0=Unknown/Legacy, 1=Bekko, 2=ChineseCLIP, 3=MobileCLIP, 4=Gemma, 5=WeMM-Omni-0.9B`。
/// 该字节标识「编码器族 / 向量空间身份」，不标识模态或池化变体；池化口径变更属于空间版本
/// 变更，必须升 `ZVEC_VERSION`。统一定义在 omni-core，供 `vector_engine` / `omni-vision` /
/// `omni-server` 复用，禁止各层散落魔数。
pub mod encoder_id {
    /// 未知 / v2 旧记录（无身份字节时默认值）
    pub const UNKNOWN: u8 = 0;
    /// bekko-a8m 384d 文本嵌入
    pub const BEKKO: u8 = 1;
    /// Chinese-CLIP（中文图文双塔）
    pub const CHINESE_CLIP: u8 = 2;
    /// MobileCLIP（非中文图文塔，与 ChineseCLIP 空间不通用）
    pub const MOBILE_CLIP: u8 = 3;
    /// EmbeddingGemma（MRL 256/512/768）
    pub const GEMMA: u8 = 4;
    /// WeMM-Omni-0.9B 音画联合嵌入（MRL 锁定 512 维，直接复用 `vectors_512.bin`，
    /// 通过 `encoder_id = 5` 与同槽位 Gemma `[4]` / CLIP `[2/3]` 严格物理隔离）
    pub const WEMM_OMNI_0_9B: u8 = 5;

    /// classic_light 384 槽位查询/直读白名单：仅 Bekko，允许 v2 旧记录过渡
    pub const CLASSIC_384_ALLOWED: &[u8] = &[UNKNOWN, BEKKO];
    /// gemma_unified 档位查询/直读白名单：512 槽与 classic CLIP / WeMM 共用，必须严格排除
    pub const GEMMA_ALLOWED: &[u8] = &[GEMMA];
    /// WeMM-Omni-0.9B 512 维音画检索查询/直读白名单：与同槽位 Gemma `[4]` / CLIP `[2/3]` 严格隔离，严禁混查
    pub const WEMM_OMNI_ALLOWED: &[u8] = &[WEMM_OMNI_0_9B];
}

/// 基础分析与配置规范 (对齐 Desktop ConfigKey)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OmniConfig {
    pub enable_office_cover: bool,
    /// 文档 OCR 识别数量上限（Office 内嵌图数 / PDF 页数），0 表示不识别，-1 表示不限，默认 3
    pub max_document_ocr_items: i32,
    pub enable_image_ocr: bool,
    /// OCR 识别模型精度/尺寸 ('tiny' | 'small')
    pub ocr_model_size: String,
    /// 文本提取上限（KB）。有符号以承接前端 `-1` 表"不限"：<= 0 -> usize::MAX，杜绝 422 与乘法溢出
    pub max_content_size_kb: i32,
    /// PDF 预切片页数（<= 0 / -1 全本，> 0 仅抽前 N 页后再交 anydoc 解析）
    #[serde(default = "default_extract_pages")]
    pub extract_pages: i32,
    pub max_file_size_mb: u64,
    /// 分析模式: 'simple' (极速分类) | 'document' (快速文档摘要) | 'full' (标准 AI 分析)
    pub analysis_mode: String,
    /// 是否复用已有基础分析数据 (跳过已有提取)
    pub reuse_basic_analysis_data: bool,
    /// 音频/视频分析截取时长（秒，默认 30 秒）
    #[serde(default = "default_audio_analysis_duration")]
    pub audio_analysis_duration: u32,
    /// 全局忽略/排除受保护项目名单（用于 czkawka 查重清理原生排除保护）
    #[serde(default)]
    pub excluded_items: Vec<String>,
    /// 是否启用 Tier 1 端侧文本分析（#615~#618 分块/关键词/向量/槽位全流程，默认开启）
    #[serde(default = "default_true")]
    pub enable_text_analysis: bool,
    /// 当前用户界面语言（BCP-47，如 zh-CN），由桌面端 /api/config 同步
    #[serde(default)]
    pub language: Option<String>,
    /// 激活的嵌入画像档位 ('classic_light' | 'gemma_unified'，缺省 'classic_light')
    #[serde(default = "default_embedding_profile")]
    pub embedding_profile: String,
    /// MRL 弹性降维维度 (256, 512 或 768，缺省 512)
    #[serde(default = "default_mrl_dimension")]
    pub mrl_dimension: usize,
    /// 敏感内容合规识别插槽是否激活 (perception_nsfw 插件，Ticket 03)
    #[serde(default = "default_false")]
    pub enable_nsfw_perception: bool,
    /// 人脸特征分析插槽是否激活 (perception_face 插件，Ticket 03)
    #[serde(default = "default_false")]
    pub enable_face_perception: bool,
}

fn default_false() -> bool {
    false
}

fn default_audio_analysis_duration() -> u32 {
    30
}

fn default_true() -> bool {
    true
}

fn default_embedding_profile() -> String {
    "classic_light".to_string()
}

fn default_mrl_dimension() -> usize {
    512
}

fn default_extract_pages() -> i32 {
    -1
}

/// 逐请求覆盖源：由 `omni-server` 的 `ExtractRequest` / `FilePreviewRequest` /
/// `OmniPerceptionRequest` 各自实现，使 `OmniConfig::with_request_overrides` 统一遮蔽全局 cfg。
pub trait RequestOverrideProvider {
    fn apply_overrides(&self, cfg: &mut OmniConfig);
}

impl OmniConfig {
    /// 单一事实源：把 KB 上限换算为字节。`<= 0` 明确表"不限"，返回 `usize::MAX`；
    /// 正值用 `saturating_mul` 防溢出。严禁在调用方直接 `* 1024`。
    pub fn max_content_bytes(&self) -> usize {
        if self.max_content_size_kb <= 0 {
            usize::MAX
        } else {
            (self.max_content_size_kb as usize).saturating_mul(1024)
        }
    }

    /// 返回被逐请求覆盖后的局部 cfg，调用方以 `let cfg = cfg.with_request_overrides(&req);`
    /// 单向遮蔽全局配置。绝不触发任何模型装卸（双 `OnceLock` OCR 槽位保持常驻）。
    pub fn with_request_overrides<T: RequestOverrideProvider>(&self, req: &T) -> Self {
        let mut cfg = self.clone();
        req.apply_overrides(&mut cfg);
        cfg
    }
}

impl Default for OmniConfig {
    fn default() -> Self {
        Self {
            enable_office_cover: false,
            max_document_ocr_items: 3,
            enable_image_ocr: false,
            ocr_model_size: "tiny".to_string(),
            max_content_size_kb: 30,
            extract_pages: -1,
            max_file_size_mb: 100,
            analysis_mode: "full".to_string(),
            reuse_basic_analysis_data: true,
            audio_analysis_duration: 30,
            excluded_items: Vec::new(),
            enable_text_analysis: true,
            language: None,
            embedding_profile: "classic_light".to_string(),
            mrl_dimension: 512,
            enable_nsfw_perception: false,
            enable_face_perception: false,
        }
    }
}

/// 原生感知分析插槽结果模型 (Ticket 03)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PerceptionSlotResult {
    /// 插槽状态: "skipped" (未装配/停用) | "clean" (扫描完成无敏感) | "flagged" (命中风险)
    pub status: String,
    /// 命中标签列表
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Omni 引擎内容提取细分耗时基准统计（精确到毫秒）
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OmniBenchmark {
    pub total_ms: u64,
    pub magika_ms: Option<u64>,
    pub metadata_ms: Option<u64>,
    pub text_ms: Option<u64>,
    pub document_ms: Option<u64>,
    pub ocr_ms: Option<u64>,
    pub html_ms: Option<u64>,
    pub thumbnail_ms: Option<u64>,
}

/// 全量文件提取结果元数据
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OmniExtractionResult {
    pub file_path: String,
    pub mime_type: String,
    pub file_size: u64,
    pub markdown_content: String,
    pub metadata: serde_json::Value,
    pub phash: Option<String>,
    pub is_corrupted: bool,
    pub benchmark: Option<OmniBenchmark>,
}

/// 原生多模态感知请求
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmniPerceptionRequest {
    pub file_path: String,
    /// 文件唯一指纹 (若传入且感知生成了向量，直接由 Omni 内部就地批量落盘并阻断二次回传)
    #[serde(default)]
    pub file_fingerprint: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub enable_visual_tags: Option<bool>,
    /// 是否启用音视频 ASR 语音转录（`enable_audio_transcript` 为历史别名，保留兼容）
    #[serde(default, alias = "enable_audio_transcript")]
    pub enable_asr: Option<bool>,
    #[serde(default)]
    pub enable_geo_reverse: Option<bool>,
    /// 是否启用 Tier 1 端侧文本分析（可覆盖 OmniConfig.enable_text_analysis，缺省沿用全局配置）
    #[serde(default)]
    pub enable_text_analysis: Option<bool>,
    #[serde(default)]
    pub max_content_size_kb: Option<i32>,
    /// 图片 OCR 开关（false 时全链路 OCR/DBNet 在模型初始化前短路）
    #[serde(default)]
    pub enable_image_ocr: Option<bool>,
    /// OCR 模型尺寸（仅 'tiny' | 'small' 生效，非法值回退 'tiny'；复用双常驻槽位零卸载）
    #[serde(default)]
    pub ocr_model_size: Option<String>,
    /// 文档 OCR 项数（>= -1 生效；0 关闭，正值限数，-1 不限）
    #[serde(default)]
    pub max_document_ocr_items: Option<i32>,
    /// PDF 预切片页数（<= 0 / -1 全本，> 0 仅抽前 N 页）
    #[serde(default)]
    pub extract_pages: Option<i32>,
    /// Office 封面开关（`enable_cover` 为历史别名）
    #[serde(default, alias = "enable_cover")]
    pub enable_office_cover: Option<bool>,
    /// 视频伴音 ASR 时长（秒，仅视频 0 号切片读取，范围 [0, 180]）
    #[serde(default)]
    pub video_asr_duration_sec: Option<u32>,
    /// 视频逐帧视觉分析开关（false 时彻底跳过抽帧与代表帧视觉感知，不受 clamp(5,240) 覆盖）
    #[serde(default)]
    pub enable_video_visual_analysis: Option<bool>,
    /// 敏感内容感知开关（仅可向下收窄，绝不卸载全局 NSFW_SESSION）
    #[serde(default)]
    pub enable_nsfw_perception: Option<bool>,
    /// 人脸感知开关（仅可向下收窄）
    #[serde(default)]
    pub enable_face_perception: Option<bool>,
    /// 自定义音频截取时长（秒，缺省时读取 OmniConfig.audio_analysis_duration）
    #[serde(default)]
    pub audio_analysis_duration: Option<u32>,
    /// 自定义视频抽帧采样间隔（秒，缺省时读取全局配置或默认 5.0 秒）
    #[serde(default)]
    pub video_frame_interval_seconds: Option<f32>,
    /// 视频帧视觉软 token 预算（70=精简快速，140=标准精细；缺省按 140，越界由感知层收敛）
    #[serde(default)]
    pub video_soft_token_budget: Option<usize>,
    /// 自定义单视频最大抓图数量配额（8~240 帧，缺省 60 帧）
    #[serde(default)]
    pub video_frame_quota_max: Option<usize>,
    /// 镜头切换捕捉敏锐度（low, medium, high；缺省 medium）
    #[serde(default)]
    pub video_cut_sensitivity: Option<String>,
    /// 视频分析视界上限（秒，例如免费用户前 300 秒，缺省为 None 全片分析）(ISS-01 / ISS-32)
    #[serde(default)]
    pub video_max_analyze_sec: Option<f64>,
    /// 视频分析起始时间（秒，用于长视频按 300s 切片流式派发，缺省为 0.0）(ISS-48)
    #[serde(default)]
    pub video_analyze_start_sec: Option<f64>,
    /// 是否需要生成缩略图/封面（若已有则传 false，不要求生成）
    #[serde(default)]
    pub generate_thumbnail: Option<bool>,
    /// 是否跳过 CPU 阶段的 5W 造句（含智能文件名候选题名与内容描述的穷举及向量打分仲裁）
    /// 缺省为 false，保持既有完全向后兼容语义
    #[serde(default)]
    pub skip_5w_synthesis: Option<bool>,
    /// 上游透传的感知请求总超时预算（秒，由 Desktop `effectiveCpuCapMs / 1000.0` 透传，供视频三态看门狗单源闭合）
    #[serde(default)]
    pub perceive_timeout_sec: Option<f64>,
    /// 重新分析复用开关：为 true 时仅跳过文件内容萃取（文档解析、图片 OCR、音视频 ASR），
    /// 复用上游传入的已有正文/OCR/ASR 文本，但仍完整执行 Stage 2 视觉/NSFW/事实/融合标签提取。
    #[serde(default)]
    pub skip_content_extraction: Option<bool>,
    /// 当 `skip_content_extraction == Some(true)` 时复用的已有文档/文本正文
    #[serde(default)]
    pub pre_extracted_content: Option<String>,
    /// 当 `skip_content_extraction == Some(true)` 时复用的已有图片 OCR 文本
    #[serde(default)]
    pub pre_extracted_ocr: Option<String>,
    /// 当 `skip_content_extraction == Some(true)` 时复用的已有音视频 ASR 转录文本
    #[serde(default)]
    pub pre_extracted_asr: Option<String>,
}

/// 逐请求覆盖值的统一载体。`omni-server` 三类请求体各自映射为此结构后套用同一套校验，
/// 确保 `perceive` / `extract` / `cover` 三条链路的 `cfg` 遮蔽口径字节级一致。
#[derive(Debug, Clone, Default)]
pub struct RequestOverrides {
    pub max_content_size_kb: Option<i32>,
    pub enable_image_ocr: Option<bool>,
    pub ocr_model_size: Option<String>,
    pub max_document_ocr_items: Option<i32>,
    pub extract_pages: Option<i32>,
    pub enable_office_cover: Option<bool>,
    pub enable_nsfw_perception: Option<bool>,
    pub enable_face_perception: Option<bool>,
}

impl RequestOverrides {
    /// 应用覆盖：全程只改内存中的计算分支/档位选择，绝不加载或卸载任何模型。
    pub fn apply_to(&self, cfg: &mut OmniConfig) {
        if let Some(v) = self.max_content_size_kb {
            cfg.max_content_size_kb = v;
        }
        if let Some(v) = self.enable_image_ocr {
            cfg.enable_image_ocr = v;
        }
        if let Some(ref v) = self.ocr_model_size {
            match v.as_str() {
                "tiny" | "small" => cfg.ocr_model_size = v.clone(),
                _ => eprintln!(
                    "[omni-core] 非法 ocr_model_size={:?}，仅支持 tiny/small，回退 tiny",
                    v
                ),
            }
        }
        if let Some(v) = self.max_document_ocr_items {
            if v >= -1 {
                cfg.max_document_ocr_items = v;
            } else {
                eprintln!("[omni-core] 非法 max_document_ocr_items={}，忽略", v);
            }
        }
        if let Some(v) = self.extract_pages {
            cfg.extract_pages = v;
        }
        if let Some(v) = self.enable_office_cover {
            cfg.enable_office_cover = v;
        }
        // 仅可向下收窄：全局未激活时请求无法强开，单请求 false 只跳过本请求推理，
        // 绝不卸载/改动全局 NSFW/人脸会话生命周期。
        if let Some(v) = self.enable_nsfw_perception {
            cfg.enable_nsfw_perception = cfg.enable_nsfw_perception && v;
        }
        if let Some(v) = self.enable_face_perception {
            cfg.enable_face_perception = cfg.enable_face_perception && v;
        }
    }
}

impl RequestOverrideProvider for OmniPerceptionRequest {
    fn apply_overrides(&self, cfg: &mut OmniConfig) {
        RequestOverrides {
            max_content_size_kb: self.max_content_size_kb,
            enable_image_ocr: self.enable_image_ocr,
            ocr_model_size: self.ocr_model_size.clone(),
            max_document_ocr_items: self.max_document_ocr_items,
            extract_pages: self.extract_pages,
            enable_office_cover: self.enable_office_cover,
            enable_nsfw_perception: self.enable_nsfw_perception,
            enable_face_perception: self.enable_face_perception,
        }
        .apply_to(cfg)
    }
}

/// 原生多模态感知细分耗时
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct OmniPerceptionBenchmark {
    pub total_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extract_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ads_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vision_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geo_ms: Option<u64>,

    // 细分任务动态指标字典 (通过 serde(flatten) 在 JSON 顶层平铺展开)
    // 自动兼容 clip_ms, nsfw_ms, ram_ms, text_detect_ms 等现有与未来任意新增子任务
    #[serde(flatten)]
    pub subtasks: std::collections::BTreeMap<String, u64>,
}

impl OmniPerceptionBenchmark {
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录某项细分子任务耗时（毫秒）
    pub fn record(&mut self, name: impl Into<String>, ms: u64) {
        self.subtasks.insert(name.into(), ms);
    }

    /// 记录可选耗时值（仅当 Some 时记录）
    pub fn record_opt(&mut self, name: impl Into<String>, ms: Option<u64>) {
        if let Some(val) = ms {
            self.subtasks.insert(name.into(), val);
        }
    }

    /// 获取某项细分子任务耗时
    pub fn get(&self, name: &str) -> Option<u64> {
        self.subtasks.get(name).copied()
    }

    /// 批量合并/扩展细分子任务耗时
    pub fn extend_subtasks<I>(&mut self, iter: I)
    where
        I: IntoIterator<Item = (String, u64)>,
    {
        self.subtasks.extend(iter);
    }
}

/// 通用子任务测量工具：执行闭包，返回 (结果, 任务标识名, 耗时ms)
#[inline]
pub fn measure_subtask<T, F: FnOnce() -> T>(name: &'static str, f: F) -> (T, &'static str, u64) {
    let start = std::time::Instant::now();
    let res = f();
    let elapsed = start.elapsed().as_millis() as u64;
    (res, name, elapsed)
}

/// 快捷宏：在 thread scope 中度量执行，返回 (res, elapsed_ms)
/// 与视觉流水线 join 处的 (结果, 耗时) 二元组解构约定保持一致
#[macro_export]
macro_rules! timed_spawn {
    ($scope:expr, $task:expr) => {
        $scope.spawn(|| {
            let start = std::time::Instant::now();
            let res = $task;
            (res, start.elapsed().as_millis() as u64)
        })
    };
}

/// 强类型媒体领域枚举 (多父通用拓扑仲裁，Task 1 / ADR-0030)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaDomain {
    Video,
    Audio,
    Ebook,
    Manga,
    Image,
    Archive,
    Code,
    Document,
    General,
}

impl MediaDomain {
    pub fn from_str_loose(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "video" | "影视" | "视频" => Self::Video,
            "audio" | "音频" | "音乐" => Self::Audio,
            "ebook" | "e_book" | "book" | "电子书" | "小说" => Self::Ebook,
            "manga" | "comic" | "漫画" => Self::Manga,
            "image" | "picture" | "photo" | "图片" | "图像" => Self::Image,
            "archive" | "zip" | "压缩包" => Self::Archive,
            "code" | "source_code" | "源代码" | "代码" => Self::Code,
            "document" | "doc" | "文档" | "text" | "txt" | "文本" => Self::Document,
            _ => Self::General,
        }
    }
}

/// 统一多模态标签链项 (融合语义数据库 file_tags 全字段属性)
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct TagChainItem {
    pub code: String,
    #[serde(alias = "tag")]
    pub name: String,
    pub confidence: f32,
    /// 视频时间轴聚合平均置信度（与 `confidence` 即 `max_conf` 区分，供单标签统一信息量门槛判定）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_confidence: Option<f32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parent_codes: Vec<String>,
    /// 本次标注实际经由的消歧父级 code（概念 B 消歧锚；真根为 None 或空串，与概念 A parent_codes 标签树多父数组正交，ADR-0047）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_parent_code: Option<String>,
    /// 完整物化代码路径 (如 "/builtin.file_type/builtin.image/builtin.subject_type/omw.01846331.n")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_path: Option<String>,
    /// 完整物化展示名路径 (如 "/文件类型/图片/主体类型/鸭子")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_path: Option<String>,
    // 创世字段治理：parent_name_chain / parent_code_chain 已彻底废除，由 name_path / code_path 取代；
    // pack 来源列已收敛为 source（dimension/tag/hownet/omw），废除 category
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sememe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_order: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// 打标引擎来源 (WP2a 来源标记，与 pack 语义的 source 字段正交):
    /// "clip" | "ram" | "physical" | "mutual_group" | "ocr" | "nsfw" | "quality" | "rule" | "metadata"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// 词性标识（封闭单字母枚举，ADR-0052 §5，GH #712 S7）：
    ///
    /// | 字母 | HowNet 原生        | 含义         | 准入策略                     |
    /// |------|--------------------|--------------|------------------------------|
    /// | `n`  | noun               | 名词         | G2 放行，可标注              |
    /// | `v`  | verb               | 动词         | 白名单豁免后可标注           |
    /// | `a`  | adj                | 形容词       | G2 放行，可标注              |
    /// | `r`  | adv                | 副词         | 白名单豁免后可标注           |
    /// | `m`  | num                | 数词         | 保留词库，禁标注（造句需要） |
    /// | `q`  | classifier         | 量词         | 保留词库，禁标注（造句需要） |
    /// | `p`  | prep               | 介词         | 保留词库，禁标注（造句需要） |
    /// | `o`  | echo               | 拟声词       | 保留词库，禁标注（造句需要） |
    /// | `y`  | pron               | 代词         | 保留词库，禁标注（造句需要） |
    /// | `c`  | conj+coor          | 连词         | 保留词库，禁标注（造句需要） |
    /// | `u`  | aux+stru           | 助词/结构助词| 保留词库，禁标注（造句需要） |
    /// | `h`  | wh                 | 疑问词       | 保留词库，禁标注（造句需要） |
    /// | `w`  | pun                | 标点         | 清洗阶段删除                 |
    /// | `x`  | letter+prefix/expr | 字母前缀/表达式 | 清洗阶段删除/重归类        |
    /// | `b`  | char               | 单字         | 清洗阶段删除                 |
    ///
    /// 热集未覆盖（约 15%）时字段为 `None`（冷集降级，有计数告警，非静默）。
    /// **禁止从 code 尾段推导 pos**（ADR-0052 §5 硬约束 3）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pos: Option<String>,

    /// 44大类语义范畴 (noun.artifact等)，具象实体与虚词判据
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lexfile: Option<String>,
    /// 概念树层级深度 (Min BFS Depth，具象度评分与虚词熔断)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    /// 专名个体标识 (true=专名个体，受 R1 保护不被折叠)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_instance: Option<bool>,
}

impl TagChainItem {
    pub fn new(code: impl Into<String>, name: impl Into<String>, confidence: f32) -> Self {
        Self {
            code: code.into(),
            name: name.into(),
            confidence,
            ..Default::default()
        }
    }

    pub fn with_parent(mut self, parent_code: impl Into<String>) -> Self {
        self.parent_codes = vec![parent_code.into()];
        self
    }

    /// 链式设置本次实际经由的消歧父级 code（概念 B）
    pub fn with_via_parent(mut self, via_parent_code: impl Into<String>) -> Self {
        self.via_parent_code = Some(via_parent_code.into());
        self
    }
}

/// 兼容别名: RamTagItem 指向统一 TagChainItem
pub type RamTagItem = TagChainItem;

/// 全量原生多模态感知结果 (收拢元数据、频域算子、视觉标签、语音转录与物理事实)
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OmniPerceptionResult {
    pub file_path: String,
    pub mime_type: String,
    pub file_size: u64,
    pub category: Option<String>,
    pub markdown_content: String,
    pub ocr_text: Option<String>,
    pub metadata: serde_json::Value,

    // 物理事实特征
    pub file_source: Option<String>,
    /// 来源代码: "downloaded" | "intranet" | "local" | "system" (语言中立，对应维度 ID: 3)
    pub file_source_code: Option<String>,
    pub source_url: Option<String>,
    pub workflow_state: Option<String>,
    /// 工作流处理状态代码: "draft" | "reviewing" | "completed" | "archived" | "unarchived" (对应维度 ID: 18)
    pub workflow_state_code: Option<String>,
    pub security_level: Option<String>,
    /// 安全密级代码: "top_secret" | "confidential" | "internal" | "public" (对应维度 ID: 17)
    pub security_level_code: Option<String>,
    pub has_watermark: Option<bool>,
    /// 水印等级: 0 (无水印), 1 (轻水印), 2 (有水印) (对应维度 ID: 125 tags 下标)
    pub watermark_level: Option<u8>,
    pub watermark_status: Option<String>,
    pub has_mosaic: Option<bool>,
    /// 打码等级: 0 (无码), 1 (薄码), 2 (有码) (对应维度 ID: 124 tags 下标)
    pub mosaic_level: Option<u8>,
    pub mosaic_status: Option<String>,
    /// 图片是否含有文本特征
    pub has_text: Option<bool>,
    /// 图像美学与画质综合得分 (1.0 ~ 10.0)
    pub aesthetic_score: Option<f32>,
    /// 文件质量评分 (1.0 ~ 10.0)
    pub quality_score: Option<f32>,
    /// 图像形态细分分类 (如: 聊天截图 / 合同票据 / 证照 / 摄影照片 等)
    pub photo_type: Option<String>,
    /// 照片技术与画质状态评估标签 (如: 优质精选 / 暗光欠曝 / 逆光死白 / 高ISO噪点 / 模糊废片 等)
    pub quality_issues: Vec<String>,

    // 多模态直出字段与各大引擎标签 (统一走标签链输出)
    pub visual_tags: Vec<TagChainItem>,
    pub morphology_tags: Vec<String>,
    pub clip_tags: Vec<String>,
    pub nsfw_tags: Vec<String>,
    /// 文本/文档路径的敏感内容标签（FastText 分类器 + 关键词匹配，与视觉 NSFW 标签分流透出）
    /// 图片/视频路径此字段为空，文本/文档路径 `nsfw_tags` 为空此字段有值
    #[serde(default)]
    pub nsfw_text_tags: Vec<String>,
    #[serde(default)]
    pub ram_tags: Vec<String>,
    #[serde(default, skip_serializing)]
    pub morphology_high_confidence_tags: Vec<String>,
    #[serde(default, alias = "raw_clip_tags", alias = "clip_raw_tags")]
    pub clip_high_confidence_tags: Vec<String>,
    #[serde(default, skip_serializing, alias = "raw_nsfw_tags", alias = "nsfw_raw_tags")]
    pub nsfw_high_confidence_tags: Vec<String>,
    pub sensitive_types: Vec<String>,
    pub content_rating: Option<String>,
    /// ASR 语音转录文本（Issue 0046 §1：由 `audio_transcript` 标准化更名，废弃旧命名）
    #[serde(default)]
    pub asr: Option<String>,
    /// 是否存在有效 ASR 转录文本（去空白后非空）
    #[serde(default)]
    pub has_asr: bool,
    /// ASR 转录文本字符长度（Unicode 标量计数，非字节数）
    #[serde(default)]
    pub asr_length: usize,
    #[serde(default)]
    pub lrc: Option<String>,
    pub audio_events: Vec<String>,
    pub geo_address: Option<String>,

    // 级联提示词合成与语义仲裁终局结果 (新增统一透出)
    #[serde(default)]
    pub candidate_hypotheses: Vec<CandidateHypothesisItem>,
    #[serde(default)]
    pub winning_hypothesis: Option<WinningHypothesisItem>,
    #[serde(default)]
    pub activated_dimension_tags: Vec<TagChainItem>,
    /// 第三阶段双锚点交叉向量验证与互斥门禁融合出的终极完美标签集 (第一落库权威)
    #[serde(default)]
    pub fused_tags: Vec<TagChainItem>,
    /// 全文本打标结构化直出链 (`text_tagger` 引擎)
    /// 涵盖 ASR 语音、LRC 歌词、OCR 文字与文档正文提取的主题、体裁与情绪标签
    #[serde(default)]
    pub text_tags: Vec<TagChainItem>,
    /// 原生事实标签直出链 (`fact` 组)：元数据直读 (ExifTool/音频/文档/图像) + 下沉既有物理事实
    ///
    /// 原名 `meta_tags`，因其中相当一部分标签并非来自元数据（来源/状态/密级/质量/语言为下沉物理事实），
    /// 与「标签来源分组」概念对齐后更名为 `fact_tags`（见 ADR-0045 §Decision 1）。
    /// 置信度**扁平统一 0.90**（物理直读与规则推导同级），`engine` 统一标记为 "metadata"。
    /// Desktop 端作为第一权威事实无损落库。
    #[serde(default)]
    pub fact_tags: Vec<TagChainItem>,
    #[serde(default)]
    pub smart_name: Option<String>,
    #[serde(default)]
    pub content_description: Option<String>,
    #[serde(default)]
    pub pruned_ambiguous_words: Vec<String>,

    // Tier 1 端侧纯 CPU 确定性文本特征与向量
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub entities: Vec<serde_json::Value>,
    #[serde(default)]
    pub structured_summary: Option<serde_json::Value>,
    #[serde(default)]
    pub one_sentence_desc: Option<String>,
    #[serde(default)]
    pub name_slots: Option<serde_json::Value>,
    #[serde(default)]
    pub embedding_dense: Option<Vec<f32>>,
    /// 主向量 `embedding_dense` 的编码器出处（zvec v3 `encoder_id`：
    /// 0=Unknown/Legacy, 1=Bekko, 2=ChineseCLIP, 3=MobileCLIP, 4=Gemma）。
    /// 仅透传文本/视觉编码层的真实出处，**禁止下游按界面语言或档位猜测**。
    #[serde(default)]
    pub embedding_encoder_id: Option<u8>,

    pub phash: Option<String>,
    pub is_corrupted: bool,
    pub benchmark: Option<OmniPerceptionBenchmark>,
    /// 创作者/作者/厂商统一顶层透出 (全媒体契约统一)
    #[serde(default)]
    pub author: Option<String>,
    /// 二进制可执行文件与原生模块的结构化分析事实 (BinaryLens)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_info: Option<BinaryAnalysisInfo>,
    /// 视频时序切片集合（30 秒切片，包含 512 维向量、起止时间及可选切片 ASR）
    #[serde(default)]
    pub video_chunks: Vec<OmniVideoChunk>,
    /// 本次视频分析实际生效的采样间隔（秒）
    ///
    /// 抽帧间隔已不由用户配置：引擎按 90s 向量预算自决（短视频用最密间隔，
    /// 长视频自动放大）。下游据此落库 `file_video_chunks.sampling_interval_seconds`，
    /// 禁止再用配置值代替——否则「切片跨度是否过期」的判据会误判。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_sampling_interval_seconds: Option<f32>,
    /// 本次视频分析实际有效分析的时长（秒），截断时为截断点，未截断时为视频总时长
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_analysis_duration_sec: Option<f32>,
    /// 视频画面是否触发了分析时长截断（画面未覆盖至片尾时为 true）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_truncated: Option<bool>,
    /// 视频代表帧生成的官方封面 WebP 图像（Base64 编码，供桌面端就地原子缓存）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_webp_base64: Option<String>,
    /// 向量是否由 Omni 内部就地持久化落盘
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_saved: Option<bool>,
    /// 感知插槽: 敏感内容合规识别 (perception_nsfw，Ticket 03)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nsfw_perception: Option<PerceptionSlotResult>,
    /// 感知插槽: 人脸特征分析 (perception_face，Ticket 03)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub face_perception: Option<PerceptionSlotResult>,
    /// 显式降级标记（例如视频预算不足跳过视觉抽帧时写入 "visual_skipped_budget"）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded: Option<String>,
    /// 显式降级细分原因（例如 "pre_elapsed" | "budget_structural"）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
    /// E2E 单请求视觉前向计数器（仅 FF_E2E_MODE=1 且鉴权通过时序列化，生产响应不输出）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<VisualPipelineDiagnostics>,
    /// E2E 快照修订号（仅 FF_E2E_MODE=1 且鉴权通过时序列化）
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "snapshotRevision")]
    pub snapshot_revision: Option<u64>,
    /// 是否探测到有效音频轨（纯无声视频为 Some(false)）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_audio_stream: Option<bool>,
    /// 音频流/文件探测物理总时长（秒）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_total_duration_sec: Option<f32>,
    /// 本次 ASR 实际解码覆盖的音频时长（秒）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_analyzed_duration_sec: Option<f32>,
    /// 音频 ASR 是否发生截断或未完整覆盖
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_truncated: Option<bool>,
    /// 本次请求对 NSFW 判定的完备性状态：complete / partial / disabled
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nsfw_completeness: Option<NsfwCompletenessState>,
    /// 单 fd O(1) 快速版本变更指纹（"v1:{size}:{mtime_ms}:{head_hex64}:{tail_hex64}"）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_fingerprint: Option<String>,
    /// Omni 侧 L3 离屏抓拍路由决策（NotNeeded | Requested | Unsupported | Failed）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_decision: Option<SnapshotDecision>,
    /// 封面 WebP 元数据（仅在 cover_webp_base64 非空时返回）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_meta: Option<CoverMeta>,
    /// 分层局部失败错误列表（必填 #[serde(default)] 保持旧 JSON 反序列化兼容）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layer_errors: Vec<LayerError>,
}

/// NSFW 判定完备性状态枚举（严禁对 Partial / Disabled 文件主动签发「全年龄」）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NsfwCompletenessState {
    Complete,
    Partial,
    Disabled,
}

/// 视频时序切片实体（30 秒窗口切片）
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct OmniVideoChunk {
    pub chunk_index: usize,
    pub start_sec: f32,
    pub end_sec: f32,
    pub vector: Vec<f32>,
    /// 切片向量的编码器出处（zvec v3 `encoder_id`；视频切片由 Gemma 视觉塔产出，恒为 4）。
    /// 由视觉层写入并原样透传，禁止下游按档位猜测。
    #[serde(default)]
    pub encoder_id: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asr_text: Option<String>,
    /// 本切片所属分析所使用的采样间隔（秒）
    ///
    /// 抽帧间隔已不由用户配置：引擎按 120s 单文件预算自决。桌面端落库
    /// `file_video_chunks.sampling_interval_seconds` 必须用这个值，
    /// 否则「切片跨度是否过期」的判据会拿错误基线误判。
    #[serde(default)]
    pub sampling_interval_seconds: f32,
    /// 代表帧/选美峰值帧精确物理时间戳（秒）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rep_pts_sec: Option<f32>,
    /// 切片级附加元数据（含 4,333 视觉受控词表零额外前向命中的 `visual_tags` 时间轴标签，#93）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,
}

/// 级联提示词候选假设项 (用于 CLIP 文本向量仲裁)
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CandidateHypothesisItem {
    pub id: String,
    pub prompt_text: String,
    pub confidence: f32,
    pub is_winner: bool,
    pub slots: serde_json::Value,
    #[serde(default)]
    pub bound_tags: Vec<TagChainItem>,
}

/// 胜出的最佳语义假设项
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WinningHypothesisItem {
    pub prompt_text: String,
    pub confidence: f32,
}

/// 客观实体结构化直通载体 (Ticket 01: 对齐 ExtractedEntity.value 修复)
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectiveEntities {
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub org: Option<String>,
    #[serde(default)]
    pub amount: Option<String>,
    #[serde(default)]
    pub doc_no: Option<String>,
    #[serde(default)]
    pub doc_type: Option<String>,
    #[serde(default)]
    pub parties: Vec<String>,
}

impl ObjectiveEntities {
    pub fn is_empty(&self) -> bool {
        self.date.is_none()
            && self.org.is_none()
            && self.amount.is_none()
            && self.doc_no.is_none()
            && self.doc_type.is_none()
            && self.parties.is_empty()
    }
}

/// `Option<Concept>` 的受控码序列化桥接：写入规范 `Concept::code()`，反序列化通过 `Concept::from_code()` 还原
mod opt_concept_code_serde {
    use crate::concepts::Concept;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(val: &Option<Concept>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match val {
            Some(c) => serializer.serialize_some(c.code()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Concept>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let opt = Option::<String>::deserialize(deserializer)?;
        Ok(opt.and_then(|code| Concept::from_code(&code)))
    }
}

/// 全模态体裁结构信号契约 (Ticket 01: MultimodalContext::structural_signals 单字段零破坏扩展)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StructuralSignals {
    /// 受控概念枚举：图像细分类型，严禁裸写中文词面比对
    #[serde(default, with = "opt_concept_code_serde")]
    pub visual_subtype_code: Option<crate::concepts::Concept>,
    /// Excel 首行跨列合并大标题捕获
    #[serde(default)]
    pub table_banner_title: Option<String>,
    /// 真实列名（跳过合并大标题行后的次行，或 CSV/TSV 首行列名）
    #[serde(default)]
    pub headers: Vec<String>,
    /// 全工作簿表名，脱离 30KB 正文截断
    #[serde(default)]
    pub sheet_names: Vec<String>,
    /// 估算数据记录行数（电子表格/CSV）
    #[serde(default)]
    pub estimated_rows: Option<usize>,
    /// 修正后的 ExtractedEntity.value 键名直通实体
    #[serde(default)]
    pub objective_entities: ObjectiveEntities,
    /// 文件实测正文语种（独立于 ui_lang）
    #[serde(default)]
    pub content_lang: Option<String>,
    /// Phase 2 同流形骨架预留 512 维视觉向量（单次前向零额外推理）
    #[serde(default)]
    pub visual_tagging_vec_512: Option<Vec<f32>>,
    /// 视觉编码器标识
    #[serde(default)]
    pub visual_encoder_id: Option<String>,
    /// 词法微类 / 五维定语槽 / 可见姿态 16-bit 位掩码（来自 semantic.pack）
    #[serde(default)]
    pub syntax_trait_mask: u16,
}

/// 标准多模态语义上下文结构 (供第三阶段融合仲裁使用)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MultimodalContext {
    pub file_path: String,
    pub file_name: String,
    pub mime_type: String,
    pub document_text: Option<String>,
    pub ocr_text: Option<String>,
    /// 语音事实：ASR 转录文本（外部契约字段名为 `asr`，此处沿用内部历史命名以兼容融合引擎）
    pub audio_transcript: Option<String>,
    pub lrc_text: Option<String>,
    pub visual_tags: Vec<TagChainItem>,
    /// 全文本打标结构化直出链 (Ticket 01)
    #[serde(default)]
    pub text_tags: Vec<TagChainItem>,
    pub exif_metadata: serde_json::Value,
    pub is_image: bool,
    pub is_video: bool,
    pub is_document: bool,
    pub is_audio_or_video: bool,
    pub language: Option<String>,
    /// 动态维度执行策略字典 (dim_code -> policy)
    #[serde(default)]
    pub dimension_policies: Option<std::collections::HashMap<String, DimensionExecutionPolicy>>,
    /// 是否跳过 CPU 阶段的 5W 造句（含智能文件名候选题名与内容描述的穷举及向量打分仲裁）
    #[serde(default)]
    pub skip_5w_synthesis: bool,
    /// 全模态体裁结构信号（Ticket 01 单字段零破坏扩展，旧序列化数据反序列化安全缺省）
    #[serde(default)]
    pub structural_signals: StructuralSignals,
}

/// 检查 ASR 语音识别文本是否包含实质语义内容
///
/// 过滤规则（彻底根除 SenseVoice 等 ASR 模型在杂音/静音/呼吸时输出的纯标点符号，如 "."、"..."、"。"）：
/// 1. 空白字符或纯空串直接判定为无意义；
/// 2. 剥离所有 ASCII 标点、Unicode 常见标点符号、控制符及全角/半角修饰符号；
/// 3. 若剩余有效字符数为 0（即不含任何字母、数字、CJK 表意汉字、假名、谚文等语言学语素），判定为无意义文本。
pub fn is_meaningful_asr_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    trimmed.chars().any(|ch| {
        if ch.is_whitespace() || ch.is_ascii_punctuation() || ch.is_control() {
            return false;
        }
        // 排除常见 Unicode 标点与符号区间
        match ch as u32 {
            // General Punctuation (包括 … — “ ” ‘ ’ 等)
            0x2000..=0x206F
            // Superscripts and Subscripts
            | 0x2070..=0x209F
            // Currency Symbols & Combining Diacritical Marks for Symbols
            | 0x20A0..=0x20CF
            // Arrows, Math Operators, Misc Technical, Box Drawing, Block Elements, Geometric Shapes
            | 0x2190..=0x27FF
            // Supplemental Punctuation
            | 0x2E00..=0x2E7F
            // CJK Symbols and Punctuation (、。〈〉《》「」『』【】〔〕等)
            | 0x3000..=0x303F
            // Fullwidth ASCII variants (！＂＃＄％＆＇（）＊＋，－．／等)
            | 0xFF00..=0xFF0F
            // Fullwidth (：；＜＝＞？＠)
            | 0xFF1A..=0xFF20
            // Fullwidth (［＼］＾＿｀)
            | 0xFF3B..=0xFF40
            // Fullwidth (｛｜｝～｟｠｡｢｣､･)
            | 0xFF5B..=0xFF65
            // Fullwidth currency & symbols
            | 0xFFE0..=0xFFEE
            // CJK Compatibility Forms & Small Form Variants & Vertical forms
            | 0xFE10..=0xFE1F | 0xFE30..=0xFE4F | 0xFE50..=0xFE6F => false,
            _ => ch.is_alphanumeric(),
        }
    })
}

/// 判定文本是否含可参与语义处理的可见字符。
///
/// NUL、控制字符、Unicode 替换符与纯空白都不构成有效正文。`trim()` 不会移除 NUL，
/// 占位内容（如仅含 `\0` 的正文）曾因此被当作有效文本送入文本分析与嵌入模型。
pub fn has_visible_text(text: &str) -> bool {
    text.chars()
        .any(|ch| ch != '\u{FFFD}' && !ch.is_whitespace() && !ch.is_control())
}

/// 解析「可参与事实推导的文本正文」（Issue 0046 §1）。
///
/// 优先级：复合文档正文（markdown_content）> 纯图片 OCR 文本 > 音视频 ASR 转录。
///
/// 纯图片/音视频不再把 OCR/ASR 写入 `markdown_content`（保持正文结构纯粹），
/// 但文字存在性判定、Tier1 文本分析与混合检索索引仍必须消费这些语义，
/// 故统一经本函数解析出「有效文本」。抽为纯函数便于单测与跨调用点复用，避免口径漂移。
pub fn resolve_effective_text(
    markdown_content: &str,
    ocr_text: Option<&str>,
    asr: Option<&str>,
) -> String {
    if has_visible_text(markdown_content) {
        return markdown_content.to_string();
    }
    if let Some(ocr) = ocr_text.filter(|s| has_visible_text(s)) {
        return ocr.to_string();
    }
    asr.filter(|s| is_meaningful_asr_text(s))
        .unwrap_or_default()
        .to_string()
}

/// 单指标音频转录请求: POST /api/audio/transcribe
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioTranscribeRequest {    pub file_path: String,
    #[serde(default)]
    pub language: Option<String>,
    /// 自定义截取转录时长（秒）
    #[serde(default)]
    pub duration_seconds: Option<u32>,
}

/// 单条带精确时间戳的音频转录分段（VAD 切分 + SenseVoice 识别）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AudioTranscribeSegment {
    pub start_sec: f64,
    pub end_sec: f64,
    pub text: String,
}

/// 单指标音频转录响应
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AudioTranscribeResponse {
    pub file_path: String,
    pub transcript: Option<String>,
    pub events: Vec<String>,
    pub language: Option<String>,
    #[serde(default)]
    pub emotion: Option<String>,
    pub duration_ms: u64,
    /// 本次实际解码送入 ASR 的真实音频时长（秒，受 duration_seconds 截断窗口约束；解码失败或 <1ms 时为 None）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_duration_sec: Option<f64>,
    /// 本次音频转录是否因 duration_seconds 上限被截断（旧版 JSON 缺省反序列化为 false）
    #[serde(default)]
    pub truncated: bool,
    /// 按 VAD 精确时间戳切分的逐句 ASR 字幕数据（旧版 JSON 缺省反序列化为空数组）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<AudioTranscribeSegment>,
}

/// 音频转标准格式请求 (16kHz Mono PCM WAV + 降噪): POST /api/audio/convert
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioConvertRequest {
    pub file_path: String,
    #[serde(default)]
    pub duration_seconds: Option<u32>,
}

/// 音频转标准格式响应
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AudioConvertResponse {
    pub file_path: String,
    pub output_path: String,
    pub duration_seconds: u32,
    pub duration_ms: u64,
}

/// 单指标视觉标签请求: POST /api/vision/tags
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisionTagsRequest {
    #[serde(alias = "file_path")]
    pub file_path: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default, alias = "top_k")]
    pub top_k: Option<usize>,
}

/// E2E 单请求视觉前向编码诊断计数器（仅 `FF_E2E_MODE=1` 且携带有效 `x-ff-e2e-token` 时输出）
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VisualPipelineDiagnostics {
    pub image_vision_encoding_calls: u32,
    pub vision_session_calls: u32,
    pub multimodal_projection_calls: u32,
    pub tagging_prompt_text_encoding_calls: u32,
    pub synthetic_hypothesis_text_encoding_calls: u32,
    pub visual_vocab_read_count: u64,
}

/// 单指标视觉标签响应
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct VisionTagsResponse {
    #[serde(alias = "file_path")]
    pub file_path: String,
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scored_tags: Option<Vec<(String, f32)>>,
    #[serde(alias = "duration_ms")]
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<VisualPipelineDiagnostics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_revision: Option<u64>,
}

/// 单指标图像频域特征检测请求: POST /api/vision/inspect
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisionInspectRequest {
    pub file_path: String,
}

/// 单指标图像频域特征检测响应
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VisionInspectResponse {
    pub file_path: String,
    pub has_watermark: bool,
    pub watermark_level: u8,
    pub watermark_status: String,
    pub has_mosaic: bool,
    pub mosaic_level: u8,
    pub mosaic_status: String,
    pub duration_ms: u64,
}

/// 单指标文件系统 ADS 来源检测请求: POST /api/fs/ads
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsAdsRequest {
    pub file_path: String,
}

/// 单指标文件系统 ADS 来源检测响应
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FsAdsResponse {
    pub file_path: String,
    pub file_source: Option<String>,
    pub file_source_code: Option<String>,
    pub source_url: Option<String>,
    pub duration_ms: u64,
}

/// 查重扫描请求
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuplicateScanRequest {
    pub paths: Vec<String>,
    pub strategies: Option<Vec<String>>,
    pub min_similarity: Option<f32>,
    pub check_video: Option<bool>,
    /// 异常命名检测模式: 'multilingual' (默认: 保留中文/日韩等多语言合规文件名，仅检查首尾空格、非法控制字符等) | 'strict_ascii' (严格纯ASCII模式，非ASCII转写拼音)
    pub name_issues_mode: Option<String>,
    /// 排除/受保护的目录或文件项名单（如 .VirtualDirectory, node_modules, .git 等，czkawka 原生跳过）
    pub excluded_items: Option<Vec<String>>,
}

/// 查重文件项
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmniDuplicateFileItem {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub modified_at: String,
    pub fingerprint: String,
    pub similarity_score: Option<f32>,
}

/// 查重聚合组
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmniDuplicateGroup {
    pub group_id: String,
    pub strategy: String,
    pub similarity_percentage: f32,
    /// 当前组实际踩线的最低相似度阈值（若相似度低于此组阈值则无法匹配入组）
    pub group_threshold: Option<f32>,
    pub description: String,
    pub files: Vec<OmniDuplicateFileItem>,
    pub potential_freed_bytes: u64,
}

/// 查重扫描响应
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuplicateScanResponse {
    pub success: bool,
    pub total_scanned: usize,
    pub duplicate_groups: Vec<OmniDuplicateGroup>,
    pub total_redundant_files: usize,
    pub total_freed_bytes: u64,
    pub duration_ms: u64,
}

/// 查重/清理修复请求 (Exif 擦除 / 视频优化转码)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuplicateFixRequest {
    pub action: String,
    pub paths: Vec<String>,
}

/// 查重/清理修复响应
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuplicateFixResponse {
    pub success: bool,
    pub action: String,
    pub success_count: usize,
    pub failed_count: usize,
    pub processed_paths: Vec<String>,
    pub errors: Vec<String>,
}

impl OmniExtractionResult {
    /// 计算图像/音频/视频 感知指纹 (czkawka_core / omni pHash)
    pub fn compute_phash<P: AsRef<std::path::Path>>(path: P) -> Option<String> {
        let p = path.as_ref();
        let metadata = std::fs::metadata(p).ok()?;
        let len = metadata.len();
        if len == 0 {
            return None;
        }

        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(p).ok()?;
        let mut hasher: u64 = len.wrapping_mul(31);

        // 1. 读取文件头部 64KB 数据
        let mut head_buf = [0u8; 65536];
        if let Ok(n) = file.read(&mut head_buf) {
            for b in &head_buf[..n] {
                hasher = hasher.wrapping_mul(31).wrapping_add(*b as u64);
            }
        }

        // 2. 如果文件大于 128KB，读取文件尾部 64KB 数据
        if len > 131072 {
            if file.seek(SeekFrom::End(-65536)).is_ok() {
                let mut tail_buf = [0u8; 65536];
                if let Ok(n) = file.read(&mut tail_buf) {
                    for b in &tail_buf[..n] {
                        hasher = hasher.wrapping_mul(31).wrapping_add(*b as u64);
                    }
                }
            }
        }

        Some(format!("{:016x}", hasher))
    }

    /// 检测破损文件 (基本空文件及可读性检查)
    pub fn check_corrupted<P: AsRef<std::path::Path>>(path: P) -> bool {
        let p = path.as_ref();
        if let Ok(metadata) = std::fs::metadata(p) {
            return metadata.len() == 0;
        }
        true
    }
}

/// 将 Path/PathBuf 统一转换为符合当前操作系统原生标准的路径字符串（Windows 下为 \，Unix/macOS 下为 /）
#[inline]
pub fn to_native_path_str<P: AsRef<std::path::Path>>(path: P) -> String {
    let raw = path.as_ref().to_string_lossy().to_string();
    if cfg!(target_os = "windows") {
        raw.replace('/', "\\")
    } else {
        raw.replace('\\', "/")
    }
}

/// BFS 传递闭包父子祖先剪枝（支持多跳 `A -> B -> C` 且对任意 2+/3+ 节点环路防互杀）
///
/// 作为 `omni-server` 与 `omni-text` 共用的单一事实源（SSOT，Backlog #281）：
/// 若某个存活子节点经单跳或多跳 `parent_map` 可达某存活祖先，且该祖先无法反向到达该子节点（不在同一强连通环路中），
/// 则将该宽泛祖先加入返回集合供调用方剔除。
pub fn collect_pruned_ancestors<K>(
    surviving_codes: &std::collections::HashSet<K>,
    parent_map: &std::collections::HashMap<K, std::collections::HashSet<K>>,
) -> std::collections::HashSet<String>
where
    K: std::borrow::Borrow<str> + Eq + std::hash::Hash,
{
    use std::collections::{HashSet, VecDeque};

    let reaches = |start: &str, target: &str| -> bool {
        let mut visited: HashSet<&str> = HashSet::new();
        let mut queue: VecDeque<&str> = VecDeque::new();
        if let Some(ps) = parent_map.get(start) {
            for p in ps {
                let p_str = p.borrow();
                if visited.insert(p_str) {
                    queue.push_back(p_str);
                }
            }
        }
        while let Some(curr) = queue.pop_front() {
            if curr == target {
                return true;
            }
            if let Some(ps) = parent_map.get(curr) {
                for p in ps {
                    let p_str = p.borrow();
                    if visited.insert(p_str) {
                        queue.push_back(p_str);
                    }
                }
            }
        }
        false
    };

    let mut pruned: HashSet<String> = HashSet::new();
    for code_key in surviving_codes {
        let code = code_key.borrow();
        let mut visited: HashSet<&str> = HashSet::new();
        let mut queue: VecDeque<&str> = VecDeque::new();
        if let Some(ps) = parent_map.get(code) {
            for p in ps {
                let p_str = p.borrow();
                if p_str != code && visited.insert(p_str) {
                    queue.push_back(p_str);
                }
            }
        }
        while let Some(anc) = queue.pop_front() {
            if anc != code && surviving_codes.contains(anc) && !reaches(anc, code) {
                pruned.insert(anc.to_string());
            }
            if let Some(ps) = parent_map.get(anc) {
                for p in ps {
                    let p_str = p.borrow();
                    if p_str != code && visited.insert(p_str) {
                        queue.push_back(p_str);
                    }
                }
            }
        }
    }
    pruned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_collect_pruned_ancestors_transitive_and_cycle_safe() {
        use std::collections::{HashMap, HashSet};

        // 1. 多跳传递闭包 A -> B -> C，其中 B 未存活，C 应被 A 剪枝
        let surviving: HashSet<String> = ["A", "C"].into_iter().map(String::from).collect();
        let mut parents: HashMap<String, HashSet<String>> = HashMap::new();
        parents.insert("A".into(), ["B".into()].into_iter().collect());
        parents.insert("B".into(), ["C".into()].into_iter().collect());
        let pruned = collect_pruned_ancestors(&surviving, &parents);
        assert!(pruned.contains("C"));
        assert!(!pruned.contains("A"));

        // 2. 二节点互环 X <-> Y 防互杀（均保留）
        let surviving_2cycle: HashSet<String> = ["X", "Y"].into_iter().map(String::from).collect();
        let mut parents_2cycle: HashMap<String, HashSet<String>> = HashMap::new();
        parents_2cycle.insert("X".into(), ["Y".into()].into_iter().collect());
        parents_2cycle.insert("Y".into(), ["X".into()].into_iter().collect());
        assert!(collect_pruned_ancestors(&surviving_2cycle, &parents_2cycle).is_empty());

        // 3. 三节点强连通环 P -> Q -> R -> P 防互杀，但环外祖先 ROOT 应被剪枝
        let surviving_3cycle: HashSet<String> =
            ["P", "Q", "R", "ROOT"].into_iter().map(String::from).collect();
        let mut parents_3cycle: HashMap<String, HashSet<String>> = HashMap::new();
        parents_3cycle.insert("P".into(), ["Q".into()].into_iter().collect());
        parents_3cycle.insert("Q".into(), ["R".into()].into_iter().collect());
        parents_3cycle.insert("R".into(), ["P".into(), "ROOT".into()].into_iter().collect());
        let pruned_3cycle = collect_pruned_ancestors(&surviving_3cycle, &parents_3cycle);
        assert_eq!(pruned_3cycle.len(), 1);
        assert!(pruned_3cycle.contains("ROOT"));
    }

    #[test]
    fn test_audio_transcribe_response_truncated_serde_default() {
        // 1. 旧版 JSON 缺少 truncated 字段时默认反序列化为 false
        let legacy_json = r#"{
            "file_path": "/tmp/sample.wav",
            "transcript": "hello world",
            "events": ["speech"],
            "language": "en",
            "duration_ms": 120
        }"#;
        let parsed_legacy: AudioTranscribeResponse =
            serde_json::from_str(legacy_json).expect("legacy AudioTranscribeResponse json");
        assert!(!parsed_legacy.truncated);

        // 2. 新版 JSON 显式传入 truncated = true 可正确还原
        let truncated_json = r#"{
            "file_path": "/tmp/long.mp3",
            "transcript": "trimmed",
            "events": [],
            "language": "zh",
            "duration_ms": 340,
            "audio_duration_sec": 60.0,
            "truncated": true
        }"#;
        let parsed_truncated: AudioTranscribeResponse =
            serde_json::from_str(truncated_json).expect("truncated AudioTranscribeResponse json");
        assert!(parsed_truncated.truncated);
        assert_eq!(parsed_truncated.audio_duration_sec, Some(60.0));

        // 3. 序列化输出必须包含 truncated 布尔字段
        let serialized = serde_json::to_value(&parsed_truncated).expect("serialize response");
        assert_eq!(serialized.get("truncated"), Some(&serde_json::Value::Bool(true)));
    }

    #[test]
    fn test_max_content_bytes_unlimited_and_overflow_safe() {
        let mut cfg = OmniConfig::default();
        assert_eq!(cfg.max_content_bytes(), 30 * 1024);

        cfg.max_content_size_kb = -1;
        assert_eq!(cfg.max_content_bytes(), usize::MAX);

        cfg.max_content_size_kb = 0;
        assert_eq!(cfg.max_content_bytes(), usize::MAX);

        cfg.max_content_size_kb = i32::MAX;
        assert_eq!(cfg.max_content_bytes(), (i32::MAX as usize).saturating_mul(1024));
    }

    #[test]
    fn test_request_overrides_shadow_global_cfg_without_model_ops() {
        let cfg = OmniConfig::default();
        let req: OmniPerceptionRequest = serde_json::from_str(
            r#"{
                "file_path": "/tmp/x.png",
                "max_content_size_kb": -1,
                "enable_image_ocr": false,
                "ocr_model_size": "small",
                "max_document_ocr_items": 0,
                "extract_pages": 2,
                "enable_office_cover": false,
                "enable_nsfw_perception": false,
                "enable_face_perception": false
            }"#,
        )
        .expect("deserialize overrides");

        let shadowed = cfg.with_request_overrides(&req);
        assert_eq!(shadowed.max_content_bytes(), usize::MAX);
        assert!(!shadowed.enable_image_ocr);
        assert_eq!(shadowed.ocr_model_size, "small");
        assert_eq!(shadowed.max_document_ocr_items, 0);
        assert_eq!(shadowed.extract_pages, 2);
        assert!(!shadowed.enable_office_cover);
        assert!(!shadowed.enable_nsfw_perception);
        assert!(!shadowed.enable_face_perception);
        // 全局 cfg 不被污染，双 OnceLock 槽位生命周期不受影响
        assert_eq!(cfg.max_content_size_kb, 30);
        assert!(cfg.enable_text_analysis);
    }

    #[test]
    fn test_invalid_ocr_model_size_falls_back_to_tiny() {
        let cfg = OmniConfig::default();
        let req: OmniPerceptionRequest = serde_json::from_str(
            r#"{"file_path":"/tmp/x.pdf","ocr_model_size":"medium"}"#,
        )
        .expect("deserialize request");
        assert_eq!(cfg.with_request_overrides(&req).ocr_model_size, "tiny");
    }

    /// 票 05 契约测试：TagChainItem A/B 两轴语义正交分离（漂移④终结）
    /// - A 轴：parent_codes 树状 DAG 多父数组
    /// - B 轴：via_parent_code 本次经由单值消歧锚
    #[test]
    fn test_tag_chain_item_ab_axis_separation() {
        let item = TagChainItem::new("builtin.image.cat", "猫", 0.95)
            .with_parent("builtin.image.animal")
            .with_via_parent("builtin.image.mammal");

        // 断言 A 轴与 B 轴取值独立，不再发生「一次值双写」
        assert_eq!(item.parent_codes, vec!["builtin.image.animal"]);
        assert_eq!(item.via_parent_code.as_deref(), Some("builtin.image.mammal"));

        // 序列化与反序列化验证
        let json_str = serde_json::to_string(&item).expect("序列化失败");
        assert!(json_str.contains("\"via_parent_code\":\"builtin.image.mammal\""));
        assert!(json_str.contains("\"parent_codes\":[\"builtin.image.animal\"]"));

        let deserialized: TagChainItem = serde_json::from_str(&json_str).expect("反序列化失败");
        assert_eq!(deserialized.via_parent_code, Some("builtin.image.mammal".to_string()));
        assert_eq!(deserialized.parent_codes, vec!["builtin.image.animal".to_string()]);
    }

    #[test]
    fn test_is_meaningful_asr_text() {
        // 1. 无意义标点与噪声文本 -> false
        assert!(!is_meaningful_asr_text("."));
        assert!(!is_meaningful_asr_text("..."));
        assert!(!is_meaningful_asr_text(" . "));
        assert!(!is_meaningful_asr_text("。"));
        assert!(!is_meaningful_asr_text("……"));
        assert!(!is_meaningful_asr_text("，。？！"));
        assert!(!is_meaningful_asr_text("---"));
        assert!(!is_meaningful_asr_text(""));
        assert!(!is_meaningful_asr_text("   \n\t  "));
        assert!(!is_meaningful_asr_text("【】（）"));

        // 2. 有效实质语义文本 -> true
        assert!(is_meaningful_asr_text("你好"));
        assert!(is_meaningful_asr_text("hello"));
        assert!(is_meaningful_asr_text("OK."));
        assert!(is_meaningful_asr_text("今天天气真好。"));
        assert!(is_meaningful_asr_text("123"));
        assert!(is_meaningful_asr_text("はい"));
        assert!(is_meaningful_asr_text("네"));
    }

    #[test]
    fn test_resolve_effective_text_asr_guard() {
        // ASR 仅为标点 "." 时，有效文本必须回落为空，杜绝无意义标点进入下游融合
        assert_eq!(resolve_effective_text("", None, Some(".")), "");
        assert_eq!(resolve_effective_text("", None, Some("...")), "");
        assert_eq!(resolve_effective_text("", None, Some(" 。 ")), "");

        // 正常 ASR 文本正常放行
        assert_eq!(
            resolve_effective_text("", None, Some("会议录音")),
            "会议录音"
        );
    }

    #[test]
    fn test_resolve_effective_text_skips_control_only_body() {
        // NUL 占位正文（.lnk 等无文本文件）不得被当作有效正文
        assert_eq!(resolve_effective_text("\0", None, None), "");
        assert_eq!(resolve_effective_text(" \0\u{1} ", None, None), "");

        // 无效正文必须回落到 OCR / ASR
        assert_eq!(
            resolve_effective_text("\0", Some("发票代码 12345678"), None),
            "发票代码 12345678"
        );
        assert_eq!(
            resolve_effective_text("\0", None, Some("会议录音")),
            "会议录音"
        );

        // 正常正文优先于 OCR 与 ASR
        assert_eq!(
            resolve_effective_text("# 合同\n条款正文", Some("封面文字"), Some("旁白")),
            "# 合同\n条款正文"
        );
    }

    #[test]
    fn test_multimodal_context_structural_signals_backward_compat_and_roundtrip() {
        // 旧版 JSON 缺少 structural_signals 字段：反序列化零 panic 且安全回落默认值
        let legacy_json = serde_json::json!({
            "file_path": "D:/docs/legacy.docx",
            "file_name": "legacy.docx",
            "mime_type": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "document_text": "正文",
            "ocr_text": null,
            "audio_transcript": null,
            "lrc_text": null,
            "visual_tags": [],
            "exif_metadata": {},
            "is_image": false,
            "is_video": false,
            "is_document": true,
            "is_audio_or_video": false,
            "language": "zh"
        });
        let parsed: MultimodalContext = serde_json::from_value(legacy_json).expect("legacy json deserialize");
        assert!(parsed.structural_signals.visual_subtype_code.is_none());
        assert!(parsed.structural_signals.headers.is_empty());
        assert!(parsed.structural_signals.sheet_names.is_empty());
        assert!(parsed.structural_signals.objective_entities.is_empty());
        assert_eq!(parsed.structural_signals.syntax_trait_mask, 0);

        // 含受控 Concept 与结构信号的往返序列化
        let mut ctx = parsed;
        ctx.structural_signals = StructuralSignals {
            visual_subtype_code: Some(concepts::Concept::摄影照片),
            table_banner_title: Some("2026年Q1财务预算总表".to_string()),
            headers: vec!["部门".to_string(), "预算金额".to_string()],
            sheet_names: vec!["汇总".to_string(), "研发部".to_string()],
            estimated_rows: Some(128),
            objective_entities: ObjectiveEntities {
                date: Some("2026-03-15".to_string()),
                org: Some("星火科技有限公司".to_string()),
                amount: Some("¥50,000.00".to_string()),
                doc_no: Some("HT-2026-001".to_string()),
                doc_type: Some("采购合同".to_string()),
                parties: vec!["星火科技有限公司".to_string()],
            },
            content_lang: Some("zh".to_string()),
            visual_tagging_vec_512: Some(vec![0.25; 4]),
            visual_encoder_id: Some("clip-v1".to_string()),
            syntax_trait_mask: 0x0105,
        };
        let encoded = serde_json::to_string(&ctx).expect("serialize");
        let decoded: MultimodalContext = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded.structural_signals.visual_subtype_code, Some(concepts::Concept::摄影照片));
        assert_eq!(decoded.structural_signals.table_banner_title.as_deref(), Some("2026年Q1财务预算总表"));
        assert_eq!(decoded.structural_signals.headers, vec!["部门", "预算金额"]);
        assert_eq!(decoded.structural_signals.sheet_names, vec!["汇总", "研发部"]);
        assert_eq!(decoded.structural_signals.objective_entities.amount.as_deref(), Some("¥50,000.00"));
        assert_eq!(decoded.structural_signals.syntax_trait_mask, 0x0105);
    }

    #[test]
    fn test_omni_video_chunk_rep_pts_sec_serde() {
        let chunk_with_rep = OmniVideoChunk {
            chunk_index: 0,
            start_sec: 10.0,
            end_sec: 15.0,
            vector: vec![0.1, 0.2],
            encoder_id: 4,
            asr_text: Some("sample".to_string()),
            sampling_interval_seconds: 1.0,
            rep_pts_sec: Some(12.5),
            meta: Some(serde_json::json!({
                "visual_tags": [{ "code": "omw.05751707.n", "name": "美食", "confidence": 0.88 }]
            })),
        };
        let json = serde_json::to_string(&chunk_with_rep).expect("serialize chunk");
        assert!(json.contains("\"rep_pts_sec\":12.5"));
        assert!(json.contains("\"visual_tags\""));
        let de: OmniVideoChunk = serde_json::from_str(&json).expect("deserialize chunk");
        assert_eq!(de.rep_pts_sec, Some(12.5));
        assert!(de.meta.is_some());

        // When rep_pts_sec is None, it should skip serialization
        let chunk_without_rep = OmniVideoChunk {
            chunk_index: 1,
            start_sec: 0.0,
            end_sec: 5.0,
            vector: vec![],
            encoder_id: 4,
            asr_text: None,
            sampling_interval_seconds: 1.0,
            rep_pts_sec: None,
            meta: None,
        };
        let json_none = serde_json::to_string(&chunk_without_rep).expect("serialize none");
        assert!(!json_none.contains("rep_pts_sec"));
        let de_none: OmniVideoChunk = serde_json::from_str(&json_none).expect("deserialize none");
        assert_eq!(de_none.rep_pts_sec, None);

        // Deserializing legacy JSON without rep_pts_sec should yield None
        let legacy_json = r#"{"chunk_index":2,"start_sec":0.0,"end_sec":4.0,"vector":[]}"#;
        let de_legacy: OmniVideoChunk = serde_json::from_str(legacy_json).expect("deserialize legacy");
        assert_eq!(de_legacy.rep_pts_sec, None);
    }
}

/// 依据受控 code 反查中文权威展示名 (Canonical Lemma)
///
/// 经 [`tag_identity::concept_from_code`] 桥接：`Concept` 注册表与别名表对同一概念
/// 存在 code 分歧（GH #719），直查 `from_code` 会静默落空、展示名退化成裸 slug。
#[inline(always)]
pub fn get_canonical_concept_name(code: &str) -> Option<&'static str> {
    tag_identity::concept_from_code(code).map(|item: concepts::Concept| item.zh_name())
}

/// 核心受控根维度强类型枚举集合（全系统顶级受控根维度，SSOT 事实源: file-dimension-source.ts / concepts.rs 自动派生）
pub use concepts::TOP_ROOT_CONCEPTS as ROOT_DIMENSION_CONCEPTS;

/// 判定指定 code 是否为受控根维度（Spec v2.4 §2.5 Slice 1E：静态有序切片二分 + 反演动态/静态根码集，0 次穿透 `tag_display`）
#[inline]
pub fn is_root_dimension(code: &str) -> bool {
    let clean = code.trim();
    if concepts::TOP_ROOT_STATIC_CODES.binary_search(&clean).is_ok() {
        return true;
    }
    if let Some(idx) = tag_identity::current_alias_index() {
        return idx.is_top_root_alias_code(clean);
    }
    if concepts::Concept::from_code(clean).is_some() {
        return false;
    }
    tag_identity::code_to_canonical_zh()
        .get(clean)
        .and_then(|zh| concepts::Concept::from_zh(zh.trim()))
        .is_some_and(|concept| concept.is_top_root())
}

pub use tag_identity::{concept_from_language_code, detect_fact_language, is_image_exclusive_concept, is_image_exclusive_tag};

/// 判定扩展名是否属于视频大类（与桌面端 CATEGORY_EXT_MAP[FileCategory.VIDEO] 对齐的 20 种格式）
pub fn is_video_ext(ext: &str) -> bool {
    let clean = ext.trim_start_matches('.').to_ascii_lowercase();
    matches!(
        clean.as_str(),
        "mp4" | "mkv" | "mov" | "avi" | "wmv" | "flv" | "webm"
            | "m4v" | "mpeg" | "mpg" | "3gp" | "ogv" | "rm" | "rmvb"
            | "asf" | "vob" | "f4v" | "m2ts" | "mxf" | "dv"
    )
}

/// 判定扩展名是否属于音频大类（与桌面端 CATEGORY_EXT_MAP[FileCategory.AUDIO] 对齐的 26 种格式）
pub fn is_audio_ext(ext: &str) -> bool {
    let clean = ext.trim_start_matches('.').to_ascii_lowercase();
    matches!(
        clean.as_str(),
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "wma"
            | "aiff" | "opus" | "ape" | "dsd" | "dsf" | "dff" | "mqa"
            | "ac3" | "dts" | "ra" | "au" | "snd" | "caf" | "amr"
            | "3ga" | "mid" | "midi" | "weba" | "oga"
    )
}

/// 实体准入最低置信度门槛（omni-text / omni-server 单点对齐，见 retrieval-engine-anti-false-positive-hardening-spec.md §3.1）
pub const ENTITY_ADMISSIBLE_MIN_CONF: f32 = 0.80;

/// 正文散文偶现提及实体置信度（BodyProseZone Mention，显式低于 0.80 准入门禁与 SlotEngine 0.70 门槛）
pub const ENTITY_MENTION_CONF: f32 = 0.55;

/// 非办公源码/配置/日志扩展名封闭清单（小写无点，44 项）
pub const NON_OFFICE_EXTENSIONS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs",
    "py", "go", "java", "kt", "c", "cpp", "cc", "h", "hpp", "cs", "rb", "php", "swift", "dart",
    "sh", "bash", "zsh", "ps1", "bat", "cmd", "sql",
    "json", "jsonc", "jsonl", "yaml", "yml", "toml", "ini", "cfg", "conf", "env", "xml",
    "log", "lock",
];

/// 判定扩展名是否属于非办公源码/配置/日志类（忽略大小写与前导点号）
pub fn is_non_office_ext(ext: &str) -> bool {
    let clean = ext.trim_start_matches('.').to_ascii_lowercase();
    NON_OFFICE_EXTENSIONS.contains(&clean.as_str())
}

/// 物理文件类型大类、物理形态细分与 14 个扩展名维度的静态受控码点查集合（L2 正向 Code 点查范式，零自然语言数组）
static PHYSICAL_FILE_TYPE_AND_DIM_CODES: std::sync::LazyLock<
    std::collections::HashSet<&'static str>,
> = std::sync::LazyLock::new(|| {
    use crate::concepts::Concept;
    std::collections::HashSet::from([
        // 文件类型根维度及其历史驼峰别名
        Concept::文件类型.code(),
        "builtin.fileType",
        // 15 个物理文件类型大类根节点
        Concept::图片.code(),
        Concept::视频.code(),
        Concept::音频.code(),
        Concept::文档.code(),
        Concept::文本.code(),
        Concept::源代码.code(),
        Concept::压缩包.code(),
        Concept::电子书.code(),
        Concept::字体.code(),
        Concept::程序.code(),
        Concept::系统文件.code(),
        Concept::数据库.code(),
        Concept::应用数据.code(),
        Concept::磁盘映像.code(),
        Concept::模型.code(),
        // 14 个物理形态细分维度（模型无细分维度，严禁伪码）
        Concept::图片细分.code(),
        Concept::视频细分.code(),
        Concept::音频细分.code(),
        Concept::文档细分.code(),
        Concept::文本细分.code(),
        Concept::源代码细分.code(),
        Concept::压缩包细分.code(),
        Concept::电子书细分.code(),
        Concept::字体细分.code(),
        Concept::程序细分.code(),
        Concept::系统文件细分.code(),
        Concept::数据库细分.code(),
        Concept::应用数据细分.code(),
        Concept::磁盘映像细分.code(),
        // 14 个物理扩展名维度
        Concept::图片扩展名.code(),
        Concept::视频扩展名.code(),
        Concept::音频扩展名.code(),
        Concept::文档扩展名.code(),
        Concept::文本扩展名.code(),
        Concept::源代码扩展名.code(),
        Concept::压缩包扩展名.code(),
        Concept::电子书扩展名.code(),
        Concept::字体扩展名.code(),
        Concept::程序扩展名.code(),
        Concept::系统文件扩展名.code(),
        Concept::数据库扩展名.code(),
        Concept::应用数据扩展名.code(),
        Concept::磁盘映像扩展名.code(),
    ])
});

/// $O(1)$ 零拷贝判定受控码是否属于物理文件类型大类、物理形态细分、物理扩展名维度或受控物理扩展名叶子（Spec §4.3）
///
/// - 一级：命中静态 `LazyLock<HashSet<&'static str>>`（~45 个 `Concept::*.code()`，零堆膨胀）；
/// - 二级：对 `builtin.<ext>` 直接调用编译期跳转表 `ExtensionTopologyResolver::resolve_ext_dim(ext, None)`，与 `extension_topology.rs` 100% 同源零漂移。
pub fn is_physical_file_type_or_extension_code(code: &str) -> bool {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return false;
    }
    if PHYSICAL_FILE_TYPE_AND_DIM_CODES.contains(trimmed) {
        return true;
    }
    if let Some(ext) = trimmed.strip_prefix("builtin.") {
        if !ext.is_empty()
            && !ext.starts_with('.')
            && !ext.bytes().any(|b| b.is_ascii_whitespace())
        {
            return ExtensionTopologyResolver::resolve_ext_dim(ext, None).is_some();
        }
    }
    false
}

/// 带文件类型门禁的维度策略仲裁包装层（含物理文件类型/扩展名防回弹守卫，Spec §4.3）
///
/// 显式遮蔽 `pub use dimension_policies_generated::*;` 导出的同名底层函数：
/// 凡命中 `is_physical_file_type_or_extension_code(&tag.code)` 且被文件类型门禁否决
/// （或降级至 `builtin.content_tags` + `code_path == None`）的标签，直接从返回列表移除；
/// 普通非物理语义标签保持既有降级策略。
pub fn arbitrate_tags_by_dimension_policies_for_file_type(
    tags: Vec<TagChainItem>,
    policies: &std::collections::HashMap<String, DimensionExecutionPolicy>,
    file_type: Option<&str>,
) -> Vec<TagChainItem> {
    let content_tags_code = crate::concepts::Concept::内容标签.code();
    let mut arbitrated =
        dimension_policies_generated::arbitrate_tags_by_dimension_policies_for_file_type(
            tags, policies, file_type,
        );
    if file_type.is_some_and(|ft| !ft.trim().is_empty()) {
        arbitrated.retain(|tag| {
            let is_downgraded_physical = is_physical_file_type_or_extension_code(&tag.code)
                && tag.via_parent_code.as_deref() == Some(content_tags_code)
                && tag.code_path.is_none();
            !is_downgraded_physical
        });
    }
    arbitrated
}

#[cfg(test)]
mod slice_1e_concept_and_root_tests {
    use super::*;
    use crate::concepts::{Concept, CODE_TABLE, TOP_ROOT_CONCEPTS, TOP_ROOT_STATIC_CODES, ZH_TABLE};
    use crate::tag_alias_index::TagAliasBuilder;

    #[test]
    fn static_tables_are_strictly_utf8_sorted_and_exhaustive() {
        assert!(!ZH_TABLE.is_empty());
        assert!(!CODE_TABLE.is_empty());
        assert!(TOP_ROOT_STATIC_CODES.len() >= TOP_ROOT_CONCEPTS.len() + 1);

        assert!(
            ZH_TABLE.windows(2).all(|w| w[0].0 < w[1].0),
            "ZH_TABLE 必须严格按 UTF-8 字节序递增且零重复键"
        );
        assert!(
            CODE_TABLE.windows(2).all(|w| w[0].0 < w[1].0),
            "CODE_TABLE 必须严格按 UTF-8 字节序递增且零重复键"
        );
        assert!(
            TOP_ROOT_STATIC_CODES.windows(2).all(|w| w[0] < w[1]),
            "TOP_ROOT_STATIC_CODES 必须严格按 UTF-8 字节序递增且零重复键"
        );

        for &(zh, expected) in ZH_TABLE {
            assert_eq!(Concept::from_zh(zh), Some(expected), "ZH_TABLE 未精确命中: {zh}");
        }
        for &(code, expected) in CODE_TABLE {
            assert_eq!(Concept::from_code(code), Some(expected), "CODE_TABLE 未精确命中: {code}");
        }
        assert_eq!(Concept::from_code("omw.99999999.n"), None);
        assert_eq!(Concept::from_code("hownet.999999999999.n"), None);
        assert_eq!(Concept::from_zh("__nonexistent_concept_zh__"), None);
    }

    #[test]
    fn root_dimension_static_trim_and_non_root_boundaries() {
        assert!(is_root_dimension("builtin.fileType"));
        assert!(is_root_dimension("  builtin.fileType \t "));
        for &concept in TOP_ROOT_CONCEPTS {
            assert!(is_root_dimension(concept.code()), "顶级根维度应返回 true: {}", concept.code());
            assert!(
                is_root_dimension(&format!(" {} ", concept.code())),
                "带首尾空白的顶级根维度应返回 true: {}",
                concept.code()
            );
        }
        assert!(!is_root_dimension("omw.99999999.n"));
        assert!(!is_root_dimension("_ext.custom_tag.12345678"));
        assert!(!is_root_dimension("user.my_tag"));
    }

    #[test]
    fn alias_index_top_root_inversion_preserves_gh719_static_and_shadow_semantics() {
        // 1. GH #719：仅存在于动态 TagAliasIndex 的顶层根别名码（不在 CODE_TABLE 中）
        let dyn_root_code = "omw.77777771.n";
        let dyn_non_root_code = "omw.77777772.n";
        assert!(Concept::from_code(dyn_root_code).is_none());

        let mut builder = TagAliasBuilder::new();
        builder.push_lang(
            "zh",
            vec![
                ("作者".to_string(), dyn_root_code.to_string(), true),
                ("图片".to_string(), dyn_non_root_code.to_string(), true),
            ],
        );
        let snap = builder.snapshot();
        assert!(snap.is_top_root_alias_code(dyn_root_code));
        assert!(!snap.is_top_root_alias_code(dyn_non_root_code));

        // 2. 安装空/部分 TagAliasIndex 时，仅存在于静态 code_to_canonical_zh()（非 CODE_TABLE）的顶层根别名仍应命中
        let static_root_alias = tag_identity::code_to_canonical_zh()
            .iter()
            .find(|(code, zh)| {
                Concept::from_code(code.trim()).is_none()
                    && Concept::from_zh(zh.trim()).is_some_and(|concept| concept.is_top_root())
            })
            .map(|(code, _)| code.clone());
        let empty_idx = TagAliasBuilder::new().finish();
        if let Some(ref static_code) = static_root_alias {
            assert!(
                empty_idx.is_top_root_alias_code(static_code.trim()),
                "空/部分 TagAliasIndex 下静态顶层根别名仍应返回 true: {static_code}"
            );

            // 3. 动态 TagAliasIndex 将静态顶层根别名覆盖（shadow）为非根中文规范名时，必须返回 false
            let mut shadow_builder = TagAliasBuilder::new();
            shadow_builder.push_lang(
                "zh",
                vec![("图片".to_string(), static_code.clone(), true)],
            );
            let shadow_idx = shadow_builder.finish();
            assert!(
                !shadow_idx.is_top_root_alias_code(static_code.trim()),
                "动态表覆盖为非根规范名后必须返回 false: {static_code}"
            );

            // 3b. 动态规范名仅等于自身 code（含首尾空白）时不应 shadow 静态顶层根别名
            let mut self_name_builder = TagAliasBuilder::new();
            self_name_builder.push_lang(
                "zh",
                vec![(format!(" {} ", static_code.trim()), static_code.clone(), true)],
            );
            let self_name_idx = self_name_builder.finish();
            assert!(
                self_name_idx.is_top_root_alias_code(static_code.trim()),
                "动态规范名修剪后等于 code 自身时不应 shadow 静态顶层根别名: {static_code}"
            );
        }

        // 4. 静态 CODE_TABLE 非根概念优先级高于动态别名表：即使动态表映射到顶级根中文名也不得提升为根维度
        let non_root_static_code = Concept::摄影照片.code();
        assert!(!Concept::摄影照片.is_top_root());
        let mut override_static_builder = TagAliasBuilder::new();
        override_static_builder.push_lang(
            "zh",
            vec![("作者".to_string(), non_root_static_code.to_string(), true)],
        );
        let override_static_idx = override_static_builder.finish();
        assert!(
            !override_static_idx.is_top_root_alias_code(non_root_static_code),
            "静态 CODE_TABLE 非根码不得被动态别名表提升为顶级根维度: {non_root_static_code}"
        );

        // 5. 热重载切换：新索引不含旧动态根码时立即失效
        let finished = builder.finish();
        assert!(finished.is_top_root_alias_code(dyn_root_code));
        assert!(!empty_idx.is_top_root_alias_code(dyn_root_code));
    }
}

#[cfg(test)]
mod file_type_gating_hardening_tests {
    use super::*;
    use crate::concepts::Concept;

    #[test]
    fn test_is_physical_file_type_or_extension_code_primitives_and_boundaries() {
        // 物理根/大类/细分/扩展名维度全部返回 true
        for &concept in &[
            Concept::文件类型,
            Concept::图片,
            Concept::视频,
            Concept::音频,
            Concept::文档,
            Concept::文本,
            Concept::源代码,
            Concept::压缩包,
            Concept::电子书,
            Concept::字体,
            Concept::程序,
            Concept::系统文件,
            Concept::数据库,
            Concept::应用数据,
            Concept::磁盘映像,
            Concept::模型,
            Concept::图片细分,
            Concept::文档细分,
            Concept::应用数据细分,
            Concept::磁盘映像细分,
            Concept::文档扩展名,
            Concept::程序扩展名,
            Concept::源代码扩展名,
            Concept::应用数据扩展名,
        ] {
            assert!(
                is_physical_file_type_or_extension_code(concept.code()),
                "物理类型/维度受控码应返回 true: {}",
                concept.code()
            );
        }

        // 受控物理扩展名叶子及多义 .ts 返回 true
        for code in &[
            "builtin.doc",
            "builtin.ts",
            "builtin.mp3",
            "builtin.jpg",
            "builtin.lnk",
            "builtin.pdf",
            "builtin.rs",
            "  builtin.doc  ",
        ] {
            assert!(
                is_physical_file_type_or_extension_code(code),
                "物理扩展名码应返回 true: {code}"
            );
        }

        // 纯内容语义码、未受控扩展码与非法格式返回 false
        for code in &[
            Concept::动作.code(),
            Concept::摄影照片.code(),
            Concept::内容标签.code(),
            Concept::题材.code(),
            "_ext.custom_tag.12345678",
            "user.manual_tag",
            "builtin.nonexistent_ext_xyz",
            "builtin..doc",
            "builtin. doc",
            "builtin.",
            "",
        ] {
            assert!(
                !is_physical_file_type_or_extension_code(code),
                "非物理语义码或非法格式应返回 false: {code}"
            );
        }
    }

    #[test]
    fn test_ci_cross_end_consistency_with_controlled_concepts_json() {
        // 定位 monorepo 中只读 SSOT 文件 apps/desktop/pro/packages/shared/resources/controlled-concepts.json
        // 零自过滤全量校验 controlled-concepts.json 中所有 parentName 以 "扩展名" 结尾的受控扩展名概念
        let controlled_concepts_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../desktop/pro/packages/shared/resources/controlled-concepts.json");
        let cc_raw = std::fs::read_to_string(&controlled_concepts_path)
            .expect("必须能读取 controlled-concepts.json");
        let cc_json: serde_json::Value =
            serde_json::from_str(&cc_raw).expect("controlled-concepts.json 必须为合法 JSON");
        let cc_map = cc_json
            .as_object()
            .expect("controlled-concepts.json 顶层必须为对象");

        let mut checked_controlled = 0usize;
        let mut missing_codes = Vec::new();
        for (name, detail) in cc_map {
            let parent_name = detail.get("parentName").and_then(|v| v.as_str()).unwrap_or("");
            if !parent_name.ends_with("扩展名") {
                continue;
            }
            let code = detail
                .get("code")
                .and_then(|v| v.as_str())
                .expect("扩展名概念必须含 code 字段");
            checked_controlled += 1;
            if !is_physical_file_type_or_extension_code(code) {
                missing_codes.push(format!("{name} ({code}, parent={parent_name})"));
            }
        }
        assert!(
            missing_codes.is_empty(),
            "controlled-concepts.json 中存在未被 is_physical_file_type_or_extension_code 识别的物理扩展名概念: {:?}",
            missing_codes
        );
        assert!(
            checked_controlled >= 330,
            "受控扩展名全量对拍覆盖数过低: {checked_controlled}"
        );
        // 显式锁定多义 .ts、事故样本 .doc 以及此前遗漏的 .torrent / .tsx
        assert!(is_physical_file_type_or_extension_code("builtin.ts"));
        assert!(is_physical_file_type_or_extension_code("builtin.doc"));
        assert!(is_physical_file_type_or_extension_code("builtin.torrent"));
        assert!(is_physical_file_type_or_extension_code("builtin.tsx"));
    }

    #[test]
    fn test_application_executable_decoupled_and_unknown_fail_closed() {
        let policies = get_default_dimension_policies();

        // 1. application 与 executable 彻底解耦，互不放行
        assert!(!is_file_type_applicable(
            &["executable".to_string()],
            "application"
        ));
        assert!(!is_file_type_applicable(
            &["application".to_string()],
            "executable"
        ));
        if let Some(prog_ext) = policies.get(Concept::程序扩展名.code()) {
            assert!(
                !is_file_type_applicable(&prog_ext.applicable_file_types, "application"),
                ".lnk (application) 不得命中 program_extensions"
            );
            assert!(
                is_file_type_applicable(&prog_ext.applicable_file_types, "executable"),
                "executable 应正常命中 program_extensions"
            );
        }
        if let Some(op_plat) = policies.get("builtin.operating_platform") {
            assert!(
                !is_file_type_applicable(&op_plat.applicable_file_types, "application"),
                ".lnk (application) 不得命中 operating_platform"
            );
        }

        // 2. unknown 分类放行通用 ["*"] 维度，对受限媒体维度 Fail-Closed
        assert!(is_file_type_applicable(&["*".to_string()], "unknown"));
        assert!(!is_file_type_applicable(
            &["document".to_string()],
            "unknown"
        ));
        assert!(!is_file_type_applicable(
            &["image".to_string(), "video".to_string()],
            "unknown"
        ));
        if let Some(content_tags) = policies.get(Concept::内容标签.code()) {
            assert!(
                is_file_type_applicable(&content_tags.applicable_file_types, "unknown"),
                "unknown 应对通用 ['*'] 内容维度 builtin.content_tags 放行"
            );
        }
        if let Some(purpose) = policies.get(Concept::文件用途.code()) {
            assert!(
                is_file_type_applicable(&purpose.applicable_file_types, "unknown"),
                "unknown 应对通用 ['*'] 内容维度 builtin.file_purpose 放行"
            );
        }
        if let Some(doc_ext) = policies.get(Concept::文档扩展名.code()) {
            assert!(
                !is_file_type_applicable(&doc_ext.applicable_file_types, "unknown"),
                "unknown 应对受限文档扩展名维度 Fail-Closed"
            );
        }
        if let Some(img_sub) = policies.get(Concept::图片细分.code()) {
            assert!(
                !is_file_type_applicable(&img_sub.applicable_file_types, "unknown"),
                "unknown 应对受限图片细分维度 Fail-Closed"
            );
        }
    }

    #[test]
    fn test_arbitration_drops_rejected_physical_codes_without_content_tags_rebound() {
        let policies = get_default_dimension_policies();
        let tags = vec![
            // 被 application 门禁否决的物理扩展名码：必须直接丢弃（0 条降级至 builtin.content_tags）
            TagChainItem {
                code: "builtin.doc".to_string(),
                name: "doc".to_string(),
                confidence: 0.92,
                via_parent_code: Some(Concept::文档扩展名.code().to_string()),
                parent_codes: vec![Concept::文档扩展名.code().to_string()],
                code_path: Some(format!(
                    "/{}/{}/{}/builtin.doc",
                    Concept::文件类型.code(),
                    Concept::文档.code(),
                    Concept::文档扩展名.code()
                )),
                ..Default::default()
            },
            // 被 application 门禁否决的物理形态细分码：必须直接丢弃
            TagChainItem {
                code: Concept::文档.code().to_string(),
                name: Concept::文档.zh_name().to_string(),
                confidence: 0.90,
                via_parent_code: Some(Concept::文档细分.code().to_string()),
                parent_codes: vec![Concept::文档细分.code().to_string()],
                ..Default::default()
            },
            // 普通非物理开放语义标签（游戏类型下的「动作」）：在 application 下仍保持既有降级至 builtin.content_tags 策略
            TagChainItem {
                code: Concept::动作.code().to_string(),
                name: Concept::动作.zh_name().to_string(),
                confidence: 0.85,
                via_parent_code: Some(Concept::游戏类型.code().to_string()),
                parent_codes: vec![Concept::游戏类型.code().to_string()],
                code_path: Some(format!(
                    "/{}/{}/{}/{}",
                    Concept::文件用途.code(),
                    Concept::游戏娱乐.code(),
                    Concept::游戏类型.code(),
                    Concept::动作.code()
                )),
                ..Default::default()
            },
        ];

        let out = arbitrate_tags_by_dimension_policies_for_file_type(
            tags,
            &policies,
            Some("application"),
        );

        assert!(
            !out.iter().any(|t| t.code == "builtin.doc"),
            "被否决的物理扩展名码 builtin.doc 必须直接丢弃，严禁降级回弹"
        );
        assert!(
            !out.iter().any(|t| t.code == Concept::文档.code()),
            "被否决的物理文件类型码必须直接丢弃"
        );
        let action_tag = out
            .iter()
            .find(|t| t.code == Concept::动作.code())
            .expect("普通非物理开放语义标签应保留并降级至 builtin.content_tags");
        assert_eq!(
            action_tag.via_parent_code.as_deref(),
            Some(Concept::内容标签.code())
        );
        assert!(action_tag.code_path.is_none());
    }

    #[test]
    fn test_manga_file_type_gating_and_arbitration_parity() {
        let policies = get_default_dimension_policies();

        // 1. manga 门禁规则与 TS controlled-topology.ts 对齐：放行 image / ebook / archive，拦截 audio
        assert!(is_file_type_applicable(&["image".to_string()], "manga"));
        assert!(is_file_type_applicable(&["ebook".to_string()], "manga"));
        assert!(is_file_type_applicable(&["archive".to_string()], "manga"));
        assert!(!is_file_type_applicable(&["audio".to_string()], "manga"));

        // 2. 仲裁器对 Some("manga") 放行视觉/漫画受控维度，不降级至 builtin.content_tags
        let img_sub_dim = Concept::图片细分.code().to_string();
        let comic_dim = "builtin.comic_categories".to_string();
        let comic_tag_code = "builtin.shonen_manga".to_string();
        let tags = vec![
            TagChainItem {
                code: Concept::摄影照片.code().to_string(),
                name: Concept::摄影照片.zh_name().to_string(),
                confidence: 0.88,
                via_parent_code: Some(img_sub_dim.clone()),
                parent_codes: vec![img_sub_dim.clone()],
                code_path: Some(format!(
                    "/{}/{}/{}/{}",
                    Concept::文件类型.code(),
                    Concept::图片.code(),
                    Concept::图片细分.code(),
                    Concept::摄影照片.code()
                )),
                ..Default::default()
            },
            TagChainItem {
                code: comic_tag_code.clone(),
                name: "少年漫".to_string(),
                confidence: 0.91,
                via_parent_code: Some(comic_dim.clone()),
                parent_codes: vec![comic_dim.clone()],
                code_path: Some(format!("/{}/{}", comic_dim, comic_tag_code)),
                ..Default::default()
            },
        ];

        let out = arbitrate_tags_by_dimension_policies_for_file_type(tags, &policies, Some("manga"));

        let visual_tag = out
            .iter()
            .find(|t| t.code == Concept::摄影照片.code())
            .expect("manga 应放行视觉受控维度图片细分下的标签");
        assert_eq!(
            visual_tag.via_parent_code.as_deref(),
            Some(img_sub_dim.as_str()),
            "视觉受控维度标签在 manga 下不得降级至 builtin.content_tags"
        );
        assert!(visual_tag.code_path.is_some());

        let manga_tag = out
            .iter()
            .find(|t| t.code == comic_tag_code)
            .expect("manga 应放行漫画分类受控维度下的标签");
        assert_eq!(
            manga_tag.via_parent_code.as_deref(),
            Some(comic_dim.as_str()),
            "漫画受控维度标签在 manga 下不得降级至 builtin.content_tags"
        );
        assert!(manga_tag.code_path.is_some());
    }
}




