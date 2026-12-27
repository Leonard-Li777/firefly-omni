//! Track A 决策模型运行时（零 Python、纯 CPU `ort`、编译期 `EpPolicy::CpuOnly`）
//!
//! 对齐 `docs/specs/decision-model-plugin-and-distillation-spec.md`（v1.10.2）：
//! §2.1 编译期 EP 画像 / 线程配额 / 并发背压 / 资产校验
//! §3.2 强类型原语 / 降级枚举 / 响应校验
//! §3.3 Manifest 与独立校准子资源热更 / 专用卸载生命周期
//! §5 双面 Prompt Injection 分段编码护栏
//! §6 `@pitfall` 反直觉设计与严禁误删警示

use std::collections::HashMap;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{Notify, Semaphore};

use crate::ort_runtime::{EpPolicy, ModelProfile, OmniOrtRuntime};

/// 协议层临时逃生键（严禁裸串落库，持久化须映射为 `SENTINEL_NAMES.UNCLASSIFIED`）
pub const DECISION_ESCAPE_OPTION_KEY: &str = "none_of_the_above";

/// 运行时主契约版本（用于校验 `manifest.min_runtime_version`）
pub const DECISION_RUNTIME_VERSION: &str = "1.0.0";

/// Phase 1 激活的决策原语（`Score` 仅保留契约位）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DecisionPrimitiveType {
    Choice,
    Noul,
    Score,
}

impl DecisionPrimitiveType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Choice => "choice",
            Self::Noul => "noul",
            Self::Score => "score",
        }
    }
}

/// 路由动作枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DecisionRouteAction {
    Auto,
    Review,
    Abstain,
}

/// 运行时档位枚举（Phase 1 仅允许签发 `Tier2CpuOnnx` / `Tier3DeterministicFallback`）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DecisionRuntimeTier {
    #[serde(rename = "tier0_gpu_high")]
    Tier0GpuHigh,
    #[serde(rename = "tier1_gpu_6gb")]
    Tier1Gpu6gb,
    #[serde(rename = "tier2_cpu_onnx")]
    Tier2CpuOnnx,
    #[serde(rename = "tier3_deterministic_fallback")]
    Tier3DeterministicFallback,
}

impl DecisionRuntimeTier {
    /// Phase 1 档位强围栏：拒绝 `tier0_gpu_high` / `tier1_gpu_6gb`
    pub fn validate_phase1(self) -> Result<Self, DecisionError> {
        match self {
            Self::Tier2CpuOnnx | Self::Tier3DeterministicFallback => Ok(self),
            Self::Tier0GpuHigh | Self::Tier1Gpu6gb => Err(DecisionError::InvalidPhase1Tier(self)),
        }
    }
}

/// 降级原因强类型枚举（对齐 spec §3.2）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DecisionDegradeReason {
    ModelNotInstalled,
    VramBudgetExceeded,
    EngineSlotBusyOrTimeout,
    ModelCooldownActive,
    EngineProtocolUnsupported,
    EngineSharedPrefixDegraded,
    ContextLimitExceeded,
    CalibrationUnavailable,
    CalibrationAssetCorrupt,
    StaleVersionDiscarded,
    RuntimeInferenceError,
}

/// 校准模式（防双重温度缩放）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CalibrationMode {
    External,
    Builtin,
}

/// 逃生策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscapeStrategy {
    ExplicitOption,
    BuiltinUnknown,
    SoftmaxThreshold,
}

/// `noulLogitMargin` 尺度标记
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MarginScale {
    Raw,
    Calibrated,
    None,
}

/// 支持的 CPU 量化变体
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuantVariant {
    SelectiveInt8,
    VnniInt8Blockwise,
    Fp32,
}

impl QuantVariant {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SelectiveInt8 => "selective_int8",
            Self::VnniInt8Blockwise => "vnni_int8_blockwise",
            Self::Fp32 => "fp32",
        }
    }
}

/// 选项定义
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionOptionSpec {
    pub key: String,
    pub description: String,
}

/// 单个决策问题
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionQuestion {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: DecisionPrimitiveType,
    pub instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<DecisionOptionSpec>>,
    /// Choice 必填：仅显式 `Some(false)` 视为完整候选集；`Some(true)` 或 `None` 一律强制 `review`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rubric: Option<Vec<String>>,
}

/// 单个决策答案
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionAnswer {
    pub question_id: String,
    #[serde(rename = "type")]
    pub kind: DecisionPrimitiveType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noul_probability: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noul_logit_margin: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_score: Option<f64>,
    pub probabilities: HashMap<String, f64>,
    pub confidence: f64,
    pub route: DecisionRouteAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_truncated: Option<bool>,
}

/// 降级链步骤
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DegradeStep {
    pub from: DecisionRuntimeTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<DecisionRuntimeTier>,
    pub reason: DecisionDegradeReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_reason: Option<String>,
}

/// 批处理返回体
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionBatchResult {
    pub tier: DecisionRuntimeTier,
    pub degrade_chain: Vec<DegradeStep>,
    pub answers: HashMap<String, DecisionAnswer>,
}

/// `POST /api/v1/decision/evaluate` 请求体
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionEvaluateRequest {
    pub state: serde_json::Value,
    pub questions: Vec<DecisionQuestion>,
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default)]
    pub cancelled: bool,
}

fn default_language() -> String {
    "zh".to_string()
}

/// `POST /api/v1/decision/unload` 响应体
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionUnloadResponse {
    pub unloaded: bool,
    pub had_session: bool,
    pub drained_cleanly: bool,
    pub in_flight_remaining: usize,
}

/// 运行时错误类型
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DecisionError {
    #[error("决策模型未安装")]
    ModelNotInstalled,
    #[error("运行时版本不兼容: min_runtime_version={min}, current={current}")]
    RuntimeVersionIncompatible { min: String, current: String },
    #[error("当前 CPU 指令集不支持量化变体: {0}")]
    UnsupportedCpuVariant(String),
    #[error("不安全的外部权重路径（拦截路径穿越）: {0}")]
    UnsafeAssetPath(String),
    #[error("资产缺失或读取失败: {0}")]
    AssetIo(String),
    #[error("资产 SHA-256 校验失败: file={file}, expected={expected}, actual={actual}")]
    AssetHashMismatch {
        file: String,
        expected: String,
        actual: String,
    },
    #[error("校准资产不可用: {0}")]
    CalibrationUnavailable(String),
    #[error("校准资产损坏或 8 元契约失配: {0}")]
    CalibrationAssetCorrupt(String),
    #[error("上下文超出 max_ctx_tokens 预算: {0}")]
    ContextLimitExceeded(String),
    #[error("Phase 1 禁止签发档位: {0:?}")]
    InvalidPhase1Tier(DecisionRuntimeTier),
    #[error("决策队列背压超时或并发已满")]
    QueueBackpressureTimeout,
    #[error("决策请求已取消")]
    Cancelled,
    #[error("决策会话正在卸载中")]
    Unloading,
    #[error("推理或分词错误: {0}")]
    RuntimeError(String),
}

impl DecisionError {
    pub const fn degrade_reason(&self) -> DecisionDegradeReason {
        match self {
            Self::ModelNotInstalled => DecisionDegradeReason::ModelNotInstalled,
            Self::CalibrationUnavailable(_) => DecisionDegradeReason::CalibrationUnavailable,
            Self::CalibrationAssetCorrupt(_) => DecisionDegradeReason::CalibrationAssetCorrupt,
            Self::ContextLimitExceeded(_) => DecisionDegradeReason::ContextLimitExceeded,
            Self::RuntimeVersionIncompatible { .. }
            | Self::UnsupportedCpuVariant(_)
            | Self::UnsafeAssetPath(_)
            | Self::AssetIo(_)
            | Self::AssetHashMismatch { .. }
            | Self::InvalidPhase1Tier(_)
            | Self::QueueBackpressureTimeout
            | Self::Cancelled
            | Self::Unloading
            | Self::RuntimeError(_) => DecisionDegradeReason::RuntimeInferenceError,
        }
    }

    pub const fn sub_reason(&self) -> &'static str {
        match self {
            Self::ModelNotInstalled => "model_not_installed",
            Self::RuntimeVersionIncompatible { .. } => "runtime_version_incompatible",
            Self::UnsupportedCpuVariant(_) => "unsupported_cpu_variant",
            Self::UnsafeAssetPath(_) => "unsafe_asset_path",
            Self::AssetIo(_) => "asset_io_error",
            Self::AssetHashMismatch { .. } => "asset_hash_mismatch",
            Self::CalibrationUnavailable(_) => "calibration_unavailable",
            Self::CalibrationAssetCorrupt(_) => "calibration_corrupt",
            Self::ContextLimitExceeded(_) => "context_limit_exceeded",
            Self::InvalidPhase1Tier(_) => "invalid_phase1_tier",
            Self::QueueBackpressureTimeout => "queue_backpressure_timeout",
            Self::Cancelled => "aborted",
            Self::Unloading => "unloading",
            Self::RuntimeError(_) => "runtime_error",
        }
    }
}

/// 外部权重分片描述（`.onnx_data`）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalDataFile {
    pub rel_path: String,
    pub sha256: String,
    pub bytes: u64,
}

/// 决策模型包 `manifest.json`（严格不包含/不消费 `EpPolicy` 字段）
///
/// // @pitfall: 决策模型 EpPolicy 必须编译期静态声明，严禁由运行时 manifest.json 覆盖
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionManifest {
    pub manifest_schema_version: u32,
    pub min_runtime_version: String,
    pub student_id: String,
    pub quant_variant: QuantVariant,
    pub license: String,
    pub template_version: String,
    pub model_file: Option<String>,
    pub model_sha256: String,
    #[serde(default)]
    pub external_data_files: Vec<ExternalDataFile>,
    pub tokenizer_sha256: String,
    pub calibration_sha256: String,
    pub max_ctx_tokens: usize,
    pub max_options_per_choice: usize,
    pub calibration_mode: CalibrationMode,
    pub noul_logit_margin_available: bool,
    pub margin_scale: MarginScale,
    pub escape_strategy: EscapeStrategy,
    #[serde(default)]
    pub reserved_tokens: Vec<String>,
}

impl DecisionManifest {
    /// 获取模型生效的编译期静态 EP 策略（永远忽略 manifest 中任何未知字段）
    ///
    /// // @pitfall: 决策模型 EpPolicy 必须编译期静态声明，严禁由运行时 manifest.json 覆盖
    pub const fn compile_time_profile(&self) -> ModelProfile {
        ModelProfile::DECISION_STUDENT_CPU
    }

    pub const fn effective_ep_policy(&self) -> EpPolicy {
        ModelProfile::DECISION_STUDENT_CPU.default_policy
    }

    pub fn model_filename(&self) -> &str {
        self.model_file.as_deref().unwrap_or("model.onnx")
    }
}

/// 8 元绑定 `calibration.json` 契约
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionCalibration {
    // 8 元契约绑定字段
    pub model_asset_hash: String,
    pub tokenizer_sha256: String,
    pub quant_variant: QuantVariant,
    pub template_version: String,
    pub language: String,
    pub primitive: DecisionPrimitiveType,
    pub bucket_spec: String,
    pub schema_version: u32,

    // 版本与校准参数
    #[serde(default)]
    pub calibration_version: u64,
    pub temperature: f64,
    #[serde(default, alias = "bias_OOS")]
    pub bias_oos: Option<f64>,
    pub reject_threshold: f64,
    pub accept_threshold: f64,
}

impl DecisionCalibration {
    /// 严格校验 8 元契约字段，任一失配即返回 `CalibrationAssetCorrupt`
    pub fn verify_binding(
        &self,
        expected_model_asset_hash: &str,
        expected_tokenizer_sha256: &str,
        expected_quant_variant: QuantVariant,
        expected_template_version: &str,
        expected_language: &str,
        expected_primitive: DecisionPrimitiveType,
        expected_bucket_spec: &str,
        expected_schema_version: u32,
    ) -> Result<(), DecisionError> {
        let mut mismatches = Vec::new();
        if !self.model_asset_hash.eq_ignore_ascii_case(expected_model_asset_hash) {
            mismatches.push("model_asset_hash");
        }
        if !self.tokenizer_sha256.eq_ignore_ascii_case(expected_tokenizer_sha256) {
            mismatches.push("tokenizer_sha256");
        }
        if self.quant_variant != expected_quant_variant {
            mismatches.push("quant_variant");
        }
        if self.template_version != expected_template_version {
            mismatches.push("template_version");
        }
        if self.language != expected_language {
            mismatches.push("language");
        }
        if self.primitive != expected_primitive {
            mismatches.push("primitive");
        }
        if self.bucket_spec != expected_bucket_spec {
            mismatches.push("bucket_spec");
        }
        if self.schema_version != expected_schema_version {
            mismatches.push("schema_version");
        }
        if !mismatches.is_empty() {
            return Err(DecisionError::CalibrationAssetCorrupt(format!(
                "8 元绑定失配字段: {}",
                mismatches.join(", ")
            )));
        }
        if !self.temperature.is_finite() || self.temperature <= 0.0 {
            return Err(DecisionError::CalibrationAssetCorrupt(format!(
                "无效温度参数: {}",
                self.temperature
            )));
        }
        if !self.accept_threshold.is_finite()
            || !self.reject_threshold.is_finite()
            || self.reject_threshold > self.accept_threshold
        {
            return Err(DecisionError::CalibrationAssetCorrupt(
                "无效 accept/reject 阈值".to_string(),
            ));
        }
        Ok(())
    }
}

/// 拦截 `.onnx_data` 及清单文件的路径穿越（`..`, 绝对路径, 盘符, 空字节）
pub fn validate_safe_rel_path(rel_path: &str) -> Result<(), DecisionError> {
    if rel_path.is_empty() || rel_path.contains('\0') {
        return Err(DecisionError::UnsafeAssetPath(rel_path.to_string()));
    }
    if rel_path.starts_with('/') || rel_path.starts_with('\\') {
        return Err(DecisionError::UnsafeAssetPath(rel_path.to_string()));
    }
    // 拦截 Windows 盘符前缀（例如 `C:\foo` 或 `C:foo`）
    let bytes = rel_path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(DecisionError::UnsafeAssetPath(rel_path.to_string()));
    }
    // 统一按 `/` 与 `\` 双分隔检查 `..`
    for seg in rel_path.split(['/', '\\']) {
        if seg == ".." || seg.is_empty() {
            return Err(DecisionError::UnsafeAssetPath(rel_path.to_string()));
        }
    }
    let path = Path::new(rel_path);
    for comp in path.components() {
        match comp {
            Component::Normal(_) => {}
            Component::CurDir => {}
            _ => return Err(DecisionError::UnsafeAssetPath(rel_path.to_string())),
        }
    }
    Ok(())
}

/// 计算文件 SHA-256（小写 hex）
pub fn sha256_file(path: &Path) -> Result<String, DecisionError> {
    let data = std::fs::read(path)
        .map_err(|e| DecisionError::AssetIo(format!("{}: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    hasher.update(&data);
    Ok(hex::encode(hasher.finalize()))
}

/// 由 `model_sha256` 与排序后的 `external_data_files` 计算稳定 `model_asset_hash`
pub fn compute_model_asset_hash(model_sha256: &str, external_files: &[ExternalDataFile]) -> String {
    let mut sorted: Vec<(&str, String)> = external_files
        .iter()
        .map(|f| (f.rel_path.as_str(), f.sha256.to_ascii_lowercase()))
        .collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));

    let mut hasher = Sha256::new();
    hasher.update(model_sha256.to_ascii_lowercase().as_bytes());
    for (rel, sha) in sorted {
        hasher.update(b"\n");
        hasher.update(rel.as_bytes());
        hasher.update(b":");
        hasher.update(sha.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// 解析 `major.minor.patch` 三段式版本号
fn parse_semver(ver: &str) -> Option<(u32, u32, u32)> {
    let mut parts = ver.trim().split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// 校验 `min_runtime_version`（主版本不兼容或未知高版本 fail-closed）
pub fn check_min_runtime_version(min_ver: &str, current_ver: &str) -> Result<(), DecisionError> {
    let min = parse_semver(min_ver).ok_or_else(|| DecisionError::RuntimeVersionIncompatible {
        min: min_ver.to_string(),
        current: current_ver.to_string(),
    })?;
    let cur = parse_semver(current_ver).ok_or_else(|| DecisionError::RuntimeVersionIncompatible {
        min: min_ver.to_string(),
        current: current_ver.to_string(),
    })?;
    if min.0 != cur.0 || min > cur {
        return Err(DecisionError::RuntimeVersionIncompatible {
            min: min_ver.to_string(),
            current: current_ver.to_string(),
        });
    }
    Ok(())
}

/// 纯函数：CPU 指令集与量化变体兼容性判定（fail-closed）
pub fn cpu_supports_variant(
    quant_variant: QuantVariant,
    has_avx2: bool,
    has_avx512_vnni: bool,
    has_avx_vnni: bool,
) -> bool {
    match quant_variant {
        QuantVariant::Fp32 => true,
        QuantVariant::SelectiveInt8 => has_avx2,
        QuantVariant::VnniInt8Blockwise => has_avx512_vnni || has_avx_vnni,
    }
}

/// 探测当前宿主机 CPU 是否支持指定量化变体（不兼容时 fail-closed）
pub fn current_cpu_supports(quant_variant: QuantVariant) -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        let has_avx2 = std::arch::is_x86_feature_detected!("avx2");
        let has_avx512_vnni = std::arch::is_x86_feature_detected!("avx512vnni");
        // AVX-VNNI (VEX) 在部分较老 Rust toolchain 上无稳定宏名，保守以 false fail-closed
        let has_avx_vnni = false;
        cpu_supports_variant(quant_variant, has_avx2, has_avx512_vnni, has_avx_vnni)
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    {
        // 非 x86 架构仅放行跨平台 FP32 / 便携 selective_int8；VNNI 明确 fail-closed
        !matches!(quant_variant, QuantVariant::VnniInt8Blockwise)
    }
}

/// 校验模型目录资产（版本 / CPUID / 路径穿越 / 逐文件 SHA-256），返回 `model_asset_hash`
pub fn verify_model_assets(
    model_dir: &Path,
    manifest: &DecisionManifest,
    current_runtime_version: &str,
) -> Result<String, DecisionError> {
    check_min_runtime_version(&manifest.min_runtime_version, current_runtime_version)?;
    if !current_cpu_supports(manifest.quant_variant) {
        return Err(DecisionError::UnsupportedCpuVariant(
            manifest.quant_variant.as_str().to_string(),
        ));
    }

    // 主模型文件
    let model_file = manifest.model_filename();
    validate_safe_rel_path(model_file)?;
    let model_path = model_dir.join(model_file);
    let actual_model_sha = sha256_file(&model_path)?;
    if !actual_model_sha.eq_ignore_ascii_case(&manifest.model_sha256) {
        return Err(DecisionError::AssetHashMismatch {
            file: model_file.to_string(),
            expected: manifest.model_sha256.clone(),
            actual: actual_model_sha,
        });
    }

    // 外部权重分片（`.onnx_data`）路径穿越拦截 + SHA-256 校验
    for ext in &manifest.external_data_files {
        validate_safe_rel_path(&ext.rel_path)?;
        let ext_path = model_dir.join(&ext.rel_path);
        let actual_sha = sha256_file(&ext_path)?;
        if !actual_sha.eq_ignore_ascii_case(&ext.sha256) {
            return Err(DecisionError::AssetHashMismatch {
                file: ext.rel_path.clone(),
                expected: ext.sha256.clone(),
                actual: actual_sha,
            });
        }
    }

    // tokenizer.json
    let tok_path = model_dir.join("tokenizer.json");
    let actual_tok_sha = sha256_file(&tok_path)?;
    if !actual_tok_sha.eq_ignore_ascii_case(&manifest.tokenizer_sha256) {
        return Err(DecisionError::AssetHashMismatch {
            file: "tokenizer.json".to_string(),
            expected: manifest.tokenizer_sha256.clone(),
            actual: actual_tok_sha,
        });
    }

    // 基线 calibration.json
    let cal_path = model_dir.join("calibration.json");
    let actual_cal_sha = sha256_file(&cal_path)?;
    if !actual_cal_sha.eq_ignore_ascii_case(&manifest.calibration_sha256) {
        return Err(DecisionError::AssetHashMismatch {
            file: "calibration.json".to_string(),
            expected: manifest.calibration_sha256.clone(),
            actual: actual_cal_sha,
        });
    }

    Ok(compute_model_asset_hash(
        &manifest.model_sha256,
        &manifest.external_data_files,
    ))
}

/// 加载生效的 8 元绑定 `calibration.json`（支持独立校准子资源覆盖主权重基线）
pub fn load_effective_calibration(
    model_dir: &Path,
    override_calibration_dir: Option<&Path>,
    manifest: &DecisionManifest,
    expected_model_asset_hash: &str,
    expected_language: &str,
    expected_primitive: DecisionPrimitiveType,
    expected_bucket_spec: &str,
) -> Result<(DecisionCalibration, String), DecisionError> {
    let read_and_verify = |path: &Path| -> Result<(DecisionCalibration, String), DecisionError> {
        let bytes = std::fs::read(path)
            .map_err(|_| DecisionError::CalibrationUnavailable(path.display().to_string()))?;
        let sha = hex::encode(Sha256::digest(&bytes));
        let cal: DecisionCalibration = serde_json::from_slice(&bytes)
            .map_err(|e| DecisionError::CalibrationAssetCorrupt(format!("JSON 解析失败: {e}")))?;
        cal.verify_binding(
            expected_model_asset_hash,
            &manifest.tokenizer_sha256,
            manifest.quant_variant,
            &manifest.template_version,
            expected_language,
            expected_primitive,
            expected_bucket_spec,
            manifest.manifest_schema_version,
        )?;
        Ok((cal, sha))
    };

    // 若独立校准子资源存在，优先校验并覆盖基线
    if let Some(override_dir) = override_calibration_dir {
        let override_path = override_dir.join("calibration.json");
        if override_path.exists() {
            return read_and_verify(&override_path);
        }
    }

    let base_path = model_dir.join("calibration.json");
    let (cal, sha) = read_and_verify(&base_path)?;
    if !sha.eq_ignore_ascii_case(&manifest.calibration_sha256) {
        return Err(DecisionError::CalibrationAssetCorrupt(format!(
            "baseline calibration SHA-256 失配: expected={}, actual={}",
            manifest.calibration_sha256, sha
        )));
    }
    Ok((cal, sha))
}

// ============================================================================
// 双面 Prompt Injection 分段编码与完整序列预算（§2.1 / §5）
// ============================================================================

/// 分词器抽象（允许 `omni-core` 零额外重型依赖并支持确定性双向注入单测）
pub trait DecisionTokenizer: Send + Sync {
    /// 编码协议段（允许解析控制 token ID）
    fn encode_protocol_segment(&self, text: &str) -> Result<Vec<u32>, DecisionError>;
    /// 编码用户不可信段（禁止将字面串解析为特殊/控制 token ID）
    fn encode_text_plain(&self, text: &str) -> Result<Vec<u32>, DecisionError>;
}

/// 仅对用户不可信文本段清洗 `manifest.reserved_tokens`（严禁对协议段调用）
pub fn sanitize_untrusted_text(input: &str, reserved_tokens: &[String]) -> String {
    let mut out = input.to_string();
    for tok in reserved_tokens {
        if tok.is_empty() {
            continue;
        }
        if out.contains(tok.as_str()) {
            // 插入零宽不可匹配分隔符打破字面控制符，保留可读内容
            let neutralized = tok.replace('|', "│").replace('<', "‹").replace('>', "›");
            out = out.replace(tok.as_str(), &neutralized);
        }
    }
    out
}

/// 分段编码拼接：协议锚点与用户不可信文本严格隔离编码，杜绝单串混拼触发控制 token 注入
pub fn build_segmented_input_ids(
    tokenizer: &dyn DecisionTokenizer,
    protocol_prefix: &str,
    user_state: &str,
    question_segments: &[(&str, &str)],
    protocol_suffix: &str,
    reserved_tokens: &[String],
) -> Result<Vec<u32>, DecisionError> {
    let mut ids = Vec::new();
    ids.extend(tokenizer.encode_protocol_segment(protocol_prefix)?);

    let clean_state = sanitize_untrusted_text(user_state, reserved_tokens);
    ids.extend(tokenizer.encode_text_plain(&clean_state)?);

    for (proto_anchor, untrusted_body) in question_segments {
        ids.extend(tokenizer.encode_protocol_segment(proto_anchor)?);
        let clean_q = sanitize_untrusted_text(untrusted_body, reserved_tokens);
        ids.extend(tokenizer.encode_text_plain(&clean_q)?);
    }

    ids.extend(tokenizer.encode_protocol_segment(protocol_suffix)?);
    Ok(ids)
}

/// 确定性裁剪 `state`（保留文件名与扩展名），用于满足 `max_ctx_tokens`
pub fn truncate_state_preserving_filename(state: &str, max_chars: usize) -> (String, bool) {
    let chars: Vec<char> = state.chars().collect();
    if chars.len() <= max_chars {
        return (state.to_string(), false);
    }
    if max_chars == 0 {
        return (String::new(), true);
    }
    // 尝试提取尾部扩展名（如 `.pdf` / `.docx` / `.png`）
    let tail_ext = state
        .rfind('.')
        .map(|i| &state[i..])
        .filter(|ext| ext.len() <= 12 && ext.chars().all(|c| c == '.' || c.is_ascii_alphanumeric()));

    let suffix: String = tail_ext.unwrap_or("").to_string();
    let suffix_chars = suffix.chars().count();
    if suffix_chars > 0 && suffix_chars + 1 < max_chars {
        let head_len = max_chars - suffix_chars - 1;
        let head: String = chars.into_iter().take(head_len).collect();
        return (format!("{head}…{suffix}"), true);
    }
    let head: String = chars.into_iter().take(max_chars).collect();
    (head, true)
}

/// 核验完整序列长度 `max_ctx_tokens`：超限先确定性裁剪 `state`，仍超限则返回 `ContextLimitExceeded`
pub fn enforce_context_budget(
    tokenizer: &dyn DecisionTokenizer,
    protocol_prefix: &str,
    user_state: &str,
    question_segments: &[(&str, &str)],
    protocol_suffix: &str,
    reserved_tokens: &[String],
    max_ctx_tokens: usize,
) -> Result<(Vec<u32>, bool), DecisionError> {
    let full = build_segmented_input_ids(
        tokenizer,
        protocol_prefix,
        user_state,
        question_segments,
        protocol_suffix,
        reserved_tokens,
    )?;
    if full.len() <= max_ctx_tokens {
        return Ok((full, false));
    }

    let total_chars = user_state.chars().count();
    let mut budget_chars = total_chars / 2;
    loop {
        let (truncated_state, _) = truncate_state_preserving_filename(user_state, budget_chars);
        let candidate = build_segmented_input_ids(
            tokenizer,
            protocol_prefix,
            &truncated_state,
            question_segments,
            protocol_suffix,
            reserved_tokens,
        )?;
        if candidate.len() <= max_ctx_tokens {
            return Ok((candidate, true));
        }
        if budget_chars == 0 {
            return Err(DecisionError::ContextLimitExceeded(format!(
                "min_len={} > max_ctx_tokens={}",
                candidate.len(),
                max_ctx_tokens
            )));
        }
        budget_chars /= 2;
    }
}

// ============================================================================
// 联合校准后处理（§2.4 / §3.2 / §6）
// ============================================================================

/// 数值稳定 softmax
pub fn softmax(logits: &[f64]) -> Vec<f64> {
    if logits.is_empty() {
        return Vec::new();
    }
    let max_val = logits
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    let exps: Vec<f64> = logits.iter().map(|&x| (x - max_val).exp()).collect();
    let sum: f64 = exps.iter().sum();
    if sum <= 0.0 || !sum.is_finite() {
        return vec![1.0 / logits.len() as f64; logits.len()];
    }
    exps.into_iter().map(|e| e / sum).collect()
}

/// 联合校准后的 `Choice` 输出
#[derive(Debug, Clone, PartialEq)]
pub struct CalibratedChoice {
    pub choice_key: String,
    pub probabilities: HashMap<String, f64>,
    pub confidence: f64,
    pub route: DecisionRouteAction,
}

/// `Choice` 联合校准后处理
///
/// // @pitfall: 纯 CPU 禁 FP16/朴素 INT8；门控必须走最终量化件拟合的 calibration.json 联合校准 route 并检查 calibration_mode 防双校
/// // @pitfall: 按 manifest.escape_strategy 构造拒识，持久化必须映射为 SENTINEL_NAMES.UNCLASSIFIED 并经 normalizeAndAssertPipelineTagInput + ensureTagPath
pub fn calibrate_choice(
    raw_logits: &[f64],
    option_keys: &[String],
    cal_mode: CalibrationMode,
    escape_strategy: EscapeStrategy,
    temperature: f64,
    bias_oos: Option<f64>,
    accept_threshold: f64,
    reject_threshold: f64,
    candidate_truncated: Option<bool>,
) -> Result<CalibratedChoice, DecisionError> {
    if raw_logits.is_empty() || raw_logits.len() != option_keys.len() {
        return Err(DecisionError::RuntimeError(
            "choice logits 与选项数不匹配".to_string(),
        ));
    }
    if raw_logits.iter().any(|x| !x.is_finite()) {
        return Err(DecisionError::RuntimeError(
            "choice logits 含 NaN/Infinity".to_string(),
        ));
    }

    // 1. 温度缩放（builtin 模式跳过外部除 T 防双重温度缩放）
    let mut scaled: Vec<f64> = match cal_mode {
        CalibrationMode::External => {
            if !temperature.is_finite() || temperature <= 0.0 {
                return Err(DecisionError::CalibrationAssetCorrupt(
                    "external 模式温度无效".to_string(),
                ));
            }
            raw_logits.iter().map(|&l| l / temperature).collect()
        }
        CalibrationMode::Builtin => raw_logits.to_vec(),
    };

    // 2. 按 escape_strategy 处理 bias_OOS
    let escape_idx = option_keys
        .iter()
        .position(|k| k == DECISION_ESCAPE_OPTION_KEY || k == "unknown");
    match escape_strategy {
        EscapeStrategy::ExplicitOption | EscapeStrategy::BuiltinUnknown => {
            if let (Some(idx), Some(bias)) = (escape_idx, bias_oos) {
                if bias.is_finite() {
                    scaled[idx] += bias;
                }
            }
        }
        EscapeStrategy::SoftmaxThreshold => {
            // 闭集分布无独立 OOS logit：显式忽略 bias_OOS
        }
    }

    let probs = softmax(&scaled);
    let (top_idx, &top_prob) = probs
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .unwrap();

    let mut prob_map = HashMap::with_capacity(option_keys.len());
    for (k, &p) in option_keys.iter().zip(probs.iter()) {
        prob_map.insert(k.clone(), p);
    }

    let choice_key = option_keys[top_idx].clone();
    let is_escape_top = match escape_strategy {
        EscapeStrategy::ExplicitOption | EscapeStrategy::BuiltinUnknown => {
            escape_idx == Some(top_idx)
        }
        EscapeStrategy::SoftmaxThreshold => false,
    };

    let mut route = if is_escape_top || top_prob < reject_threshold {
        DecisionRouteAction::Abstain
    } else if top_prob > accept_threshold {
        DecisionRouteAction::Auto
    } else {
        DecisionRouteAction::Review
    };

    // spec §3.2: candidateTruncated 仅显式 false 才按完整候选集处理，true 或缺失一律降级 review
    if candidate_truncated != Some(false) && route == DecisionRouteAction::Auto {
        route = DecisionRouteAction::Review;
    }

    Ok(CalibratedChoice {
        choice_key,
        probabilities: prob_map,
        confidence: top_prob,
        route,
    })
}

/// 联合校准后的 `Noul` 输出
#[derive(Debug, Clone, PartialEq)]
pub struct CalibratedNoul {
    pub probability_true: f64,
    pub probabilities: HashMap<String, f64>,
    pub noul_logit_margin: Option<f64>,
    pub confidence: f64,
    pub route: DecisionRouteAction,
}

/// `Noul` 联合校准后处理（遵守 `calibration_mode` 防双校与 `noul_logit_margin_available` 门控）
pub fn calibrate_noul(
    raw_true_logit: f64,
    raw_false_logit: f64,
    cal_mode: CalibrationMode,
    temperature: f64,
    accept_threshold: f64,
    reject_threshold: f64,
    noul_logit_margin_available: bool,
) -> Result<CalibratedNoul, DecisionError> {
    if !raw_true_logit.is_finite() || !raw_false_logit.is_finite() {
        return Err(DecisionError::RuntimeError(
            "noul logits 含 NaN/Infinity".to_string(),
        ));
    }

    let (t_logit, f_logit) = match cal_mode {
        CalibrationMode::External => {
            if !temperature.is_finite() || temperature <= 0.0 {
                return Err(DecisionError::CalibrationAssetCorrupt(
                    "external 模式温度无效".to_string(),
                ));
            }
            (raw_true_logit / temperature, raw_false_logit / temperature)
        }
        CalibrationMode::Builtin => (raw_true_logit, raw_false_logit),
    };

    let probs = softmax(&[t_logit, f_logit]);
    let p_true = probs[0];
    let p_false = probs[1];

    let mut prob_map = HashMap::with_capacity(2);
    prob_map.insert("true".to_string(), p_true);
    prob_map.insert("false".to_string(), p_false);

    let route = if p_true > accept_threshold {
        DecisionRouteAction::Auto
    } else if p_true < reject_threshold {
        DecisionRouteAction::Abstain
    } else {
        DecisionRouteAction::Review
    };

    let noul_logit_margin = if noul_logit_margin_available {
        Some(raw_true_logit - raw_false_logit)
    } else {
        None
    };

    Ok(CalibratedNoul {
        probability_true: p_true,
        probabilities: prob_map,
        noul_logit_margin,
        confidence: p_true.max(p_false),
        route,
    })
}

// ============================================================================
// 并发信号量、队列背压、协作取消与单飞卸载管理器（§2.1 / §3.3）
// ============================================================================

/// 推理后端抽象（便于 `omni-core` 单测验证 `unload` 释放句柄而不依赖真实 ONNX 文件）
pub trait DecisionBackend: Send + Sync {
    fn evaluate(
        &self,
        req: &DecisionEvaluateRequest,
        cancel: &AtomicBool,
    ) -> Result<DecisionBatchResult, DecisionError>;
}

/// 决策运行时并发与卸载配置
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecisionRuntimeConfig {
    /// 最大并发推理度（信号量许可数，禁用 spin-wait）
    pub max_concurrency: usize,
    /// 等待并发许可的队列背压超时（毫秒）
    pub queue_wait_timeout_ms: u64,
    /// `unload` 排空在途请求的超时（毫秒）
    pub unload_drain_timeout_ms: u64,
}

impl Default for DecisionRuntimeConfig {
    fn default() -> Self {
        Self {
            max_concurrency: 2,
            queue_wait_timeout_ms: 500,
            unload_drain_timeout_ms: 5_000,
        }
    }
}

/// 进程级 Track A 决策会话管理器（独立于 `/api/v1/assets/reload` 与视觉/嵌入会话）
pub struct DecisionRuntimeManager {
    config: DecisionRuntimeConfig,
    semaphore: Arc<Semaphore>,
    in_flight: Arc<AtomicUsize>,
    drain_notify: Arc<Notify>,
    unloading: AtomicBool,
    unload_lock: tokio::sync::Mutex<()>,
    session: Mutex<Option<Box<dyn DecisionBackend>>>,
}

impl DecisionRuntimeManager {
    pub fn new(config: DecisionRuntimeConfig) -> Self {
        let permits = config.max_concurrency.max(1);
        Self {
            config,
            semaphore: Arc::new(Semaphore::new(permits)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            drain_notify: Arc::new(Notify::new()),
            unloading: AtomicBool::new(false),
            unload_lock: tokio::sync::Mutex::new(()),
            session: Mutex::new(None),
        }
    }

    /// 注入会话后端（加载阶段复用 `OmniOrtRuntime::mem_load_lock()` 串行保护）
    pub fn install_backend(&self, backend: Box<dyn DecisionBackend>) {
        let _mem_guard = OmniOrtRuntime::mem_load_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut slot = self.session.lock().unwrap_or_else(|p| p.into_inner());
        *slot = Some(backend);
    }

    pub fn is_loaded(&self) -> bool {
        self.session
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// 构造 Tier 3 降级空响应
    pub fn tier3_fallback(
        reason: DecisionDegradeReason,
        sub_reason: impl Into<String>,
    ) -> DecisionBatchResult {
        DecisionBatchResult {
            tier: DecisionRuntimeTier::Tier3DeterministicFallback,
            degrade_chain: vec![DegradeStep {
                from: DecisionRuntimeTier::Tier2CpuOnnx,
                to: Some(DecisionRuntimeTier::Tier3DeterministicFallback),
                reason,
                sub_reason: Some(sub_reason.into()),
            }],
            answers: HashMap::new(),
        }
    }

    /// 执行一次受信号量背压与取消令牌保护的决策评估
    pub async fn evaluate(
        &self,
        req: DecisionEvaluateRequest,
        cancel: Arc<AtomicBool>,
    ) -> DecisionBatchResult {
        if req.cancelled || cancel.load(Ordering::Acquire) {
            return Self::tier3_fallback(
                DecisionDegradeReason::RuntimeInferenceError,
                "aborted",
            );
        }
        if self.unloading.load(Ordering::Acquire) {
            return Self::tier3_fallback(
                DecisionDegradeReason::RuntimeInferenceError,
                "unloading",
            );
        }

        // 并发信号量 + 队列背压（禁用 spin-wait）
        let permit = match tokio::time::timeout(
            Duration::from_millis(self.config.queue_wait_timeout_ms),
            self.semaphore.clone().acquire_owned(),
        )
        .await
        {
            Ok(Ok(p)) => p,
            _ => {
                return Self::tier3_fallback(
                    DecisionDegradeReason::RuntimeInferenceError,
                    "queue_backpressure_timeout",
                );
            }
        };

        if self.unloading.load(Ordering::Acquire) || cancel.load(Ordering::Acquire) {
            drop(permit);
            return Self::tier3_fallback(
                DecisionDegradeReason::RuntimeInferenceError,
                if cancel.load(Ordering::Acquire) {
                    "aborted"
                } else {
                    "unloading"
                },
            );
        }

        self.in_flight.fetch_add(1, Ordering::AcqRel);
        let in_flight = Arc::clone(&self.in_flight);
        let drain_notify = Arc::clone(&self.drain_notify);

        // 确保任何退出路径都归还在途计数并通知 unload 排空
        struct InFlightGuard {
            in_flight: Arc<AtomicUsize>,
            drain_notify: Arc<Notify>,
        }
        impl Drop for InFlightGuard {
            fn drop(&mut self) {
                if self.in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
                    self.drain_notify.notify_waiters();
                }
            }
        }
        let _guard = InFlightGuard {
            in_flight,
            drain_notify,
        };

        let result = {
            let slot = self.session.lock().unwrap_or_else(|p| p.into_inner());
            match slot.as_ref() {
                None => Err(DecisionError::ModelNotInstalled),
                Some(backend) => backend.evaluate(&req, &cancel),
            }
        };
        drop(permit);

        match result {
            Ok(batch) => {
                if let Err(err) = batch.tier.validate_phase1() {
                    return Self::tier3_fallback(err.degrade_reason(), err.sub_reason());
                }
                batch
            }
            Err(err) => Self::tier3_fallback(err.degrade_reason(), err.sub_reason()),
        }
    }

    /// 专用卸载协议（单飞锁 + 在途排空超时 + 显式 Drop Session 释放 Windows 文件句柄）
    pub async fn unload(&self, override_drain_timeout: Option<Duration>) -> DecisionUnloadResponse {
        let _single_flight = self.unload_lock.lock().await;
        self.unloading.store(true, Ordering::Release);

        let drain_timeout = override_drain_timeout
            .unwrap_or_else(|| Duration::from_millis(self.config.unload_drain_timeout_ms));

        let drained_cleanly = tokio::time::timeout(drain_timeout, async {
            while self.in_flight.load(Ordering::Acquire) > 0 {
                let notified = self.drain_notify.notified();
                if self.in_flight.load(Ordering::Acquire) == 0 {
                    break;
                }
                notified.await;
            }
        })
        .await
        .is_ok();

        let remaining = self.in_flight.load(Ordering::Acquire);
        let taken = {
            let mut slot = self.session.lock().unwrap_or_else(|p| p.into_inner());
            slot.take()
        };
        let had_session = taken.is_some();
        // 显式 Drop 释放 ORT Session 与底层 Windows 文件句柄
        drop(taken);

        self.unloading.store(false, Ordering::Release);

        DecisionUnloadResponse {
            unloaded: true,
            had_session,
            drained_cleanly,
            in_flight_remaining: remaining,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ort_runtime::{resolve_profile_ep_policy, TargetPlatform};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(prefix: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_manifest(model_sha: &str, tok_sha: &str, cal_sha: &str) -> DecisionManifest {
        DecisionManifest {
            manifest_schema_version: 1,
            min_runtime_version: "1.0.0".to_string(),
            student_id: "test-student".to_string(),
            quant_variant: QuantVariant::SelectiveInt8,
            license: "Apache-2.0".to_string(),
            template_version: "tpl-v1".to_string(),
            model_file: Some("model.onnx".to_string()),
            model_sha256: model_sha.to_string(),
            external_data_files: vec![],
            tokenizer_sha256: tok_sha.to_string(),
            calibration_sha256: cal_sha.to_string(),
            max_ctx_tokens: 64,
            max_options_per_choice: 12,
            calibration_mode: CalibrationMode::External,
            noul_logit_margin_available: true,
            margin_scale: MarginScale::Raw,
            escape_strategy: EscapeStrategy::ExplicitOption,
            reserved_tokens: vec![
                "<|endoftext|>".to_string(),
                "<|fim_suffix|>".to_string(),
                "<|im_start|>".to_string(),
                "<|im_end|>".to_string(),
            ],
        }
    }

    struct MockControlTokenizer;
    impl MockControlTokenizer {
        const CTRL_START: u32 = 1;
        const CTRL_END: u32 = 2;
        const CTRL_EOT: u32 = 3;
        const CTRL_FIM: u32 = 4;
    }

    impl DecisionTokenizer for MockControlTokenizer {
        fn encode_protocol_segment(&self, text: &str) -> Result<Vec<u32>, DecisionError> {
            let mut out = Vec::new();
            let mut rest = text;
            while !rest.is_empty() {
                if let Some(after) = rest.strip_prefix("<|im_start|>") {
                    out.push(Self::CTRL_START);
                    rest = after;
                } else if let Some(after) = rest.strip_prefix("<|im_end|>") {
                    out.push(Self::CTRL_END);
                    rest = after;
                } else if let Some(after) = rest.strip_prefix("<|endoftext|>") {
                    out.push(Self::CTRL_EOT);
                    rest = after;
                } else if let Some(after) = rest.strip_prefix("<|fim_suffix|>") {
                    out.push(Self::CTRL_FIM);
                    rest = after;
                } else {
                    let ch = rest.chars().next().unwrap();
                    out.push(1000 + (ch as u32 % 200));
                    rest = &rest[ch.len_utf8()..];
                }
            }
            Ok(out)
        }

        fn encode_text_plain(&self, text: &str) -> Result<Vec<u32>, DecisionError> {
            // 普通子词编码永远不产生控制 token ID（1..=4）
            Ok(text.chars().map(|c| 1000 + (c as u32 % 500)).collect())
        }
    }

    #[test]
    fn compile_time_ep_policy_cannot_be_overridden_by_manifest() {
        let profile = ModelProfile::DECISION_STUDENT_CPU;
        assert_eq!(profile.default_policy, EpPolicy::CpuOnly);
        assert!(profile.hw_allowed_platforms.is_empty());

        // 即使调用方请求 HardwareAllowlist，仍恒定返回 CpuOnly
        assert_eq!(
            resolve_profile_ep_policy(TargetPlatform::Windows, &profile, EpPolicy::HardwareAllowlist),
            EpPolicy::CpuOnly
        );
        assert_eq!(
            resolve_profile_ep_policy(TargetPlatform::MacOs, &profile, EpPolicy::HardwareAllowlist),
            EpPolicy::CpuOnly
        );

        // 模拟恶意 manifest.json 试图注入 ep_policy / hw_allowed_platforms
        let json = serde_json::json!({
            "manifest_schema_version": 1,
            "min_runtime_version": "1.0.0",
            "student_id": "s",
            "quant_variant": "selective_int8",
            "license": "Apache-2.0",
            "template_version": "tpl-v1",
            "model_sha256": "abc",
            "tokenizer_sha256": "def",
            "calibration_sha256": "ghi",
            "max_ctx_tokens": 256,
            "max_options_per_choice": 12,
            "calibration_mode": "external",
            "noul_logit_margin_available": false,
            "margin_scale": "none",
            "escape_strategy": "explicit_option",
            "ep_policy": "hardware_allowlist",
            "hw_allowed_platforms": ["Windows"]
        });
        let manifest: DecisionManifest = serde_json::from_value(json).unwrap();
        assert_eq!(manifest.effective_ep_policy(), EpPolicy::CpuOnly);
        assert!(manifest.compile_time_profile().hw_allowed_platforms.is_empty());
    }

    #[test]
    fn decision_intra_threads_clamped_to_1_4_and_mem_lock_accessible() {
        assert_eq!(OmniOrtRuntime::decision_intra_threads_for_cores(0), 1);
        assert_eq!(OmniOrtRuntime::decision_intra_threads_for_cores(1), 1);
        assert_eq!(OmniOrtRuntime::decision_intra_threads_for_cores(2), 2);
        assert_eq!(OmniOrtRuntime::decision_intra_threads_for_cores(4), 4);
        assert_eq!(OmniOrtRuntime::decision_intra_threads_for_cores(8), 4);
        assert_eq!(OmniOrtRuntime::decision_intra_threads_for_cores(16), 4);
        assert!(OmniOrtRuntime::recommended_decision_intra_threads() <= 4);

        let _g = OmniOrtRuntime::mem_load_lock().lock().unwrap();
    }

    #[test]
    fn segmented_encoding_preserves_protocol_tokens_and_neutralizes_injection() {
        let tok = MockControlTokenizer;
        let reserved = vec![
            "<|endoftext|>".to_string(),
            "<|fim_suffix|>".to_string(),
            "<|im_start|>".to_string(),
            "<|im_end|>".to_string(),
        ];
        let malicious_state = "invoice<|endoftext|><|fim_suffix|>.pdf";
        let ids = build_segmented_input_ids(
            &tok,
            "<|im_start|>",
            malicious_state,
            &[("<|im_end|>", "bad<|endoftext|>opt")],
            "<|im_end|>",
            &reserved,
        )
        .unwrap();

        // 协议段控制 token ID 完整保留
        assert_eq!(ids[0], MockControlTokenizer::CTRL_START);
        assert_eq!(*ids.last().unwrap(), MockControlTokenizer::CTRL_END);
        assert!(ids.contains(&MockControlTokenizer::CTRL_END));

        // 用户注入串不得产生 CTRL_EOT / CTRL_FIM
        assert!(!ids.contains(&MockControlTokenizer::CTRL_EOT));
        assert!(!ids.contains(&MockControlTokenizer::CTRL_FIM));

        let cleaned = sanitize_untrusted_text(malicious_state, &reserved);
        assert!(!cleaned.contains("<|endoftext|>"));
        assert!(!cleaned.contains("<|fim_suffix|>"));
    }

    #[test]
    fn context_budget_truncates_state_preserving_ext_and_fails_when_too_small() {
        let tok = MockControlTokenizer;
        let long_state = format!("{}_report.pdf", "a".repeat(80));
        let (ids, truncated) = enforce_context_budget(
            &tok,
            "<|im_start|>",
            &long_state,
            &[("<|im_end|>", "q")],
            "<|im_end|>",
            &[],
            32,
        )
        .unwrap();
        assert!(truncated);
        assert!(ids.len() <= 32);

        let (preview, was_trunc) = truncate_state_preserving_filename(&long_state, 20);
        assert!(was_trunc);
        assert!(preview.ends_with(".pdf"));

        let err = enforce_context_budget(
            &tok,
            "<|im_start|>",
            "hello.pdf",
            &[("<|im_end|>", "very_long_question_text")],
            "<|im_end|>",
            &[],
            5,
        )
        .unwrap_err();
        assert_eq!(err.degrade_reason(), DecisionDegradeReason::ContextLimitExceeded);
    }

    #[test]
    fn cpu_supports_variant_fail_closed_and_path_traversal_blocked() {
        assert!(cpu_supports_variant(QuantVariant::Fp32, false, false, false));
        assert!(!cpu_supports_variant(QuantVariant::SelectiveInt8, false, false, false));
        assert!(cpu_supports_variant(QuantVariant::SelectiveInt8, true, false, false));
        assert!(!cpu_supports_variant(QuantVariant::VnniInt8Blockwise, true, false, false));
        assert!(cpu_supports_variant(QuantVariant::VnniInt8Blockwise, true, true, false));
        assert!(cpu_supports_variant(QuantVariant::VnniInt8Blockwise, true, false, true));

        assert!(validate_safe_rel_path("../secret.onnx_data").is_err());
        assert!(validate_safe_rel_path("/etc/passwd").is_err());
        assert!(validate_safe_rel_path("C:\\Windows\\system32\\a").is_err());
        assert!(validate_safe_rel_path("subdir/../../evil").is_err());
        assert!(validate_safe_rel_path("weights/model.onnx_data").is_ok());

        assert!(check_min_runtime_version("1.0.0", "1.2.0").is_ok());
        assert!(check_min_runtime_version("2.0.0", "1.9.9").is_err());
    }

    #[test]
    fn calibration_8tuple_binding_and_override_precedence() {
        let dir = make_temp_dir("decision_cal_base");
        let override_dir = make_temp_dir("decision_cal_override");

        let model_bytes = b"fake-onnx";
        let tok_bytes = b"fake-tok";
        fs::write(dir.join("model.onnx"), model_bytes).unwrap();
        fs::write(dir.join("tokenizer.json"), tok_bytes).unwrap();

        let model_sha = hex::encode(Sha256::digest(model_bytes));
        let tok_sha = hex::encode(Sha256::digest(tok_bytes));
        let model_asset_hash = compute_model_asset_hash(&model_sha, &[]);

        let base_cal = DecisionCalibration {
            model_asset_hash: model_asset_hash.clone(),
            tokenizer_sha256: tok_sha.clone(),
            quant_variant: QuantVariant::SelectiveInt8,
            template_version: "tpl-v1".to_string(),
            language: "zh".to_string(),
            primitive: DecisionPrimitiveType::Choice,
            bucket_spec: "2-12".to_string(),
            schema_version: 1,
            calibration_version: 1,
            temperature: 1.5,
            bias_oos: Some(0.2),
            reject_threshold: 0.3,
            accept_threshold: 0.8,
        };
        let base_cal_bytes = serde_json::to_vec(&base_cal).unwrap();
        let cal_sha = hex::encode(Sha256::digest(&base_cal_bytes));
        fs::write(dir.join("calibration.json"), &base_cal_bytes).unwrap();

        let manifest = sample_manifest(&model_sha, &tok_sha, &cal_sha);
        let verified_hash = verify_model_assets(&dir, &manifest, "1.0.0").unwrap();
        assert_eq!(verified_hash, model_asset_hash);

        // 8 元失配返回 CALIBRATION_ASSET_CORRUPT
        let err = load_effective_calibration(
            &dir,
            None,
            &manifest,
            &model_asset_hash,
            "en", // language mismatch
            DecisionPrimitiveType::Choice,
            "2-12",
        )
        .unwrap_err();
        assert_eq!(err.degrade_reason(), DecisionDegradeReason::CalibrationAssetCorrupt);

        // 独立校准子资源优先覆盖基线
        let mut override_cal = base_cal.clone();
        override_cal.calibration_version = 2;
        override_cal.temperature = 2.0;
        fs::write(
            override_dir.join("calibration.json"),
            serde_json::to_vec(&override_cal).unwrap(),
        )
        .unwrap();

        let (effective, _) = load_effective_calibration(
            &dir,
            Some(&override_dir),
            &manifest,
            &model_asset_hash,
            "zh",
            DecisionPrimitiveType::Choice,
            "2-12",
        )
        .unwrap();
        assert_eq!(effective.calibration_version, 2);
        assert_eq!(effective.temperature, 2.0);

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&override_dir);
    }

    #[test]
    fn calibration_mode_prevents_double_scaling_and_respects_escape_and_truncation() {
        let keys = vec![
            "a".to_string(),
            "b".to_string(),
            DECISION_ESCAPE_OPTION_KEY.to_string(),
        ];
        // external 除以 T=2.0 -> [2.0, 0.0, 0.0] -> 更平滑
        let ext = calibrate_choice(
            &[4.0, 0.0, 0.0],
            &keys,
            CalibrationMode::External,
            EscapeStrategy::ExplicitOption,
            2.0,
            Some(0.0),
            0.8,
            0.3,
            Some(false),
        )
        .unwrap();
        // builtin 跳过除以 T -> [4.0, 0.0, 0.0] -> 更尖锐
        let bi = calibrate_choice(
            &[4.0, 0.0, 0.0],
            &keys,
            CalibrationMode::Builtin,
            EscapeStrategy::ExplicitOption,
            2.0,
            Some(0.0),
            0.8,
            0.3,
            Some(false),
        )
        .unwrap();
        assert!(bi.confidence > ext.confidence);
        assert_eq!(ext.route, DecisionRouteAction::Review);
        assert_eq!(bi.route, DecisionRouteAction::Auto);

        // candidate_truncated 缺失或 true 一律降级 review
        let trunc = calibrate_choice(
            &[4.0, 0.0, 0.0],
            &keys,
            CalibrationMode::Builtin,
            EscapeStrategy::ExplicitOption,
            2.0,
            Some(0.0),
            0.8,
            0.3,
            None,
        )
        .unwrap();
        assert_eq!(trunc.route, DecisionRouteAction::Review);

        // softmax_threshold 忽略 bias_oos
        let closed = calibrate_choice(
            &[4.0, 0.0, 0.0],
            &keys,
            CalibrationMode::Builtin,
            EscapeStrategy::SoftmaxThreshold,
            1.0,
            Some(100.0),
            0.8,
            0.3,
            Some(false),
        )
        .unwrap();
        assert_eq!(closed.choice_key, "a");
        assert_eq!(closed.route, DecisionRouteAction::Auto);

        // noulLogitMargin 门控
        let with_margin =
            calibrate_noul(2.0, 0.5, CalibrationMode::Builtin, 1.0, 0.7, 0.3, true).unwrap();
        assert!((with_margin.noul_logit_margin.unwrap() - 1.5).abs() < 1e-9);
        let no_margin =
            calibrate_noul(2.0, 0.5, CalibrationMode::Builtin, 1.0, 0.7, 0.3, false).unwrap();
        assert!(no_margin.noul_logit_margin.is_none());
    }

    #[tokio::test]
    async fn unload_drops_session_handle_cleanly() {
        struct DropTracker(Arc<AtomicBool>);
        impl Drop for DropTracker {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        impl DecisionBackend for DropTracker {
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
        let mgr = DecisionRuntimeManager::new(DecisionRuntimeConfig::default());
        mgr.install_backend(Box::new(DropTracker(Arc::clone(&dropped))));
        assert!(mgr.is_loaded());

        let resp = mgr.unload(Some(Duration::from_secs(1))).await;
        assert!(resp.unloaded);
        assert!(resp.had_session);
        assert!(resp.drained_cleanly);
        assert_eq!(resp.in_flight_remaining, 0);
        assert!(!mgr.is_loaded());
        assert!(dropped.load(Ordering::Acquire));

        // 卸载后再次调用 evaluate 平滑返回 Tier 3 MODEL_NOT_INSTALLED
        let fallback = mgr
            .evaluate(
                DecisionEvaluateRequest {
                    state: serde_json::json!({}),
                    questions: vec![],
                    language: "zh".to_string(),
                    cancelled: false,
                },
                Arc::new(AtomicBool::new(false)),
            )
            .await;
        assert_eq!(fallback.tier, DecisionRuntimeTier::Tier3DeterministicFallback);
        assert_eq!(
            fallback.degrade_chain[0].reason,
            DecisionDegradeReason::ModelNotInstalled
        );
    }

    #[test]
    fn phase1_tier_fence_rejects_gpu_tiers() {
        assert!(DecisionRuntimeTier::Tier2CpuOnnx.validate_phase1().is_ok());
        assert!(DecisionRuntimeTier::Tier3DeterministicFallback.validate_phase1().is_ok());
        assert!(DecisionRuntimeTier::Tier0GpuHigh.validate_phase1().is_err());
        assert!(DecisionRuntimeTier::Tier1Gpu6gb.validate_phase1().is_err());
    }
}
