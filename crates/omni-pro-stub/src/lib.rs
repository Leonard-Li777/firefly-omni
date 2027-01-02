use omni_core::{DuplicateScanRequest, DuplicateScanResponse, OmniDuplicateGroup};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub fn is_pro_enabled() -> bool {
    false
}

pub fn is_text_nsfw_l3_ready() -> bool {
    false
}

pub fn register_pro_decision_scorer() {}

pub fn register_pro_decision_bundle_loader() {}

pub mod pro_handshake {
    use omni_core::decision_runtime::Zeroizing;
    use tokio::io::{AsyncRead, BufReader};

    pub struct ProHandshakeResult {
        pub session_token: Zeroizing<[u8; 32]>,
        pub effective_master_key: Zeroizing<[u8; 32]>,
        pub ack_hex: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ProHandshakeError;

    pub async fn run_startup_handshake<R: AsyncRead + Unpin>(
        _reader: &mut BufReader<R>,
        _pro_handshake_stdio: bool,
    ) -> Result<ProHandshakeResult, ProHandshakeError> {
        Err(ProHandshakeError)
    }

    pub fn exit_on_handshake_failure(_err: &ProHandshakeError) -> ! {
        std::process::exit(78);
    }

    pub fn verify_session_token_hex(_candidate_hex: &str, _expected_raw: &[u8; 32]) -> bool {
        false
    }
}

pub use pro_handshake::{
    exit_on_handshake_failure, run_startup_handshake, verify_session_token_hex, ProHandshakeError,
    ProHandshakeResult,
};

pub fn register_pro_provenance_provider() {}

pub fn register_pro_windows_memory_probe() {}

pub fn try_run_preflight_batch_from_env_args() -> Option<i32> {
    None
}

pub mod geo {
    use super::*;

    #[derive(Debug, Clone, Copy, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct GeoQueryPoint {
        pub latitude: f64,
        pub longitude: f64,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[serde(rename_all = "camelCase")]
    pub struct GeoPlaceResult {
        pub found: bool,
        pub country: Option<String>,
        pub province: Option<String>,
        pub city: Option<String>,
        pub distance_km: Option<f64>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ReverseOutcome {
        pub available: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub dataset_version: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub results: Option<Vec<GeoPlaceResult>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub reason: Option<String>,
    }

    pub struct GeoService;

    impl GeoService {
        pub fn unavailable() -> Self {
            Self
        }
        pub fn from_path<P: AsRef<std::path::Path>>(_path: P) -> Self {
            Self
        }
        pub fn is_available(&self) -> bool {
            false
        }
        pub fn reverse(
            &self,
            _points: &[GeoQueryPoint],
            _lang: Option<&str>,
            _max_city_km: Option<f64>,
            _max_any_km: Option<f64>,
        ) -> ReverseOutcome {
            ReverseOutcome {
                available: false,
                dataset_version: None,
                results: None,
                reason: Some(String::from("Open-core mode: omni-pro not present")),
            }
        }
    }

    pub fn discover_dataset_path() -> Option<std::path::PathBuf> {
        None
    }
}

pub mod cleanup {
    use super::*;

    pub struct OmniCleanup;

    impl OmniCleanup {
        pub fn init() {}

        pub fn scan(
            _req: &DuplicateScanRequest,
            _stop_flag: &Arc<AtomicBool>,
        ) -> DuplicateScanResponse {
            DuplicateScanResponse {
                success: false,
                total_scanned: 0,
                duplicate_groups: Vec::new(),
                total_redundant_files: 0,
                total_freed_bytes: 0,
                duration_ms: 0,
            }
        }

        pub fn scan_streaming<FG, FP>(
            _req: &DuplicateScanRequest,
            _stop_flag: &Arc<AtomicBool>,
            _on_group: FG,
            _on_progress: FP,
        ) -> DuplicateScanResponse
        where
            FG: Fn(&OmniDuplicateGroup) + Send + Sync + 'static,
            FP: Fn(usize, usize, &str) + Send + Sync + 'static,
        {
            DuplicateScanResponse {
                success: false,
                total_scanned: 0,
                duplicate_groups: Vec::new(),
                total_redundant_files: 0,
                total_freed_bytes: 0,
                duration_ms: 0,
            }
        }

        pub fn execute_fix(
            _action: &str,
            _paths: Vec<String>,
        ) -> (usize, usize, Vec<String>, Vec<String>) {
            (0, 0, Vec::new(), vec!["Open-core mode: omni-cleanup not present".to_string()])
        }
    }

    pub type CzkawkaBridge = OmniCleanup;
}

pub mod cover {
    use omni_core::{CoverMeta, DesignMetadata, LayerErrorCode, ProCoverGate};
    use std::path::Path;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum RepresentativeSource {
        EmbeddedPreview,
        NativeRaster,
        OffscreenSnapshot,
        PluginFallback,
    }

    #[must_use]
    pub struct RepresentativeImage {
        pub image: image::DynamicImage,
        pub source: RepresentativeSource,
        pub color_space: &'static str,
        pub page_index: u32,
        pub original_width: Option<u32>,
        pub original_height: Option<u32>,
        pub design_meta: Option<DesignMetadata>,
    }

    impl RepresentativeImage {
        pub fn into_webp(self, _max_edge: u16, _quality: u8) -> anyhow::Result<Vec<u8>> {
            anyhow::bail!("Open-core mode: cover extraction requires omni-pro");
        }

        pub fn into_webp_with_meta(
            self,
            _max_edge: u16,
            _file_fingerprint: Option<String>,
        ) -> Result<(Vec<u8>, CoverMeta), LayerErrorCode> {
            Err(LayerErrorCode::COVER_UNAVAILABLE)
        }
    }

    #[derive(Debug, Clone)]
    pub enum CoverError {
        NoPreview { design_meta: Option<DesignMetadata> },
        Layer(LayerErrorCode, String),
        UnsupportedFormat(String),
    }

    impl std::fmt::Display for CoverError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::NoPreview { .. } => write!(f, "无内嵌预览图"),
                Self::Layer(code, msg) => write!(f, "{}: {}", code.as_str(), msg),
                Self::UnsupportedFormat(ext) => write!(f, "不支持的格式: .{}", ext),
            }
        }
    }

    impl std::error::Error for CoverError {}

    pub struct CoverRenderer;

    impl CoverRenderer {
        pub fn render_representative_image<P: AsRef<Path>>(
            _file_path: P,
            _allow_libreoffice: bool,
        ) -> Result<RepresentativeImage, CoverError> {
            Err(CoverError::Layer(
                LayerErrorCode::COVER_UNAVAILABLE,
                "Open-core mode: cover extraction requires omni-pro".to_string(),
            ))
        }

        pub fn render_cover<P: AsRef<Path>>(_file_path: P) -> anyhow::Result<Vec<u8>> {
            anyhow::bail!("Open-core mode: cover extraction requires omni-pro");
        }

        pub fn render_cover_with_options<P: AsRef<Path>>(
            _file_path: P,
            _allow_libreoffice: bool,
        ) -> anyhow::Result<Vec<u8>> {
            anyhow::bail!("Open-core mode: cover extraction requires omni-pro");
        }

        pub fn render_cover_with_meta<P: AsRef<Path>>(
            _file_path: P,
            _max_edge: u16,
            _allow_libreoffice: bool,
            _file_fingerprint: Option<String>,
        ) -> Result<(Vec<u8>, CoverMeta), CoverError> {
            Err(CoverError::Layer(
                LayerErrorCode::COVER_UNAVAILABLE,
                "Open-core mode: cover extraction requires omni-pro".to_string(),
            ))
        }

        pub fn render_pdf_page_images<P: AsRef<Path>>(
            _file_path: P,
            _max_pages: usize,
        ) -> anyhow::Result<Vec<image::DynamicImage>> {
            Ok(Vec::new())
        }

        pub fn render_pdf_page_png_buffers<P: AsRef<Path>>(
            _file_path: P,
            _max_pages: usize,
        ) -> anyhow::Result<Vec<Vec<u8>>> {
            Ok(Vec::new())
        }
    }

    pub fn raw_to_webp(
        _samples: &[u8],
        _width: u32,
        _height: u32,
        _channels: u8,
    ) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("Open-core mode: cover extraction requires omni-pro");
    }

    pub const WORKER_RETRY_AFTER_SECS: u64 = 300;

    #[derive(Debug, Clone)]
    pub enum WorkerDispatchError {
        PoolUnavailable(String),
        WorkerCrash(String),
        Decoder {
            code: omni_core::LayerErrorCode,
            message: String,
            design_meta: Option<omni_core::DesignMetadata>,
        },
    }

    impl WorkerDispatchError {
        pub fn code(&self) -> omni_core::LayerErrorCode {
            match self {
                Self::PoolUnavailable(_) => omni_core::LayerErrorCode::COVER_UNAVAILABLE,
                Self::WorkerCrash(_) => omni_core::LayerErrorCode::DECODE_WORKER_CRASH,
                Self::Decoder { code, .. } => *code,
            }
        }
        pub fn is_pool_unavailable(&self) -> bool {
            matches!(self, Self::PoolUnavailable(_))
        }
        pub fn message(&self) -> String {
            match self {
                Self::PoolUnavailable(m) | Self::WorkerCrash(m) => m.clone(),
                Self::Decoder { message, .. } => message.clone(),
            }
        }
    }

    pub fn try_run_decode_worker_from_env_args() -> Option<i32> {
        None
    }

    pub fn decode_vision_buffer_via_worker(
        _bytes: &[u8],
        _max_edge: u32,
    ) -> Result<image::DynamicImage, WorkerDispatchError> {
        Err(WorkerDispatchError::PoolUnavailable(
            "decode-worker requires Pro edition".to_string(),
        ))
    }

    pub fn encode_webp_budgeted(
        _img: &image::DynamicImage,
        _ladder: &[u32],
        _quality: u8,
        _file_fingerprint: Option<String>,
    ) -> Result<(Vec<u8>, CoverMeta), LayerErrorCode> {
        Err(LayerErrorCode::COVER_UNAVAILABLE)
    }

    /// Open-core stub `ProCoverGate`: only exposes the open-source basic subset.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct OpenCoreCoverGate;

    impl ProCoverGate for OpenCoreCoverGate {
        fn is_cover_candidate_extension(&self, path: &Path) -> bool {
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                return false;
            };
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "pdf" | "doc" | "docx" | "ppt" | "pptx" | "xls" | "xlsx" | "odt" | "rtf"
                    | "mp4" | "mov" | "avi" | "mkv" | "webm"
                    | "mp3" | "flac" | "m4a" | "ogg" | "wav"
            )
        }

        fn is_visual_design_asset(&self, _path: &Path) -> bool {
            false
        }

        fn is_raw_photo(&self, _path: &Path) -> bool {
            false
        }

        fn thumbnail_providers(&self, _path: &Path) -> Vec<String> {
            vec!["none".to_string()]
        }
    }

    pub fn pro_cover_gate() -> &'static dyn ProCoverGate {
        static GATE: OpenCoreCoverGate = OpenCoreCoverGate;
        &GATE
    }
}

pub use cover::{
    decode_vision_buffer_via_worker, encode_webp_budgeted, pro_cover_gate, raw_to_webp,
    try_run_decode_worker_from_env_args, CoverError, CoverRenderer, OpenCoreCoverGate,
    RepresentativeImage, RepresentativeSource, WorkerDispatchError, WORKER_RETRY_AFTER_SECS,
};


pub mod representative {
    use image::RgbImage;

    #[derive(Clone, Debug)]
    pub struct RepresentativeFrameCandidate {
        pub score: f32,
        pub timestamp_sec: f64,
        pub scan_index: usize,
        pub frame: RgbImage,
    }

    pub struct RepresentativeFrameSelector {
        _total_duration_sec: f64,
        _total_planned_frames: usize,
    }

    impl RepresentativeFrameSelector {
        pub fn new(total_duration_sec: f64, total_planned_frames: usize) -> Self {
            Self {
                _total_duration_sec: total_duration_sec,
                _total_planned_frames: total_planned_frames,
            }
        }
        pub fn observe(&mut self, _frame: &RgbImage, _timestamp_sec: f64, _scan_index: usize) {}
        pub fn finish(self) -> Option<RgbImage> {
            None
        }
        pub fn finish_with_candidate(self) -> Option<RepresentativeFrameCandidate> {
            None
        }
    }
}
pub use representative::*;

pub mod perceive {
    use std::path::Path;

    pub fn detect_watermark_level(_img: &image::DynamicImage) -> u8 {
        0
    }

    pub fn detect_watermark_status(_img: &image::DynamicImage) -> &'static str {
        "none"
    }

    pub fn detect_mosaic_level(_img: &image::DynamicImage) -> u8 {
        0
    }

    pub fn detect_mosaic_status(_img: &image::DynamicImage) -> &'static str {
        "none"
    }

    pub fn detect_exif_orientation_fast<P: AsRef<Path>>(_path: P) -> Option<String> {
        None
    }

    pub fn detect_ntfs_zone_identifier<P: AsRef<Path>>(_path: P) -> (Option<String>, Option<String>, Option<String>) {
        (None, None, None)
    }

    pub fn detect_ntfs_zone_identifier_with_lang<P: AsRef<Path>>(_path: P, _lang: Option<&str>) -> (Option<String>, Option<String>, Option<String>) {
        (None, None, None)
    }

    pub fn detect_workflow_state(_path_str: &str, _metadata: &serde_json::Value) -> String {
        "unarchived".to_string()
    }

    pub fn detect_security_level(_path_str: &str, _content_preview: &str) -> String {
        "public".to_string()
    }

    pub fn evaluate_image_aesthetic_and_quality(_img: &image::DynamicImage, _exif_orientation: Option<&str>) -> (f32, Vec<String>) {
        (7.5, Vec::new())
    }

    pub fn infer_image_modal_type(
        _img: &image::DynamicImage,
        _morphology_tags: &[String],
        _clip_tags: &[String],
        _nsfw_tags: &[String],
        _has_text: bool,
        _file_name: &str,
    ) -> String {
        "摄影照片".to_string()
    }

    /// 事实标签提取存根 (Task 2)：开源构建下不发生原生事实标签抽取
    ///
    /// 与 `omni-extract::fact_tags::OmniFactTagExtractor` 保持 API 形制一致，
    /// 开源模式恒返回空集合（Pro 版由真实 omni-extract 实现）。
    pub fn extract_fact_tags(_metadata: &serde_json::Value) -> Vec<omni_core::TagChainItem> {
        Vec::new()
    }

    pub fn detect_video_dynamic_watermark(_video_path: &Path) -> (u8, &'static str) {
        (0, "none")
    }

    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct VideoProcessTimings {
        pub ffmpeg_ms: u64,
        pub decode_ms: u64,
        pub vision_ms: u64,
        /// 本次实际分析的时长上限（镜像私有版契约）；桩恒为 `None`
        pub analysis_duration_sec: Option<f64>,
        pub visual_analysis_duration_sec: Option<f64>,
        pub audio_analysis_duration_sec: Option<f64>,
        pub video_truncated: Option<bool>,
        pub degraded: Option<&'static str>,
        pub degraded_reason: Option<&'static str>,
        pub slice_nsfw_probs: Option<[f32; 5]>,
        pub slice_nsfw_tags: Vec<String>,
        pub slice_sensitive_types: Vec<String>,
        pub slice_content_rating: Option<String>,
        pub slice_mosaic_level: Option<u8>,
        pub has_audio_stream: Option<bool>,
        pub probed_total_duration_sec: Option<f64>,
        pub slice_nsfw_evaluated_frames: usize,
        pub rep_frame_raw_vector: Option<Vec<f32>>,
        pub watermark_level: Option<u8>,
        pub watermark_status: Option<&'static str>,
    }

    #[derive(Debug, Clone, Copy, Default, PartialEq)]
    pub struct MediaProbeInfo {
        pub duration_sec: Option<f64>,
        pub has_audio_stream: Option<bool>,
    }

    pub fn probe_media_info(_ffmpeg: &Path, _media_path: &Path) -> MediaProbeInfo {
        MediaProbeInfo::default()
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct VideoDecoupledBudget {
        pub video_duration_sec: f64,
        pub audio_duration_sec: f64,
        pub effective_interval_sec: f64,
        pub estimated_frames: usize,
        pub audio_truncated: bool,
        pub video_truncated: bool,
    }

    /// 纯音频管线综合 RTF（镜像私有版契约）
    pub const AUDIO_PIPELINE_REALTIME_FACTOR: f64 = 0.20;

    /// 单文件「向量化 + ASR」预算（镜像私有版契约：总 120s − AI 阶段预留 30s）
    pub const VIDEO_ANALYSIS_BUDGET_SEC: f64 = 90.0;

    /// 预算内预留的固定开销（镜像私有版契约）
    pub const VIDEO_ANALYSIS_FIXED_OVERHEAD_SEC: f64 = 5.0;

    /// 纯音频在单文件预算内可分析的最大时长（镜像私有版契约，公式同私有版）
    pub fn max_audio_analysis_duration_sec() -> f64 {
        (VIDEO_ANALYSIS_BUDGET_SEC - VIDEO_ANALYSIS_FIXED_OVERHEAD_SEC)
            / AUDIO_PIPELINE_REALTIME_FACTOR
    }

    /// 视频帧视觉软 token 预算下界（开源桩镜像私有版契约，保证调用方 API 一致）
    ///
    /// 2026-10-24 D3 裁决：70 档由 48 档替换（两者检索一致性相同，48 快 35%）
    pub const VIDEO_SOFT_TOKEN_BUDGET_MIN: usize = 48;

    /// 视频帧视觉软 token 预算上界
    pub const VIDEO_SOFT_TOKEN_BUDGET_MAX: usize = 140;

    /// 视频帧视觉软 token 预算缺省值
    pub const VIDEO_SOFT_TOKEN_BUDGET_DEFAULT: usize = VIDEO_SOFT_TOKEN_BUDGET_MAX;

    /// 将软 token 预算收敛到受支持区间（镜像私有版行为）
    pub fn normalize_video_soft_token_budget(budget: usize) -> usize {
        budget.clamp(VIDEO_SOFT_TOKEN_BUDGET_MIN, VIDEO_SOFT_TOKEN_BUDGET_MAX)
    }

    /// 按执行后端归一软 token 预算（镜像私有版签名）
    ///
    /// 开源桩不含视觉塔与执行后端，故 `has_accelerator` 分支无实际作用，
    /// 保留同签名只为让调用方代码在两种构建下都能编译。
    pub fn resolve_video_soft_token_budget(requested: usize, _has_accelerator: bool) -> usize {
        normalize_video_soft_token_budget(requested)
    }

    pub fn solve_video_analysis_budget_decoupled_with_asr(
        duration_sec: f64,
        _soft_token_budget: usize,
        min_interval_sec: f64,
        _asr_cap_sec: f64,
        _skip_decode_rate: f64,
    ) -> VideoDecoupledBudget {
        VideoDecoupledBudget {
            video_duration_sec: duration_sec,
            audio_duration_sec: duration_sec.min(30.0),
            effective_interval_sec: min_interval_sec.max(1.0),
            estimated_frames: 1,
            audio_truncated: false,
            video_truncated: false,
        }
    }

    /// 开源桩无硬件加速后端
    pub fn video_accelerator_available() -> bool {
        false
    }

    pub fn init_frame_cost_ema_cache(_path: std::path::PathBuf) {}

    pub fn process_video_time_chunks(
        _video_path: &Path,
        _sampling_interval_seconds: f32,
        _asr_text: Option<&str>,
    ) -> Vec<omni_core::OmniVideoChunk> {
        Vec::new()
    }

    pub fn process_video_time_chunks_with_timings(
        _video_path: &Path,
        _sampling_interval_seconds: f32,
        _asr_text: Option<&str>,
        _soft_token_budget: usize,
        _audio_analysis_duration_sec: Option<f64>,
    ) -> (Vec<omni_core::OmniVideoChunk>, VideoProcessTimings) {
        (Vec::new(), VideoProcessTimings::default())
    }

    pub fn process_video_time_chunks_with_representative(
        _video_path: &Path,
        _sampling_interval_seconds: f32,
        _asr_text: Option<&str>,
        _soft_token_budget: usize,
        _audio_analysis_duration_sec: Option<f64>,
    ) -> (Vec<omni_core::OmniVideoChunk>, VideoProcessTimings, Option<image::RgbImage>) {
        (Vec::new(), VideoProcessTimings::default(), None)
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum VideoCutSensitivity {
        Low,
        #[default]
        Medium,
        High,
    }

    impl VideoCutSensitivity {
        pub fn from_str_opt(s: Option<&str>) -> Self {
            match s.map(|v| v.to_ascii_lowercase()).as_deref() {
                Some("low") => Self::Low,
                Some("high") => Self::High,
                _ => Self::Medium,
            }
        }
    }

    pub fn process_video_time_chunks_with_options_and_budget(
        _video_path: &Path,
        _sampling_interval_seconds: f32,
        _asr_text: Option<&str>,
        _soft_token_budget: usize,
        _audio_analysis_duration_sec: Option<f64>,
        _frame_quota_max: Option<usize>,
        _cut_sensitivity: Option<VideoCutSensitivity>,
        _max_analyze_sec: Option<f64>,
        _analyze_start_sec: Option<f64>,
        _perceive_timeout_sec: Option<f64>,
        _elapsed_before_visual_sec: f64,
        _cancel_flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<(Vec<omni_core::OmniVideoChunk>, VideoProcessTimings, Option<image::RgbImage>), super::PipelineError> {
        Ok((Vec::new(), VideoProcessTimings::default(), None))
    }

    pub fn process_video_time_chunks_with_safety_options(
        _video_path: &Path,
        _sampling_interval_seconds: f32,
        _asr_text: Option<&str>,
        _soft_token_budget: usize,
        _audio_analysis_duration_sec: Option<f64>,
        _frame_quota_max: Option<usize>,
        _cut_sensitivity: Option<VideoCutSensitivity>,
        _max_analyze_sec: Option<f64>,
        _analyze_start_sec: Option<f64>,
        _perceive_timeout_sec: Option<f64>,
        _elapsed_before_visual_sec: f64,
        _cancel_flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        _enable_nsfw: bool,
    ) -> Result<(Vec<omni_core::OmniVideoChunk>, VideoProcessTimings, Option<image::RgbImage>), super::PipelineError> {
        Ok((Vec::new(), VideoProcessTimings::default(), None))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn process_video_time_chunks_with_parallel_options(
        _video_path: &Path,
        _sampling_interval_seconds: f32,
        _asr_text: Option<&str>,
        _soft_token_budget: usize,
        _audio_analysis_duration_sec: Option<f64>,
        _frame_quota_max: Option<usize>,
        _cut_sensitivity: Option<VideoCutSensitivity>,
        _max_analyze_sec: Option<f64>,
        _analyze_start_sec: Option<f64>,
        _perceive_timeout_sec: Option<f64>,
        _elapsed_before_visual_sec: f64,
        _cancel_flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        _enable_nsfw: bool,
        _asr_runs_in_parallel: bool,
    ) -> Result<(Vec<omni_core::OmniVideoChunk>, VideoProcessTimings, Option<image::RgbImage>), super::PipelineError> {
        Ok((Vec::new(), VideoProcessTimings::default(), None))
    }

    pub fn resolve_prejoin_video_asr_duration_sec(
        requested_asr_duration: u32,
        video_max_analyze_sec: Option<f64>,
    ) -> u32 {
        if requested_asr_duration == 0 {
            return 0;
        }
        let ceiling = (max_audio_analysis_duration_sec().floor().max(1.0)) as u32;
        let mut effective_cap = requested_asr_duration.min(ceiling);
        if let Some(window_sec) = video_max_analyze_sec.filter(|v| v.is_finite() && *v > 0.0) {
            let window_cap = window_sec.round().max(1.0).min(u32::MAX as f64) as u32;
            effective_cap = effective_cap.min(window_cap);
        }
        effective_cap
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ShotDetectDegrade {
        FilterUnavailable,
        InvocationFailed,
        EmptyOutput,
    }

    impl ShotDetectDegrade {
        pub fn is_expected(&self) -> bool {
            matches!(self, Self::FilterUnavailable)
        }
    }

    pub const MAX_SCDET_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
    pub const SCDET_DEFAULT_THRESHOLD: f64 = 10.0;

    pub fn parse_scdet_cuts(_output: &str) -> Result<Vec<f64>, ShotDetectDegrade> {
        Ok(Vec::new())
    }

    pub fn split_video_by_shots(
        _total_duration_sec: f32,
        _cuts: &[f64],
        _max_chunk_sec: f32,
    ) -> Vec<(usize, f32, f32)> {
        Vec::new()
    }

    pub fn detect_shot_cuts(_ffmpeg_path: &Path, _video_path: &Path) -> Result<Vec<f64>, ShotDetectDegrade> {
        Err(ShotDetectDegrade::FilterUnavailable)
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct VideoShotBudget {
        pub selected_shots: Vec<(usize, f32, f32)>,
        pub analysis_duration_sec: f64,
        pub truncated: bool,
        pub estimated_cost_sec: f64,
    }

    pub fn solve_video_shots_budget(
        _total_duration_sec: f64,
        _raw_cuts: &[f64],
        _soft_token_budget: usize,
        _asr_cap_sec: f64,
    ) -> VideoShotBudget {
        VideoShotBudget {
            selected_shots: Vec::new(),
            analysis_duration_sec: 0.0,
            truncated: false,
            estimated_cost_sec: 0.0,
        }
    }

    pub fn detect_shot_cuts_with_options(
        _ffmpeg_path: &Path,
        _video_path: &Path,
        _threshold: f64,
        _duration_sec: Option<f64>,
        _max_probe_sec: Option<f64>,
    ) -> Result<Vec<f64>, ShotDetectDegrade> {
        Err(ShotDetectDegrade::FilterUnavailable)
    }
}

pub mod vision {
    use std::path::Path;

    /// 无 pro 资产构建下的降级实现。
    ///
    /// 虽然 CLIP 词表层与 NSFW 模型层不可用，但**「敏感内容」子树判据纯词表/受控码，
    /// 不依赖任何 pro 资产**，故必须委托 `omni_core::is_sensitive_subtree_tag`。
    /// 早期此处恒返回 `false`（静默放行全部敏感叶子），一旦以 stub 构建，
    /// 全年龄纯净闸与词表闸会同时失效且无任何告警——属 AGENTS §2.9 禁止的静默降级。
    pub fn is_nsfw_or_restricted_tag(word: &str) -> bool {
        omni_core::is_sensitive_subtree_tag(word)
    }

    /// 签名必须与 pro 版 `omni_vision::is_vocab_layer_blocked(word, is_zh)` **完全一致**，
    /// 否则 feature 切换（pro 资产缺失 ⇒ 走 stub）时调用方无法共用同一调用点、直接编译失败。
    pub fn is_vocab_layer_blocked(word: &str, _is_zh: bool) -> bool {
        omni_core::is_sensitive_subtree_tag(word)
    }

    #[derive(Debug, Clone)]
    pub struct OCRBoxResult {
        pub box_rect: [u32; 4],
        pub text: String,
        pub confidence: f32,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum PipelineError {
        MissingAsset(String),
        CorruptAsset(String),
        StaleVocab(String),
        CorruptInput(String),
        InferenceFailed(String),
    }

    impl PipelineError {
        pub fn http_status_u16(&self) -> u16 {
            match self {
                Self::MissingAsset(_) | Self::CorruptAsset(_) | Self::InferenceFailed(_) => 500,
                Self::StaleVocab(_) => 409,
                Self::CorruptInput(_) => 422,
            }
        }

        pub fn from_asset_error(err: &omni_core::runtime_asset::AssetError) -> Self {
            use omni_core::runtime_asset::AssetError;
            match err {
                AssetError::AssetMissing { .. } => Self::MissingAsset(err.to_string()),
                AssetError::AssetCorrupt { reason, .. } => Self::CorruptAsset(reason.clone()),
                AssetError::Incompatible { reason, .. } => Self::StaleVocab(reason.clone()),
                AssetError::NotProvisioned { .. } => Self::StaleVocab(err.to_string()),
            }
        }
    }

    impl std::fmt::Display for PipelineError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::MissingAsset(m) => write!(f, "ASSET_MISSING: {m}"),
                Self::CorruptAsset(m) => write!(f, "ASSET_CORRUPT: {m}"),
                Self::StaleVocab(m) => write!(f, "VISUAL_VOCAB_STALE: {m}"),
                Self::CorruptInput(m) => write!(f, "CORRUPT_INPUT: {m}"),
                Self::InferenceFailed(m) => write!(f, "INFERENCE_FAILED: {m}"),
            }
        }
    }

    impl std::error::Error for PipelineError {}

    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    pub enum MediaDomain {
        Image,
        Video,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum TaggerSource {
        ChineseClip,
        MobileClip,
        Gemma,
    }

    impl TaggerSource {
        pub const fn as_str(self) -> &'static str {
            match self {
                Self::ChineseClip => "chinese_clip",
                Self::MobileClip => "mobile_clip",
                Self::Gemma => "gemma",
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum VisualTagSourceKind {
        SystemDimension,
        MutualGroup,
        FineGrainedEntity,
        PhysicalOperator,
        OcrText,
        Nsfw,
        Quality,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum VisualMutualGroup {
        ContentForm,
        TextPresence,
        ColorMode,
        PhotoGenre,
        ComicLayout,
        ComicAudience,
        BillType,
        CertType,
        ScreenshotScene,
        GenerateVector,
        ShotScale,
        Lighting,
        Perspective,
        Layout,
        SystemEcology,
        NumberOfSubjects,
        TimeSeason,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum OcrEvidenceState {
        #[default]
        NoText,
        Detected,
        Unavailable,
    }

    #[derive(Debug, Clone, Default)]
    pub struct OcrEvidence {
        pub raw_text: String,
        pub char_count: usize,
        pub has_large_title: bool,
        pub state: OcrEvidenceState,
    }

    #[derive(Debug, Clone)]
    pub struct VisionRequestContext {
        pub media_domain: MediaDomain,
        pub lang: Option<String>,
        pub path_hint: Option<String>,
        pub file_name: String,
        pub photo_type_override: Option<String>,
        pub ocr: OcrEvidence,
        pub width: u32,
        pub height: u32,
        pub top_k: usize,
    }

    impl VisionRequestContext {
        pub fn for_image(
            file_name: impl Into<String>,
            width: u32,
            height: u32,
            lang: Option<String>,
            ocr: OcrEvidence,
        ) -> Self {
            Self {
                media_domain: MediaDomain::Image,
                lang,
                path_hint: None,
                file_name: file_name.into(),
                photo_type_override: None,
                ocr,
                width,
                height,
                top_k: 10,
            }
        }

        pub fn for_video(
            file_name: impl Into<String>,
            width: u32,
            height: u32,
            lang: Option<String>,
        ) -> Self {
            Self {
                media_domain: MediaDomain::Video,
                lang,
                path_hint: None,
                file_name: file_name.into(),
                photo_type_override: None,
                ocr: OcrEvidence {
                    state: OcrEvidenceState::Unavailable,
                    ..Default::default()
                },
                width,
                height,
                top_k: 10,
            }
        }
    }

    #[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct VisualTagOutput {
        pub code: String,
        pub name: String,
        pub confidence: f32,
        pub raw_dot: f32,
        pub source_kind: VisualTagSourceKind,
        pub mutual_group: Option<VisualMutualGroup>,
        pub engine: &'static str,
        pub origin: TaggerSource,
    }

    #[derive(Debug, Clone)]
    pub struct SingleForwardVectors {
        pub retrieval_vec: Vec<f32>,
        pub tagging_vec_512: Vec<f32>,
        pub encoder_id: u8,
        pub encoder_digest: String,
    }

    #[derive(Debug, Clone)]
    pub struct VisualPerceptionOutput {
        pub vectors: SingleForwardVectors,
        pub modal_type: String,
        pub domain_id: u16,
        pub tags: Vec<VisualTagOutput>,
    }

    #[derive(Debug, Clone, Default)]
    pub struct SemanticClosureSnapshot;

    #[derive(Debug, Clone, Default)]
    pub struct VisualRuntimeSnapshot {
        pub compiled_at_ms: u64,
        pub snapshot_revision: u64,
    }

    pub fn current_runtime_snapshot() -> Option<std::sync::Arc<VisualRuntimeSnapshot>> {
        None
    }

    pub fn export_active_code_masks() -> Option<std::collections::BTreeMap<String, u16>> {
        None
    }

    pub fn vocab_layers_health() -> omni_core::runtime_asset::AssetHealth {
        omni_core::runtime_asset::AssetHealth {
            status: omni_core::runtime_asset::AssetStatus::NotProvisioned,
            source: "asset",
            path: None,
            version: None,
            reason: Some("Community Edition".to_string()),
            last_failure_at_ms: None,
            retry_after_ms: None,
        }
    }

    pub fn domain_matrix_health() -> omni_core::runtime_asset::AssetHealth {
        vocab_layers_health()
    }

    pub fn detect_physical_operators_for_domain(
        _img: Option<&image::DynamicImage>,
        _width: u32,
        _height: u32,
        _ocr_char_count: usize,
        _has_large_title: bool,
        _domain: MediaDomain,
    ) -> Vec<(omni_core::concepts::Concept, &'static str)> {
        Vec::new()
    }

    #[derive(Debug, Clone, serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct VisualTaggerEncoderSlotHealth {
        pub encoder_id: u8,
        pub status: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub vocab_status: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub code: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub error: Option<String>,
    }

    #[derive(Debug, Clone, serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct VisualTaggerSlotsHealth {
        pub chinese_clip: omni_core::runtime_asset::AssetHealth,
        pub mobile_clip: omni_core::runtime_asset::AssetHealth,
        pub gemma: omni_core::runtime_asset::AssetHealth,
        pub snapshot_ready: bool,
        pub status: String,
        pub by_encoder: std::collections::HashMap<String, VisualTaggerEncoderSlotHealth>,
    }

    #[derive(Debug, Clone, serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct VisualVocabEngineStatus {
        pub active_status: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub active_vocab_status: Option<String>,
        pub active_encoder_id: u8,
        pub by_encoder: std::collections::HashMap<String, VisualTaggerEncoderSlotHealth>,
    }

    #[derive(Debug, Clone)]
    pub struct LoadedVisualCodeTable {
        pub encoder_id: u8,
        pub encoder_digest: String,
        pub embedding_space_id: String,
        pub bake_revision: u32,
        pub version: String,
        pub entries: Vec<()>,
    }

    fn disabled_encoder_slot_health(encoder_id: u8) -> VisualTaggerEncoderSlotHealth {
        VisualTaggerEncoderSlotHealth {
            encoder_id,
            status: "not_provisioned".to_string(),
            vocab_status: None,
            code: Some("COMMUNITY_EDITION".to_string()),
            error: Some("Community Edition".to_string()),
        }
    }

    pub fn tagger_slots_health() -> VisualTaggerSlotsHealth {
        let disabled = omni_core::runtime_asset::AssetHealth {
            status: omni_core::runtime_asset::AssetStatus::NotProvisioned,
            source: "asset",
            path: None,
            version: None,
            reason: Some("Community Edition".to_string()),
            last_failure_at_ms: None,
            retry_after_ms: None,
        };
        let mut by_encoder = std::collections::HashMap::with_capacity(3);
        by_encoder.insert("2".to_string(), disabled_encoder_slot_health(2));
        by_encoder.insert("3".to_string(), disabled_encoder_slot_health(3));
        by_encoder.insert("4".to_string(), disabled_encoder_slot_health(4));
        VisualTaggerSlotsHealth {
            chinese_clip: disabled.clone(),
            mobile_clip: disabled.clone(),
            gemma: disabled,
            snapshot_ready: false,
            status: "not_provisioned".to_string(),
            by_encoder,
        }
    }

    pub fn build_visual_vocab_status(
        embedding_profile: &str,
        _lang_opt: Option<&str>,
    ) -> (VisualVocabEngineStatus, &'static str) {
        let h = tagger_slots_health();
        let active_encoder_id = if embedding_profile == "gemma_unified" {
            4
        } else {
            2
        };
        (
            VisualVocabEngineStatus {
                active_status: "not_provisioned".to_string(),
                active_vocab_status: None,
                active_encoder_id,
                by_encoder: h.by_encoder,
            },
            "unavailable",
        )
    }

    pub fn verify_visual_vocab_staging_dir(
        _dir: &Path,
        _expected_encoder_id: Option<u8>,
    ) -> Result<LoadedVisualCodeTable, omni_core::runtime_asset::AssetError> {
        Err(omni_core::runtime_asset::AssetError::NotProvisioned {
            kind: omni_core::runtime_asset::AssetKind::Tagger,
        })
    }

    pub fn reload_runtime_snapshot(
        _closure: &SemanticClosureSnapshot,
        _force_slots: bool,
    ) -> Result<std::sync::Arc<VisualRuntimeSnapshot>, omni_core::runtime_asset::AssetError> {
        Err(omni_core::runtime_asset::AssetError::NotProvisioned {
            kind: omni_core::runtime_asset::AssetKind::Tagger,
        })
    }

    pub fn set_initial_snapshot_warming(_warming: bool) {}

    pub fn is_initial_snapshot_warming() -> bool {
        false
    }

    pub const CLIP_TEXT_DIM: usize = 512;
    pub const CLIP_TEXT_OUTPUT_UNSUPPORTED: &str = "unsupported_text_output";

    pub fn clip_text_model_ready(_clip_dir: &Path) -> bool {
        false
    }

    pub fn clip_text_vocab_ready(_clip_dir: &Path) -> bool {
        false
    }

    pub fn clip_text_session_is_cold() -> bool {
        true
    }

    pub fn clip_text_output_verified() -> Option<bool> {
        None
    }

    pub fn mobileclip_text_model_ready(_clip_dir: &Path) -> bool {
        false
    }

    pub fn mobileclip_tokenizer_ready(_clip_dir: &Path) -> bool {
        false
    }

    pub fn mobileclip_text_session_is_cold() -> bool {
        true
    }

    pub fn mobileclip_text_output_verified() -> Option<bool> {
        None
    }

    pub fn active_clip_image_encoder_label(_lang: Option<&str>) -> &'static str {
        "none"
    }

    pub struct CircuitBreaker;
    impl CircuitBreaker {
        pub fn is_disabled(&self) -> bool {
            false
        }
        pub fn trip(&self, _reason: String) {}
        pub fn mark_ready(&self) {}
    }

    pub struct EmbeddingGemmaEngine;
    impl EmbeddingGemmaEngine {
        pub fn circuit_breaker(&self) -> &CircuitBreaker {
            static CB: CircuitBreaker = CircuitBreaker;
            &CB
        }
    }

    pub struct OmniVisionEngine;

    impl OmniVisionEngine {
        pub fn gemma_engine() -> &'static EmbeddingGemmaEngine {
            static ENGINE: EmbeddingGemmaEngine = EmbeddingGemmaEngine;
            &ENGINE
        }

        pub fn unload_nsfw_model() {}
        /// CE 版确定性文件类型探测（魔数头 + 扩展名策略，`source = "magic_header"`，严禁伪造神经网络高分）
        pub fn detect_file_type<P: AsRef<Path>>(path: P) -> omni_core::FileTypeDetection {
            omni_core::detect_file_type_deterministic(path.as_ref())
        }

        pub fn detect_mime_type<P: AsRef<Path>>(path: P) -> anyhow::Result<String> {
            Ok(Self::detect_file_type(path).mime_type)
        }

        pub fn group_boxes_into_lines(_boxes: Vec<OCRBoxResult>) -> String {
            String::new()
        }

        pub fn ctc_decode(_preds: &[f32], _char_list: &[&str], _seq_len: usize, _num_classes: usize) -> (String, f32) {
            (String::new(), 0.0)
        }

        pub fn fast_detect_has_text(_img: &image::DynamicImage) -> bool {
            true
        }

        pub fn fast_detect_has_text_with_size(_img: &image::DynamicImage, _model_size: &str) -> bool {
            true
        }

        pub fn warmup_gemma_text() -> anyhow::Result<bool> {
            Ok(false)
        }

        pub fn warmup_gemma_vision() -> anyhow::Result<bool> {
            Ok(false)
        }

        pub fn is_gemma_text_resident() -> bool {
            false
        }

        pub fn gemma_text_state() -> &'static str {
            "cold_uninitialized"
        }

        pub fn evict_gemma_text_if_idle() -> bool {
            false
        }

        pub fn is_gemma_text_loaded_nonblocking() -> bool {
            false
        }

        pub fn try_pin_gemma_text_session(
        ) -> Option<std::sync::Arc<dyn std::any::Any + Send + Sync>> {
            None
        }

        pub fn warmup_ocr(_model_size: &str) -> bool {
            false
        }

        pub fn warmup_nsfw() -> bool {
            false
        }

        pub fn is_nsfw_model_loaded() -> bool {
            false
        }

        pub fn warmup_clip_vision(_lang: Option<&str>) -> bool {
            false
        }

        pub fn recognize_ocr_text_with_size<P: AsRef<Path>>(_image_path: P, _model_size: &str) -> anyhow::Result<String> {
            Ok(String::new())
        }

        pub fn recognize_ocr_text<P: AsRef<Path>>(_image_path: P) -> anyhow::Result<String> {
            Ok(String::new())
        }

        pub fn recognize_ocr_dynamic_image(_img: &image::DynamicImage, _model_size: &str) -> anyhow::Result<String> {
            Ok(String::new())
        }

        pub fn recognize_ocr_image_bytes(_bytes: &[u8], _model_size: &str) -> anyhow::Result<String> {
            Ok(String::new())
        }

        pub fn resolve_tag_to_chain_item(tag: &str, confidence: f32) -> omni_core::TagChainItem {
            Self::resolve_tag_to_chain_item_with_lang(tag, confidence, None)
        }

        pub fn resolve_tag_to_chain_item_with_lang(
            tag: &str,
            confidence: f32,
            current_lang: Option<&str>,
        ) -> omni_core::TagChainItem {
            // G1 词形闸（拒绝先于铸造）：与 omni_core::tag_identity 保持一致，严禁 format!("builtin.{}") 伪受控码。
            let tag_clean = tag.trim();
            if let Some((code, canonical)) =
                omni_core::tag_identity::resolve_controlled_tag_two_stage(tag_clean, current_lang)
            {
                return omni_core::TagChainItem {
                    code: code.to_string(),
                    name: canonical.unwrap_or_else(|| tag_clean.to_string()),
                    confidence,
                    ..Default::default()
                };
            }
            if omni_core::tag_admissibility::try_config().is_ok()
                && omni_core::tag_admissibility::is_g1_rejected(tag_clean)
            {
                return omni_core::TagChainItem {
                    code: String::new(),
                    name: String::new(),
                    confidence,
                    ..Default::default()
                };
            }
            omni_core::TagChainItem {
                code: omni_core::tag_identity::derive_ext_tag_code(tag_clean),
                name: tag_clean.to_string(),
                confidence,
                ..Default::default()
            }
        }

        pub fn calibrate_clip_score(sim: f32) -> f32 {
            sim
        }

        pub fn apply_domain_matrix_gating(
            _tags: &mut Vec<String>,
            _clip_mutual_tags: &[(String, f32, &'static str)],
            _photo_type: Option<&str>,
            _engine_lookup: &std::collections::HashMap<String, String>,
        ) {}

        pub fn resolve_chinese_clip_model_dir() -> Option<std::path::PathBuf> {
            None
        }

        pub fn resolve_mobile_clip_model_dir() -> Option<std::path::PathBuf> {
            None
        }

        pub fn resolve_nsfw_model_path() -> Option<std::path::PathBuf> {
            None
        }

        pub fn encode_text_with_clip_timed(
            _text: &str,
            _clip_dir: &std::path::PathBuf,
        ) -> Result<(Vec<f32>, u128, u128), &'static str> {
            Err("model_missing")
        }

        pub fn encode_text_with_mobileclip_timed(
            _text: &str,
            _clip_dir: &std::path::PathBuf,
        ) -> Result<(Vec<f32>, u128, u128), &'static str> {
            Err("model_missing")
        }

        pub fn encode_clip_text_timed(
            _text: &str,
            _clip_dir: &std::path::PathBuf,
            _lang: Option<&str>,
        ) -> Result<(Vec<f32>, u8, u128, u128), &'static str> {
            Err("model_missing")
        }

        pub fn filter_mutual_groups_top1(tags: Vec<String>) -> Vec<String> {
            tags
        }

        pub fn extract_gemma_visual_tags_scored_from_image(
            _img: &image::DynamicImage,
            _top_k: usize,
        ) -> Vec<(String, f32)> {
            Vec::new()
        }

        pub fn set_gemma_mrl_dimension(_dim: usize) {}

        pub fn gemma_mrl_dimension() -> usize {
            512
        }

        pub fn encode_gemma_text(_text: &str) -> anyhow::Result<Vec<f32>> {
            Ok(Vec::new())
        }

        pub fn encode_gemma_texts(
            texts: &[&str],
            _cancel_flag: Option<&std::sync::atomic::AtomicBool>,
        ) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(vec![Vec::new(); texts.len()])
        }

        pub fn encode_gemma_sentences(sentences: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(vec![Vec::new(); sentences.len()])
        }

        pub fn encode_gemma_sentences_cancellable(
            sentences: &[&str],
            _target_dim: usize,
            _cancel_flag: Option<&std::sync::atomic::AtomicBool>,
            _deadline: Option<std::time::Instant>,
        ) -> anyhow::Result<Vec<Option<Vec<f32>>>> {
            Ok(vec![Some(Vec::new()); sentences.len()])
        }

        pub fn gemma_cache_identity() -> Option<super::text::EmbedCacheIdentity> {
            None
        }

        pub fn encode_gemma_image(_img: &image::DynamicImage) -> anyhow::Result<Vec<f32>> {
            Ok(Vec::new())
        }

        pub fn gemma_vision_status() -> String {
            "uninitialized".to_string()
        }

        pub fn evict_gemma_vision() {}

        pub fn is_gemma_vision_resident() -> bool {
            false
        }

        pub fn extract_morphology_tags(
            _img: &image::DynamicImage,
            _has_text: bool,
        ) -> Vec<String> {
            Vec::new()
        }

        pub fn extract_morphology_high_confidence_tags(
            _img: &image::DynamicImage,
            _has_text: bool,
        ) -> Vec<String> {
            Vec::new()
        }

        pub fn detect_nsfw_tags_and_rating(
            _img: &image::DynamicImage,
            _ocr_text: &str,
            _clip_tags: &[String],
        ) -> (Vec<String>, Vec<String>, Option<String>) {
            (Vec::new(), Vec::new(), None)
        }

        pub fn detect_is_black_and_white(_img: &image::DynamicImage) -> bool {
            false
        }

        pub fn detect_resolution_quality(_width: u32, _height: u32) -> Option<omni_core::concepts::Concept> {
            None
        }

        pub fn detect_background_type(_img: &image::DynamicImage) -> omni_core::concepts::Concept {
            omni_core::concepts::Concept::实景背景
        }

        pub fn detect_aspect_ratio_type(_width: u32, _height: u32) -> omni_core::concepts::Concept {
            omni_core::concepts::Concept::正方形
        }

        pub fn detect_text_density(_ocr_char_count: usize, _has_large_title: bool) -> Option<omni_core::concepts::Concept> {
            None
        }

        pub fn detect_main_color_and_series(_img: &image::DynamicImage) -> (Option<omni_core::concepts::Concept>, Option<omni_core::concepts::Concept>) {
            (Some(omni_core::concepts::Concept::中性黑白灰), Some(omni_core::concepts::Concept::黑色))
        }

        pub fn derive_morphology_tags(
            _aspect_ratio: f32,
            _has_text: bool,
            _is_bw: bool,
        ) -> (Vec<String>, Vec<String>) {
            (Vec::new(), Vec::new())
        }

        pub fn run_nsfw_model(_img: &image::DynamicImage) -> Option<[f32; 5]> {
            None
        }

        pub fn cross_verify_nsfw_probs_with_gemma_vec(
            probs: [f32; 5],
            _gemma_vec: &[f32],
        ) -> ([f32; 5], bool) {
            (probs, false)
        }

        pub fn derive_nsfw_tags_and_rating_from_probs(
            _probs_opt: Option<[f32; 5]>,
            _ocr_text: &str,
            _clip_tags: &[String],
        ) -> (Vec<String>, Vec<String>, Option<String>) {
            (vec!["全年龄".to_string()], Vec::new(), Some("safe".to_string()))
        }

        pub fn nsfw_rating_priority(rating: Option<&str>) -> u8 {
            match rating {
                Some("r18g") => 5,
                Some("r18") => 4,
                Some("r15") => 3,
                Some("pg13") => 2,
                Some("safe") => 1,
                _ => 0,
            }
        }

        pub fn escalate_nsfw_rating(cur: &mut Option<String>, candidate: &str) {
            let cur_prio = Self::nsfw_rating_priority(cur.as_deref());
            let cand_prio = Self::nsfw_rating_priority(Some(candidate));
            if cand_prio > cur_prio || cur.is_none() {
                *cur = Some(candidate.to_string());
            }
        }

        pub fn evaluate_nsfw_visual_probs(_probs: [f32; 5]) -> (Vec<String>, Vec<String>, Option<String>) {
            (Vec::new(), Vec::new(), None)
        }

        pub fn is_nsfw_path_whitelisted(_path_hint: Option<&str>) -> bool {
            false
        }

        pub fn derive_nsfw_tags_and_rating_full(
            _probs_opt: Option<[f32; 5]>,
            _ocr_text: &str,
            _prompt_text: &str,
            _clip_tags: &[String],
            _lang: Option<&str>,
            _path_hint: Option<&str>,
        ) -> (Vec<String>, Vec<String>, Option<String>) {
            (Vec::new(), Vec::new(), None)
        }

        pub fn extract_clip_image_embedding(
            _img: &image::DynamicImage,
            _lang: Option<&str>,
        ) -> Option<(Vec<f32>, u8)> {
            None
        }

        pub fn classify_mutual_exclusive_groups(
            _image_embedding: &[f32],
            _lang: Option<&str>,
        ) -> Vec<(String, f32, &'static str)> {
            Vec::new()
        }

        pub fn classify_mutual_exclusive_groups_with_encoder(
            _image_embedding: &[f32],
            _image_encoder_id: Option<u8>,
            _lang: Option<&str>,
        ) -> Vec<(String, f32, &'static str)> {
            Vec::new()
        }

        pub fn apply_mutual_exclusion_gating(
            _tags: &mut Vec<String>,
            _clip_mutual_tags: &[(String, f32, &'static str)],
            _content_rating: Option<&str>,
            _sensitive_types: &[String],
            _quality_score: Option<f32>,
        ) {}

        pub fn synthesize_cascade_hypotheses_and_arbitrate(
            _file_path: &str,
            _system_dimension_tags: &[String],
            _subject_tags: &[omni_core::TagChainItem],
            _morphology_tags: &[String],
            _nsfw_tags: &[String],
            _image_embedding: Option<&[f32]>,
            _lang: Option<&str>,
        ) -> (
            Vec<omni_core::CandidateHypothesisItem>,
            Option<omni_core::WinningHypothesisItem>,
            Vec<omni_core::TagChainItem>,
            Option<String>,
            Option<String>,
            Vec<String>,
        ) {
            (Vec::new(), None, Vec::new(), None, None, Vec::new())
        }

        pub fn synthesize_cascade_hypotheses_and_arbitrate_with_encoder(
            _file_path: &str,
            _system_dimension_tags: &[String],
            _subject_tags: &[omni_core::TagChainItem],
            _morphology_tags: &[String],
            _nsfw_tags: &[String],
            _image_embedding: Option<&[f32]>,
            _image_encoder_id: Option<u8>,
            _lang: Option<&str>,
        ) -> (
            Vec<omni_core::CandidateHypothesisItem>,
            Option<omni_core::WinningHypothesisItem>,
            Vec<omni_core::TagChainItem>,
            Option<String>,
            Option<String>,
            Vec<String>,
        ) {
            (Vec::new(), None, Vec::new(), None, None, Vec::new())
        }

        pub fn derive_nsfw_high_confidence_tags(
            _tags: &[String],
            _rating: Option<&str>,
        ) -> Vec<String> {
            Vec::new()
        }

        pub fn detect_physical_operators_for_domain(
            _img: Option<&image::DynamicImage>,
            _width: u32,
            _height: u32,
            _ocr_char_count: usize,
            _has_large_title: bool,
            _domain: MediaDomain,
        ) -> Vec<(omni_core::concepts::Concept, &'static str)> {
            Vec::new()
        }

        pub fn encode_single_forward_for_profile(
            _img: &image::DynamicImage,
            _embedding_profile: &str,
            _lang: Option<&str>,
            _target_retrieval_dim: usize,
        ) -> Result<(SingleForwardVectors, TaggerSource), PipelineError> {
            Err(PipelineError::MissingAsset("Open-core mode: visual perception requires omni-pro".to_string()))
        }

        pub fn encode_for_visual_pipeline(
            _img: &image::DynamicImage,
            _embedding_profile: &str,
            _lang: Option<&str>,
            _target_retrieval_dim: usize,
            _closure_opt: Option<&SemanticClosureSnapshot>,
        ) -> Result<(std::sync::Arc<VisualRuntimeSnapshot>, SingleForwardVectors, TaggerSource), PipelineError> {
            Err(PipelineError::MissingAsset("Open-core mode: visual perception requires omni-pro".to_string()))
        }

        pub fn prepare_visual_pipeline_from_gemma_raw_vec(
            _raw_vec: &[f32],
            _target_retrieval_dim: usize,
            _closure_opt: Option<&SemanticClosureSnapshot>,
        ) -> Result<(std::sync::Arc<VisualRuntimeSnapshot>, SingleForwardVectors, TaggerSource), PipelineError> {
            Err(PipelineError::MissingAsset("Open-core mode: visual perception requires omni-pro".to_string()))
        }

        pub fn project_gemma_raw_vec_to_retrieval(
            _raw_vec: &[f32],
            _target_retrieval_dim: usize,
        ) -> Result<(Vec<f32>, u8), PipelineError> {
            Err(PipelineError::MissingAsset("Open-core mode: visual perception requires omni-pro".to_string()))
        }

        pub fn finish_visual_pipeline(
            _snapshot: &VisualRuntimeSnapshot,
            _vectors: SingleForwardVectors,
            _origin: TaggerSource,
            _ctx: &VisionRequestContext,
            _img_opt: Option<&image::DynamicImage>,
        ) -> Result<VisualPerceptionOutput, PipelineError> {
            Err(PipelineError::MissingAsset("Open-core mode: visual perception requires omni-pro".to_string()))
        }

        pub fn perceive_visual_single_forward(
            _img: &image::DynamicImage,
            _embedding_profile: &str,
            _target_retrieval_dim: usize,
            _ctx: &VisionRequestContext,
            _closure_opt: Option<&SemanticClosureSnapshot>,
        ) -> Result<VisualPerceptionOutput, PipelineError> {
            Err(PipelineError::MissingAsset("Open-core mode: visual perception requires omni-pro".to_string()))
        }
    }
}

pub use vision::{
    is_nsfw_or_restricted_tag, is_vocab_layer_blocked, OCRBoxResult, OmniVisionEngine, PipelineError,
};

pub mod hownet {
    use super::*;
    use std::path::{Path, PathBuf};

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "camelCase")]
    pub struct HowNetEntry {
        pub id: i64,
        pub wc: String,
        pub we: String,
        pub gc: Option<String>,
        pub ge: Option<String>,
        pub rmk: Option<String>,
        pub is_common: bool,
        pub rmk_category: Option<String>,
        pub def: Option<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "camelCase")]
    pub struct WordSlot {
        pub slot_name: String,
        pub zh: String,
        pub target_value: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "camelCase")]
    pub struct RamAlignmentInfo {
        pub ram_word: String,
        pub level: i32,
        pub hownet_entry_id: i64,
        pub we_alias: Option<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "camelCase")]
    pub struct HowNetDescribeResult {
        pub word: String,
        pub found: bool,
        pub is_aligned: bool,
        pub alignment_level: Option<i32>,
        pub top_concept: Option<String>,
        pub slots: Vec<WordSlot>,
        pub synonyms: Vec<String>,
        pub antonyms: Vec<String>,
        pub description: String,
    }

    #[derive(Debug, Clone, Deserialize, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct HowNetDescribeRequest {
        pub word: String,
    }

    pub struct OmniHowNetService;

    impl OmniHowNetService {
        pub fn unavailable() -> Self {
            Self
        }
        pub fn open<P: AsRef<Path>>(_path: P) -> anyhow::Result<Self> {
            Ok(Self)
        }
        pub fn is_available(&self) -> bool {
            false
        }
        pub fn lookup_word(&self, _word: &str) -> anyhow::Result<Option<HowNetEntry>> {
            Ok(None)
        }
        pub fn lookup_by_we(&self, _we: &str) -> anyhow::Result<Option<HowNetEntry>> {
            Ok(None)
        }
        pub fn get_slots(&self, _word: &str) -> anyhow::Result<Vec<WordSlot>> {
            Ok(Vec::new())
        }
        pub fn get_synonyms(&self, _tag: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
        pub fn get_antonyms(&self, _word: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
        pub fn get_alignment(&self, _ram_word: &str) -> anyhow::Result<Option<RamAlignmentInfo>> {
            Ok(None)
        }
        pub fn describe(&self, word: &str) -> anyhow::Result<HowNetDescribeResult> {
            Ok(HowNetDescribeResult {
                word: word.to_string(),
                found: false,
                is_aligned: false,
                alignment_level: None,
                top_concept: None,
                slots: Vec::new(),
                synonyms: Vec::new(),
                antonyms: Vec::new(),
                description: format!("Open-core mode: hownet not available for '{}'", word),
            })
        }
    }

    pub fn discover_hownet_db_path() -> Option<PathBuf> {
        None
    }
}

pub mod text {
    use super::*;
    use chrono::{DateTime, Utc};
    use std::collections::HashMap;

    /// 量词接线存根（GH #710 S9）：CE 开源版无 semantic.pack classifier 数据源，
    /// API 面与 `omni-pro::text::classifier_lookup` 对齐以保证 omni-server 双版本可编译。
    pub mod classifier_lookup {
        /// 存根恒 miss：无可消费量词数据（造句直接落无量词名词）
        pub fn clf_for(_lemma: &str) -> Option<String> {
            None
        }

        /// 存根复位（no-op：缓存从未灌入）
        pub fn reset_classifier_map() {}

        /// 存根恒 `Ok(0)`：与真版 API 面对齐的等价空表契约（CE 下调用方经
        /// `is_available()` 早退先行，此为防御性兜底，避免 warn 噪音）
        pub fn hydrate_from_conn(_conn: &rusqlite::Connection) -> anyhow::Result<usize> {
            Ok(0)
        }
    }

    pub const EMBEDDING_DIM: usize = 384;

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
    pub struct DocumentChunk {
        pub index: usize,
        pub title: Option<String>,
        pub content: String,
        pub char_count: usize,
        pub has_inlined_ocr: bool,
    }

    pub struct DocumentChunker;
    impl DocumentChunker {
        pub fn extract_leading_core_chunk(markdown: &str, _max_chars: usize) -> String {
            markdown.to_string()
        }
        pub fn chunk_document(markdown: &str, _chunk_size_chars: usize) -> Vec<DocumentChunk> {
            vec![DocumentChunk {
                index: 0,
                title: None,
                content: markdown.to_string(),
                char_count: markdown.chars().count(),
                has_inlined_ocr: false,
            }]
        }
    }

    pub fn format_inlined_ocr(ocr_text: &str) -> String {
        ocr_text.to_string()
    }

    pub fn replace_image_placeholders(markdown: &str, _ocr_map: &HashMap<String, String>) -> String {
        markdown.to_string()
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    pub struct LanguageDetectionResult {
        pub lang: String,
        pub confidence: f32,
        pub duration_us: u64,
    }

    pub struct LanguageDetector;
    impl LanguageDetector {
        pub fn detect(_text: &str) -> LanguageDetectionResult {
            LanguageDetectionResult {
                lang: "zh".to_string(),
                confidence: 0.5,
                duration_us: 0,
            }
        }
    }

    pub struct TextTokenizer;
    impl TextTokenizer {
        pub fn warmup() {}
        pub fn extract_candidate_keywords(_text: &str, _lang: &str) -> Vec<String> {
            Vec::new()
        }
        pub fn tokenize(_text: &str) -> Vec<String> {
            Vec::new()
        }
    }

    pub const SHORT_TOKEN_BUCKET_MAX_LEN: usize = 32;
    pub const EMBED_MICRO_BATCH_CAP: usize = 64;
    pub const SHORT_TERM_EMBED_LRU_BUDGET_BYTES: usize = 6 * 1024 * 1024;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct EmbedCacheIdentity {
        pub encoder_id: u8,
        pub dim: usize,
        pub model_revision: u64,
    }

    pub trait TextEmbedder: Send + Sync {
        fn embed_text(&self, text: &str) -> anyhow::Result<Vec<f32>>;
        fn supports_true_batch(&self) -> bool {
            false
        }
        fn cache_identity(&self) -> Option<EmbedCacheIdentity> {
            None
        }
        fn embed_texts(
            &self,
            texts: &[&str],
            cancel_flag: Option<&std::sync::atomic::AtomicBool>,
        ) -> anyhow::Result<Vec<Vec<f32>>> {
            let mut out = Vec::with_capacity(texts.len());
            for text in texts {
                if cancel_flag.is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed)) {
                    anyhow::bail!("text embedding cancelled");
                }
                out.push(self.embed_text(text)?);
            }
            Ok(out)
        }
        fn keybert_candidate_cap(&self) -> usize {
            0
        }
        fn embed_sentence_batch(&self, sentences: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            let mut out = Vec::with_capacity(sentences.len());
            for &s in sentences {
                out.push(self.embed_text(s)?);
            }
            Ok(out)
        }
    }

    pub trait SentenceBatchEncoder: Send + Sync {
        /// 按句子实际 token 长度分桶为 `[B, max_len]` 真 2D 批次，不污染常驻短词 LRU。
        fn encode_sentence_batch(&self, sentences: &[&str]) -> Vec<Vec<f32>>;
        /// 分桶步长：按 token 长度向上取整到 16 的倍数分桶（16/32/48/64...）。
        fn bucket_step() -> usize
        where
            Self: Sized,
        {
            16
        }
    }

    pub struct BekkoEmbedder;
    impl BekkoEmbedder {
        pub fn new() -> Self {
            Self
        }
        pub fn warmup_session() -> anyhow::Result<bool> {
            Ok(false)
        }
        pub fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            Ok(vec![0.0f32; EMBEDDING_DIM])
        }
        pub fn batch_embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(vec![vec![0.0f32; EMBEDDING_DIM]; texts.len()])
        }
        pub fn cosine_similarity(_a: &[f32], _b: &[f32]) -> f32 {
            0.0
        }
    }

    impl TextEmbedder for BekkoEmbedder {
        fn embed_text(&self, text: &str) -> anyhow::Result<Vec<f32>> {
            self.embed(text)
        }
    }

    impl SentenceBatchEncoder for BekkoEmbedder {
        fn encode_sentence_batch(&self, sentences: &[&str]) -> Vec<Vec<f32>> {
            self.batch_embed(sentences)
                .unwrap_or_else(|_| vec![vec![0.0f32; EMBEDDING_DIM]; sentences.len()])
        }
    }

    /// 快速识别输入上下文 (对齐 MultimodalContext)
    #[derive(Debug, Clone, Serialize, Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    pub struct FastRecognizeContext {
        pub file_name: Option<String>,
        pub text: Option<String>,
        pub ocr: Option<String>,
        pub language: Option<String>,
        pub threshold: Option<f32>,
        pub max_candidates: Option<usize>,
        pub top_k: Option<usize>,
    }

    /// 识别命中的标签项
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[serde(rename_all = "camelCase")]
    pub struct RecognizedTagItem {
        pub tag_code: String,
        pub lemma: String,
        pub score: f32,
        pub confidence: f64,
        pub source: String,
    }

    /// 快速识别标准化响应
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[serde(rename_all = "camelCase")]
    pub struct FastRecognizeResponse {
        pub tags: Vec<RecognizedTagItem>,
        pub elapsed_ms: f64,
        pub total_candidates: usize,
    }

    /// 预固化向量表存根
    #[derive(Debug, Clone, Default)]
    pub struct PrecomputedVectorTable;

    impl PrecomputedVectorTable {
        pub fn discover_table_path() -> Option<std::path::PathBuf> {
            None
        }
        pub fn load_from_file<P: AsRef<std::path::Path>>(_path: P) -> anyhow::Result<Self> {
            Ok(Self)
        }
    }

    /// 非 Pro 存根的开放词先验常量：必须与 Pro 侧
    /// `omni_text::ASR_UNCONTROLLED_CONFIDENCE` 同值同源
    /// （`omni_core::tag_thresholds::OBJECTIVE_TEXT_PRIOR_CONFIDENCE` = `0.90`）。
    /// 存根与被替代实现同口径，避免非 Pro 构建下出现第二份先验值。
    pub const ASR_UNCONTROLLED_CONFIDENCE: f32 =
        omni_core::tag_thresholds::OBJECTIVE_TEXT_PRIOR_CONFIDENCE;
    pub const CONTROLLED_TEXT_TAG_CONFIDENCE: f32 = 0.90;

    pub const EXT_CODE_PREFIX: &str = "_ext.";

    /// 全文本打标器存根 (Ticket 01)
    pub struct TextTagger;

    impl TextTagger {
        pub fn tag_text(
            _text: &str,
            _source_kind: Option<&str>,
            _vector_table: Option<&PrecomputedVectorTable>,
        ) -> Vec<omni_core::TagChainItem> {
            Vec::new()
        }

        pub fn tag_asr_or_lrc(
            _asr: Option<&str>,
            _lrc: Option<&str>,
            _vector_table: Option<&PrecomputedVectorTable>,
        ) -> Vec<omni_core::TagChainItem> {
            Vec::new()
        }

        /// 批 B 打标入口存根（spec §2.2.1）：开源构建无受控词表与编码器，恒空
        pub fn tag_text_with_anchor(
            _text: &str,
            _source_kind: Option<&str>,
            _vector_table: Option<&PrecomputedVectorTable>,
            _allow_new_tags: bool,
            _exclude_names: &[String],
            _anchor: Option<(&dyn TextEmbedder, &[f32])>,
        ) -> Vec<omni_core::TagChainItem> {
            Vec::new()
        }

        pub fn build_tag_candidates(
            _text: &str,
            _source_kind: Option<&str>,
            _vector_table: Option<&PrecomputedVectorTable>,
            _allow_new_tags: bool,
            _exclude_names: &[String],
        ) -> Vec<omni_core::TagChainItem> {
            Vec::new()
        }

        pub fn apply_anchor_cosine_gate_with_context(
            _candidates: &mut Vec<omni_core::TagChainItem>,
            _source_kind: Option<&str>,
            _allow_new_tags: bool,
            _text: &str,
            _cached_anchor: Option<(&dyn TextEmbedder, &[f32])>,
            _anchor_context_text: Option<&str>,
            _context_embedder: Option<&dyn TextEmbedder>,
            _cancel_flag: Option<&std::sync::atomic::AtomicBool>,
        ) -> Option<Vec<f32>> {
            None
        }

        pub fn finalize_tag_candidates_with_source(
            _candidates: Vec<omni_core::TagChainItem>,
            _source_kind: Option<&str>,
        ) -> Vec<omni_core::TagChainItem> {
            Vec::new()
        }
    }

    /// 两阶段快速标签识别编排器存根
    pub struct FastTagRecognizer;

    impl FastTagRecognizer {
        pub fn recognize(
            _ctx: &FastRecognizeContext,
            _conn: Option<&rusqlite::Connection>,
            _vector_table: Option<&PrecomputedVectorTable>,
            _embedder: &BekkoEmbedder,
        ) -> FastRecognizeResponse {
            FastRecognizeResponse {
                tags: Vec::new(),
                elapsed_ms: 0.0,
                total_candidates: 0,
            }
        }
    }

    pub struct KeyBertExtractor;
    impl KeyBertExtractor {
        pub fn extract_keywords(
            _doc_text: &str,
            candidates: &[String],
            _embedder: &BekkoEmbedder,
            top_k: usize,
            _diversity: f32,
        ) -> Vec<String> {
            candidates.iter().take(top_k).cloned().collect()
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    pub struct ExtractedEntity {
        pub category: String,
        pub value: String,
        pub confidence: f32,
    }

    pub struct EntitySlotExtractor;
    impl EntitySlotExtractor {
        pub fn extract_entities(
            _text: &str,
            _file_name: &str,
            _mtime: Option<DateTime<Utc>>,
        ) -> Vec<ExtractedEntity> {
            Vec::new()
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
    pub struct SemanticSlots {
        pub agent: Option<String>,
        pub patient: Option<String>,
        pub function: Option<String>,
        pub instrument: Option<String>,
        pub time: Option<String>,
        pub location: Option<String>,
        pub doc_type: Option<String>,
        pub classifier: Option<String>,
        pub form: Option<String>,
        pub style: Option<String>,
        pub shot_type: Option<String>,
        pub modifiers: Vec<String>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub enum GrammarArchetype {
        ChineseAdverbial,
        WesternSvoPostposition,
        EastAsianSovAgglutinative,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    pub struct CandidateSentence {
        pub text: String,
        pub archetype: GrammarArchetype,
        pub pattern_id: String,
        pub slot_coverage: f32,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    pub struct ScoredSentence {
        pub sentence: String,
        pub archetype: GrammarArchetype,
        pub pattern_id: String,
        pub similarity: f32,
        pub composite_score: f32,
    }

    pub struct ArchetypeGenerator;
    impl ArchetypeGenerator {
        pub fn generate_candidates(_slots: &SemanticSlots, _lang: &str) -> Vec<CandidateSentence> {
            Vec::new()
        }
    }

    pub struct SentenceRanker;
    impl SentenceRanker {
        pub fn rank_candidates(
            _candidates: &[CandidateSentence],
            _reference_text: &str,
            _embedder: &BekkoEmbedder,
        ) -> Vec<ScoredSentence> {
            Vec::new()
        }
        pub fn select_best_sentence(
            _slots: &SemanticSlots,
            _lang: &str,
            _reference_text: &str,
            _embedder: &BekkoEmbedder,
        ) -> Option<ScoredSentence> {
            None
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
    pub struct StructuredSummaryItem {
        pub what: Option<String>,
        pub who: Option<String>,
        pub where_loc: Option<String>,
        pub when: Option<String>,
        pub why: Option<String>,
        pub key_points: Vec<String>,
    }

    pub struct SlotEngine;
    impl SlotEngine {
        pub fn generate_5w_summary(
            _entities: &[ExtractedEntity],
            keywords: &[String],
        ) -> StructuredSummaryItem {
            StructuredSummaryItem {
                what: keywords.first().cloned(),
                who: None,
                where_loc: None,
                when: None,
                why: None,
                key_points: keywords.to_vec(),
            }
        }
        pub fn generate_one_sentence_desc(_summary: &StructuredSummaryItem) -> Option<String> {
            None
        }
        pub fn generate_smart_name(
            _entities: &[ExtractedEntity],
            _keywords: &[String],
            _original_file_name: &str,
        ) -> (Option<String>, serde_json::Value) {
            (None, serde_json::json!({}))
        }
        pub fn generate_candidate_matrix(
            _ctx: &omni_core::MultimodalContext,
        ) -> Vec<omni_core::CandidateHypothesisItem> {
            Vec::new()
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    pub struct TextAnalysisResult {
        pub title: Option<String>,
        pub language: String,
        pub keywords: Vec<String>,
        pub entities: Vec<ExtractedEntity>,
        pub structured_summary: StructuredSummaryItem,
        pub one_sentence_desc: Option<String>,
        pub smart_name: Option<String>,
        pub name_slots: serde_json::Value,
        pub embedding_dense: Vec<f32>,
        pub chunks: Vec<DocumentChunk>,
        pub duration_ms: u64,
        #[serde(default)]
        pub bekko_embed_ms: u64,
        #[serde(default)]
        pub keybert_ms: u64,
        #[serde(default)]
        pub slot_summary_ms: u64,
    }

    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    pub struct FusionPerfBreakdown {
        pub global_anchor_ms: u64,
        pub candidate_pool_ms: u64,
        pub candidate_pool_count: usize,
        pub score_initial_ms: u64,
        pub prune_ms: u64,
        pub fused_tags_count: usize,
        pub slots_name_ms: u64,
        pub name_slots_count: usize,
        pub slots_desc_ms: u64,
        pub desc_slots_count: usize,
        pub gen_hypotheses_ms: u64,
        pub candidates_count: usize,
        pub arbitrate_embed_ms: u64,
        pub finalize_ms: u64,
        pub total_ms: u64,
        pub embed_calls_est: usize,
    }

    #[derive(Debug, Clone, Default)]
    pub struct FusedPerceptionOutcome {
        pub smart_name: Option<String>,
        pub content_description: Option<String>,
        pub fused_tags: Vec<omni_core::TagChainItem>,
        pub candidate_hypotheses: Vec<omni_core::CandidateHypothesisItem>,
        pub perf_breakdown: Option<FusionPerfBreakdown>,
        pub anchor_vector: Option<Vec<f32>>,
    }

    pub struct OmniMultimodalFusionEngine;
    impl OmniMultimodalFusionEngine {
        pub fn fuse_and_arbitrate(ctx: &omni_core::MultimodalContext) -> FusedPerceptionOutcome {
            Self::fuse_and_arbitrate_with_embedder(ctx, &BekkoEmbedder::new())
        }

        pub fn fuse_and_arbitrate_with_embedder(
            ctx: &omni_core::MultimodalContext,
            _embedder: &dyn TextEmbedder,
        ) -> FusedPerceptionOutcome {
            FusedPerceptionOutcome {
                smart_name: None,
                content_description: None,
                fused_tags: ctx.visual_tags.clone(),
                candidate_hypotheses: Vec::new(),
                perf_breakdown: None,
                anchor_vector: None,
            }
        }

        pub fn resolve_ext_tag_parent(_tag_name: &str, _tag_code: &str) -> String {
            String::new()
        }
    }

    pub struct OmniTextEngine;
    impl OmniTextEngine {
        pub fn analyze_with_embedder(
            text: &str,
            file_name: &str,
            mtime: Option<DateTime<Utc>>,
            hownet: Option<&super::hownet::OmniHowNetService>,
            _embedder: &dyn TextEmbedder,
            _embedding_fallback_dim: usize,
        ) -> TextAnalysisResult {
            Self::analyze(text, file_name, mtime, hownet)
        }

        pub fn analyze(
            _text: &str,
            _file_name: &str,
            _mtime: Option<DateTime<Utc>>,
            _hownet: Option<&super::hownet::OmniHowNetService>,
        ) -> TextAnalysisResult {
            TextAnalysisResult {
                title: None,
                language: "zh".to_string(),
                keywords: Vec::new(),
                entities: Vec::new(),
                structured_summary: StructuredSummaryItem::default(),
                one_sentence_desc: None,
                smart_name: None,
                name_slots: serde_json::json!({}),
                embedding_dense: vec![0.0f32; EMBEDDING_DIM],
                chunks: Vec::new(),
                duration_ms: 0,
                bekko_embed_ms: 0,
                keybert_ms: 0,
                slot_summary_ms: 0,
            }
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ResolveParentOutcome {
        pub success: bool,
        pub parent_code: String,
        pub parent_name: String,
        pub confidence: f32,
        pub suggested_depth: u32,
    }

    #[derive(Clone, Default)]
    pub struct TaxonomyVectorBase;

    impl TaxonomyVectorBase {
        pub fn global() -> &'static TaxonomyVectorBase {
            static INSTANCE: TaxonomyVectorBase = TaxonomyVectorBase;
            &INSTANCE
        }
        pub fn resolve_parent(
            &self,
            _tag_name: &str,
            _language: Option<&str>,
            _context_hint: Option<&str>,
        ) -> ResolveParentOutcome {
            ResolveParentOutcome {
                success: true,
                parent_code: "builtin.zhu_ti_nei_rong.13364ec8".to_string(),
                parent_name: "主题内容".to_string(),
                confidence: 0.50,
                suggested_depth: 2,
            }
        }
    }

    pub struct FastTextNsfwClassifier;

    impl FastTextNsfwClassifier {
        pub fn asset_health() -> (
            omni_core::runtime_asset::AssetHealth,
            omni_core::runtime_asset::AssetHealth,
        ) {
            use omni_core::runtime_asset::{AssetError, AssetHealth, AssetKind};
            (
                AssetHealth::from_error(&AssetError::NotProvisioned {
                    kind: AssetKind::NsfwConfig,
                }),
                AssetHealth::from_error(&AssetError::NotProvisioned {
                    kind: AssetKind::NsfwRules,
                }),
            )
        }

        pub fn classify(_text: &str, _lang_opt: Option<&str>) -> (Vec<String>, Vec<String>, Option<String>) {
            (vec!["全年龄".to_string()], Vec::new(), Some("safe".to_string()))
        }

        pub fn reload_config() -> bool {
            true
        }
    }
}

pub mod search {
    use super::*;

    pub const EMBEDDING_DIM: usize = 384;

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct IndexedDocument {
        pub fingerprint: String,
        /// 空向量 = 仅稀疏轨（与专业版契约一致，缺省字段同样允许）
        #[serde(default)]
        pub embedding: Vec<f32>,
        pub searchable_text: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct HybridHit {
        pub fingerprint: String,
        pub dense_distance: Option<f32>,
        pub bm25_score: Option<f32>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct FusedResult {
        pub fingerprint: String,
        pub rrf_score: f32,
        pub final_score: f32,
        pub dense_rank: Option<usize>,
        pub bm25_rank: Option<usize>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ClusterDocument {
        pub fingerprint: String,
        pub embedding: Vec<f32>,
        pub keywords: Vec<String>,
        /// 送嵌入引擎的富文本 (与 pro 实现保持同一 IPC 契约)
        #[serde(default)]
        pub embedding_text: Option<String>,
        /// 正文无可见语义文本时强制按富文本重编码 (与 pro 实现保持同一 IPC 契约)
        #[serde(default)]
        pub prefer_embedding_text: bool,
        /// 受控文件大类：'application' | 'media' | 'document' | 'other'，用于跨模态互斥门禁
        #[serde(default)]
        pub file_category: Option<String>,
        /// 视觉/物理属性标签（颜色、画质、水印、纵横比等）
        #[serde(default)]
        pub attribute_keywords: Vec<String>,
        /// V3 §4.1：受控本体上位词链（近→远顺序）
        #[serde(default)]
        pub hypernym_paths: Vec<Vec<String>>,
        /// Phase 2：关联文件归一化质心向量
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub file_centroid_embedding: Option<Vec<f32>>,
        /// Phase 2：采样关联文件指纹集
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub file_fingerprints: Option<Vec<String>>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ClusterModality {
        Image,
        Audio,
        Video,
        Document,
        Code,
        Application,
        Mixed,
    }

    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ClusterConstraints {
        #[serde(default)]
        pub must_link: Vec<[String; 2]>,
        #[serde(default)]
        pub cannot_link: Vec<[String; 2]>,
    }

    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ClusterGroup {
        pub fingerprints: Vec<String>,
        pub folder_name: String,
        pub path: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub fallback_category: Option<ClusterModality>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub concept_code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub naming_tier: Option<String>,
        #[serde(default)]
        pub is_medoid_fallback: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub centroid_embedding: Option<Vec<f32>>,
        #[serde(default)]
        pub cohesion: f32,
        #[serde(default)]
        pub top_reasons: Vec<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ClusterTreeResult {
        pub clusters: Vec<ClusterGroup>,
        #[serde(rename = "unclassifiedFiles", alias = "otherFiles")]
        pub unclassified_files: Vec<String>,
        pub duration_ms: u64,
    }

    impl ClusterTreeResult {
        #[inline]
        pub fn other_files(&self) -> &[String] {
            &self.unclassified_files
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ClusteringMode {
        #[serde(rename = "precise", alias = "accuracy")]
        Precise,
        #[serde(rename = "balanced")]
        Balanced,
        #[serde(rename = "complete", alias = "coverage", alias = "recall")]
        Complete,
    }

    impl Default for ClusteringMode {
        fn default() -> Self {
            ClusteringMode::Balanced
        }
    }

    fn default_allow_single_fallback_cluster() -> bool {
        true
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ClusterTreeOptions {
        pub max_depth: usize,
        pub max_root_directories: usize,
        pub max_subdirectories: usize,
        pub distance_threshold: f32,
        #[serde(default)]
        pub coarse_distance_threshold: Option<f32>,
        pub max_leaf_size: usize,
        pub similarity_floor: f32,
        pub similarity_step: f32,
        #[serde(default)]
        pub clustering_mode: ClusteringMode,
        #[serde(default)]
        pub include_attribute_keywords: bool,
        #[serde(default)]
        pub banned_naming_lemmas: Vec<String>,
        /// 最小成簇规模（None 时沿用既有规则；Some(v) 时钳制至少为 2）
        #[serde(default)]
        pub min_cluster_size: Option<usize>,
        /// 是否显式禁用关键词 Jaccard 距离项（默认 false）
        #[serde(default)]
        pub disable_keyword_jaccard: bool,
        /// 未能形成任何有效簇时是否允许打包成 1 个全局兜底簇（默认 true）
        #[serde(default = "default_allow_single_fallback_cluster")]
        pub allow_single_fallback_cluster: bool,
        /// Phase 2：是否对批次主向量执行均值中心化
        #[serde(default)]
        pub enable_mean_centering: bool,
        /// Phase 2：命名策略
        #[serde(default)]
        pub naming_strategy: Option<String>,
        /// V3 §5.2：半监督 Must-Link / Cannot-Link 约束对
        #[serde(default)]
        pub constraints: Option<ClusterConstraints>,
        /// 是否启用原始空间有门禁二轮原型吸收（默认 false，泛维度标签聚类传 true）
        #[serde(default)]
        pub enable_guarded_absorption: bool,
        /// 二轮原型吸收最低原始空间余弦相似度（默认 0.60）
        #[serde(default)]
        pub guarded_absorption_min_similarity: Option<f32>,
    }

    impl Default for ClusterTreeOptions {
        fn default() -> Self {
            Self {
                max_depth: 3,
                max_root_directories: 5,
                max_subdirectories: 5,
                distance_threshold: 0.40,
                coarse_distance_threshold: None,
                max_leaf_size: 50,
                similarity_floor: 0.20,
                similarity_step: 0.10,
                clustering_mode: ClusteringMode::default(),
                include_attribute_keywords: false,
                banned_naming_lemmas: Vec::new(),
                min_cluster_size: None,
                disable_keyword_jaccard: false,
                allow_single_fallback_cluster: true,
                enable_mean_centering: false,
                naming_strategy: None,
                constraints: None,
                enable_guarded_absorption: false,
                guarded_absorption_min_similarity: None,
            }
        }
    }

    #[derive(Debug, Clone)]
    pub struct ClusterCacheOutcome {
        pub result: ClusterTreeResult,
        pub cache_key: Option<String>,
        pub cache_hit: bool,
    }

    pub fn constrained_hac(
        _docs: &[ClusterDocument],
        _prompt_embedding: Option<&[f32]>,
        _distance_threshold: f32,
        _max_leaf_size: usize,
    ) -> anyhow::Result<ClusterTreeResult> {
        Ok(ClusterTreeResult {
            clusters: Vec::new(),
            unclassified_files: Vec::new(),
            duration_ms: 0,
        })
    }

    pub fn constrained_hac_with_options(
        _docs: &[ClusterDocument],
        _prompt_embedding: Option<&[f32]>,
        _options: ClusterTreeOptions,
    ) -> anyhow::Result<ClusterTreeResult> {
        Ok(ClusterTreeResult {
            clusters: Vec::new(),
            unclassified_files: Vec::new(),
            duration_ms: 0,
        })
    }

    pub struct OmniSearchService;

    impl Default for OmniSearchService {
        fn default() -> Self {
            Self
        }
    }

    impl OmniSearchService {
        pub fn new<P: AsRef<std::path::Path>>(_index_dir: P) -> Self {
            Self
        }
        pub fn is_available(&self) -> bool {
            false
        }
        pub fn ensure_index(&self) -> anyhow::Result<()> {
            Ok(())
        }
        pub fn upsert_batch(&self, _docs: &[IndexedDocument]) -> anyhow::Result<usize> {
            Ok(0)
        }
        pub fn search_hybrid(
            &self,
            _query_text: Option<&str>,
            _query_embedding: Option<&[f32]>,
            _top_k: usize,
        ) -> anyhow::Result<Vec<FusedResult>> {
            Ok(Vec::new())
        }
        pub fn cluster(
            &self,
            _docs: &[ClusterDocument],
            _prompt_embedding: Option<&[f32]>,
            _distance_threshold: f32,
            _max_leaf_size: usize,
        ) -> anyhow::Result<ClusterTreeResult> {
            Ok(ClusterTreeResult {
                clusters: Vec::new(),
                unclassified_files: Vec::new(),
                duration_ms: 0,
            })
        }
        pub fn cluster_with_options(
            &self,
            _docs: &[ClusterDocument],
            _prompt_embedding: Option<&[f32]>,
            _options: ClusterTreeOptions,
        ) -> anyhow::Result<ClusterTreeResult> {
            Ok(ClusterTreeResult {
                clusters: Vec::new(),
                unclassified_files: Vec::new(),
                duration_ms: 0,
            })
        }
        pub fn cluster_with_options_cancellable(
            &self,
            _docs: &[ClusterDocument],
            _prompt_embedding: Option<&[f32]>,
            _options: ClusterTreeOptions,
            cancel_flag: Option<&std::sync::atomic::AtomicBool>,
        ) -> anyhow::Result<ClusterTreeResult> {
            if let Some(flag) = cancel_flag {
                if flag.load(std::sync::atomic::Ordering::Relaxed) {
                    anyhow::bail!("CLUSTER_CANCELLED");
                }
            }
            Ok(ClusterTreeResult {
                clusters: Vec::new(),
                unclassified_files: Vec::new(),
                duration_ms: 0,
            })
        }
        pub fn try_cut_cached(
            &self,
            _cache_key: &str,
            _options: ClusterTreeOptions,
        ) -> anyhow::Result<Option<ClusterCacheOutcome>> {
            Ok(None)
        }
        pub fn cluster_and_cache(
            &self,
            _docs: &[ClusterDocument],
            _prompt_embedding: Option<&[f32]>,
            _options: ClusterTreeOptions,
            _cache_key: String,
        ) -> anyhow::Result<ClusterCacheOutcome> {
            Ok(ClusterCacheOutcome {
                result: ClusterTreeResult {
                    clusters: Vec::new(),
                    unclassified_files: Vec::new(),
                    duration_ms: 0,
                },
                cache_key: None,
                cache_hit: false,
            })
        }
        pub fn cluster_and_cache_cancellable(
            &self,
            _docs: &[ClusterDocument],
            _prompt_embedding: Option<&[f32]>,
            _options: ClusterTreeOptions,
            _cache_key: String,
            cancel_flag: Option<&std::sync::atomic::AtomicBool>,
        ) -> anyhow::Result<ClusterCacheOutcome> {
            if let Some(flag) = cancel_flag {
                if flag.load(std::sync::atomic::Ordering::Relaxed) {
                    anyhow::bail!("CLUSTER_CANCELLED");
                }
            }
            Ok(ClusterCacheOutcome {
                result: ClusterTreeResult {
                    clusters: Vec::new(),
                    unclassified_files: Vec::new(),
                    duration_ms: 0,
                },
                cache_key: None,
                cache_hit: false,
            })
        }
    }
}

pub mod semantic_loader {
    use std::path::{Path, PathBuf};

    pub struct SemanticPackLoader;

    impl SemanticPackLoader {
        pub fn resolve_derived_key() -> [u8; 32] {
            [0u8; 32]
        }
        pub fn discover_pack_path() -> Option<PathBuf> {
            None
        }
        pub fn load_from_file<P: AsRef<Path>>(_path: P) -> anyhow::Result<rusqlite::Connection> {
            anyhow::bail!("Open-core mode: semantic pack requires omni-pro");
        }
        pub fn load_pack_raw_from_file<P: AsRef<Path>>(_path: P) -> anyhow::Result<Vec<u8>> {
            anyhow::bail!("Open-core mode: semantic pack requires omni-pro");
        }
        pub fn load_from_bytes(_bytes: &[u8]) -> anyhow::Result<rusqlite::Connection> {
            anyhow::bail!("Open-core mode: semantic pack requires omni-pro");
        }
        pub fn create_semantic_pack(_sqlite_bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
            anyhow::bail!("Open-core mode: semantic pack requires omni-pro");
        }
        pub fn load_dense_embeddings() -> anyhow::Result<crate::text::PrecomputedVectorTable> {
            anyhow::bail!("Open-core mode: dense embeddings require omni-pro");
        }
    }
}

pub mod vector_engine {
    use serde::{Deserialize, Serialize};
    use std::path::Path;

    pub use omni_core::encoder_id;

    /// 向量维度契约：适配 384 维 bekko-a8m 与 512 维 EmbeddingGemma 模型
    pub const VECTOR_DIM_384: usize = 384;
    pub const VECTOR_DIM_DENSE: usize = VECTOR_DIM_384;
    pub const VECTOR_DIM_512: usize = 512;
    pub const VECTOR_DIM: usize = VECTOR_DIM_512;

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct VectorMatchResult {
        pub file_fingerprint: String,
        pub score: f32,
        pub encoder_id: u8,
    }

    pub type VectorMatch = VectorMatchResult;

    #[derive(Debug, Clone, Deserialize, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct VectorUpsertItem {
        #[serde(alias = "file_fingerprint")]
        pub file_fingerprint: String,
        pub vector: Vec<f32>,
        #[serde(default)]
        pub encoder_id: u8,
    }

    #[derive(Debug, Clone, Deserialize, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct VectorUpsertRequest {
        pub items: Vec<VectorUpsertItem>,
    }

    #[derive(Debug, Clone, Deserialize, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct VectorSearchRequest {
        pub vector: Vec<f32>,
        #[serde(default = "default_top_k")]
        pub top_k: usize,
        pub threshold: Option<f32>,
        #[serde(default)]
        pub encoder_filter: Option<Vec<u8>>,
    }

    fn default_top_k() -> usize {
        10
    }

    #[derive(Debug, Clone, Deserialize, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct VectorDeleteRequest {
        pub file_fingerprints: Vec<String>,
    }

    pub struct VectorEngine;

    impl VectorEngine {
        pub fn dir(&self) -> &Path {
            Path::new("")
        }
        pub fn open<P: AsRef<Path>>(_dir: P) -> anyhow::Result<Self> {
            Ok(Self)
        }
        pub fn open_default() -> anyhow::Result<Self> {
            Ok(Self)
        }
        pub fn in_memory() -> Self {
            Self
        }
        pub fn count(&self) -> usize {
            0
        }
        pub fn count_by_dim(&self, _dim: usize) -> usize {
            0
        }
        pub fn upsert(&self, _fingerprint: &str, _vec: &[f32], _encoder_id: u8) -> anyhow::Result<()> {
            anyhow::bail!("Open-core mode: vector engine requires omni-pro");
        }
        pub fn batch_upsert(&self, _items: &[VectorUpsertItem]) -> anyhow::Result<usize> {
            anyhow::bail!("Open-core mode: vector engine requires omni-pro");
        }
        pub fn save_count_by_dim(&self, _dim: usize) -> usize {
            0
        }
        pub fn search(
            &self,
            _query: &[f32],
            _top_k: usize,
            _threshold: Option<f32>,
            _encoder_filter: Option<&[u8]>,
        ) -> anyhow::Result<Vec<VectorMatchResult>> {
            Ok(Vec::new())
        }
        pub fn search_with_scope(
            &self,
            _query: &[f32],
            _top_k: usize,
            _threshold: Option<f32>,
            _encoder_filter: Option<&[u8]>,
            _allowed_fingerprints: Option<&std::collections::HashSet<String>>,
        ) -> anyhow::Result<Vec<VectorMatchResult>> {
            Ok(Vec::new())
        }
        pub fn get_vector(
            &self,
            _fingerprint: &str,
            _dim: usize,
            _allowed: Option<&[u8]>,
        ) -> Option<Vec<f32>> {
            None
        }
        pub fn get_vector_entry(&self, _fingerprint: &str, _dim: usize) -> Option<(Vec<f32>, u8)> {
            None
        }
        pub fn get_vector_encoder_id(&self, _fingerprint: &str, _dim: usize) -> Option<u8> {
            None
        }
        pub fn delete(&self, _fingerprints: &[String]) -> anyhow::Result<usize> {
            Ok(0)
        }
        pub fn clear(&self) -> anyhow::Result<()> {
            Ok(())
        }
    }
}

pub mod semantic_graph {
    #[derive(Clone, Default)]
    pub struct SemanticGraph;

    impl SemanticGraph {
        pub fn enrich_tag_chain_item(&self, _tag: &mut omni_core::TagChainItem) {}
        pub fn enrich_tag_chain_item_with_context(
            &self,
            _tag: &mut omni_core::TagChainItem,
            _file_group: Option<&str>,
        ) {}
        /// R5 泛化入口镜像（CE 无语义包 ⇒ 恒空，与真仓 `SemanticGraph::antonym_codes`
        /// API 面对齐，保证 omni-server 双版本共享代码可编译）
        pub fn antonym_codes(&self, _code: &str) -> Vec<String> {
            Vec::new()
        }
    }
}

pub mod omw_db {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    #[derive(Clone)]
    pub struct OmwDb;

    impl OmwDb {
        pub fn unavailable() -> Self {
            Self
        }
        pub fn open_read_only<P: AsRef<Path>>(_path: P) -> anyhow::Result<Self> {
            anyhow::bail!("Open-core mode: omw requires omni-pro");
        }
        pub fn load_pack_bytes(&self, _pack_bytes: &[u8]) -> anyhow::Result<()> {
            anyhow::bail!("Open-core mode: omw requires omni-pro");
        }
        pub fn connect<P: AsRef<Path>>(&self, _path: P) -> anyhow::Result<()> {
            anyhow::bail!("Open-core mode: omw requires omni-pro");
        }
        /// 只读语义包挂载存根（GH #710 R3 补齐）：CE 无 semantic.pack，
        /// 与真仓 `OmwDb::connect_pack` API 面对齐，保证 omni-server 双版本可编译
        pub fn connect_pack<P: AsRef<Path>>(&self, _path: P) -> anyhow::Result<()> {
            anyhow::bail!("Open-core mode: omw requires omni-pro");
        }
        pub fn disconnect(&self) {}
        pub fn semantic_graph(&self) -> Option<Arc<super::semantic_graph::SemanticGraph>> {
            None
        }
        /// 数据源能力位镜像（omni-server `/health` 与 reconnect 响应消费）：
        /// CE 无语义包 ⇒ 恒 false
        pub fn is_pack(&self) -> bool {
            false
        }
        pub fn is_available(&self) -> bool {
            false
        }
        pub fn db_path(&self) -> Option<PathBuf> {
            None
        }
        pub fn validate(&self) -> bool {
            false
        }
        pub fn build_visual_semantic_closure(&self) -> anyhow::Result<crate::vision::SemanticClosureSnapshot> {
            anyhow::bail!("Open-core mode: omw requires omni-pro");
        }
        pub fn with_conn<F, T>(&self, _f: F) -> anyhow::Result<T>
        where
            F: FnOnce(&rusqlite::Connection) -> anyhow::Result<T>,
        {
            anyhow::bail!("Open-core mode: omw requires omni-pro");
        }
        pub fn reconnect<P: AsRef<Path>>(&self, _new_path: Option<P>) -> anyhow::Result<bool> {
            Ok(false)
        }
    }
}

pub mod omw_query {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct TreeNode {
        pub code: String,
        pub name: String,
        pub parent_codes: Vec<String>,
        pub source: String,
        pub depth: i64,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct TaxonomyNode {
        pub code: String,
        pub name: String,
        pub parent_code: Option<String>,
        pub parent_codes: Vec<String>,
        pub source: String,
        pub sort_order: i64,
        pub children: Vec<TaxonomyNode>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct TaxonomyTreeResponse {
        pub locale: String,
        pub root_nodes: Vec<TaxonomyNode>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct AliasEntry {
        pub lemma: String,
        pub tag_code: String,
        pub confidence: f32,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct TaxonomyAliasesResponse {
        pub locale: String,
        pub aliases: Vec<AliasEntry>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct GroupCount {
        pub key: String,
        pub count: i64,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct UnmappedStats {
        pub by_lexfile: Vec<GroupCount>,
        pub by_top_ancestor: Vec<GroupCount>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct OmwSynsetResult {
        pub id: String,
        pub pos: String,
        pub lemmas: Vec<String>,
        pub definition: Option<String>,
        pub meta: serde_json::Value,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct OmwTagResult {
        pub tag_code: String,
        pub tag_name: String,
        pub match_level: i32,
        pub confidence: f64,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct OmwAntonymResult {
        pub word: String,
        pub antonym: String,
        pub source: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct OmwSynsetNode {
        pub synset_id: String,
        pub rel_type: String,
        pub lemmas: Vec<String>,
    }

    #[derive(Debug, Clone, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct OmwLookupRequest {
        pub word: String,
        pub language: Option<String>,
    }

    #[derive(Debug, Clone, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct OmwHierarchyRequest {
        pub synset_id: String,
    }

    #[derive(Debug, Clone, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct OmwAntonymsRequest {
        pub word: String,
        pub language: Option<String>,
    }

    #[derive(Debug, Clone, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct OmwDescribeRequest {
        pub word: String,
        pub language: Option<String>,
    }

    #[derive(Debug, Clone, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct OmwMappingRequest {
        pub tag_name: String,
    }

    #[derive(Debug, Clone, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct OmwTreeRequest {
        pub root: String,
        #[serde(default = "default_tree_depth")]
        pub depth: i64,
    }

    fn default_tree_depth() -> i64 {
        1
    }

    pub fn resolve_tag_aliases_table(lang: &str) -> &'static str {
        let lower = lang.trim().to_lowercase().replace('-', "_");
        if lower.starts_with("zh") || lower.starts_with("cmn") {
            "tag_aliases_zh_CN"
        } else if lower.starts_with("ja") || lower.starts_with("jpn") {
            "tag_aliases_ja_JP"
        } else if lower.starts_with("ko") || lower.starts_with("kor") {
            "tag_aliases_ko_KR"
        } else if lower.starts_with("fr") || lower.starts_with("fra") {
            "tag_aliases_fr_FR"
        } else if lower.starts_with("de") || lower.starts_with("deu") {
            "tag_aliases_de_DE"
        } else if lower.starts_with("es") || lower.starts_with("spa") {
            "tag_aliases_es_ES"
        } else if lower.starts_with("ru") || lower.starts_with("rus") {
            "tag_aliases_ru_RU"
        } else if lower.starts_with("pt") || lower.starts_with("por") {
            "tag_aliases_pt_PT"
        } else if lower.starts_with("ar") || lower.starts_with("ara") {
            "tag_aliases_ar_EG"
        } else {
            "tag_aliases_en_US"
        }
    }

    pub fn lookup(
        _conn: &rusqlite::Connection,
        _word: &str,
        _language: &str,
    ) -> anyhow::Result<Vec<OmwSynsetResult>> {
        Ok(Vec::new())
    }

    pub fn hierarchy(
        _conn: &rusqlite::Connection,
        _synset_id: &str,
    ) -> anyhow::Result<Vec<OmwSynsetNode>> {
        Ok(Vec::new())
    }

    pub fn antonyms(
        _conn: &rusqlite::Connection,
        _word: &str,
        _language: &str,
    ) -> anyhow::Result<Vec<OmwAntonymResult>> {
        Ok(Vec::new())
    }

    pub fn mapping(
        _conn: &rusqlite::Connection,
        _tag_name: &str,
    ) -> anyhow::Result<Vec<OmwTagResult>> {
        Ok(Vec::new())
    }

    pub fn tree(
        _conn: &rusqlite::Connection,
        _root: &str,
        _depth: i64,
    ) -> anyhow::Result<Vec<TreeNode>> {
        Ok(Vec::new())
    }

    pub fn unmapped_stats(
        _conn: &rusqlite::Connection,
    ) -> anyhow::Result<UnmappedStats> {
        Ok(UnmappedStats {
            by_lexfile: Vec::new(),
            by_top_ancestor: Vec::new(),
        })
    }
}


pub use semantic_loader::SemanticPackLoader;
pub use vector_engine::{
    encoder_id, VectorDeleteRequest, VectorEngine, VectorMatch, VectorMatchResult,
    VectorSearchRequest, VectorUpsertItem, VectorUpsertRequest, VECTOR_DIM, VECTOR_DIM_384,
    VECTOR_DIM_512, VECTOR_DIM_DENSE,
};
pub use omw_db::OmwDb;
pub use omw_query::{
    antonyms, hierarchy, lookup, mapping, resolve_tag_aliases_table, tree, unmapped_stats,
    AliasEntry, GroupCount, OmwAntonymResult, OmwAntonymsRequest, OmwDescribeRequest,
    OmwHierarchyRequest, OmwLookupRequest, OmwMappingRequest, OmwSynsetNode, OmwSynsetResult,
    OmwTagResult, OmwTreeRequest, TaxonomyAliasesResponse, TaxonomyNode, TaxonomyTreeResponse,
    TreeNode, UnmappedStats,
};
pub use text::FastTextNsfwClassifier;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ce_stub_basic_flags() {
        assert!(!is_pro_enabled());
    }

    #[test]
    fn test_ce_stub_nsfw_and_vocab_blocked() {
        // 敏感子树判据纯受控码/词表，不依赖 pro 资产 ⇒ stub 构建下也必须拦下
        assert!(!is_nsfw_or_restricted_tag("any_word"));
        assert!(is_nsfw_or_restricted_tag("师生情色"));
        assert!(!is_vocab_layer_blocked("any_word", true));
        assert!(is_vocab_layer_blocked("师生情色", true));
    }

    #[test]
    fn test_ce_stub_video_watermark() {
        let (lvl, status) = perceive::detect_video_dynamic_watermark(std::path::Path::new("dummy.mp4"));
        assert_eq!(lvl, 0);
        assert_eq!(status, "none");
    }

    #[test]
    fn test_ce_stub_vision_engine_methods() {
        assert_eq!(OmniVisionEngine::calibrate_clip_score(0.75), 0.75);

        let mut tags = vec!["tag1".to_string()];
        let engine_lookup = std::collections::HashMap::new();
        OmniVisionEngine::apply_domain_matrix_gating(&mut tags, &[], None, &engine_lookup);
        assert_eq!(tags.len(), 1);

        let ctx = vision::VisionRequestContext::for_image(
            "ce.png",
            1,
            1,
            None,
            vision::OcrEvidence::default(),
        );
        let pipe_res = OmniVisionEngine::perceive_visual_single_forward(
            &image::DynamicImage::new_rgb8(1, 1),
            "classic_light",
            512,
            &ctx,
            None,
        );
        assert!(matches!(pipe_res, Err(PipelineError::MissingAsset(_))));

        let (v_status, t_src) = vision::build_visual_vocab_status("classic_light", None);
        assert_eq!(v_status.active_status, "not_provisioned");
        assert_eq!(t_src, "unavailable");

        let chain = OmniVisionEngine::resolve_tag_to_chain_item_with_lang("测试", 0.9, Some("zh"));
        assert_ne!(chain.code, "builtin.测试");
    }

    #[test]
    fn test_ce_stub_multimodal_fusion() {
        let parent = text::OmniMultimodalFusionEngine::resolve_ext_tag_parent("cat", "builtin.cat");
        assert_eq!(parent, "");
    }

    #[test]
    fn test_ce_stub_fast_tag_recognizer() {
        let ctx = text::FastRecognizeContext::default();
        let embedder = text::BekkoEmbedder::new();
        let res = text::FastTagRecognizer::recognize(&ctx, None, None, &embedder);
        assert!(res.tags.is_empty());
        assert_eq!(res.total_candidates, 0);
    }

    #[test]
    fn test_ce_stub_semantic_loader() {
        let res = SemanticPackLoader::load_dense_embeddings();
        assert!(res.is_err());
    }

    #[test]
    fn test_ce_stub_omw_query() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        assert!(omw_query::lookup(&conn, "word", "en").unwrap().is_empty());
        assert!(omw_query::hierarchy(&conn, "00001740-n").unwrap().is_empty());
        assert!(omw_query::antonyms(&conn, "word", "cmn").unwrap().is_empty());
        assert!(omw_query::mapping(&conn, "tag").unwrap().is_empty());
        assert!(omw_query::tree(&conn, "root", 1).unwrap().is_empty());
        let stats = omw_query::unmapped_stats(&conn).unwrap();
        assert!(stats.by_lexfile.is_empty());
        assert!(stats.by_top_ancestor.is_empty());
    }
}






pub mod audio {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[derive(Clone, Debug, Default)]
    pub struct CancellationToken {
        is_cancelled: Arc<AtomicBool>,
    }

    impl CancellationToken {
        pub fn new() -> Self {
            Self {
                is_cancelled: Arc::new(AtomicBool::new(false)),
            }
        }
        pub fn cancel(&self) {
            self.is_cancelled.store(true, Ordering::SeqCst);
        }
        pub fn is_cancelled(&self) -> bool {
            self.is_cancelled.load(Ordering::Relaxed)
        }
        pub fn flag(&self) -> Arc<AtomicBool> {
            self.is_cancelled.clone()
        }
    }

    pub type SessionId = String;

    pub struct SessionHandle {
        pub id: SessionId,
        pub cancel: CancellationToken,
        pub created_at: std::time::Instant,
    }

    #[derive(Clone, Default)]
    pub struct SingleSessionCoordinator;

    impl SingleSessionCoordinator {
        pub fn new() -> Self {
            Self
        }
        pub async fn acquire_or_preempt(&self, new_id: SessionId) -> Arc<SessionHandle> {
            Arc::new(SessionHandle {
                id: new_id,
                cancel: CancellationToken::new(),
                created_at: std::time::Instant::now(),
            })
        }
        pub async fn is_active(&self) -> bool {
            false
        }
        pub async fn clear_if_current(&self, _id: &str) {}
    }

    #[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
    pub struct SenseVoiceTimedSegment {
        pub start_sec: f64,
        pub end_sec: f64,
        pub text: String,
    }

    #[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
    pub struct SenseVoiceResult {
        pub text: String,
        pub lang: Option<String>,
        pub emotion: Option<String>,
        pub audio_events: Vec<String>,
        #[serde(default)]
        pub segments: Vec<SenseVoiceTimedSegment>,
    }

    pub fn normalize_ced_audio_event(_raw_event: &str) -> String {
        String::new()
    }

    /// 纯内存 16kHz 单声道音频解码详细结果（CE 桩：恒返回 `truncated: false`）
    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct DecodedAudio16k {
        pub samples: Vec<f32>,
        pub truncated: bool,
    }

    /// CE 桩函数：开源模式无本地音频解码管线，恒返回 `None`（默认结果 `truncated` 恒为 `false`）
    pub fn decode_audio_to_16k_mono_detailed(
        _file_path: &Path,
        _duration_seconds: Option<u32>,
    ) -> Option<DecodedAudio16k> {
        None
    }

    /// CE 桩函数：可取消音频解码镜像（恒返回 `None`）
    pub fn decode_audio_to_16k_mono_detailed_cancellable(
        _file_path: &Path,
        _duration_seconds: Option<u32>,
        _cancel_flag: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<DecodedAudio16k> {
        None
    }

    /// 保留原函数签名为 `decode_audio_to_16k_mono_detailed` 薄包装（CE 桩恒返回 `None`）
    pub fn decode_audio_to_16k_mono<P: AsRef<Path>>(
        path: P,
        duration_seconds: Option<u32>,
    ) -> Option<Vec<f32>> {
        decode_audio_to_16k_mono_detailed(path.as_ref(), duration_seconds).map(|d| d.samples)
    }

    pub fn decode_audio_to_16k_mono_bandpass<P: AsRef<Path>>(
        _path: P,
        _duration_seconds: Option<u32>,
    ) -> Option<Vec<f32>> {
        None
    }

    pub const PERCEIVE_ASR_YIELD_CHUNK_SEC: f32 = 12.0;

    pub fn split_pcm_for_yield_chunks(
        samples: &[f32],
        sample_rate: i32,
        _target_chunk_sec: f32,
    ) -> Vec<(f64, usize, usize)> {
        if samples.is_empty() || sample_rate <= 0 {
            return Vec::new();
        }
        vec![(0.0, 0, samples.len())]
    }

    pub fn merge_sense_voice_chunks(
        chunks: Vec<(f64, SenseVoiceResult)>,
    ) -> Option<SenseVoiceResult> {
        chunks.into_iter().next().map(|(_, res)| res)
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum AsrBackendKind {
        SenseVoiceSmallInt8,
        NemotronStreaming06BInt8,
        WhisperLargeV3TurboInt8,
    }

    impl AsrBackendKind {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::SenseVoiceSmallInt8 => "sensevoice_small_int8",
                Self::NemotronStreaming06BInt8 => "nemotron_3_5_streaming_0_6b_int8",
                Self::WhisperLargeV3TurboInt8 => "whisper_large_v3_turbo_int8",
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
    pub struct AsrCueItem {
        pub start_ms: u64,
        pub end_ms: u64,
        pub text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub confidence: Option<f32>,
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct AsrCuesRunResult {
        pub cues: Vec<AsrCueItem>,
        pub backend: AsrBackendKind,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum AsrCueError {
        Cancelled,
        DecodeFailed(String),
        ModelNotReady(String),
        UnsupportedLanguage {
            language: String,
            attempted_backends: Vec<AsrBackendKind>,
        },
    }

    impl std::fmt::Display for AsrCueError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Cancelled => write!(f, "ASR cue request cancelled"),
                Self::DecodeFailed(msg) => write!(f, "Audio decode failed: {msg}"),
                Self::ModelNotReady(msg) => write!(f, "ASR model not ready: {msg}"),
                Self::UnsupportedLanguage {
                    language,
                    attempted_backends,
                } => {
                    let names: Vec<&str> = attempted_backends.iter().map(|b| b.as_str()).collect();
                    write!(
                        f,
                        "Language '{}' is not supported by available local sherpa-onnx ASR models (attempted: [{}])",
                        language,
                        names.join(", ")
                    )
                }
            }
        }
    }

    impl std::error::Error for AsrCueError {}

    pub fn filter_cues_by_core_window(
        cues: Vec<AsrCueItem>,
        core_start_ms: u64,
        core_end_ms: u64,
    ) -> Vec<AsrCueItem> {
        if core_end_ms <= core_start_ms {
            return Vec::new();
        }
        cues.into_iter()
            .filter(|cue| {
                let end = cue.end_ms.max(cue.start_ms);
                let midpoint = cue.start_ms.saturating_add((end - cue.start_ms) / 2);
                midpoint >= core_start_ms && midpoint < core_end_ms
            })
            .collect()
    }

    #[derive(Clone, Default)]
    pub struct AudioWindowSessionCache;

    impl AudioWindowSessionCache {
        pub fn new() -> Self {
            Self
        }
        pub fn evict_session(&self, _session_id: &str) {}
        pub fn decode_window_cancellable(
            &self,
            _session_id: Option<&str>,
            _file_path: &Path,
            _decode_start_ms: u64,
            _decode_end_ms: u64,
            _cancel_flag: Option<&AtomicBool>,
        ) -> Option<Vec<f32>> {
            None
        }
    }

    pub struct SherpaManager;
    impl SherpaManager {
        pub fn new() -> Self {
            Self
        }
        pub fn new_with_onnx_dir(_onnx_dir: Option<&std::path::Path>) -> Self {
            Self
        }
        pub fn new_deferred_with_onnx_dir(_onnx_dir: Option<&std::path::Path>) -> Self {
            Self
        }
        pub fn evict_if_idle(&self, _timeout: Option<std::time::Duration>) -> usize {
            0
        }
        pub fn has_any_loaded_session(&self) -> bool {
            false
        }
        pub fn estimated_resident_bytes(&self) -> u64 {
            0
        }
        pub fn denoise(&self, _samples: &[f32], _sample_rate: i32) -> Vec<f32> {
            Vec::new()
        }
        pub fn vad_filter(&self, _samples: &[f32], _sample_rate: i32) -> (bool, Vec<f32>) {
            (false, Vec::new())
        }
        pub fn transcribe_full(&self, _samples: &[f32], _sample_rate: i32) -> Option<SenseVoiceResult> {
            None
        }
        pub fn transcribe_full_cancellable(
            &self,
            _samples: &[f32],
            _sample_rate: i32,
            _cancel_flag: Option<&std::sync::atomic::AtomicBool>,
        ) -> Option<SenseVoiceResult> {
            None
        }
        pub fn transcribe_asr_cues_lightweight_cancellable(
            &self,
            _samples: &[f32],
            _sample_rate: i32,
            _decode_start_ms: u64,
            _language_hint: Option<&str>,
            _cancel_flag: Option<&AtomicBool>,
        ) -> Result<AsrCuesRunResult, AsrCueError> {
            Err(AsrCueError::ModelNotReady(
                "CE stub: local ASR cues disabled".to_string(),
            ))
        }
        pub fn transcribe(&self, _samples: &[f32], _sample_rate: i32) -> Option<String> {
            None
        }
        pub fn process_audio_pipeline_full(
            &self,
            _samples: &[f32],
            _sample_rate: i32,
        ) -> (Option<SenseVoiceResult>, Vec<String>) {
            (None, Vec::new())
        }
        pub fn process_audio_pipeline_full_cancellable(
            &self,
            _samples: &[f32],
            _sample_rate: i32,
            _cancel_flag: Option<&std::sync::atomic::AtomicBool>,
        ) -> (Option<SenseVoiceResult>, Vec<String>) {
            (None, Vec::new())
        }
        pub fn tag_audio(&self, _samples: &[f32], _sample_rate: i32, _top_k: usize) -> Vec<String> {
            Vec::new()
        }
        pub fn drop_session(&self) -> u64 {
            0
        }
        pub fn unload(&self) {}
        pub fn is_asr_ready(&self) -> bool {
            false
        }
        pub fn is_asr_installed(&self) -> bool {
            false
        }
        pub fn ensure_recognizer(&self) -> bool {
            false
        }
        pub fn is_purification_ready(&self) -> bool {
            false
        }
        pub fn purify_vocal_and_extract_dry_stem(&self, _samples: &[f32], _sample_rate: i32) -> Result<Vec<f32>, String> {
            Err("Audio purification not available in Community Edition".to_string())
        }
    }

    #[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
    pub struct VoicePromptData {
        pub voice_id: String,
        pub name: String,
    }

    #[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
    pub struct SynthResult {
        pub wav_bytes: Vec<u8>,
        pub hit_cap: bool,
        pub steps: usize,
    }

    pub fn scale_wav_speed(_wav_bytes: &[u8], _speed: f32) -> Result<Vec<u8>, String> {
        Err("Speed scaling not available in Community Edition".to_string())
    }

    pub struct MossTtsManager;
    impl MossTtsManager {
        pub fn new() -> Self {
            Self
        }
        pub fn new_deferred() -> Self {
            Self
        }
        pub fn warmup(&self) {}
        pub fn unload(&self) {}
        pub fn drop_session(&self) {}
        pub fn is_ready(&self) -> bool {
            false
        }
        pub fn is_installed(&self) -> bool {
            false
        }
        pub fn reset_unload_guard(&self) {}
        pub fn ensure_ready(&self) -> Result<(), String> {
            Err("MODULE_NOT_INSTALLED".to_string())
        }
        pub fn semaphore(&self) -> Arc<tokio::sync::Semaphore> {
            Arc::new(tokio::sync::Semaphore::new(1))
        }
        pub async fn total_voices(&self) -> usize {
            0
        }
        pub async fn list_voice_ids(&self) -> Vec<String> {
            Vec::new()
        }
        pub async fn get_voice(&self, _id: &str) -> Option<VoicePromptData> {
            None
        }
        pub async fn register_voice(
            &self,
            _id: String,
            _display_name: Option<String>,
            _gender: Option<String>,
            _lang: Option<String>,
            _sid: Option<i32>,
            _frames: usize,
            _codes: Vec<Vec<i16>>,
        ) -> Result<(), String> {
            Err("个性化声音克隆与朗读 is not available in Community Edition".to_string())
        }
        pub fn synthesize(&self, _text: &str, _voice: &VoicePromptData, _speed: f32) -> Result<SynthResult, String> {
            Err("个性化声音克隆与朗读 is not available in Community Edition".to_string())
        }
        pub fn synthesize_with_cancel(&self, _text: &str, _voice: &VoicePromptData, _speed: f32, _cancel_signal: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>) -> Result<SynthResult, String> {
            Err("个性化声音克隆与朗读 is not available in Community Edition".to_string())
        }
        pub fn extract_voice_codes(&self, _samples_16k: &[f32]) -> Result<Vec<Vec<i16>>, String> {
            Err("Voice extraction not available in Community Edition".to_string())
        }
    }

    #[derive(Debug, Clone, serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct M5VoiceData {
        pub id: String,
        pub display_name: String,
        pub gender: String,
        pub lang: String,
        pub desc: String,
        pub recommended: bool,
        pub prompt_text: String,
        pub prompt_token_length: usize,
    }

    #[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct M5VoiceSummary {
        pub id: String,
        pub display_name: String,
        pub gender: String,
        pub lang: String,
        pub desc: String,
        pub recommended: bool,
    }

    pub const M5_DEFAULT_VOICE_ID: &str = "voice_m5_azure_云希";

    pub struct M5TtsManager;
    impl M5TtsManager {
        pub fn new() -> Self {
            Self
        }
        pub fn new_deferred() -> Self {
            Self
        }
        pub fn warmup(&self) {}
        pub fn unload(&self) {}
        pub fn drop_session(&self) {}
        pub fn is_ready(&self) -> bool {
            false
        }
        pub fn is_installed(&self) -> bool {
            false
        }
        pub fn reset_unload_guard(&self) {}
        pub fn ensure_ready(&self) -> Result<(), String> {
            Err("MODULE_NOT_INSTALLED".to_string())
        }
        pub fn semaphore(&self) -> Arc<tokio::sync::Semaphore> {
            Arc::new(tokio::sync::Semaphore::new(1))
        }
        pub async fn total_voices(&self) -> usize {
            0
        }
        pub async fn list_voices(&self) -> Vec<M5VoiceSummary> {
            Vec::new()
        }
        pub async fn get_voice(&self, _id: &str) -> Option<M5VoiceData> {
            None
        }
        pub fn coordinator(&self) -> Arc<SingleSessionCoordinator> {
            Arc::new(SingleSessionCoordinator::new())
        }
        pub fn synthesize(&self, _text: &str, _voice: &M5VoiceData, _speed: f32) -> Result<SynthResult, String> {
            Err("极速语音合成与朗读 is not available in Community Edition".to_string())
        }
        pub fn synthesize_stream_blocking(
            &self,
            _session_id: &str,
            _text: &str,
            _voice: &M5VoiceData,
            _speed: f32,
            _resume_char_start: usize,
            _cancel_token: CancellationToken,
            _sender: tokio::sync::mpsc::Sender<Result<Vec<u8>, String>>,
        ) -> Result<(), String> {
            Err("极速语音合成与朗读 is not available in Community Edition".to_string())
        }
        pub fn synthesize_with_cancel(&self, _text: &str, _voice: &M5VoiceData, _speed: f32, _cancel_signal: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>) -> Result<SynthResult, String> {
            Err("极速语音合成与朗读 is not available in Community Edition".to_string())
        }
    }
}
pub use audio::*;


pub mod fact_tags {
    use omni_core::TagChainItem;
    use serde_json::Value;

    pub const ENGINE_METADATA: &str = "metadata";

    #[derive(Debug, Clone, Default)]
    pub struct FactTagContext<'a> {
        pub metadata: &'a Value,
        pub file_path: Option<&'a str>,
        pub extension: Option<&'a str>,
        pub media_domain: Option<omni_core::MediaDomain>,
        pub file_source: Option<String>,
        pub workflow_state: Option<String>,
        pub security_level: Option<String>,
        pub quality_score: Option<f32>,
        pub language_label: Option<String>,
    }

    pub struct OmniFactTagExtractor;

    impl OmniFactTagExtractor {
        pub fn extract(_ctx: &FactTagContext<'_>) -> Vec<TagChainItem> {
            Vec::new()
        }
    }

    pub fn extract_fact_tags(_metadata: &Value) -> Vec<TagChainItem> {
        Vec::new()
    }
}
pub use fact_tags::*;

pub mod binarylens {
    use std::path::Path;
    use omni_core::{BinaryAnalysisInfo, BinaryLensError};

    pub fn analyze_binary(_path: &Path) -> Result<BinaryAnalysisInfo, BinaryLensError> {
        Err(BinaryLensError::UnsupportedFormat("BinaryLens is a Pro feature".to_string()))
    }
}
pub use binarylens::*;

pub mod cluster_prewarm {
    use serde::{Deserialize, Serialize};
    use std::collections::HashMap;
    use std::sync::{
        atomic::AtomicBool,
        Arc, Mutex, OnceLock,
    };
    use std::time::Instant;

    use crate::search::ClusterDocument;

    pub const MAX_SESSION_ITEMS: usize = 0;
    pub const MAX_SESSION_BYTES: usize = 0;
    pub const SESSION_IDLE_TTL_SECS: u64 = 0;
    pub const MAX_SESSION_LIFETIME_SECS: u64 = 0;
    pub const SESSION_JIT_CHUNK_SIZE: usize = 16;

    #[inline]
    pub fn is_supported() -> bool {
        false
    }

    pub fn derive_jit_text(doc: &ClusterDocument) -> String {
        if let Some(text) = doc
            .embedding_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            text.to_string()
        } else if !doc.keywords.is_empty() {
            doc.keywords.join(" ")
        } else {
            doc.fingerprint.clone()
        }
    }

    pub fn hash_jit_text(_profile: &str, _dim: usize, _text: &str) -> u64 {
        0
    }

    pub fn quantize_f32_to_i8(_vec: &[f32]) -> (Box<[i8]>, f32) {
        (Vec::new().into_boxed_slice(), 0.0)
    }

    pub fn dequantize_i8_to_f32(_quantized: &[i8], _scale: f32) -> Vec<f32> {
        Vec::new()
    }

    pub fn estimate_entry_bytes(_doc: &ClusterDocument, _quantized_len: usize) -> usize {
        0
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum SessionStatus {
        Appending,
        Running,
        Completed,
        Deleted,
    }

    #[derive(Debug, Clone)]
    pub struct SessionEntry {
        pub file_id: i64,
        pub doc_meta: ClusterDocument,
        pub text_hash: u64,
        pub quantized_vec: Box<[i8]>,
        pub scale: f32,
        pub approx_bytes: usize,
    }

    #[derive(Debug)]
    pub struct InFlightGuard;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum SessionError {
        Unsupported,
        Expired,
        Mismatch,
        CapacityExceeded { current_items: usize, current_bytes: usize },
        RunInProgress,
        RunBusy,
        ExpectedCountMismatch { expected: usize, actual: usize },
        Cancelled,
    }

    pub struct ClusterPrewarmSessionManager {
        run_lock: Arc<Mutex<()>>,
    }

    impl Default for ClusterPrewarmSessionManager {
        fn default() -> Self {
            Self::new()
        }
    }

    impl ClusterPrewarmSessionManager {
        pub fn new() -> Self {
            Self {
                run_lock: Arc::new(Mutex::new(())),
            }
        }

        pub fn run_lock(&self) -> Arc<Mutex<()>> {
            self.run_lock.clone()
        }

        pub fn sweep_expired_at(&self, _now: Instant) -> usize {
            0
        }

        pub fn create_session(&self, _profile: String, _target_dim: usize) -> (String, u64) {
            (String::new(), 0)
        }

        pub fn begin_append(
            &self,
            _session_id: &str,
            _expected_epoch: Option<u64>,
        ) -> Result<
            (
                String,
                usize,
                u64,
                InFlightGuard,
                Arc<AtomicBool>,
                HashMap<i64, u64>,
            ),
            SessionError,
        > {
            Err(SessionError::Unsupported)
        }

        pub fn commit_append_entries(
            &self,
            _session_id: &str,
            _expected_epoch: u64,
            _entries: Vec<SessionEntry>,
        ) -> Result<(usize, usize, usize), SessionError> {
            Err(SessionError::Unsupported)
        }

        pub fn get_completed_result(&self, _session_id: &str) -> Option<serde_json::Value> {
            None
        }

        pub fn begin_run(
            &self,
            _session_id: &str,
            _expected_epoch: Option<u64>,
            _expected_count: Option<usize>,
        ) -> Result<
            (
                u64,
                String,
                usize,
                Vec<SessionEntry>,
                InFlightGuard,
                Arc<AtomicBool>,
            ),
            SessionError,
        > {
            Err(SessionError::Unsupported)
        }

        pub fn finish_run_completed(
            &self,
            _session_id: &str,
            _expected_epoch: u64,
            _response: serde_json::Value,
        ) {
        }

        pub fn finish_run_failed(&self, _session_id: &str, _expected_epoch: u64, _cancelled: bool) {}

        pub fn delete_session(&self, _session_id: &str) -> bool {
            false
        }
    }

    static GLOBAL_SESSION_MANAGER: OnceLock<ClusterPrewarmSessionManager> = OnceLock::new();

    pub fn global_session_manager() -> &'static ClusterPrewarmSessionManager {
        GLOBAL_SESSION_MANAGER.get_or_init(ClusterPrewarmSessionManager::new)
    }
}
