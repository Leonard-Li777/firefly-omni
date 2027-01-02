//! Track A 决策模型运行时（零 Python、纯 CPU `ort`、编译期 `EpPolicy::CpuOnly`）
// @oss-thin-shell: FFDM container framing, 6-state runtime manager, and ProDecisionBundleLoader trait (actual .ffpc decryption & split-key live in omni-pro)
//!
//! 对齐 `docs/specs/decision-model-plugin-and-distillation-spec.md`（v1.10.4）：
//! §2.1 编译期 EP 画像 / 线程配额 / 并发背压 / 资产校验
//! §2.4.3 多桶校准路由（`calibrations.json` + BCP-47 归一化 + 8 语种确定性回退）
//! §3.2 强类型原语 / 降级枚举 / 响应校验
//! §3.3 Manifest 与独立校准子资源热更 / 专用卸载生命周期
//! §5 双面 Prompt Injection 分段编码护栏
//! §6 `@pitfall` 反直觉设计与严禁误删警示

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{Notify, Semaphore};
pub use zeroize::Zeroizing;

use crate::ort_runtime::{EpPolicy, ModelProfile, ModelTier, OmniOrtRuntime};

/// 决策模型 `.ffpc` v2 加密容器槽位名
pub const DECISION_MODEL_FFPC_SLOT: &str = "decision_model";
/// 决策模型 `.ffpc` v2 加密容器角色名
pub const DECISION_MODEL_FFPC_ROLE: &str = "decision_bundle";
/// 决策模型 `FFDM` 单文件双载荷内部明文帧魔数
pub const DECISION_FFDM_MAGIC: &[u8; 4] = b"FFDM";
/// 决策模型 `FFDM` 内部明文帧版本号
pub const DECISION_FFDM_VERSION: u16 = 1;
/// `FFDM` 固定头长度：magic(4) + version(2) + onnx_len(4) + tok_len(4)
pub const DECISION_FFDM_HEADER_LEN: usize = 14;
/// `.ffpc` 磁盘容器最大允许字节数（320 MiB，分配缓冲前强校验）
pub const DECISION_MAX_FFPC_FILE_BYTES: usize = 320 * 1024 * 1024;
/// 单文件自包含 ONNX 最大允许字节数（256 MiB）
pub const DECISION_MAX_ONNX_BYTES: usize = 256 * 1024 * 1024;
/// 裁剪后 `tokenizer.json` 最大允许字节数（32 MiB）
pub const DECISION_MAX_TOK_BYTES: usize = 32 * 1024 * 1024;
/// `FFDM` 明文总帧上限（封包与运行时共用）
pub const DECISION_MAX_FFDM_PLAINTEXT_BYTES: usize =
    DECISION_FFDM_HEADER_LEN + DECISION_MAX_ONNX_BYTES + DECISION_MAX_TOK_BYTES;

/// 封装单文件自包含 ONNX 与裁剪 `tokenizer.json` 为 `FFDM` 双载荷明文帧
///
/// // @pitfall: commit_from_memory 要求单文件自包含 ONNX，严禁拆出 .onnx_data
pub fn encode_ffdm_frame(onnx_bytes: &[u8], tok_bytes: &[u8]) -> Result<Vec<u8>, DecisionError> {
    if onnx_bytes.is_empty() || onnx_bytes.len() > DECISION_MAX_ONNX_BYTES {
        return Err(DecisionError::FfpcDecryptFailed(
            FfpcDecryptFailureReason::FfdmFrameCorrupt,
        ));
    }
    if tok_bytes.is_empty() || tok_bytes.len() > DECISION_MAX_TOK_BYTES {
        return Err(DecisionError::FfpcDecryptFailed(
            FfpcDecryptFailureReason::FfdmFrameCorrupt,
        ));
    }
    let total_len = DECISION_FFDM_HEADER_LEN
        .checked_add(onnx_bytes.len())
        .and_then(|v| v.checked_add(tok_bytes.len()))
        .filter(|&v| v <= DECISION_MAX_FFDM_PLAINTEXT_BYTES)
        .ok_or(DecisionError::FfpcDecryptFailed(
            FfpcDecryptFailureReason::FfdmFrameCorrupt,
        ))?;
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(DECISION_FFDM_MAGIC);
    out.extend_from_slice(&DECISION_FFDM_VERSION.to_le_bytes());
    out.extend_from_slice(&(onnx_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&(tok_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(onnx_bytes);
    out.extend_from_slice(tok_bytes);
    Ok(out)
}

/// 零拷贝切片解析 `FFDM` 双载荷明文帧（严格边界检查，任何越界/零长/尾部垃圾一律 fail-closed）
pub fn parse_ffdm_frame<'a>(plaintext: &'a [u8]) -> Result<(&'a [u8], &'a [u8]), DecisionError> {
    if plaintext.len() < DECISION_FFDM_HEADER_LEN
        || plaintext.len() > DECISION_MAX_FFDM_PLAINTEXT_BYTES
    {
        return Err(DecisionError::FfpcDecryptFailed(
            FfpcDecryptFailureReason::FfdmFrameCorrupt,
        ));
    }
    if &plaintext[0..4] != DECISION_FFDM_MAGIC {
        return Err(DecisionError::FfpcDecryptFailed(
            FfpcDecryptFailureReason::FfdmFrameCorrupt,
        ));
    }
    let version = u16::from_le_bytes([plaintext[4], plaintext[5]]);
    if version != DECISION_FFDM_VERSION {
        return Err(DecisionError::FfpcDecryptFailed(
            FfpcDecryptFailureReason::FfdmFrameCorrupt,
        ));
    }
    let onnx_len = u32::from_le_bytes([plaintext[6], plaintext[7], plaintext[8], plaintext[9]]) as usize;
    let tok_len = u32::from_le_bytes([plaintext[10], plaintext[11], plaintext[12], plaintext[13]]) as usize;
    if onnx_len == 0
        || onnx_len > DECISION_MAX_ONNX_BYTES
        || tok_len == 0
        || tok_len > DECISION_MAX_TOK_BYTES
    {
        return Err(DecisionError::FfpcDecryptFailed(
            FfpcDecryptFailureReason::FfdmFrameCorrupt,
        ));
    }
    let expected_len = DECISION_FFDM_HEADER_LEN
        .checked_add(onnx_len)
        .and_then(|v| v.checked_add(tok_len));
    if expected_len != Some(plaintext.len()) {
        return Err(DecisionError::FfpcDecryptFailed(
            FfpcDecryptFailureReason::FfdmFrameCorrupt,
        ));
    }
    let onnx_end = DECISION_FFDM_HEADER_LEN + onnx_len;
    Ok((
        &plaintext[DECISION_FFDM_HEADER_LEN..onnx_end],
        &plaintext[onnx_end..],
    ))
}

/// 协议层临时逃生键（严禁裸串落库，持久化须映射为 `SENTINEL_NAMES.UNCLASSIFIED`）
pub const DECISION_ESCAPE_OPTION_KEY: &str = "none_of_the_above";

/// 离线训练同源逃生选项规范文本（与 `scripts/decision-model-training/distill_and_export_onnx.py` 100% 一致）
///
/// // @pitfall: Siamese 左右塔必须严守单锚点纯卡片与 ESCAPE_CANONICAL_TEXT/targetText 训推同构，同锚点多 Noul 走 [1+M] 单次前向
pub const ESCAPE_CANONICAL_TEXT: &str = "none_of_the_above | 无匹配选项 | out of scope";

/// `optionPriorLogits` 允许的最大绝对偏置幅度（`τ_prior <= 1.0`）
pub const PRIOR_LOGIT_MAX_ABS: f64 = 1.0;

/// `optionPriorLogits` 与 TS 侧共享的定点量化精度缩放因子（4 位小数，单位 1e-4）
pub const PRIOR_LOGIT_FIXED_SCALE: f64 = 10_000.0;

/// 将 `optionPriorLogits` 值按与 TS `T3` 完全一致的规则进行有限性检查、钳制与定点整数化：
/// - 非有限值（`NaN`/`±Inf`）返回 `None`
/// - 钳制至 `[-tau_max, +tau_max]`（默认 `tau_max = 1.0`）
/// - 使用 `floor(x * 10000 + 0.5)`（与 JS `Math.floor(x * 10000 + 0.5)` 严格同构），消除 `-0.0` 与 `1e-12` 浮点抖动
pub fn quantize_prior_logit_units(value: f64, tau_max: f64) -> Option<i64> {
    if !value.is_finite() || !tau_max.is_finite() || tau_max <= 0.0 {
        return None;
    }
    let limit = tau_max.min(PRIOR_LOGIT_MAX_ABS);
    let clamped = value.clamp(-limit, limit);
    let scaled = clamped * PRIOR_LOGIT_FIXED_SCALE;
    let units = (scaled + 0.5).floor() as i64;
    Some(units)
}

/// 返回定点量化后的 `f64` 偏置值（保证无 `-0.0`）
pub fn quantize_prior_logit(value: f64, tau_max: f64) -> Option<f64> {
    let units = quantize_prior_logit_units(value, tau_max)?;
    if units == 0 {
        Some(0.0)
    } else {
        Some((units as f64) / PRIOR_LOGIT_FIXED_SCALE)
    }
}

/// 无歧义转义编码批内全局唯一 `question.id`（防止 `item_id` 含 `:` 时键冲突覆写）
pub fn encode_batch_question_id(item_id: &str, local_q_id: &str) -> String {
    fn escape_part(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for ch in s.chars() {
            match ch {
                '%' => out.push_str("%25"),
                ':' => out.push_str("%3A"),
                _ => out.push(ch),
            }
        }
        out
    }
    format!("{}:{}", escape_part(item_id), escape_part(local_q_id))
}

/// 运行时主契约版本（用于校验 `manifest.min_runtime_version`）
pub const DECISION_RUNTIME_VERSION: &str = "1.0.0";

/// 校准文件独立 schema 版本常量（与 `manifest.manifest_schema_version` 解耦，v1.10.4）
pub const DECISION_CALIBRATION_SCHEMA_VERSION: u32 = 1;

/// 冻结的 Choice 原语校准分桶枚举（v1.10.4）
pub const DECISION_BUCKET_SPEC_CHOICE: &str = "k_2_12";

/// 冻结的 Noul 原语校准分桶枚举（v1.10.4）
pub const DECISION_BUCKET_SPEC_NOUL: &str = "binary";

/// 返回原语对应的冻结 `bucket_spec` 规范枚举
pub const fn canonical_bucket_spec(primitive: DecisionPrimitiveType) -> &'static str {
    match primitive {
        DecisionPrimitiveType::Choice => DECISION_BUCKET_SPEC_CHOICE,
        DecisionPrimitiveType::Noul => DECISION_BUCKET_SPEC_NOUL,
        DecisionPrimitiveType::Score => "score",
    }
}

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
    #[serde(default)]
    pub instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<DecisionOptionSpec>>,
    /// Choice 必填：仅显式 `Some(false)` 视为完整候选集；`Some(true)` 或 `None` 一律强制 `review`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rubric: Option<Vec<String>>,
    /// Noul 对偶右塔纯文本（搜索候选卡 / 右簇卡片 / 受控标签规范别名）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_text: Option<String>,
    /// S2+ 个性化有界先验偏置（post-temperature `scaled` 空间与 `bias_oos` 同量纲单点叠加）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_prior_logits: Option<HashMap<String, f64>>,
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
    /// 单题级错误隔离通道（如 `CONTEXT_LIMIT_EXCEEDED`），保证同批其余合法题零连坐
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<DecisionDegradeReason>,
    /// Choice 叠加 `optionPriorLogits` 前的双路基准输出（零额外前向，严禁 TS 侧减法重构）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_selected_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_route: Option<DecisionRouteAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_probability: Option<f64>,
    /// T14b：叠加 `optionPriorLogits` 前的完整基础概率分布（供 Group-CRC 离线分位门控）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_probabilities: Option<HashMap<String, f64>>,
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

/// 单锚点批处理项（每文件独立左塔 `stateText`，严禁多文件混塞单一 `state`）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionBatchEvalItem {
    pub item_id: String,
    pub state_text: String,
    pub questions: Vec<DecisionQuestion>,
}

/// T0b 快车道槽位繁忙瞬退原因码（严禁污染 `decision_tier3_ratio_1h` 故障率，单列 `fast_lane_busy_skip`）
pub const ENGINE_SLOT_BUSY_OR_TIMEOUT: &str = "ENGINE_SLOT_BUSY_OR_TIMEOUT";

/// T0b 决策调度优先级：`interactive` 走 `try_acquire` 零阻塞快车道，`background` 走慢车道并礼让交互请求
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DecisionPriority {
    Interactive,
    #[default]
    Background,
}

/// `POST /api/v1/decision/evaluate` 请求体
///
/// 支持新版 `batchItems`（`alias = "batch_items"`）与旧版顶层 `state` + `questions` 向后兼容归一化；
/// 若同时提供或为空批次，拒绝并返回 `schema_invalid`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionEvaluateRequest {
    #[serde(default)]
    pub state: serde_json::Value,
    #[serde(default)]
    pub questions: Vec<DecisionQuestion>,
    #[serde(default, alias = "batch_items", skip_serializing_if = "Vec::is_empty")]
    pub batch_items: Vec<DecisionBatchEvalItem>,
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub priority: DecisionPriority,
}

impl DecisionEvaluateRequest {
    /// 将顶层旧协议或新版 `batchItems` 归一化为标准单锚点批次，并校验冲突、空批与全局 `q.id` 唯一性
    pub fn normalize_batch_items(&self) -> Result<Vec<DecisionBatchEvalItem>, DecisionError> {
        let has_legacy = !self.state.is_null() || !self.questions.is_empty();
        let has_batch = !self.batch_items.is_empty();

        if has_legacy && has_batch {
            return Err(DecisionError::SchemaInvalid(
                "顶层 state/questions 与 batchItems 不可同时提供".to_string(),
            ));
        }

        let items = if has_batch {
            if self.batch_items.iter().all(|it| it.questions.is_empty()) {
                return Err(DecisionError::SchemaInvalid(
                    "batchItems 不含任何问题".to_string(),
                ));
            }
            self.batch_items.clone()
        } else if has_legacy {
            if self.questions.is_empty() {
                return Err(DecisionError::SchemaInvalid(
                    "空批次请求：questions 为空".to_string(),
                ));
            }
            vec![DecisionBatchEvalItem {
                item_id: "__legacy__".to_string(),
                state_text: serialize_state_for_siamese(&self.state),
                questions: self.questions.clone(),
            }]
        } else {
            return Err(DecisionError::SchemaInvalid(
                "空批次请求：缺少 questions 或 batchItems".to_string(),
            ));
        };

        let mut seen_ids = std::collections::HashSet::new();
        for item in &items {
            for q in &item.questions {
                if q.id.trim().is_empty() {
                    return Err(DecisionError::SchemaInvalid(
                        "存在空 question.id".to_string(),
                    ));
                }
                if !seen_ids.insert(q.id.as_str()) {
                    return Err(DecisionError::SchemaInvalid(format!(
                        "批内存在重复的 question.id: `{}`",
                        q.id
                    )));
                }
            }
        }

        Ok(items)
    }

    /// 统计请求中的总问题数（兼容顶层 `questions` 与 `batchItems`）
    pub fn total_question_count(&self) -> usize {
        if !self.batch_items.is_empty() {
            self.batch_items.iter().map(|i| i.questions.len()).sum()
        } else {
            self.questions.len()
        }
    }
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

/// `.ffpc` 解密/装载内部细分失败原因（仅用于 `tracing::warn!` 脱敏日志，严禁透传至 HTTP 响应体防 oracle）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FfpcDecryptFailureReason {
    HeaderMismatch,
    EpochMismatch,
    Sha256Mismatch,
    AeadAuthFailed,
    FfdmFrameCorrupt,
    OrtCommitFailed,
    TokenizerParseFailed,
    HandshakeKeyUnavailable,
    ExternalDataForbidden,
    PlainOnnxForbidden,
}

/// 运行时错误类型
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DecisionError {
    #[error("决策模型未安装")]
    ModelNotInstalled,
    #[error("决策模型 .ffpc 解密或纯内存装载失败: {0:?}")]
    FfpcDecryptFailed(FfpcDecryptFailureReason),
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
    #[error("请求协议非法: {0}")]
    SchemaInvalid(String),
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
            | Self::FfpcDecryptFailed(_)
            | Self::UnsupportedCpuVariant(_)
            | Self::UnsafeAssetPath(_)
            | Self::AssetIo(_)
            | Self::AssetHashMismatch { .. }
            | Self::InvalidPhase1Tier(_)
            | Self::QueueBackpressureTimeout
            | Self::Cancelled
            | Self::Unloading
            | Self::SchemaInvalid(_)
            | Self::RuntimeError(_) => DecisionDegradeReason::RuntimeInferenceError,
        }
    }

    pub const fn sub_reason(&self) -> &'static str {
        match self {
            Self::ModelNotInstalled => "model_not_installed",
            Self::FfpcDecryptFailed(_) => "decision_ffpc_decrypt_failed",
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
            Self::SchemaInvalid(_) => "schema_invalid",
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibrations_sha256: Option<String>,
    /// 单 item 编码上下文上限（与 `max_seq_len` 独立配置，严禁隐式自动联动）
    pub max_ctx_tokens: usize,
    /// S1+ 模型序列长度预算（v1.0 默认 96，v1.5/v2.0 为 256；与 `max_ctx_tokens` 独立解耦）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_seq_len: Option<usize>,
    pub max_options_per_choice: usize,
    pub calibration_mode: CalibrationMode,
    pub noul_logit_margin_available: bool,
    pub margin_scale: MarginScale,
    pub escape_strategy: EscapeStrategy,
    #[serde(default)]
    pub reserved_tokens: Vec<String>,
    /// S1+ / S3+ 评分器架构声明（缺省 `None` 视为 `"siamese"`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scorer_architecture: Option<String>,
    /// S1+ v1.5 `[N+U]` 共享句向量快分支开关（缺省 `false` 走 v1.0 单 `"logits"` 兼容分支）
    #[serde(default)]
    pub supports_shared_option_embs: bool,
    /// Gate 0b 5 维量化门禁通过标记（折叠进受签名保护的 manifest.json；默认 false）
    #[serde(default)]
    pub review_adoption_gate_passed: bool,
    /// 可选显式 `model.onnx` 小写 SHA-256 摘要（与 `model_sha256` 双检，失配即 fail-closed）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onnx_sha256: Option<String>,
    /// 可选 manifest 签名摘要（覆盖包含 `review_adoption_gate_passed` 在内的 canonical payload）
    #[serde(
        default,
        alias = "manifest_signature",
        skip_serializing_if = "Option::is_none"
    )]
    pub signature: Option<String>,
    /// 资产封装格式（`"ffpc_v2"` | `"plain_onnx"`；缺省 `None` 视为 CE/旧明文格式）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_format: Option<String>,
    /// `.ffpc` 单文件加密容器相对文件名（例如 `"decision-model.ffpc"`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffpc_file: Option<String>,
    /// 磁盘 `.ffpc` 密文文件 64-hex 小写 SHA-256（解密前强校验）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffpc_sha256: Option<String>,
    /// `.ffpc` v2 头部 16B `resource_id_hash` 的 32-hex 小写全量摘要
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id_hash: Option<String>,
    /// `.ffpc` 密钥代次（必须严格等于 `ffp_crypto::LOCAL_KEY_EPOCH` 与头部 `key_epoch`）
    #[serde(
        default,
        alias = "ffpc_key_epoch",
        skip_serializing_if = "Option::is_none"
    )]
    pub key_epoch: Option<u16>,
}

impl DecisionManifest {
    /// 是否为 Pro `.ffpc` v2 加密容器资产格式
    pub fn is_ffpc_v2(&self) -> bool {
        self.asset_format.as_deref() == Some("ffpc_v2")
    }
}

/// S1+ / S3+ 决策模型评分器架构（T15：`siamese` | `cross_encoder` | `listwise_schema`）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScorerArchitecture {
    Siamese,
    CrossEncoder,
    ListwiseSchema,
}

impl ScorerArchitecture {
    pub fn parse_manifest_value(raw: Option<&str>) -> Result<Self, DecisionError> {
        match raw.map(str::trim) {
            None | Some("") | Some("siamese") => Ok(Self::Siamese),
            Some("cross_encoder") => Ok(Self::CrossEncoder),
            Some("listwise_schema") => Ok(Self::ListwiseSchema),
            Some(other) => Err(DecisionError::SchemaInvalid(format!(
                "不支持的 scorer_architecture: `{other}`"
            ))),
        }
    }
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

    /// 获取独立配置的 `max_seq_len`（缺省 96，严禁与 `max_ctx_tokens` 自动联动）
    pub fn effective_max_seq_len(&self) -> usize {
        self.max_seq_len.unwrap_or(96).max(8)
    }

    /// 获取独立配置的 `max_ctx_tokens`（单 item 编码上下文上限，严禁与 `max_seq_len` 自动联动）
    pub fn effective_max_ctx_tokens(&self) -> usize {
        self.max_ctx_tokens.max(8)
    }

    /// T15：解析 `scorer_architecture`（缺省为 `Siamese`，非法值 fail-closed 报错）
    pub fn effective_scorer_architecture(&self) -> Result<ScorerArchitecture, DecisionError> {
        ScorerArchitecture::parse_manifest_value(self.scorer_architecture.as_deref())
    }

    /// 有效 `model.onnx` 预期 SHA-256（优先显式 `onnx_sha256`，否则回退 `model_sha256`）
    pub fn effective_onnx_sha256(&self) -> &str {
        self.onnx_sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.model_sha256)
    }

    /// 生成供验签使用的确定性 canonical JSON payload（覆盖所有门禁与摘要关键字段）
    ///
    /// 仅当 `asset_format == Some("ffpc_v2")` 时合并序列化 5 个 `.ffpc` 扩展字段，
    /// `None`/`"plain_onnx"` 保持原 16 字段载荷逐字节不变以保障 CE 与既有夹具零回归。
    pub fn canonical_manifest_payload(&self) -> String {
        let mut payload = serde_json::json!({
            "manifest_schema_version": self.manifest_schema_version,
            "min_runtime_version": self.min_runtime_version,
            "student_id": self.student_id,
            "quant_variant": self.quant_variant,
            "template_version": self.template_version,
            "model_file": self.model_filename(),
            "model_sha256": self.model_sha256.to_ascii_lowercase(),
            "onnx_sha256": self.onnx_sha256.as_deref().map(str::to_ascii_lowercase),
            "tokenizer_sha256": self.tokenizer_sha256.to_ascii_lowercase(),
            "calibration_sha256": self.calibration_sha256.to_ascii_lowercase(),
            "calibrations_sha256": self.calibrations_sha256.as_deref().map(str::to_ascii_lowercase),
            "max_ctx_tokens": self.max_ctx_tokens,
            "max_seq_len": self.max_seq_len,
            "scorer_architecture": self.scorer_architecture,
            "supports_shared_option_embs": self.supports_shared_option_embs,
            "review_adoption_gate_passed": self.review_adoption_gate_passed,
        });
        if self.asset_format.as_deref() == Some("ffpc_v2") {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "asset_format".to_string(),
                    serde_json::json!("ffpc_v2"),
                );
                obj.insert(
                    "ffpc_file".to_string(),
                    serde_json::json!(self.ffpc_file.as_deref()),
                );
                obj.insert(
                    "ffpc_sha256".to_string(),
                    serde_json::json!(self.ffpc_sha256.as_deref().map(str::to_ascii_lowercase)),
                );
                obj.insert(
                    "resource_id_hash".to_string(),
                    serde_json::json!(self.resource_id_hash.as_deref().map(str::to_ascii_lowercase)),
                );
                obj.insert(
                    "key_epoch".to_string(),
                    serde_json::json!(self.key_epoch),
                );
            }
        }
        serde_json::to_string(&payload).unwrap_or_default()
    }
}

/// 校验 `manifest.json` 签名（canonical payload SHA-256 或 `manifest.sig`）与显式 `onnx_sha256`
/// 返回 `(effective_review_adoption_gate_passed, integrity_ok)`；任一失配即 fail-closed + `tracing::warn!`。
pub fn verify_manifest_integrity_for_load(
    model_dir: &Path,
    manifest: &DecisionManifest,
    actual_model_sha: &str,
) -> (bool, bool) {
    let mut integrity_ok = true;

    // 1. 显式 onnx_sha256 与实际 model.onnx 文件逐字节小写比对
    if let Some(expected_onnx_sha) = manifest
        .onnx_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if expected_onnx_sha != actual_model_sha {
            tracing::warn!(
                expected = %expected_onnx_sha,
                actual = %actual_model_sha,
                "[DecisionRuntime] manifest.onnx_sha256 与实际模型文件不匹配，fail-closed 关闭门禁与共享句向量"
            );
            integrity_ok = false;
        }
    }

    // 2. manifest 签名校验（若内联 signature 或存在 manifest.sig）
    let sig_from_file = std::fs::read_to_string(model_dir.join("manifest.sig"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let expected_sig = manifest
        .signature
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(sig_from_file.as_deref());

    if let Some(sig) = expected_sig {
        let canonical = manifest.canonical_manifest_payload();
        let actual_digest = hex::encode(Sha256::digest(canonical.as_bytes()));
        if sig != actual_digest {
            tracing::warn!(
                expected_prefix = %sig.chars().take(12).collect::<String>(),
                actual_prefix = %actual_digest.chars().take(12).collect::<String>(),
                "[DecisionRuntime] manifest.json 签名校验失败（canonical payload 被篡改），fail-closed 关闭门禁与共享句向量"
            );
            integrity_ok = false;
        }
    } else if manifest.review_adoption_gate_passed || manifest.supports_shared_option_embs {
        tracing::warn!(
            review_adoption_gate_passed = manifest.review_adoption_gate_passed,
            supports_shared_option_embs = manifest.supports_shared_option_embs,
            "[DecisionRuntime] manifest.json 缺少签名且启用了门禁/共享句向量，fail-closed 关闭门禁与共享句向量"
        );
        integrity_ok = false;
    }

    let effective_gate = integrity_ok && manifest.review_adoption_gate_passed;
    (effective_gate, integrity_ok)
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

    if manifest.asset_format.as_deref() == Some("ffpc_v2") {
        // @pitfall: commit_from_memory 要求单文件自包含 ONNX，严禁拆出 .onnx_data
        if !manifest.external_data_files.is_empty() {
            return Err(DecisionError::FfpcDecryptFailed(
                FfpcDecryptFailureReason::ExternalDataForbidden,
            ));
        }
        let Some(epoch) = manifest.key_epoch else {
            return Err(DecisionError::FfpcDecryptFailed(
                FfpcDecryptFailureReason::EpochMismatch,
            ));
        };
        if epoch != ffp_crypto::LOCAL_KEY_EPOCH {
            return Err(DecisionError::FfpcDecryptFailed(
                FfpcDecryptFailureReason::EpochMismatch,
            ));
        }
        let ffpc_file = manifest
            .ffpc_file
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(DecisionError::FfpcDecryptFailed(
                FfpcDecryptFailureReason::HeaderMismatch,
            ))?;
        validate_safe_rel_path(ffpc_file)?;
        let ffpc_path = model_dir.join(ffpc_file);
        let meta = std::fs::metadata(&ffpc_path)
            .map_err(|e| DecisionError::AssetIo(format!("{}: {e}", ffpc_path.display())))?;
        if meta.len() == 0 || meta.len() > DECISION_MAX_FFPC_FILE_BYTES as u64 {
            return Err(DecisionError::FfpcDecryptFailed(
                FfpcDecryptFailureReason::HeaderMismatch,
            ));
        }
        let expected_ffpc_sha = manifest
            .ffpc_sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| s.len() == 64)
            .ok_or(DecisionError::FfpcDecryptFailed(
                FfpcDecryptFailureReason::Sha256Mismatch,
            ))?;
        let actual_ffpc_sha = sha256_file(&ffpc_path)?;
        if !actual_ffpc_sha.eq_ignore_ascii_case(expected_ffpc_sha) {
            return Err(DecisionError::FfpcDecryptFailed(
                FfpcDecryptFailureReason::Sha256Mismatch,
            ));
        }
    } else {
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

    // 多桶 calibrations.json（v1.10.4：文件存在或 manifest.calibrations_sha256 非空时强制小写逐字节 SHA-256 校验）
    let cals_path = model_dir.join("calibrations.json");
    let expected_cals_sha = manifest
        .calibrations_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if expected_cals_sha.is_some() || cals_path.exists() {
        let Some(expected) = expected_cals_sha else {
            return Err(DecisionError::CalibrationAssetCorrupt(
                "检测到 calibrations.json 但 manifest.calibrations_sha256 缺失".to_string(),
            ));
        };
        let actual_cals_sha = sha256_file(&cals_path).map_err(|e| {
            DecisionError::CalibrationAssetCorrupt(format!("读取 calibrations.json 失败: {e}"))
        })?;
        // 严格小写逐字节比对（非小写 hex 或内容被篡改一律 fail-closed）
        if actual_cals_sha != expected {
            return Err(DecisionError::CalibrationAssetCorrupt(format!(
                "calibrations.json SHA-256 失配: expected={expected}, actual={actual_cals_sha}"
            )));
        }
    }

    Ok(compute_model_asset_hash(
        &manifest.model_sha256,
        &manifest.external_data_files,
    ))
}

/// 提取 BCP-47 主语言子标签（小写）；空串默认回退 `"en"`
pub fn normalize_bcp47_primary_language(locale: &str) -> String {
    let trimmed = locale.trim();
    if trimmed.is_empty() {
        return "en".to_string();
    }
    let primary = trimmed
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match primary.as_str() {
        "zh" => "zh".to_string(),
        "en" => "en".to_string(),
        "" => "en".to_string(),
        other => other.to_string(),
    }
}

/// 校准桶语言归一化（默认双语模型：`zh*` → `"zh"`，`en*` → `"en"`，其余 8 语种确定性回退 `"en"`）
pub fn resolve_calibration_language(locale: &str) -> String {
    match normalize_bcp47_primary_language(locale).as_str() {
        "zh" => "zh".to_string(),
        _ => "en".to_string(),
    }
}

/// 结合 `calibrations.json` 中实际可用语言桶集合做 BCP-47 归一化与确定性路由（v1.10.4 §2.4.3）：
/// - `zh*` → `"zh"`，`en*` → `"en"`；
/// - 其余 8 种语言（`es-ES`、`ar-EG`、`pt-PT`、`ru-RU`、`ja-JP`、`de-DE`、`fr-FR`、`ko-KR` 等）
///   若存在专属桶（按完整 BCP-47 或主语言子标签命中）则精确命中，否则确定性回退至 `"en"` 桶。
pub fn resolve_calibration_language_for_buckets<'a, I>(locale: &str, available_languages: I) -> String
where
    I: IntoIterator<Item = &'a str>,
{
    let trimmed = locale.trim();
    let primary = normalize_bcp47_primary_language(trimmed);
    if primary == "zh" || primary == "en" {
        return primary;
    }
    let avail: Vec<&str> = available_languages.into_iter().collect();
    if let Some(exact) = avail
        .iter()
        .find(|lang| lang.eq_ignore_ascii_case(trimmed))
    {
        return (*exact).to_string();
    }
    if let Some(prim) = avail
        .iter()
        .find(|lang| lang.eq_ignore_ascii_case(&primary))
    {
        return (*prim).to_string();
    }
    "en".to_string()
}

/// 进程内多桶校准集合（支持 `calibrations.json` 数组与向后兼容的单对象 `calibration.json`）
#[derive(Debug, Clone)]
pub struct DecisionCalibrationBundle {
    pub buckets: Vec<DecisionCalibration>,
    pub calibration_sha256: String,
    pub calibrations_sha256: Option<String>,
}

impl DecisionCalibrationBundle {
    /// 按 `(locale, primitive)` 路由到目标校准桶，并对命中的桶再次执行严格 8 元 `verify_binding()`（含 `language` 全等校验）
    pub fn select_bucket(
        &self,
        locale: &str,
        primitive: DecisionPrimitiveType,
        manifest: &DecisionManifest,
        expected_model_asset_hash: &str,
    ) -> Result<&DecisionCalibration, DecisionError> {
        let expected_bucket_spec = canonical_bucket_spec(primitive);
        let available_langs: Vec<&str> = self
            .buckets
            .iter()
            .filter(|b| b.primitive == primitive && b.bucket_spec == expected_bucket_spec)
            .map(|b| b.language.as_str())
            .collect();
        let resolved_lang = resolve_calibration_language_for_buckets(locale, available_langs);

        let bucket = self
            .buckets
            .iter()
            .find(|b| {
                b.primitive == primitive
                    && b.bucket_spec == expected_bucket_spec
                    && b.language == resolved_lang
            })
            .ok_or_else(|| {
                DecisionError::CalibrationAssetCorrupt(format!(
                    "未找到匹配校准桶: resolved_language={resolved_lang} (locale={locale}), primitive={}, bucket_spec={expected_bucket_spec}",
                    primitive.as_str()
                ))
            })?;

        // 归一化查桶后仍必须严格全等校验全部 8 元字段（严禁跳过 language）
        bucket.verify_binding(
            expected_model_asset_hash,
            &manifest.tokenizer_sha256,
            manifest.quant_variant,
            &manifest.template_version,
            &resolved_lang,
            primitive,
            expected_bucket_spec,
            DECISION_CALIBRATION_SCHEMA_VERSION,
        )?;
        Ok(bucket)
    }
}

fn parse_and_verify_calibrations_array(
    bytes: &[u8],
    manifest: &DecisionManifest,
    expected_model_asset_hash: &str,
) -> Result<(Vec<DecisionCalibration>, String), DecisionError> {
    let sha = hex::encode(Sha256::digest(bytes));
    let root: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|e| DecisionError::CalibrationAssetCorrupt(format!("calibrations.json 解析失败: {e}")))?;

    // 兼容两种物理格式：
    // 1) 历史纯数组：[DecisionCalibration, ...]
    // 2) T05 方案 A 内嵌 4 张 Group CRC 分位表对象：{ "buckets": [...], "group_crc": { "k2": ..., "k3_5": ..., "k6_8": ..., "k9_12": ... } }
    let buckets: Vec<DecisionCalibration> = match root {
        serde_json::Value::Array(_) => serde_json::from_value(root).map_err(|e| {
            DecisionError::CalibrationAssetCorrupt(format!("calibrations.json 数组解析失败: {e}"))
        })?,
        serde_json::Value::Object(mut obj) => {
            let arr = obj
                .remove("buckets")
                .or_else(|| obj.remove("calibrations"))
                .ok_or_else(|| {
                    DecisionError::CalibrationAssetCorrupt(
                        "calibrations.json 对象格式缺少 buckets 数组字段".to_string(),
                    )
                })?;
            serde_json::from_value(arr).map_err(|e| {
                DecisionError::CalibrationAssetCorrupt(format!(
                    "calibrations.json buckets 字段解析失败: {e}"
                ))
            })?
        }
        _ => {
            return Err(DecisionError::CalibrationAssetCorrupt(
                "calibrations.json 必须为 JSON 数组或含 buckets 的对象".to_string(),
            ));
        }
    };
    if buckets.is_empty() {
        return Err(DecisionError::CalibrationAssetCorrupt(
            "calibrations.json 不允许为空数组".to_string(),
        ));
    }
    for cal in &buckets {
        if cal.language.trim().is_empty() {
            return Err(DecisionError::CalibrationAssetCorrupt(
                "校准桶 language 不能为空".to_string(),
            ));
        }
        let expected_spec = canonical_bucket_spec(cal.primitive);
        cal.verify_binding(
            expected_model_asset_hash,
            &manifest.tokenizer_sha256,
            manifest.quant_variant,
            &manifest.template_version,
            &cal.language,
            cal.primitive,
            expected_spec,
            DECISION_CALIBRATION_SCHEMA_VERSION,
        )?;
    }
    Ok((buckets, sha))
}

/// 加载生效的多桶校准集合（优先独立校准子资源目录，优先 `calibrations.json`，向后兼容单文件 `calibration.json`）
pub fn load_effective_calibration_bundle(
    model_dir: &Path,
    override_calibration_dir: Option<&Path>,
    manifest: &DecisionManifest,
    expected_model_asset_hash: &str,
) -> Result<DecisionCalibrationBundle, DecisionError> {
    // 1. 独立校准子资源覆盖优先
    if let Some(override_dir) = override_calibration_dir {
        let override_cals = override_dir.join("calibrations.json");
        let override_cal = override_dir.join("calibration.json");
        if override_cals.exists() {
            let cals_bytes = std::fs::read(&override_cals).map_err(|_| {
                DecisionError::CalibrationUnavailable(override_cals.display().to_string())
            })?;
            let (buckets, cals_sha) =
                parse_and_verify_calibrations_array(&cals_bytes, manifest, expected_model_asset_hash)?;
            let cal_sha = if override_cal.exists() {
                let cal_bytes = std::fs::read(&override_cal).map_err(|_| {
                    DecisionError::CalibrationUnavailable(override_cal.display().to_string())
                })?;
                let cal: DecisionCalibration = serde_json::from_slice(&cal_bytes).map_err(|e| {
                    DecisionError::CalibrationAssetCorrupt(format!("calibration.json 解析失败: {e}"))
                })?;
                let expected_spec = canonical_bucket_spec(cal.primitive);
                cal.verify_binding(
                    expected_model_asset_hash,
                    &manifest.tokenizer_sha256,
                    manifest.quant_variant,
                    &manifest.template_version,
                    &cal.language,
                    cal.primitive,
                    expected_spec,
                    DECISION_CALIBRATION_SCHEMA_VERSION,
                )?;
                hex::encode(Sha256::digest(&cal_bytes))
            } else {
                cals_sha.clone()
            };
            return Ok(DecisionCalibrationBundle {
                buckets,
                calibration_sha256: cal_sha,
                calibrations_sha256: Some(cals_sha),
            });
        }
        if override_cal.exists() {
            let cal_bytes = std::fs::read(&override_cal).map_err(|_| {
                DecisionError::CalibrationUnavailable(override_cal.display().to_string())
            })?;
            let cal_sha = hex::encode(Sha256::digest(&cal_bytes));
            let cal: DecisionCalibration = serde_json::from_slice(&cal_bytes).map_err(|e| {
                DecisionError::CalibrationAssetCorrupt(format!("calibration.json 解析失败: {e}"))
            })?;
            let expected_spec = canonical_bucket_spec(cal.primitive);
            cal.verify_binding(
                expected_model_asset_hash,
                &manifest.tokenizer_sha256,
                manifest.quant_variant,
                &manifest.template_version,
                &cal.language,
                cal.primitive,
                expected_spec,
                DECISION_CALIBRATION_SCHEMA_VERSION,
            )?;
            return Ok(DecisionCalibrationBundle {
                buckets: vec![cal],
                calibration_sha256: cal_sha,
                calibrations_sha256: None,
            });
        }
    }

    // 2. 模型目录基线校准
    let base_cal_path = model_dir.join("calibration.json");
    let base_cal_bytes = std::fs::read(&base_cal_path)
        .map_err(|_| DecisionError::CalibrationUnavailable(base_cal_path.display().to_string()))?;
    let base_cal_sha = hex::encode(Sha256::digest(&base_cal_bytes));
    if !base_cal_sha.eq_ignore_ascii_case(&manifest.calibration_sha256) {
        return Err(DecisionError::CalibrationAssetCorrupt(format!(
            "baseline calibration SHA-256 失配: expected={}, actual={}",
            manifest.calibration_sha256, base_cal_sha
        )));
    }

    let base_cals_path = model_dir.join("calibrations.json");
    let expected_cals_sha = manifest
        .calibrations_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if expected_cals_sha.is_some() || base_cals_path.exists() {
        let Some(expected) = expected_cals_sha else {
            return Err(DecisionError::CalibrationAssetCorrupt(
                "存在 calibrations.json 但 manifest.calibrations_sha256 缺失".to_string(),
            ));
        };
        let cals_bytes = std::fs::read(&base_cals_path).map_err(|_| {
            DecisionError::CalibrationAssetCorrupt(format!(
                "calibrations.json 缺失或不可读: {}",
                base_cals_path.display()
            ))
        })?;
        let (buckets, actual_cals_sha) =
            parse_and_verify_calibrations_array(&cals_bytes, manifest, expected_model_asset_hash)?;
        if actual_cals_sha != expected {
            return Err(DecisionError::CalibrationAssetCorrupt(format!(
                "calibrations.json SHA-256 失配: expected={expected}, actual={actual_cals_sha}"
            )));
        }
        return Ok(DecisionCalibrationBundle {
            buckets,
            calibration_sha256: base_cal_sha,
            calibrations_sha256: Some(actual_cals_sha),
        });
    }

    // 向后兼容老包：仅存在单对象 calibration.json
    let cal: DecisionCalibration = serde_json::from_slice(&base_cal_bytes)
        .map_err(|e| DecisionError::CalibrationAssetCorrupt(format!("JSON 解析失败: {e}")))?;
    let expected_spec = canonical_bucket_spec(cal.primitive);
    cal.verify_binding(
        expected_model_asset_hash,
        &manifest.tokenizer_sha256,
        manifest.quant_variant,
        &manifest.template_version,
        &cal.language,
        cal.primitive,
        expected_spec,
        DECISION_CALIBRATION_SCHEMA_VERSION,
    )?;
    Ok(DecisionCalibrationBundle {
        buckets: vec![cal],
        calibration_sha256: base_cal_sha,
        calibrations_sha256: None,
    })
}

/// 加载生效的 8 元绑定校准条目（支持 `calibrations.json` 多桶路由与单对象 `calibration.json` 向后兼容）
pub fn load_effective_calibration(
    model_dir: &Path,
    override_calibration_dir: Option<&Path>,
    manifest: &DecisionManifest,
    expected_model_asset_hash: &str,
    expected_language: &str,
    expected_primitive: DecisionPrimitiveType,
    expected_bucket_spec: &str,
) -> Result<(DecisionCalibration, String), DecisionError> {
    let bundle = load_effective_calibration_bundle(
        model_dir,
        override_calibration_dir,
        manifest,
        expected_model_asset_hash,
    )?;
    let available_langs: Vec<&str> = bundle
        .buckets
        .iter()
        .filter(|b| b.primitive == expected_primitive && b.bucket_spec == expected_bucket_spec)
        .map(|b| b.language.as_str())
        .collect();
    let resolved_lang = resolve_calibration_language_for_buckets(expected_language, available_langs);

    let cal = bundle
        .buckets
        .into_iter()
        .find(|b| {
            b.primitive == expected_primitive
                && b.bucket_spec == expected_bucket_spec
                && b.language == resolved_lang
        })
        .ok_or_else(|| {
            DecisionError::CalibrationAssetCorrupt(format!(
                "未找到匹配校准桶: language={resolved_lang}, primitive={}, bucket_spec={expected_bucket_spec}",
                expected_primitive.as_str()
            ))
        })?;

    cal.verify_binding(
        expected_model_asset_hash,
        &manifest.tokenizer_sha256,
        manifest.quant_variant,
        &manifest.template_version,
        &resolved_lang,
        expected_primitive,
        expected_bucket_spec,
        DECISION_CALIBRATION_SCHEMA_VERSION,
    )?;

    let effective_sha = bundle
        .calibrations_sha256
        .unwrap_or(bundle.calibration_sha256);
    Ok((cal, effective_sha))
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

/// 联合校准后的 `Choice` 输出（含叠加 `optionPriorLogits` 前的双路基准输出）
#[derive(Debug, Clone, PartialEq)]
pub struct CalibratedChoice {
    pub choice_key: String,
    pub probabilities: HashMap<String, f64>,
    pub confidence: f64,
    pub route: DecisionRouteAction,
    /// 叠加 `optionPriorLogits` 前的基准选中键（零额外前向，严禁 TS 侧减法重构）
    pub base_selected_id: String,
    /// 叠加 `optionPriorLogits` 前的基准校准路由
    pub base_route: DecisionRouteAction,
    /// 叠加 `optionPriorLogits` 前的基准最高概率
    pub base_probability: f64,
    /// 叠加 `optionPriorLogits` 前的完整基础概率分布（T14b Group-CRC 消费）
    pub base_probabilities: HashMap<String, f64>,
}

fn route_from_scaled_choice(
    scaled: &[f64],
    option_keys: &[String],
    escape_idx: Option<usize>,
    escape_strategy: EscapeStrategy,
    accept_threshold: f64,
    reject_threshold: f64,
    candidate_truncated: Option<bool>,
) -> (String, HashMap<String, f64>, f64, DecisionRouteAction) {
    let probs = softmax(scaled);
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

    (choice_key, prob_map, top_prob, route)
}

/// `Choice` 联合校准后处理（无先验偏置便捷入口）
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
    calibrate_choice_with_priors(
        raw_logits,
        option_keys,
        cal_mode,
        escape_strategy,
        temperature,
        bias_oos,
        accept_threshold,
        reject_threshold,
        candidate_truncated,
        None,
    )
}

/// `Choice` 联合校准后处理（支持 post-temperature `scaled` 空间单点叠加 `optionPriorLogits` 与双路基准输出）
#[allow(clippy::too_many_arguments)]
pub fn calibrate_choice_with_priors(
    raw_logits: &[f64],
    option_keys: &[String],
    cal_mode: CalibrationMode,
    escape_strategy: EscapeStrategy,
    temperature: f64,
    bias_oos: Option<f64>,
    accept_threshold: f64,
    reject_threshold: f64,
    candidate_truncated: Option<bool>,
    option_prior_logits: Option<&HashMap<String, f64>>,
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

    // 3. 叠加 optionPriorLogits 前的双路基准输出（零额外前向，严禁 TS 侧减法重构）
    let (base_selected_id, base_probs, base_probability, base_route) = route_from_scaled_choice(
        &scaled,
        option_keys,
        escape_idx,
        escape_strategy,
        accept_threshold,
        reject_threshold,
        candidate_truncated,
    );

    // 4. 在 post-temperature scaled 空间（与 bias_oos 同量纲）单点叠加 optionPriorLogits
    let mut applied_any_prior = false;
    if let Some(priors) = option_prior_logits {
        if !priors.is_empty() {
            let key_to_idx: HashMap<&str, usize> = option_keys
                .iter()
                .enumerate()
                .map(|(i, k)| (k.as_str(), i))
                .collect();
            for (k, &raw_prior) in priors {
                if k == DECISION_ESCAPE_OPTION_KEY || k == "unknown" {
                    tracing::warn!(
                        key = %k,
                        "[DecisionRuntime] optionPriorLogits 禁止作用于逃生键，已告警忽略"
                    );
                    continue;
                }
                let Some(q_prior) = quantize_prior_logit(raw_prior, PRIOR_LOGIT_MAX_ABS) else {
                    tracing::warn!(
                        key = %k,
                        raw_prior = %raw_prior,
                        "[DecisionRuntime] optionPriorLogits 含非有限值，已告警忽略"
                    );
                    continue;
                };
                match key_to_idx.get(k.as_str()) {
                    Some(&idx) => {
                        if q_prior != 0.0 {
                            scaled[idx] += q_prior;
                            applied_any_prior = true;
                        }
                    }
                    None => {
                        tracing::warn!(
                            key = %k,
                            "[DecisionRuntime] optionPriorLogits 含未知候选键，已按白名单过滤忽略"
                        );
                    }
                }
            }
        }
    }

    if !applied_any_prior {
        return Ok(CalibratedChoice {
            choice_key: base_selected_id.clone(),
            probabilities: base_probs.clone(),
            confidence: base_probability,
            route: base_route,
            base_selected_id,
            base_route,
            base_probability,
            base_probabilities: base_probs,
        });
    }

    let (choice_key, probabilities, confidence, route) = route_from_scaled_choice(
        &scaled,
        option_keys,
        escape_idx,
        escape_strategy,
        accept_threshold,
        reject_threshold,
        candidate_truncated,
    );

    Ok(CalibratedChoice {
        choice_key,
        probabilities,
        confidence,
        route,
        base_selected_id,
        base_route,
        base_probability,
        base_probabilities: base_probs,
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
// 真实 `tokenizers::Tokenizer` + `ort::Session` Siamese CPU 推理后端（Ticket 06）
// ============================================================================

/// 基于 HuggingFace `tokenizer.json` 的安全分词器
///
/// 显式禁用不可信文本的 `add_special_tokens`，并仅在协议边界封装 BOS/EOS。
pub struct HfDecisionTokenizer {
    inner: tokenizers::Tokenizer,
    bos_id: i64,
    eos_id: i64,
    pad_id: i64,
}

impl HfDecisionTokenizer {
    pub fn from_file(path: &Path) -> Result<Self, DecisionError> {
        let inner = tokenizers::Tokenizer::from_file(path)
            .map_err(|e| DecisionError::RuntimeError(format!("加载 tokenizer.json 失败: {e}")))?;
        Ok(Self::from_inner(inner))
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DecisionError> {
        let inner = tokenizers::Tokenizer::from_bytes(bytes).map_err(|_| {
            DecisionError::FfpcDecryptFailed(FfpcDecryptFailureReason::TokenizerParseFailed)
        })?;
        Ok(Self::from_inner(inner))
    }

    fn from_inner(inner: tokenizers::Tokenizer) -> Self {
        let bos_id = inner
            .token_to_id("<s>")
            .or_else(|| inner.token_to_id("[CLS]"))
            .unwrap_or(0) as i64;
        let eos_id = inner
            .token_to_id("</s>")
            .or_else(|| inner.token_to_id("[SEP]"))
            .unwrap_or(2) as i64;
        let pad_id = inner
            .get_padding()
            .map(|p| p.pad_id)
            .or_else(|| inner.token_to_id("<pad>"))
            .or_else(|| inner.token_to_id("[PAD]"))
            .unwrap_or(1) as i64;
        Self {
            inner,
            bos_id,
            eos_id,
            pad_id,
        }
    }

    pub const fn bos_id(&self) -> i64 {
        self.bos_id
    }

    pub const fn eos_id(&self) -> i64 {
        self.eos_id
    }

    pub const fn pad_id(&self) -> i64 {
        self.pad_id
    }

    /// 编码单行 Siamese 输入（`add_special_tokens = false` 防控制 token 注入，边界由运行时显式包裹 BOS/EOS）
    pub fn encode_siamese_row(
        &self,
        untrusted_text: &str,
        reserved_tokens: &[String],
        max_tokens: usize,
        preserve_filename_ext: bool,
    ) -> Result<(Vec<i64>, bool), DecisionError> {
        let budget = max_tokens.max(3);
        let max_body = budget - 2;
        let clean = sanitize_untrusted_text(untrusted_text, reserved_tokens);
        let mut plain_ids = self.encode_text_plain(&clean)?;
        let mut truncated = false;

        if plain_ids.len() > max_body {
            truncated = true;
            if preserve_filename_ext {
                // 尽量保留文件名扩展名后再按 token 预算封顶
                let approx_chars = max_body.saturating_mul(2).max(16);
                let (shrunk, _) = truncate_state_preserving_filename(&clean, approx_chars);
                plain_ids = self.encode_text_plain(&shrunk)?;
            }
            if plain_ids.len() > max_body {
                plain_ids.truncate(max_body);
            }
        }

        let mut row = Vec::with_capacity(plain_ids.len() + 2);
        row.push(self.bos_id);
        row.extend(plain_ids.into_iter().map(i64::from));
        row.push(self.eos_id);
        Ok((row, truncated))
    }
}

impl DecisionTokenizer for HfDecisionTokenizer {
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

/// 真实 `ort::Session` CPU Siamese 决策推理后端
///
/// 严格沿用 `ModelProfile::DECISION_STUDENT_CPU`（`EpPolicy::CpuOnly`、`intra_threads = clamp(1, 4)`、`mem_load_lock()`）。
/// 当 `DecisionRuntimeManager::unload()` 排空在途请求并 `Drop` 本后端时，`ort::Session` 与底层模型文件句柄随之释放。
pub struct OrtDecisionBackend {
    session: Mutex<ort::session::Session>,
    tokenizer: HfDecisionTokenizer,
    manifest: DecisionManifest,
    model_asset_hash: String,
    calibrations: DecisionCalibrationBundle,
    /// 加载期一次性求值锁定的 `[N+U]` 共享句向量生效位（验签/摘要/3张量校验任一失败即 false）
    effective_supports_shared_option_embs: bool,
    /// 加载期经验签/`onnx_sha256` 校验后的 Gate 0b 门禁生效位
    effective_review_adoption_gate_passed: bool,
}

impl OrtDecisionBackend {
    /// 从模型目录（及可选独立校准子资源目录）全量校验并加载真实 ORT CPU 会话
    pub fn load_from_dir(
        model_dir: &Path,
        override_calibration_dir: Option<&Path>,
    ) -> Result<Self, DecisionError> {
        let manifest_path = model_dir.join("manifest.json");
        let manifest_bytes = std::fs::read(&manifest_path)
            .map_err(|e| DecisionError::AssetIo(format!("{}: {e}", manifest_path.display())))?;
        let manifest: DecisionManifest = serde_json::from_slice(&manifest_bytes).map_err(|e| {
            DecisionError::RuntimeError(format!("manifest.json 解析失败: {e}"))
        })?;

        let model_asset_hash = verify_model_assets(model_dir, &manifest, DECISION_RUNTIME_VERSION)?;
        if manifest.is_ffpc_v2() {
            let loader = pro_decision_bundle_loader().ok_or(DecisionError::FfpcDecryptFailed(
                FfpcDecryptFailureReason::HandshakeKeyUnavailable,
            ))?;
            return loader.load_ffpc_backend(
                model_dir,
                override_calibration_dir,
                manifest,
                model_asset_hash,
            );
        }
        // Fail-Closed：当 Pro 加载器已注册时，生产态禁止明文 ONNX 回退；
        // 仅 debug_assertions + FIREFLY_DECISION_ALLOW_PLAIN_ONNX=1 允许本地调试明文模型。
        if pro_decision_bundle_loader().is_some() {
            let allow_plain_debug = cfg!(debug_assertions)
                && std::env::var("FIREFLY_DECISION_ALLOW_PLAIN_ONNX")
                    .ok()
                    .as_deref()
                    == Some("1");
            if !allow_plain_debug {
                tracing::warn!(
                    model_dir = %model_dir.display(),
                    asset_format = ?manifest.asset_format,
                    "[DecisionRuntime] Pro 构建拒绝加载明文决策模型，必须使用 ffpc_v2 加密容器"
                );
                return Err(DecisionError::FfpcDecryptFailed(
                    FfpcDecryptFailureReason::PlainOnnxForbidden,
                ));
            }
        }
        let model_path = model_dir.join(manifest.model_filename());
        let actual_model_sha = sha256_file(&model_path)?;
        let (effective_review_adoption_gate_passed, integrity_ok) =
            verify_manifest_integrity_for_load(model_dir, &manifest, &actual_model_sha);

        let calibrations = load_effective_calibration_bundle(
            model_dir,
            override_calibration_dir,
            &manifest,
            &model_asset_hash,
        )?;
        let tokenizer = HfDecisionTokenizer::from_file(&model_dir.join("tokenizer.json"))?;

        let physical_cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let session = OmniOrtRuntime::build_decision_cpu_session_from_file(
            &model_path,
            physical_cores,
        )
        .map_err(|e| {
            DecisionError::RuntimeError(format!(
                "构建决策模型 CPU ORT Session 失败 ({}): {e}",
                model_path.display()
            ))
        })?;

        let effective_supports_shared_option_embs = integrity_ok
            && manifest.supports_shared_option_embs
            && matches!(
                manifest.effective_scorer_architecture(),
                Ok(ScorerArchitecture::Siamese)
            )
            && pro_decision_scorer()
                .is_some_and(|s| s.validate_shared_option_embs_session(&session, &manifest));

        let cals_prefix: String = calibrations
            .calibrations_sha256
            .as_deref()
            .unwrap_or(&calibrations.calibration_sha256)
            .chars()
            .take(8)
            .collect();
        tracing::info!(
            manifest_claimed = manifest.supports_shared_option_embs,
            effective = effective_supports_shared_option_embs,
            effective_max_seq_len = manifest.effective_max_seq_len(),
            calibrations_sha256_prefix = %cals_prefix,
            review_adoption_gate_passed = effective_review_adoption_gate_passed,
            "[DecisionRuntime] loaded model manifest diagnostics"
        );

        Ok(Self {
            session: Mutex::new(session),
            tokenizer,
            manifest,
            model_asset_hash,
            calibrations,
            effective_supports_shared_option_embs,
            effective_review_adoption_gate_passed,
        })
    }

    /// 从已解密纯内存 `onnx_bytes` 与 `tok_bytes` 构建真实 ORT CPU 会话（供 `omni-pro` `.ffpc` 解密管线调用）
    ///
    /// // @pitfall: commit_from_memory 要求单文件自包含 ONNX，严禁拆出 .onnx_data
    pub fn from_memory_bundle(
        model_dir: &Path,
        override_calibration_dir: Option<&Path>,
        manifest: DecisionManifest,
        model_asset_hash: String,
        onnx_bytes: &[u8],
        tok_bytes: &[u8],
    ) -> Result<Self, DecisionError> {
        let actual_model_sha = hex::encode(Sha256::digest(onnx_bytes));
        if !actual_model_sha.eq_ignore_ascii_case(&manifest.model_sha256) {
            return Err(DecisionError::FfpcDecryptFailed(
                FfpcDecryptFailureReason::Sha256Mismatch,
            ));
        }
        let actual_tok_sha = hex::encode(Sha256::digest(tok_bytes));
        if !actual_tok_sha.eq_ignore_ascii_case(&manifest.tokenizer_sha256) {
            return Err(DecisionError::FfpcDecryptFailed(
                FfpcDecryptFailureReason::Sha256Mismatch,
            ));
        }

        let (effective_review_adoption_gate_passed, integrity_ok) =
            verify_manifest_integrity_for_load(model_dir, &manifest, &actual_model_sha);

        let calibrations = load_effective_calibration_bundle(
            model_dir,
            override_calibration_dir,
            &manifest,
            &model_asset_hash,
        )?;
        let tokenizer = HfDecisionTokenizer::from_bytes(tok_bytes)?;

        let physical_cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let intra_threads = OmniOrtRuntime::decision_intra_threads_for_cores(physical_cores);
        let session = OmniOrtRuntime::build_session_from_memory(
            onnx_bytes,
            ModelTier::Tier1,
            &ModelProfile::DECISION_STUDENT_CPU,
            intra_threads,
        )
        .map_err(|e| {
            tracing::warn!(
                error = %e,
                "[DecisionRuntime] commit_from_memory 构建决策模型 CPU ORT Session 失败"
            );
            DecisionError::FfpcDecryptFailed(FfpcDecryptFailureReason::OrtCommitFailed)
        })?;

        let effective_supports_shared_option_embs = integrity_ok
            && manifest.supports_shared_option_embs
            && matches!(
                manifest.effective_scorer_architecture(),
                Ok(ScorerArchitecture::Siamese)
            )
            && pro_decision_scorer()
                .is_some_and(|s| s.validate_shared_option_embs_session(&session, &manifest));

        Ok(Self {
            session: Mutex::new(session),
            tokenizer,
            manifest,
            model_asset_hash,
            calibrations,
            effective_supports_shared_option_embs,
            effective_review_adoption_gate_passed,
        })
    }

    pub fn effective_supports_shared_option_embs(&self) -> bool {
        self.effective_supports_shared_option_embs
    }

    pub fn effective_review_adoption_gate_passed(&self) -> bool {
        self.effective_review_adoption_gate_passed
    }

    pub fn manifest(&self) -> &DecisionManifest {
        &self.manifest
    }

    pub fn model_asset_hash(&self) -> &str {
        &self.model_asset_hash
    }

    pub fn calibration_bundle(&self) -> &DecisionCalibrationBundle {
        &self.calibrations
    }

    pub fn session(&self) -> &Mutex<ort::session::Session> {
        &self.session
    }

    pub fn tokenizer(&self) -> &HfDecisionTokenizer {
        &self.tokenizer
    }

    /// 执行一次 Siamese ONNX 前向推理：
    /// - 输入：`input_ids` (`int64`, `[1 + N, seq_len]`)、`attention_mask` (`int64`, `[1 + N, seq_len]`)
    ///   - row 0 为脱敏后 `state`
    ///   - rows `1..=N` 为候选选项或目标假设
    /// - 输出：`logits` (`float32`, `[N, 2]`, 即 `[false_logit, true_logit]`)
    pub fn run_siamese_logits(
        &self,
        state_text: &str,
        candidate_texts: &[String],
    ) -> Result<(Vec<[f32; 2]>, bool), DecisionError> {
        let mut cache = HashMap::new();
        let cancel = AtomicBool::new(false);
        self.run_siamese_logits_with_cache(state_text, candidate_texts, &mut cache, &cancel)
    }

    /// 带批内候选分词缓存、单次 ORT Run 细粒度锁释放与取消令牌绑定的 Siamese 前向推理
    ///
    /// // @pitfall: Siamese 左右塔必须严守单锚点纯卡片与 ESCAPE_CANONICAL_TEXT/targetText 训推同构，同锚点多 Noul 走 [1+M] 单次前向
    pub fn run_siamese_logits_with_cache(
        &self,
        state_text: &str,
        candidate_texts: &[String],
        cand_tok_cache: &mut HashMap<String, Vec<i64>>,
        cancel: &AtomicBool,
    ) -> Result<(Vec<[f32; 2]>, bool), DecisionError> {
        if candidate_texts.is_empty() {
            return Err(DecisionError::RuntimeError(
                "Siamese 前向候选列表不能为空".to_string(),
            ));
        }
        if cancel.load(Ordering::Acquire) {
            return Err(DecisionError::Cancelled);
        }

        let max_ctx = self.manifest.max_ctx_tokens.max(8);
        let (state_row, state_truncated) = self.tokenizer.encode_siamese_row(
            state_text,
            &self.manifest.reserved_tokens,
            max_ctx,
            true,
        )?;

        let mut rows: Vec<Vec<i64>> = Vec::with_capacity(1 + candidate_texts.len());
        rows.push(state_row);
        for cand in candidate_texts {
            if let Some(cached) = cand_tok_cache.get(cand) {
                rows.push(cached.clone());
            } else {
                let (cand_row, _) = self.tokenizer.encode_siamese_row(
                    cand,
                    &self.manifest.reserved_tokens,
                    max_ctx,
                    false,
                )?;
                cand_tok_cache.insert(cand.clone(), cand_row.clone());
                rows.push(cand_row);
            }
        }

        let batch_size = rows.len();
        let seq_len = rows.iter().map(Vec::len).max().unwrap_or(1).max(1);
        let pad_id = self.tokenizer.pad_id();

        let mut flat_ids = vec![pad_id; batch_size * seq_len];
        let mut flat_mask = vec![0i64; batch_size * seq_len];
        for (r_idx, row) in rows.iter().enumerate() {
            let base = r_idx * seq_len;
            for (c_idx, &tok_id) in row.iter().enumerate() {
                flat_ids[base + c_idx] = tok_id;
                flat_mask[base + c_idx] = 1;
            }
        }

        let ids_tensor = ort::value::Tensor::from_array((vec![batch_size, seq_len], flat_ids))
            .map_err(|e| DecisionError::RuntimeError(format!("构造 input_ids 张量失败: {e}")))?;
        let mask_tensor = ort::value::Tensor::from_array((vec![batch_size, seq_len], flat_mask))
            .map_err(|e| {
                DecisionError::RuntimeError(format!("构造 attention_mask 张量失败: {e}"))
            })?;

        let inputs: Vec<(Cow<'_, str>, ort::session::SessionInputValue<'_>)> = vec![
            (Cow::Borrowed("input_ids"), ids_tensor.into()),
            (Cow::Borrowed("attention_mask"), mask_tensor.into()),
        ];

        let run_options = ort::session::RunOptions::new().map_err(|e| {
            DecisionError::RuntimeError(format!("创建 ORT RunOptions 失败: {e}"))
        })?;
        if cancel.load(Ordering::Acquire) {
            let _ = run_options.terminate();
            return Err(DecisionError::Cancelled);
        }

        // 后台批处理按单次 ORT Run 获取/立即释放执行槽位，礼让未来 interactive 请求
        let pairs = {
            let session = self.session.lock().unwrap_or_else(|p| p.into_inner());
            if cancel.load(Ordering::Acquire) {
                let _ = run_options.terminate();
                return Err(DecisionError::Cancelled);
            }
            let outputs = session
                .run_with_options(inputs, &run_options)
                .map_err(|e| {
                    if cancel.load(Ordering::Acquire) {
                        DecisionError::Cancelled
                    } else {
                        DecisionError::RuntimeError(format!("ORT Siamese 前向失败: {e}"))
                    }
                })?;

            let logits_val = outputs.get("logits").ok_or_else(|| {
                let mut names: Vec<&str> = outputs.keys().collect();
                names.sort_unstable();
                DecisionError::RuntimeError(format!(
                    "ONNX 输出缺失 `logits` 张量（实际输出: {names:?}）"
                ))
            })?;
            let tensor = logits_val.try_extract_tensor::<f32>().map_err(|e| {
                DecisionError::RuntimeError(format!("`logits` 不是 f32 张量: {e}"))
            })?;
            let data = tensor.as_slice().ok_or_else(|| {
                DecisionError::RuntimeError("`logits` 张量非连续内存".to_string())
            })?;

            let expected_len = candidate_texts.len() * 2;
            if data.len() != expected_len {
                return Err(DecisionError::RuntimeError(format!(
                    "`logits` 元素数 {} 与期望 {}（{} × 2）不符",
                    data.len(),
                    expected_len,
                    candidate_texts.len()
                )));
            }

            let mut pairs = Vec::with_capacity(candidate_texts.len());
            for chunk in data.chunks_exact(2) {
                pairs.push([chunk[0], chunk[1]]);
            }
            pairs
        };

        Ok((pairs, state_truncated))
    }
}

/// `[N + U]` 共享句向量批量编码输出（供 `OrtDecisionBackend` 与无模型单测共用）
#[derive(Debug, Clone)]
pub struct SharedEmbsBatchOutput {
    /// 归一化句向量矩阵 `[N + U, D]`
    pub embeddings: Vec<Vec<f32>>,
    /// 逐行截断标记（长度 `N + U`）
    pub truncated_flags: Vec<bool>,
    /// 展平线性头权重 `[2 * (1 + 3*D)]`（前 `1+3*D` 为 false_logit 权重，后 `1+3*D` 为 true_logit 权重）
    pub head_weight: Vec<f32>,
    /// 线性头偏置 `[false_bias, true_bias]`
    pub head_bias: [f32; 2],
}


fn serialize_state_for_siamese(state: &serde_json::Value) -> String {
    match state {
        serde_json::Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// 构造 `Choice` 右塔训推同构候选文本：
/// - 逃生项固定编码离线训练同源常量 `ESCAPE_CANONICAL_TEXT`
/// - 普通选项仅编码纯净 `o.description`（严禁拼入 `q.instructions` 或机器键 `o.key`）
pub fn build_siamese_choice_candidate_texts(options: &[DecisionOptionSpec]) -> Vec<String> {
    options
        .iter()
        .map(|o| {
            if o.key == DECISION_ESCAPE_OPTION_KEY || o.key == "unknown" {
                ESCAPE_CANONICAL_TEXT.to_string()
            } else if o.description.trim().is_empty() {
                o.key.clone()
            } else {
                o.description.clone()
            }
        })
        .collect()
}

/// 构造 `Noul` 右塔训推同构对偶目标文本（优先纯净 `targetText`，向后兼容回退 `instructions`）
pub fn resolve_siamese_noul_target_text(q: &DecisionQuestion) -> String {
    q.target_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| q.instructions.trim())
        .to_string()
}

/// 构造单题 `CONTEXT_LIMIT_EXCEEDED` 最小合法占位答案（保证同批其余合法题零连坐）
pub fn make_context_limit_placeholder(q: &DecisionQuestion) -> DecisionAnswer {
    DecisionAnswer {
        question_id: q.id.clone(),
        kind: q.kind,
        choice_key: None,
        noul_probability: None,
        noul_logit_margin: None,
        expected_score: None,
        probabilities: HashMap::new(),
        confidence: 0.0,
        route: DecisionRouteAction::Review,
        candidate_truncated: if q.kind == DecisionPrimitiveType::Choice {
            q.candidate_truncated
        } else {
            None
        },
        state_truncated: None,
        degraded_reason: Some(DecisionDegradeReason::ContextLimitExceeded),
        base_selected_id: None,
        base_route: None,
        base_probability: None,
        base_probabilities: None,
    }
}

/// 通用批次求值管线（供 `OrtDecisionBackend` 与无模型单测共用，确保左右塔同构、`[1+M]` Noul 合并与单题超限隔离）
pub fn evaluate_batch_items_with_scorer<FScore, FTargetLen>(
    req: &DecisionEvaluateRequest,
    manifest: &DecisionManifest,
    calibrations: &DecisionCalibrationBundle,
    model_asset_hash: &str,
    cancel: &AtomicBool,
    mut score_siamese: FScore,
    mut measure_noul_target_tokens: FTargetLen,
) -> Result<DecisionBatchResult, DecisionError>
where
    FScore: FnMut(&str, &[String]) -> Result<(Vec<[f32; 2]>, bool), DecisionError>,
    FTargetLen: FnMut(&str) -> Result<usize, DecisionError>,
{
    let items = req.normalize_batch_items()?;
    let total_questions: usize = items.iter().map(|i| i.questions.len()).sum();
    let mut answers = HashMap::with_capacity(total_questions);

    // 预留 S1+ (T12) `[N+U]` 共享句向量快分支开关；缺省 false 走 v1.0 单 `"logits"` 兼容分支
    let _use_shared_option_embs = manifest.supports_shared_option_embs;
    let max_ctx_tokens = manifest.max_ctx_tokens.max(8);

    for item in &items {
        if req.cancelled || cancel.load(Ordering::Acquire) {
            return Err(DecisionError::Cancelled);
        }

        let mut pending_nouls: Vec<(&DecisionQuestion, String)> = Vec::new();

        for q in &item.questions {
            if req.cancelled || cancel.load(Ordering::Acquire) {
                return Err(DecisionError::Cancelled);
            }

            match q.kind {
                DecisionPrimitiveType::Choice => {
                    let options = q.options.as_deref().unwrap_or(&[]);
                    if options.is_empty() {
                        return Err(DecisionError::SchemaInvalid(format!(
                            "Choice 问题 `{}` 缺少 options",
                            q.id
                        )));
                    }
                    if options.len() > manifest.max_options_per_choice {
                        tracing::warn!(
                            question_id = %q.id,
                            option_count = options.len(),
                            max_options = manifest.max_options_per_choice,
                            "[DecisionRuntime] Choice 单题选项数超限，返回 CONTEXT_LIMIT_EXCEEDED 占位隔离"
                        );
                        answers.insert(q.id.clone(), make_context_limit_placeholder(q));
                        continue;
                    }

                    let cal = calibrations.select_bucket(
                        &req.language,
                        DecisionPrimitiveType::Choice,
                        manifest,
                        model_asset_hash,
                    )?;

                    let option_keys: Vec<String> = options.iter().map(|o| o.key.clone()).collect();
                    let candidate_texts = build_siamese_choice_candidate_texts(options);

                    let (logit_pairs, state_truncated) =
                        score_siamese(&item.state_text, &candidate_texts)?;
                    // Siamese 输出 [false_logit, true_logit]，Choice 得分取 true_logit - false_logit
                    let raw_scores: Vec<f64> = logit_pairs
                        .iter()
                        .map(|pair| f64::from(pair[1]) - f64::from(pair[0]))
                        .collect();

                    let calibrated = calibrate_choice_with_priors(
                        &raw_scores,
                        &option_keys,
                        manifest.calibration_mode,
                        manifest.escape_strategy,
                        cal.temperature,
                        cal.bias_oos,
                        cal.accept_threshold,
                        cal.reject_threshold,
                        q.candidate_truncated,
                        q.option_prior_logits.as_ref(),
                    )?;

                    answers.insert(
                        q.id.clone(),
                        DecisionAnswer {
                            question_id: q.id.clone(),
                            kind: DecisionPrimitiveType::Choice,
                            choice_key: Some(calibrated.choice_key),
                            noul_probability: None,
                            noul_logit_margin: None,
                            expected_score: None,
                            probabilities: calibrated.probabilities,
                            confidence: calibrated.confidence,
                            route: calibrated.route,
                            candidate_truncated: q.candidate_truncated,
                            state_truncated: Some(state_truncated),
                            degraded_reason: None,
                            base_selected_id: Some(calibrated.base_selected_id),
                            base_route: Some(calibrated.base_route),
                            base_probability: Some(calibrated.base_probability),
                            base_probabilities: Some(calibrated.base_probabilities),
                        },
                    );
                }
                DecisionPrimitiveType::Noul => {
                    let target_text = resolve_siamese_noul_target_text(q);
                    let target_tokens = measure_noul_target_tokens(&target_text)?;
                    if target_tokens > max_ctx_tokens {
                        tracing::warn!(
                            question_id = %q.id,
                            target_tokens,
                            max_ctx_tokens,
                            "[DecisionRuntime] Noul 单题目标上下文超限，返回 CONTEXT_LIMIT_EXCEEDED 占位隔离"
                        );
                        answers.insert(q.id.clone(), make_context_limit_placeholder(q));
                        continue;
                    }
                    pending_nouls.push((q, target_text));
                }
                DecisionPrimitiveType::Score => {
                    return Err(DecisionError::RuntimeError(format!(
                        "Phase 1 暂未启用 Score 原语 (`{}`)",
                        q.id
                    )));
                }
            }
        }

        // 同一 stateText 下包含 M 道 Noul 题时，走原生 [1 + M, seq_len] -> [M, 2] 单次合并前向
        if !pending_nouls.is_empty() {
            if req.cancelled || cancel.load(Ordering::Acquire) {
                return Err(DecisionError::Cancelled);
            }
            let cal = calibrations.select_bucket(
                &req.language,
                DecisionPrimitiveType::Noul,
                manifest,
                model_asset_hash,
            )?;
            let target_texts: Vec<String> = pending_nouls
                .iter()
                .map(|(_, text)| text.clone())
                .collect();
            let (logit_pairs, state_truncated) = score_siamese(&item.state_text, &target_texts)?;
            if logit_pairs.len() != pending_nouls.len() {
                return Err(DecisionError::RuntimeError(format!(
                    "Noul 批前向输出数 {} 与问题数 {} 不符",
                    logit_pairs.len(),
                    pending_nouls.len()
                )));
            }
            for ((q, _), pair) in pending_nouls.into_iter().zip(logit_pairs.into_iter()) {
                let raw_false = f64::from(pair[0]);
                let raw_true = f64::from(pair[1]);
                let calibrated = calibrate_noul(
                    raw_true,
                    raw_false,
                    manifest.calibration_mode,
                    cal.temperature,
                    cal.accept_threshold,
                    cal.reject_threshold,
                    manifest.noul_logit_margin_available,
                )?;
                answers.insert(
                    q.id.clone(),
                    DecisionAnswer {
                        question_id: q.id.clone(),
                        kind: DecisionPrimitiveType::Noul,
                        choice_key: None,
                        noul_probability: Some(calibrated.probability_true),
                        noul_logit_margin: calibrated.noul_logit_margin,
                        expected_score: None,
                        probabilities: calibrated.probabilities,
                        confidence: calibrated.confidence,
                        route: calibrated.route,
                        candidate_truncated: None,
                        state_truncated: Some(state_truncated),
                        degraded_reason: None,
                        base_selected_id: None,
                        base_route: None,
                        base_probability: None,
                        base_probabilities: None,
                    },
                );
            }
        }
    }

    Ok(DecisionBatchResult {
        tier: DecisionRuntimeTier::Tier2CpuOnnx,
        degrade_chain: vec![],
        answers,
    })
}


/// T15：v2.0 `listwise_schema` 评分器批处理管线（Choice 走单序列 `[CLS] FileCard [OPT] Opt_1 ... [OPT] Escape`，
/// Noul 走配对交叉编码，保留 `CONTEXT_LIMIT_EXCEEDED` 单题零连坐隔离与 `base_probabilities` 输出）。
pub fn evaluate_batch_items_with_listwise_schema<FListwise, FNoul, FTargetLen>(
    req: &DecisionEvaluateRequest,
    manifest: &DecisionManifest,
    calibrations: &DecisionCalibrationBundle,
    model_asset_hash: &str,
    cancel: &AtomicBool,
    mut score_listwise: FListwise,
    mut score_noul_pairs: FNoul,
    mut measure_noul_target_tokens: FTargetLen,
) -> Result<DecisionBatchResult, DecisionError>
where
    FListwise: FnMut(&str, &[DecisionOptionSpec]) -> Result<(Vec<String>, Vec<f64>, bool), DecisionError>,
    FNoul: FnMut(&str, &[String]) -> Result<(Vec<[f32; 2]>, bool), DecisionError>,
    FTargetLen: FnMut(&str) -> Result<usize, DecisionError>,
{
    let items = req.normalize_batch_items()?;
    let total_questions: usize = items.iter().map(|i| i.questions.len()).sum();
    let mut answers = HashMap::with_capacity(total_questions);
    let max_ctx_tokens = manifest.effective_max_ctx_tokens();

    for item in &items {
        if req.cancelled || cancel.load(Ordering::Acquire) {
            return Err(DecisionError::Cancelled);
        }

        let mut pending_nouls: Vec<(&DecisionQuestion, String)> = Vec::new();

        for q in &item.questions {
            if req.cancelled || cancel.load(Ordering::Acquire) {
                return Err(DecisionError::Cancelled);
            }
            match q.kind {
                DecisionPrimitiveType::Choice => {
                    let options = q.options.as_deref().unwrap_or(&[]);
                    if options.is_empty() {
                        return Err(DecisionError::SchemaInvalid(format!(
                            "Choice 问题 `{}` 缺少 options",
                            q.id
                        )));
                    }
                    if options.len() > manifest.max_options_per_choice {
                        answers.insert(q.id.clone(), make_context_limit_placeholder(q));
                        continue;
                    }
                    let cal = calibrations.select_bucket(
                        &req.language,
                        DecisionPrimitiveType::Choice,
                        manifest,
                        model_asset_hash,
                    )?;
                    let (ordered_keys, raw_scores, state_truncated) =
                        score_listwise(&item.state_text, options)?;
                    let calibrated = calibrate_choice_with_priors(
                        &raw_scores,
                        &ordered_keys,
                        manifest.calibration_mode,
                        manifest.escape_strategy,
                        cal.temperature,
                        cal.bias_oos,
                        cal.accept_threshold,
                        cal.reject_threshold,
                        q.candidate_truncated,
                        q.option_prior_logits.as_ref(),
                    )?;
                    answers.insert(
                        q.id.clone(),
                        DecisionAnswer {
                            question_id: q.id.clone(),
                            kind: DecisionPrimitiveType::Choice,
                            choice_key: Some(calibrated.choice_key),
                            noul_probability: None,
                            noul_logit_margin: None,
                            expected_score: None,
                            probabilities: calibrated.probabilities,
                            confidence: calibrated.confidence,
                            route: calibrated.route,
                            candidate_truncated: q.candidate_truncated,
                            state_truncated: Some(state_truncated),
                            degraded_reason: None,
                            base_selected_id: Some(calibrated.base_selected_id),
                            base_route: Some(calibrated.base_route),
                            base_probability: Some(calibrated.base_probability),
                            base_probabilities: Some(calibrated.base_probabilities),
                        },
                    );
                }
                DecisionPrimitiveType::Noul => {
                    let target_text = resolve_siamese_noul_target_text(q);
                    let target_tokens = measure_noul_target_tokens(&target_text)?;
                    if target_tokens > max_ctx_tokens {
                        answers.insert(q.id.clone(), make_context_limit_placeholder(q));
                        continue;
                    }
                    pending_nouls.push((q, target_text));
                }
                DecisionPrimitiveType::Score => {
                    return Err(DecisionError::RuntimeError(format!(
                        "Phase 1 暂未启用 Score 原语 (`{}`)",
                        q.id
                    )));
                }
            }
        }

        if !pending_nouls.is_empty() {
            let cal = calibrations.select_bucket(
                &req.language,
                DecisionPrimitiveType::Noul,
                manifest,
                model_asset_hash,
            )?;
            let target_texts: Vec<String> = pending_nouls.iter().map(|(_, t)| t.clone()).collect();
            let (logit_pairs, state_truncated) = score_noul_pairs(&item.state_text, &target_texts)?;
            if logit_pairs.len() != pending_nouls.len() {
                return Err(DecisionError::RuntimeError(format!(
                    "Noul 批量交叉编码返回数量 {} 与请求 {} 不符",
                    logit_pairs.len(),
                    pending_nouls.len()
                )));
            }
            for ((q, _), pair) in pending_nouls.into_iter().zip(logit_pairs.into_iter()) {
                let calibrated = calibrate_noul(
                    f64::from(pair[1]),
                    f64::from(pair[0]),
                    manifest.calibration_mode,
                    cal.temperature,
                    cal.accept_threshold,
                    cal.reject_threshold,
                    manifest.noul_logit_margin_available,
                )?;
                answers.insert(
                    q.id.clone(),
                    DecisionAnswer {
                        question_id: q.id.clone(),
                        kind: DecisionPrimitiveType::Noul,
                        choice_key: None,
                        noul_probability: Some(calibrated.probability_true),
                        noul_logit_margin: calibrated.noul_logit_margin,
                        expected_score: None,
                        probabilities: calibrated.probabilities,
                        confidence: calibrated.confidence,
                        route: calibrated.route,
                        candidate_truncated: None,
                        state_truncated: Some(state_truncated),
                        degraded_reason: None,
                        base_selected_id: None,
                        base_route: None,
                        base_probability: None,
                        base_probabilities: None,
                    },
                );
            }
        }
    }

    Ok(DecisionBatchResult {
        tier: DecisionRuntimeTier::Tier2CpuOnnx,
        degrade_chain: vec![],
        answers,
    })
}


/// 专有 Stage 5 决策推理扩展钩子（由私有 `omni-pro` 实现并注册；CE/Lite 构建为 `None`）
pub trait ProDecisionScorer: Send + Sync {
    /// 加载期校验 ORT Session 3 输出张量是否满足 `[N+U]` 共享句向量契约（CE/Lite 缺省 false）
    fn validate_shared_option_embs_session(
        &self,
        _session: &ort::session::Session,
        _manifest: &DecisionManifest,
    ) -> bool {
        false
    }

    fn evaluate_shared_option_embs(
        &self,
        backend: &OrtDecisionBackend,
        req: &DecisionEvaluateRequest,
        cancel: &AtomicBool,
    ) -> Result<DecisionBatchResult, DecisionError>;

    fn run_cross_encoder_logits(
        &self,
        backend: &OrtDecisionBackend,
        state_text: &str,
        candidates: &[String],
        cancel: &AtomicBool,
    ) -> Result<(Vec<[f32; 2]>, bool), DecisionError>;

    fn run_listwise_schema_logits(
        &self,
        backend: &OrtDecisionBackend,
        state_text: &str,
        options: &[DecisionOptionSpec],
        cancel: &AtomicBool,
    ) -> Result<(Vec<String>, Vec<f64>, bool), DecisionError>;
}

static PRO_DECISION_SCORER: OnceLock<Arc<dyn ProDecisionScorer>> = OnceLock::new();

pub fn register_pro_decision_scorer(scorer: Arc<dyn ProDecisionScorer>) {
    let _ = PRO_DECISION_SCORER.set(scorer);
}

pub fn pro_decision_scorer() -> Option<&'static Arc<dyn ProDecisionScorer>> {
    PRO_DECISION_SCORER.get()
}

/// Pro 专有 `.ffpc` 单文件纯内存解密装载器 trait（由 `omni-pro` 在启动阶段注册）
pub trait ProDecisionBundleLoader: Send + Sync {
    fn load_ffpc_backend(
        &self,
        model_dir: &Path,
        override_calibration_dir: Option<&Path>,
        manifest: DecisionManifest,
        model_asset_hash: String,
    ) -> Result<OrtDecisionBackend, DecisionError>;
}

static PRO_DECISION_BUNDLE_LOADER: OnceLock<Arc<dyn ProDecisionBundleLoader>> = OnceLock::new();

pub fn register_pro_decision_bundle_loader(loader: Arc<dyn ProDecisionBundleLoader>) {
    let _ = PRO_DECISION_BUNDLE_LOADER.set(loader);
}

pub fn pro_decision_bundle_loader() -> Option<&'static Arc<dyn ProDecisionBundleLoader>> {
    PRO_DECISION_BUNDLE_LOADER.get()
}

pub const PRO_V2_REQUIRED_ERROR: &str = "v2.0 CrossEncoder/ListwiseSchema requires omni-pro";

impl DecisionBackend for OrtDecisionBackend {
    fn supports_shared_option_embs(&self) -> bool {
        self.effective_supports_shared_option_embs
    }

    fn review_adoption_gate_passed(&self) -> bool {
        self.effective_review_adoption_gate_passed
    }

    fn evaluate(
        &self,
        req: &DecisionEvaluateRequest,
        cancel: &AtomicBool,
    ) -> Result<DecisionBatchResult, DecisionError> {
        let arch = self.manifest.effective_scorer_architecture()?;
        match arch {
            ScorerArchitecture::ListwiseSchema => {
                let scorer = pro_decision_scorer().ok_or_else(|| {
                    DecisionError::RuntimeError(PRO_V2_REQUIRED_ERROR.to_string())
                })?;
                return evaluate_batch_items_with_listwise_schema(
                    req,
                    &self.manifest,
                    &self.calibrations,
                    &self.model_asset_hash,
                    cancel,
                    |state_text, options| {
                        scorer.run_listwise_schema_logits(self, state_text, options, cancel)
                    },
                    |state_text, cands| {
                        // V2.0 ListwiseSchema NoUL：严格对齐 train_and_eval_v20_listwise.py 2 槽位序列
                        // `[OPT] false: 不匹配 / not same group / false [OPT] true: <target>`，
                        // 从 `[1, S]`（如 `[1, 16]`）logits 取 `[logit_false, logit_true]`，绝不路由至 CrossEncoder [B, 2] 校验。
                        let mut pairs = Vec::with_capacity(cands.len());
                        let mut any_truncated = false;
                        for target_text in cands {
                            let noul_opts = [
                                DecisionOptionSpec {
                                    key: "false".to_string(),
                                    description: "不匹配 / not same group / false".to_string(),
                                },
                                DecisionOptionSpec {
                                    key: "true".to_string(),
                                    description: target_text.clone(),
                                },
                            ];
                            let (ordered_keys, logits, truncated) = scorer
                                .run_listwise_schema_logits(self, state_text, &noul_opts, cancel)?;
                            if ordered_keys.len() < 2 || logits.len() < 2 {
                                return Err(DecisionError::RuntimeError(format!(
                                    "ListwiseSchema NoUL 返回槽位不足 2: keys={}, logits={}",
                                    ordered_keys.len(),
                                    logits.len()
                                )));
                            }
                            let idx_false = ordered_keys
                                .iter()
                                .position(|k| k == "false")
                                .unwrap_or(0);
                            let idx_true = ordered_keys
                                .iter()
                                .position(|k| k == "true")
                                .unwrap_or(1);
                            pairs.push([logits[idx_false] as f32, logits[idx_true] as f32]);
                            any_truncated |= truncated;
                        }
                        Ok((pairs, any_truncated))
                    },
                    |target_text| {
                        let clean =
                            sanitize_untrusted_text(target_text, &self.manifest.reserved_tokens);
                        let ids = self.tokenizer.encode_text_plain(&clean)?;
                        Ok(ids.len())
                    },
                );
            }
            ScorerArchitecture::CrossEncoder => {
                let scorer = pro_decision_scorer().ok_or_else(|| {
                    DecisionError::RuntimeError(PRO_V2_REQUIRED_ERROR.to_string())
                })?;
                return evaluate_batch_items_with_scorer(
                    req,
                    &self.manifest,
                    &self.calibrations,
                    &self.model_asset_hash,
                    cancel,
                    |state_text, candidate_texts| {
                        scorer.run_cross_encoder_logits(self, state_text, candidate_texts, cancel)
                    },
                    |target_text| {
                        let clean =
                            sanitize_untrusted_text(target_text, &self.manifest.reserved_tokens);
                        let ids = self.tokenizer.encode_text_plain(&clean)?;
                        Ok(ids.len())
                    },
                );
            }
            ScorerArchitecture::Siamese => {}
        }

        if self.effective_supports_shared_option_embs {
            if let Some(scorer) = pro_decision_scorer() {
                return scorer.evaluate_shared_option_embs(self, req, cancel);
            }
        }

        let mut cand_tok_cache: HashMap<String, Vec<i64>> = HashMap::new();
        evaluate_batch_items_with_scorer(
            req,
            &self.manifest,
            &self.calibrations,
            &self.model_asset_hash,
            cancel,
            |state_text, candidate_texts| {
                self.run_siamese_logits_with_cache(
                    state_text,
                    candidate_texts,
                    &mut cand_tok_cache,
                    cancel,
                )
            },
            |target_text| {
                let clean =
                    sanitize_untrusted_text(target_text, &self.manifest.reserved_tokens);
                let ids = self.tokenizer.encode_text_plain(&clean)?;
                Ok(ids.len())
            },
        )
    }
}

// ============================================================================
// 并发信号量、队列背压、协作取消与单飞卸载管理器（§2.1 / §3.3）
// ============================================================================

/// 推理后端抽象（便于 `omni-core` 单测验证 `unload` 释放句柄而不依赖真实 ONNX 文件）
pub trait DecisionBackend: Send + Sync {
    /// 是否支持 S1+ `[N + U]` 共享句向量单次前向（缺省 false）
    fn supports_shared_option_embs(&self) -> bool {
        false
    }

    /// Gate 0b 5 维量化门禁通过标记（经加载期验签与 `onnx_sha256` 校验，缺省 false）
    fn review_adoption_gate_passed(&self) -> bool {
        false
    }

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

/// 决策运行时 6 态加载状态机（由 `DecisionRuntimeManager` 单一 `Mutex` 独占维护）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionLoadState {
    NotMounted,
    Loading { gen: u64 },
    Ready { gen: u64 },
    Failed {
        gen: u64,
        reason: String,
        retryable: bool,
        failed_at_ms: u64,
        attempts: u32,
    },
    Unloading,
    Unloaded,
}

impl DecisionLoadState {
    /// 映射至前端/SSE 契约 `decisionLoadState` 枚举字符串：
    /// `"not_mounted" | "loading" | "ready" | "unloaded" | "epoch_mismatch" | "failed"`
    pub fn wire_name(&self) -> &'static str {
        match self {
            Self::NotMounted => "not_mounted",
            Self::Loading { .. } | Self::Unloading => "loading",
            Self::Ready { .. } => "ready",
            Self::Unloaded => "unloaded",
            Self::Failed { reason, .. } => {
                if reason == "epoch_mismatch" {
                    "epoch_mismatch"
                } else {
                    "failed"
                }
            }
        }
    }
}

/// `DecisionRuntimeManager::evaluate_with_status` 返回结果（供路由层精确映射 HTTP 200 / 503 / 500）
#[derive(Debug)]
pub enum DecisionEvaluateOutcome {
    /// 正常推理结果或 `NotMounted` / `Unloaded` 降级 Tier 3（HTTP 200）
    Ok(DecisionBatchResult),
    /// 模型处于 `Loading` / `Unloading`（HTTP 503 + `DECISION_MODEL_LOADING` + `Retry-After: 1`）
    Loading,
    /// 模型处于 `Failed` 终态（HTTP 500 + `DECISION_FFPC_DECRYPT_FAILED`，不泄露内部细分原因）
    Failed,
}

fn decision_now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn classify_load_error(err: &DecisionError) -> (&'static str, bool) {
    match err {
        DecisionError::FfpcDecryptFailed(FfpcDecryptFailureReason::EpochMismatch) => {
            ("epoch_mismatch", false)
        }
        DecisionError::FfpcDecryptFailed(_) => ("ffpc_decrypt_failed", false),
        DecisionError::AssetIo(_) => ("transient_io", true),
        _ => ("load_failed", false),
    }
}

struct DecisionManagerInner {
    state: DecisionLoadState,
    active_gen: u64,
    session: Option<Arc<dyn DecisionBackend>>,
    in_flight_load: Option<u64>,
}

/// 进程级 Track A 决策会话管理器（独立于 `/api/v1/assets/reload` 与视觉/嵌入会话）
///
/// `(state, active_gen, session, in_flight_load)` 收口为单一 `Mutex`，
/// 保留 `in_flight` / `drain_notify` / `unload_lock` 保障在途推理排空与句柄释放。
pub struct DecisionRuntimeManager {
    config: DecisionRuntimeConfig,
    semaphore: Arc<Semaphore>,
    in_flight: Arc<AtomicUsize>,
    drain_notify: Arc<Notify>,
    unload_lock: tokio::sync::Mutex<()>,
    inner: Mutex<DecisionManagerInner>,
}

impl DecisionRuntimeManager {
    pub fn new(config: DecisionRuntimeConfig) -> Self {
        let permits = config.max_concurrency.max(1);
        Self {
            config,
            semaphore: Arc::new(Semaphore::new(permits)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            drain_notify: Arc::new(Notify::new()),
            unload_lock: tokio::sync::Mutex::new(()),
            inner: Mutex::new(DecisionManagerInner {
                state: DecisionLoadState::NotMounted,
                active_gen: 0,
                session: None,
                in_flight_load: None,
            }),
        }
    }

    /// 注入会话后端（加载阶段复用 `OmniOrtRuntime::mem_load_lock()` 串行保护，并将状态原子置为 `Ready`）
    pub fn install_backend(&self, backend: Box<dyn DecisionBackend>) {
        let _mem_guard = OmniOrtRuntime::mem_load_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let old = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            guard.active_gen = guard.active_gen.wrapping_add(1).max(1);
            let gen = guard.active_gen;
            guard.state = DecisionLoadState::Ready { gen };
            guard.in_flight_load = None;
            guard.session.replace(Arc::from(backend))
        };
        drop(old);
    }

    /// 从磁盘目录加载真实 `OrtDecisionBackend` 并注册为当前单活会话（同步路径，CE/测试复用）
    pub fn load_model_dir(
        &self,
        model_dir: &Path,
        override_calibration_dir: Option<&Path>,
    ) -> Result<(), DecisionError> {
        let backend = OrtDecisionBackend::load_from_dir(model_dir, override_calibration_dir)?;
        self.install_backend(Box::new(backend));
        Ok(())
    }

    /// 查询当前 6 态加载状态快照
    pub fn load_state(&self) -> DecisionLoadState {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .state
            .clone()
    }

    /// 查询 `decisionLoadState` 协议字符串
    pub fn load_state_wire(&self) -> &'static str {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .state
            .wire_name()
    }

    /// 绑定端口前预置 `Loading { gen }`（仅在已挂载决策插件目录时调用），返回本次加载代际 `gen`
    pub fn begin_background_load(&self) -> u64 {
        let old = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            guard.active_gen = guard.active_gen.wrapping_add(1).max(1);
            let gen = guard.active_gen;
            guard.state = DecisionLoadState::Loading { gen };
            guard.in_flight_load = Some(gen);
            guard.session.take()
        };
        drop(old);
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active_gen
    }

    /// 后台加载任务原子提交：
    /// - 仅当 `state == Loading { gen }` 且 `active_gen == task_gen` 时才发布 `Ready` / `Failed`；
    /// - 若已被 `unload` 抢占或代际过期，则立即在锁外 `drop(backend)`，绝不发布 `Ready` / `Failed`；
    /// - 若当前处于 `Unloading` 且 `in_flight_load == Some(task_gen)`，清空 `in_flight_load` 并收敛至 `Unloaded`。
    pub fn finish_background_load(
        &self,
        task_gen: u64,
        result: Result<Box<dyn DecisionBackend>, DecisionError>,
        attempts: u32,
    ) -> DecisionLoadState {
        let (final_state, dropped_backend) = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let is_active_loading =
                guard.active_gen == task_gen && guard.state == DecisionLoadState::Loading { gen: task_gen };
            if is_active_loading {
                guard.in_flight_load = None;
                match result {
                    Ok(backend) => {
                        let prev = guard.session.replace(Arc::from(backend));
                        guard.state = DecisionLoadState::Ready { gen: task_gen };
                        (guard.state.clone(), prev)
                    }
                    Err(err) => {
                        let (reason, retryable) = classify_load_error(&err);
                        tracing::warn!(
                            task_gen,
                            attempts,
                            reason,
                            error = %err,
                            "[DecisionRuntime] 后台加载决策模型失败，收敛至 Failed 终态"
                        );
                        guard.state = DecisionLoadState::Failed {
                            gen: task_gen,
                            reason: reason.to_string(),
                            retryable,
                            failed_at_ms: decision_now_unix_ms(),
                            attempts,
                        };
                        (guard.state.clone(), None)
                    }
                }
            } else {
                // 代际已过期或被 unload 抢占：绝不发布 Ready/Failed，丢弃新加载的 session
                let discarded = result.ok().map(Arc::from);
                if guard.in_flight_load == Some(task_gen) {
                    guard.in_flight_load = None;
                    if matches!(guard.state, DecisionLoadState::Unloading) {
                        guard.state = DecisionLoadState::Unloaded;
                    }
                }
                (guard.state.clone(), discarded)
            }
        };
        drop(dropped_backend);
        final_state
    }

    /// 检查 `task_gen` 是否仍为当前有效的 `Loading` 任务（供瞬态重试退避前早停）
    fn is_loading_gen_active(&self, task_gen: u64) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.active_gen == task_gen && guard.state == DecisionLoadState::Loading { gen: task_gen }
    }

    /// 启动后台单飞加载任务（带 RAII panic/drop 兜底 + 瞬态 IO 错至多 `max_transient_attempts` 次退避重试 + 终态回调）
    pub fn spawn_background_load_with_loader<F, C>(
        self: &Arc<Self>,
        task_gen: u64,
        retry_delay: Duration,
        max_transient_attempts: u32,
        loader_fn: F,
        on_terminal: C,
    ) -> tokio::task::JoinHandle<()>
    where
        F: Fn() -> Result<Box<dyn DecisionBackend>, DecisionError> + Send + Sync + 'static,
        C: FnOnce(&'static str) + Send + 'static,
    {
        let mgr = Arc::clone(self);
        let loader = Arc::new(loader_fn);
        let max_attempts = max_transient_attempts.max(1);

        tokio::spawn(async move {
            // RAII 兜底守卫：若任务被取消或意外 unwind，确保状态机绝不永久卡死在 Loading
            struct LoadFinalizeGuard {
                mgr: Arc<DecisionRuntimeManager>,
                task_gen: u64,
                committed: bool,
                on_terminal: Option<Box<dyn FnOnce(&'static str) + Send>>,
            }
            impl Drop for LoadFinalizeGuard {
                fn drop(&mut self) {
                    if !self.committed {
                        let st = self.mgr.finish_background_load(
                            self.task_gen,
                            Err(DecisionError::RuntimeError(
                                "background decision load task aborted or panicked".to_string(),
                            )),
                            1,
                        );
                        if let Some(cb) = self.on_terminal.take() {
                            cb(st.wire_name());
                        }
                    }
                }
            }

            let mut guard = LoadFinalizeGuard {
                mgr: Arc::clone(&mgr),
                task_gen,
                committed: false,
                on_terminal: Some(Box::new(on_terminal)),
            };

            let mut attempt: u32 = 0;
            let final_res: Result<Box<dyn DecisionBackend>, DecisionError> = loop {
                attempt += 1;
                if !mgr.is_loading_gen_active(task_gen) {
                    break Err(DecisionError::Cancelled);
                }
                let loader_clone = Arc::clone(&loader);
                let step = tokio::task::spawn_blocking(move || (loader_clone)()).await;
                match step {
                    Ok(Ok(backend)) => break Ok(backend),
                    Ok(Err(err)) => {
                        let (_, retryable) = classify_load_error(&err);
                        if retryable && attempt < max_attempts && mgr.is_loading_gen_active(task_gen) {
                            tracing::warn!(
                                task_gen,
                                attempt,
                                max_attempts,
                                retry_delay_ms = retry_delay.as_millis() as u64,
                                error = %err,
                                "[DecisionRuntime] 后台加载遭遇瞬态 IO 错误，退避重试"
                            );
                            tokio::time::sleep(retry_delay).await;
                            continue;
                        }
                        break Err(err);
                    }
                    Err(join_err) => {
                        tracing::error!(
                            task_gen,
                            attempt,
                            error = %join_err,
                            "[DecisionRuntime] 后台加载 spawn_blocking 任务异常中止（panic/cancel）"
                        );
                        break Err(DecisionError::RuntimeError(format!(
                            "decision background load task failed: {join_err}"
                        )));
                    }
                }
            };

            let final_state = mgr.finish_background_load(task_gen, final_res, attempt);
            guard.committed = true;
            if let Some(cb) = guard.on_terminal.take() {
                cb(final_state.wire_name());
            }
        })
    }

    pub fn is_loaded(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        matches!(guard.state, DecisionLoadState::Ready { .. }) && guard.session.is_some()
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// 将当前决策学生模型槽位注册到全局 `OmniSessionVault`：
    /// `tier1` / `cpu` / `is_evictable()=false` / `protected_by=Some("decision_phase1")`，
    /// 严禁触碰 Phase 1 `Score` 围栏或被 LRU/拓扑特权驱逐。
    pub fn register_vault_slot(self: &Arc<Self>) {
        let inspect_mgr = Arc::clone(self);
        crate::session_vault::ClosureVaultSlot::register_with_policy(
            "decision_student_cpu",
            "tier1",
            "cpu",
            96,
            false,
            Some("decision_phase1"),
            move || (inspect_mgr.is_loaded(), inspect_mgr.in_flight_count()),
            || Ok(false),
        );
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

    /// 执行一次受信号量背压、6 态状态机与取消令牌保护的决策评估，返回带 HTTP 语义的 `DecisionEvaluateOutcome`。
    /// 严禁在 `Unloaded` / `NotMounted` 状态下隐式触发重新加载（保护 Windows `EBUSY` 删盘锁）。
    pub async fn evaluate_with_status(
        &self,
        req: DecisionEvaluateRequest,
        cancel: Arc<AtomicBool>,
    ) -> DecisionEvaluateOutcome {
        if req.cancelled || cancel.load(Ordering::Acquire) {
            return DecisionEvaluateOutcome::Ok(Self::tier3_fallback(
                DecisionDegradeReason::RuntimeInferenceError,
                "aborted",
            ));
        }

        let backend_supports_shared_embs = {
            let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            match &guard.state {
                DecisionLoadState::NotMounted | DecisionLoadState::Unloaded => {
                    return DecisionEvaluateOutcome::Ok(Self::tier3_fallback(
                        DecisionDegradeReason::ModelNotInstalled,
                        "model_not_installed",
                    ));
                }
                DecisionLoadState::Loading { .. } | DecisionLoadState::Unloading => {
                    return DecisionEvaluateOutcome::Loading;
                }
                DecisionLoadState::Failed { .. } => {
                    return DecisionEvaluateOutcome::Failed;
                }
                DecisionLoadState::Ready { .. } => match guard.session.as_ref() {
                    Some(b) => b.supports_shared_option_embs(),
                    None => {
                        return DecisionEvaluateOutcome::Ok(Self::tier3_fallback(
                            DecisionDegradeReason::ModelNotInstalled,
                            "model_not_installed",
                        ));
                    }
                },
            }
        };

        // T0b 快/慢车道并发调度：
        // - Interactive：强制 try_acquire 瞬退，若后台单次 ORT Run 正占用槽位则立即返回 ENGINE_SLOT_BUSY_OR_TIMEOUT（零 500ms 等待）；
        // - Background：带队列背压超时的异步获取，多 item 批次按单 item/Run 释放槽位主动礼让 Interactive。
        let normalized_items = match req.normalize_batch_items() {
            Ok(items) => items,
            Err(err) => {
                return DecisionEvaluateOutcome::Ok(Self::tier3_fallback(
                    err.degrade_reason(),
                    err.sub_reason(),
                ));
            }
        };

        // 后台多 item 微批逐 item 获取/释放信号量并主动 yield，防止整批占槽饿死交互快车道；
        // 当后端启用 `[N + U]` 共享句向量快路径时，整批仅需单次 ORT Run，保留整批执行以兑现 >=60% 降耗。
        if req.priority == DecisionPriority::Background
            && normalized_items.len() > 1
            && !backend_supports_shared_embs
        {
            let mut merged_answers = HashMap::new();
            let mut merged_degrade = Vec::new();
            for item in normalized_items {
                if req.cancelled || cancel.load(Ordering::Acquire) {
                    return DecisionEvaluateOutcome::Ok(Self::tier3_fallback(
                        DecisionDegradeReason::RuntimeInferenceError,
                        "aborted",
                    ));
                }
                if matches!(self.load_state(), DecisionLoadState::Unloading) {
                    return DecisionEvaluateOutcome::Loading;
                }
                let single_req = DecisionEvaluateRequest {
                    state: serde_json::Value::Null,
                    questions: Vec::new(),
                    batch_items: vec![item],
                    language: req.language.clone(),
                    cancelled: req.cancelled,
                    priority: DecisionPriority::Background,
                };
                let single_res = self
                    .evaluate_single_unit(single_req, Arc::clone(&cancel))
                    .await;
                if single_res.tier == DecisionRuntimeTier::Tier3DeterministicFallback {
                    return DecisionEvaluateOutcome::Ok(single_res);
                }
                merged_answers.extend(single_res.answers);
                merged_degrade.extend(single_res.degrade_chain);
                // 单次 Run 释放信号量后主动礼让调度器，给待执行的 interactive 请求让路
                tokio::task::yield_now().await;
            }
            return DecisionEvaluateOutcome::Ok(DecisionBatchResult {
                tier: DecisionRuntimeTier::Tier2CpuOnnx,
                degrade_chain: merged_degrade,
                answers: merged_answers,
            });
        }

        DecisionEvaluateOutcome::Ok(self.evaluate_single_unit(req, cancel).await)
    }

    /// 兼容旧签名：执行一次受信号量背压与取消令牌保护的决策评估，非 `Ready` 态映射为 Tier 3 降级响应
    pub async fn evaluate(
        &self,
        req: DecisionEvaluateRequest,
        cancel: Arc<AtomicBool>,
    ) -> DecisionBatchResult {
        match self.evaluate_with_status(req, cancel).await {
            DecisionEvaluateOutcome::Ok(batch) => batch,
            DecisionEvaluateOutcome::Loading => Self::tier3_fallback(
                DecisionDegradeReason::RuntimeInferenceError,
                "decision_model_loading",
            ),
            DecisionEvaluateOutcome::Failed => Self::tier3_fallback(
                DecisionDegradeReason::RuntimeInferenceError,
                "decision_ffpc_decrypt_failed",
            ),
        }
    }

    async fn evaluate_single_unit(
        &self,
        req: DecisionEvaluateRequest,
        cancel: Arc<AtomicBool>,
    ) -> DecisionBatchResult {
        let permit = match req.priority {
            DecisionPriority::Interactive => match self.semaphore.clone().try_acquire_owned() {
                Ok(p) => p,
                Err(_) => {
                    return Self::tier3_fallback(
                        DecisionDegradeReason::EngineSlotBusyOrTimeout,
                        ENGINE_SLOT_BUSY_OR_TIMEOUT,
                    );
                }
            },
            DecisionPriority::Background => match tokio::time::timeout(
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
            },
        };

        let is_unloading = matches!(self.load_state(), DecisionLoadState::Unloading);
        if is_unloading || cancel.load(Ordering::Acquire) {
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

        let backend_opt = {
            let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(guard.state, DecisionLoadState::Ready { .. }) {
                guard.session.as_ref().map(Arc::clone)
            } else {
                None
            }
        };

        let result = match backend_opt {
            None => Err(DecisionError::ModelNotInstalled),
            Some(backend) => {
                // 协议归一化前置校验（冲突或空批直接返回 schema_invalid）
                if let Err(err) = req.normalize_batch_items() {
                    Err(err)
                } else {
                    let cancel_bg = Arc::clone(&cancel);
                    // 移入 tokio::task::spawn_blocking，绝不阻塞 async runtime 工作线程
                    match tokio::task::spawn_blocking(move || backend.evaluate(&req, &cancel_bg))
                        .await
                    {
                        Ok(res) => res,
                        Err(join_err) => Err(DecisionError::RuntimeError(format!(
                            "spawn_blocking 决策任务异常中止: {join_err}"
                        ))),
                    }
                }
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

    /// 专用卸载协议（单飞锁 + 代际递增抢占过期加载 + 在途排空超时 + 显式 Drop Session 释放 Windows 文件句柄）
    pub async fn unload(&self, override_drain_timeout: Option<Duration>) -> DecisionUnloadResponse {
        let _single_flight = self.unload_lock.lock().await;
        {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            guard.active_gen = guard.active_gen.wrapping_add(1).max(1);
            guard.state = DecisionLoadState::Unloading;
        }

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
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let prev = guard.session.take();
            guard.in_flight_load = None;
            guard.state = DecisionLoadState::Unloaded;
            prev
        };
        let had_session = taken.is_some();
        // 显式 Drop 释放 ORT Session 与底层 Windows 文件句柄
        drop(taken);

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
            calibrations_sha256: None,
            max_ctx_tokens: 64,
            max_seq_len: None,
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
            scorer_architecture: None,
            supports_shared_option_embs: false,
            review_adoption_gate_passed: false,
            onnx_sha256: None,
            signature: None,
            asset_format: None,
            ffpc_file: None,
            ffpc_sha256: None,
            resource_id_hash: None,
            key_epoch: None,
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
            bucket_spec: DECISION_BUCKET_SPEC_CHOICE.to_string(),
            schema_version: DECISION_CALIBRATION_SCHEMA_VERSION,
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
            DECISION_BUCKET_SPEC_CHOICE,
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
            DECISION_BUCKET_SPEC_CHOICE,
        )
        .unwrap();
        assert_eq!(effective.calibration_version, 2);
        assert_eq!(effective.temperature, 2.0);

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&override_dir);
    }

    #[test]
    fn multibucket_calibrations_4buckets_8lang_fallback_and_tamper_degrades_tier3() {
        let dir = make_temp_dir("decision_multibucket");
        let model_bytes = b"fake-onnx-multibucket";
        let tok_bytes = b"fake-tok-multibucket";
        fs::write(dir.join("model.onnx"), model_bytes).unwrap();
        fs::write(dir.join("tokenizer.json"), tok_bytes).unwrap();

        let model_sha = hex::encode(Sha256::digest(model_bytes));
        let tok_sha = hex::encode(Sha256::digest(tok_bytes));
        let model_asset_hash = compute_model_asset_hash(&model_sha, &[]);

        let make_bucket = |lang: &str, primitive: DecisionPrimitiveType, temp: f64| DecisionCalibration {
            model_asset_hash: model_asset_hash.clone(),
            tokenizer_sha256: tok_sha.clone(),
            quant_variant: QuantVariant::SelectiveInt8,
            template_version: "tpl-v1".to_string(),
            language: lang.to_string(),
            primitive,
            bucket_spec: canonical_bucket_spec(primitive).to_string(),
            schema_version: DECISION_CALIBRATION_SCHEMA_VERSION,
            calibration_version: 1,
            temperature: temp,
            bias_oos: if primitive == DecisionPrimitiveType::Choice {
                Some(0.1)
            } else {
                None
            },
            reject_threshold: 0.35,
            accept_threshold: 0.85,
        };

        let buckets = vec![
            make_bucket("zh", DecisionPrimitiveType::Choice, 1.1),
            make_bucket("en", DecisionPrimitiveType::Choice, 1.2),
            make_bucket("zh", DecisionPrimitiveType::Noul, 1.3),
            make_bucket("en", DecisionPrimitiveType::Noul, 1.4),
        ];

        let base_cal_bytes = serde_json::to_vec(&buckets[0]).unwrap();
        let cal_sha = hex::encode(Sha256::digest(&base_cal_bytes));
        fs::write(dir.join("calibration.json"), &base_cal_bytes).unwrap();

        let cals_bytes = serde_json::to_vec(&buckets).unwrap();
        let cals_sha = hex::encode(Sha256::digest(&cals_bytes));
        fs::write(dir.join("calibrations.json"), &cals_bytes).unwrap();

        let mut manifest = sample_manifest(&model_sha, &tok_sha, &cal_sha);
        manifest.calibrations_sha256 = Some(cals_sha.clone());

        // 1. 资产校验通过
        let verified_hash = verify_model_assets(&dir, &manifest, "1.0.0").unwrap();
        assert_eq!(verified_hash, model_asset_hash);

        // 2. 加载 4 桶并验证 zh*/en* 与 8 种非中英语种回退 en 桶
        let bundle = load_effective_calibration_bundle(&dir, None, &manifest, &model_asset_hash).unwrap();
        assert_eq!(bundle.buckets.len(), 4);
        assert_eq!(bundle.calibrations_sha256.as_deref(), Some(cals_sha.as_str()));

        let zh_choice = bundle
            .select_bucket("zh-CN", DecisionPrimitiveType::Choice, &manifest, &model_asset_hash)
            .unwrap();
        assert_eq!(zh_choice.language, "zh");
        assert_eq!(zh_choice.bucket_spec, DECISION_BUCKET_SPEC_CHOICE);
        assert!((zh_choice.temperature - 1.1).abs() < 1e-9);

        let zh_tw_noul = bundle
            .select_bucket("zh-TW", DecisionPrimitiveType::Noul, &manifest, &model_asset_hash)
            .unwrap();
        assert_eq!(zh_tw_noul.language, "zh");
        assert_eq!(zh_tw_noul.bucket_spec, DECISION_BUCKET_SPEC_NOUL);
        assert!((zh_tw_noul.temperature - 1.3).abs() < 1e-9);

        let fallback_locales = [
            "en-US", "es-ES", "ar-EG", "pt-PT", "ru-RU", "ja-JP", "de-DE", "fr-FR", "ko-KR",
        ];
        for locale in fallback_locales {
            let c = bundle
                .select_bucket(locale, DecisionPrimitiveType::Choice, &manifest, &model_asset_hash)
                .unwrap();
            assert_eq!(c.language, "en", "locale {locale} should route to en choice bucket");
            assert!((c.temperature - 1.2).abs() < 1e-9);

            let n = bundle
                .select_bucket(locale, DecisionPrimitiveType::Noul, &manifest, &model_asset_hash)
                .unwrap();
            assert_eq!(n.language, "en", "locale {locale} should route to en noul bucket");
            assert!((n.temperature - 1.4).abs() < 1e-9);
        }

        // 3. 若 calibrations.json 含专属桶（例如 ja-JP），则精确命中而非回退 en
        let mut with_ja = bundle.clone();
        with_ja
            .buckets
            .push(make_bucket("ja-JP", DecisionPrimitiveType::Choice, 1.77));
        let ja_hit = with_ja
            .select_bucket("ja-JP", DecisionPrimitiveType::Choice, &manifest, &model_asset_hash)
            .unwrap();
        assert_eq!(ja_hit.language, "ja-JP");
        assert!((ja_hit.temperature - 1.77).abs() < 1e-9);

        // 4. 校验独立 schema 版本（不受 manifest_schema_version 变更影响）
        let mut bumped_manifest = manifest.clone();
        bumped_manifest.manifest_schema_version = 2;
        assert!(load_effective_calibration_bundle(&dir, None, &bumped_manifest, &model_asset_hash).is_ok());

        // 5. 篡改 calibrations.json 或 calibrations_sha256 非小写/失配 -> CalibrationAssetCorrupt（降级 Tier 3）
        let mut upper_manifest = manifest.clone();
        upper_manifest.calibrations_sha256 = Some(cals_sha.to_ascii_uppercase());
        let upper_err = verify_model_assets(&dir, &upper_manifest, "1.0.0").unwrap_err();
        assert_eq!(
            upper_err.degrade_reason(),
            DecisionDegradeReason::CalibrationAssetCorrupt
        );

        fs::write(dir.join("calibrations.json"), b"[]").unwrap();
        let tamper_err = verify_model_assets(&dir, &manifest, "1.0.0").unwrap_err();
        assert_eq!(
            tamper_err.degrade_reason(),
            DecisionDegradeReason::CalibrationAssetCorrupt
        );
        let fallback = DecisionRuntimeManager::tier3_fallback(
            tamper_err.degrade_reason(),
            tamper_err.sub_reason(),
        );
        assert_eq!(fallback.tier, DecisionRuntimeTier::Tier3DeterministicFallback);
        assert_eq!(
            fallback.degrade_chain[0].reason,
            DecisionDegradeReason::CalibrationAssetCorrupt
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn real_onnx_end_to_end_load_infer_and_unload_when_artifact_present() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let model_dir = manifest_dir
            .join("../../../..")
            .join("scripts/decision-model-training/artifacts/release-v1.0.0/decision-onnx-avx2");
        if !model_dir.join("model.onnx").exists() {
            eprintln!(
                "[skip] 本地未发现真实 ONNX 产物: {}",
                model_dir.display()
            );
            return;
        }

        // 尝试按仓库约定探测本地 onnxruntime 动态库（若已初始化则直接复用）
        let ort_candidates = [
            manifest_dir.join("../../target/debug/onnxruntime.dll"),
            manifest_dir.join("../../../desktop/resources/onnxruntime/win32-x64/onnxruntime.dll"),
            manifest_dir.join("../../../desktop/build/extraResources/onnxruntime/win32-x64/onnxruntime.dll"),
        ];
        if let Some(dll) = ort_candidates.into_iter().find(|p| p.exists()) {
            let _ = ort::init_from(dll.to_string_lossy().as_ref()).commit();
        }

        let t0 = std::time::Instant::now();
        let backend = match OrtDecisionBackend::load_from_dir(&model_dir, None) {
            Ok(b) => b,
            Err(err) => {
                eprintln!("[skip/warn] 真实 ONNX 加载失败（可能缺少本地 onnxruntime 动态库）: {err}");
                return;
            }
        };
        let load_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t_infer = std::time::Instant::now();
        let (choice_logits, state_trunc) = backend
            .run_siamese_logits(
                "2026年第一季度增值税专用发票_深圳科技.pdf",
                &[
                    "财务票据与发票".to_string(),
                    "旅游风景照片".to_string(),
                    DECISION_ESCAPE_OPTION_KEY.to_string(),
                ],
            )
            .unwrap();
        let raw_infer_ms = t_infer.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(choice_logits.len(), 3);
        assert!(!state_trunc);

        let mgr = DecisionRuntimeManager::new(DecisionRuntimeConfig::default());
        mgr.install_backend(Box::new(backend));

        let t_eval = std::time::Instant::now();
        let batch = mgr
            .evaluate(
                DecisionEvaluateRequest {
                    state: serde_json::json!({
                        "fileName": "2026年第一季度增值税专用发票_深圳科技.pdf",
                        "summary": "电子普通发票，金额 1280.00 元，开票日期 2026-03-15"
                    }),
                    questions: vec![
                        DecisionQuestion {
                            id: "q_choice".to_string(),
                            kind: DecisionPrimitiveType::Choice,
                            instructions: "判断该文件最匹配的文档类别".to_string(),
                            options: Some(vec![
                                DecisionOptionSpec {
                                    key: "invoice".to_string(),
                                    description: "财务发票与报销单据".to_string(),
                                },
                                DecisionOptionSpec {
                                    key: "photo".to_string(),
                                    description: "生活摄影与风景照片".to_string(),
                                },
                                DecisionOptionSpec {
                                    key: DECISION_ESCAPE_OPTION_KEY.to_string(),
                                    description: "以上均不符合".to_string(),
                                },
                            ]),
                            candidate_truncated: Some(false),
                            rubric: None,
                            target_text: None,
                            option_prior_logits: None,
                        },
                        DecisionQuestion {
                            id: "q_noul".to_string(),
                            kind: DecisionPrimitiveType::Noul,
                            instructions: "该文件属于财务税务票据".to_string(),
                            options: None,
                            candidate_truncated: None,
                            rubric: None,
                            target_text: None,
                            option_prior_logits: None,
                        },
                    ],
                    batch_items: vec![],
                    language: "zh-CN".to_string(),
                    cancelled: false,
            priority: DecisionPriority::Background,
                },
                Arc::new(AtomicBool::new(false)),
            )
            .await;
        let eval_ms = t_eval.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(batch.tier, DecisionRuntimeTier::Tier2CpuOnnx);
        assert!(batch.answers.contains_key("q_choice"));
        assert!(batch.answers.contains_key("q_noul"));

        eprintln!(
            "[real-onnx-e2e] load={load_ms:.1}ms raw_infer={raw_infer_ms:.1}ms eval={eval_ms:.1}ms raw_logits={choice_logits:?} q_choice={:?} q_noul={:?}",
            batch.answers.get("q_choice").and_then(|a| a.choice_key.as_deref()),
            batch.answers.get("q_noul").and_then(|a| a.noul_probability)
        );

        let unload = mgr.unload(Some(Duration::from_secs(2))).await;
        assert!(unload.unloaded);
        assert!(unload.had_session);
        assert!(unload.drained_cleanly);
        assert!(!mgr.is_loaded());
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
                    batch_items: vec![],
                    language: "zh".to_string(),
                    cancelled: false,
            priority: DecisionPriority::Background,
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

    fn make_test_calibration_bundle(
        manifest: &DecisionManifest,
        model_asset_hash: &str,
        temperature: f64,
    ) -> DecisionCalibrationBundle {
        let make_cal = |primitive: DecisionPrimitiveType| DecisionCalibration {
            model_asset_hash: model_asset_hash.to_string(),
            tokenizer_sha256: manifest.tokenizer_sha256.clone(),
            quant_variant: manifest.quant_variant,
            template_version: manifest.template_version.clone(),
            language: "zh".to_string(),
            primitive,
            bucket_spec: canonical_bucket_spec(primitive).to_string(),
            schema_version: DECISION_CALIBRATION_SCHEMA_VERSION,
            calibration_version: 1,
            temperature,
            bias_oos: Some(-0.2),
            accept_threshold: 0.7858,
            reject_threshold: 0.45,
        };
        DecisionCalibrationBundle {
            buckets: vec![
                make_cal(DecisionPrimitiveType::Choice),
                make_cal(DecisionPrimitiveType::Noul),
            ],
            calibration_sha256: manifest.calibration_sha256.clone(),
            calibrations_sha256: Some("test-cal-sha".to_string()),
        }
    }

    /// 回归用例 1：12 个异构文件 batchItems 零左塔混叠 + 1 query 对 10 Noul.targetText 仅 1 次 [1+10] 前向
    #[test]
    fn t0a_case1_batch_items_zero_aliasing_and_single_forward_noul_batch() {
        let manifest = sample_manifest("msha", "tsha", "csha");
        let bundle = make_test_calibration_bundle(&manifest, "mhash", 1.0);
        let cancel = AtomicBool::new(false);

        // 确定性双塔打分桩：仅依赖 (state_text, cand_text) 字节哈希，若左塔混叠则分数必然漂移
        let deterministic_score = |state: &str, cands: &[String]| -> Result<(Vec<[f32; 2]>, bool), DecisionError> {
            let mut out = Vec::with_capacity(cands.len());
            for cand in cands {
                let mut h = Sha256::new();
                h.update(state.as_bytes());
                h.update(b"|");
                h.update(cand.as_bytes());
                let digest = h.finalize();
                let f0 = (digest[0] as f32) / 64.0 - 2.0;
                let f1 = (digest[1] as f32) / 64.0 - 2.0;
                out.push([f0, f1]);
            }
            Ok((out, false))
        };

        // 1) 12 个异构文件 batchItems vs 12 次单文件推理误差 < 1e-5
        let mut batch_items = Vec::new();
        let mut single_probs: HashMap<String, HashMap<String, f64>> = HashMap::new();
        for idx in 0..12 {
            let item_id = format!("file:{idx}");
            let qid = encode_batch_question_id(&item_id, "q_cat");
            let state_text = format!("ext=pdf title=doc_{idx} summary=unique_payload_{idx}");
            let q = DecisionQuestion {
                id: qid.clone(),
                kind: DecisionPrimitiveType::Choice,
                instructions: "IGNORED_INSTRUCTIONS".to_string(),
                options: Some(vec![
                    DecisionOptionSpec {
                        key: "finance".to_string(),
                        description: "财务发票与税务".to_string(),
                    },
                    DecisionOptionSpec {
                        key: "design".to_string(),
                        description: "平面设计源文件".to_string(),
                    },
                    DecisionOptionSpec {
                        key: DECISION_ESCAPE_OPTION_KEY.to_string(),
                        description: "用户自定义逃生描述".to_string(),
                    },
                ]),
                candidate_truncated: Some(false),
                rubric: None,
                target_text: None,
                option_prior_logits: None,
            };

            // 单文件推理
            let single_req = DecisionEvaluateRequest {
                state: serde_json::Value::Null,
                questions: vec![],
                batch_items: vec![DecisionBatchEvalItem {
                    item_id: item_id.clone(),
                    state_text: state_text.clone(),
                    questions: vec![q.clone()],
                }],
                language: "zh".to_string(),
                cancelled: false,
            priority: DecisionPriority::Background,
            };
            let single_res = evaluate_batch_items_with_scorer(
                &single_req,
                &manifest,
                &bundle,
                "mhash",
                &cancel,
                |s, c| {
                    // 验证 Choice 右塔 100% 同构：绝不含 instructions/key，逃生项固定 ESCAPE_CANONICAL_TEXT
                    assert_eq!(c[0], "财务发票与税务");
                    assert_eq!(c[1], "平面设计源文件");
                    assert_eq!(c[2], ESCAPE_CANONICAL_TEXT);
                    deterministic_score(s, c)
                },
                |t| Ok(t.split_whitespace().count()),
            )
            .unwrap();
            single_probs.insert(qid, single_res.answers[&q.id].probabilities.clone());

            batch_items.push(DecisionBatchEvalItem {
                item_id,
                state_text,
                questions: vec![q],
            });
        }

        let batch_req = DecisionEvaluateRequest {
            state: serde_json::Value::Null,
            questions: vec![],
            batch_items,
            language: "zh".to_string(),
            cancelled: false,
            priority: DecisionPriority::Background,
        };
        let batch_res = evaluate_batch_items_with_scorer(
            &batch_req,
            &manifest,
            &bundle,
            "mhash",
            &cancel,
            deterministic_score,
            |t| Ok(t.split_whitespace().count()),
        )
        .unwrap();

        assert_eq!(batch_res.answers.len(), 12);
        for (qid, expected_map) in &single_probs {
            let actual_map = &batch_res.answers[qid].probabilities;
            for (k, &v_exp) in expected_map {
                let v_act = actual_map[k];
                assert!(
                    (v_act - v_exp).abs() < 1e-5,
                    "batch item {qid} option {k} drifted: {v_act} vs {v_exp}"
                );
            }
        }

        // 2) 1 个 query 对 10 个 Noul.targetText 仅触发 1 次 [1+10] 前向
        let mut noul_qs = Vec::new();
        for idx in 0..10 {
            noul_qs.push(DecisionQuestion {
                id: format!("noul_{idx}"),
                kind: DecisionPrimitiveType::Noul,
                instructions: "placeholder".to_string(),
                options: None,
                candidate_truncated: None,
                rubric: None,
                target_text: Some(format!("candidate_doc_{idx} financial report")),
                option_prior_logits: None,
            });
        }
        let noul_req = DecisionEvaluateRequest {
            state: serde_json::Value::Null,
            questions: vec![],
            batch_items: vec![DecisionBatchEvalItem {
                item_id: "search_q".to_string(),
                state_text: "2026 Q1 tax invoice".to_string(),
                questions: noul_qs,
            }],
            language: "zh".to_string(),
            cancelled: false,
            priority: DecisionPriority::Background,
        };
        let mut forward_calls = 0usize;
        let mut last_cand_count = 0usize;
        let noul_res = evaluate_batch_items_with_scorer(
            &noul_req,
            &manifest,
            &bundle,
            "mhash",
            &cancel,
            |s, c| {
                forward_calls += 1;
                last_cand_count = c.len();
                deterministic_score(s, c)
            },
            |t| Ok(t.split_whitespace().count()),
        )
        .unwrap();

        assert_eq!(forward_calls, 1, "同锚点 10 道 Noul 必须合并为 1 次前向");
        assert_eq!(last_cand_count, 10);
        assert_eq!(noul_res.answers.len(), 10);
    }

    /// 回归用例 2（Rust 侧）：2 道超限异常题（15 选项 Choice + 上下文超限 Noul）+ 4 道合法题零连坐隔离
    #[test]
    fn t0a_case2_per_question_context_limit_isolation_zero_collateral() {
        let manifest = sample_manifest("msha", "tsha", "csha"); // max_options=12, max_ctx_tokens=64
        let bundle = make_test_calibration_bundle(&manifest, "mhash", 1.0);
        let cancel = AtomicBool::new(false);

        let too_many_options: Vec<DecisionOptionSpec> = (0..15)
            .map(|i| DecisionOptionSpec {
                key: format!("opt_{i}"),
                description: format!("候选目录 {i}"),
            })
            .collect();

        let q_bad_choice = DecisionQuestion {
            id: "bad_choice_15".to_string(),
            kind: DecisionPrimitiveType::Choice,
            instructions: String::new(),
            options: Some(too_many_options),
            candidate_truncated: Some(false),
            rubric: None,
            target_text: None,
            option_prior_logits: None,
        };
        let q_bad_noul = DecisionQuestion {
            id: "bad_noul_ctx".to_string(),
            kind: DecisionPrimitiveType::Noul,
            instructions: String::new(),
            options: None,
            candidate_truncated: None,
            rubric: None,
            // 80 tokens > max_ctx_tokens (64)
            target_text: Some(vec!["tok"; 80].join(" ")),
            option_prior_logits: None,
        };

        let mut valid_qs = Vec::new();
        for i in 0..4 {
            valid_qs.push(DecisionQuestion {
                id: format!("valid_noul_{i}"),
                kind: DecisionPrimitiveType::Noul,
                instructions: String::new(),
                options: None,
                candidate_truncated: None,
                rubric: None,
                target_text: Some(format!("short valid target {i}")),
                option_prior_logits: None,
            });
        }

        let mut all_qs = vec![q_bad_choice, q_bad_noul];
        all_qs.extend(valid_qs);

        let req = DecisionEvaluateRequest {
            state: serde_json::Value::Null,
            questions: vec![],
            batch_items: vec![DecisionBatchEvalItem {
                item_id: "item1".to_string(),
                state_text: "valid state card".to_string(),
                questions: all_qs,
            }],
            language: "zh".to_string(),
            cancelled: false,
            priority: DecisionPriority::Background,
        };

        let res = evaluate_batch_items_with_scorer(
            &req,
            &manifest,
            &bundle,
            "mhash",
            &cancel,
            |_s, c| Ok((vec![[-1.0, 2.0]; c.len()], false)),
            |t| Ok(t.split_whitespace().count()),
        )
        .unwrap();

        assert_eq!(res.tier, DecisionRuntimeTier::Tier2CpuOnnx);
        assert_eq!(res.answers.len(), 6);

        for bad_id in ["bad_choice_15", "bad_noul_ctx"] {
            let ans = &res.answers[bad_id];
            assert_eq!(ans.route, DecisionRouteAction::Review);
            assert!(ans.probabilities.is_empty());
            assert_eq!(ans.confidence, 0.0);
            assert_eq!(
                ans.degraded_reason,
                Some(DecisionDegradeReason::ContextLimitExceeded)
            );
        }

        for i in 0..4 {
            let ans = &res.answers[&format!("valid_noul_{i}")];
            assert!(ans.degraded_reason.is_none());
            assert!(ans.noul_probability.unwrap() > 0.9);
            assert_eq!(ans.route, DecisionRouteAction::Auto);
        }
    }

    /// 回归用例 16（跨温度 T 等价）+ 非法 prior 过滤 + 双路基准输出零额外前向
    #[test]
    fn t0a_case16_cross_temperature_prior_equivalence_and_dual_baseline() {
        let keys = vec![
            "a".to_string(),
            "b".to_string(),
            DECISION_ESCAPE_OPTION_KEY.to_string(),
        ];
        let mut priors = HashMap::new();
        priors.insert("a".to_string(), 0.6);
        priors.insert("b".to_string(), -0.2500000000001);
        priors.insert(DECISION_ESCAPE_OPTION_KEY.to_string(), 0.9); // 逃生键必须被过滤
        priors.insert("unknown_key".to_string(), 0.8); // 未知键必须被白名单过滤
        priors.insert("nan_key".to_string(), f64::NAN);

        // 定点量化等价性检查
        assert_eq!(
            quantize_prior_logit_units(-0.0, 1.0),
            quantize_prior_logit_units(0.0, 1.0)
        );
        assert_eq!(
            quantize_prior_logit_units(0.2500000000001, 1.0),
            quantize_prior_logit_units(0.25, 1.0)
        );

        let expected_delta =
            quantize_prior_logit(0.6, 1.0).unwrap() - quantize_prior_logit(-0.25, 1.0).unwrap();

        for &temp in &[0.4, 1.0, 2.5] {
            let base = calibrate_choice_with_priors(
                &[0.5, 1.2, -0.5],
                &keys,
                CalibrationMode::External,
                EscapeStrategy::ExplicitOption,
                temp,
                Some(-0.1),
                0.75,
                0.35,
                Some(false),
                None,
            )
            .unwrap();
            let with_prior = calibrate_choice_with_priors(
                &[0.5, 1.2, -0.5],
                &keys,
                CalibrationMode::External,
                EscapeStrategy::ExplicitOption,
                temp,
                Some(-0.1),
                0.75,
                0.35,
                Some(false),
                Some(&priors),
            )
            .unwrap();

            // 双路基准字段与无先验输出完全一致
            assert_eq!(with_prior.base_selected_id, base.choice_key);
            assert_eq!(with_prior.base_route, base.route);
            assert!((with_prior.base_probability - base.confidence).abs() < 1e-12);

            // post-temperature scaled 空间 log-odds 增量在 T ∈ {0.4, 1.0, 2.5} 下严格等价
            let base_log_odds = (base.probabilities["a"] / base.probabilities["b"]).ln();
            let post_log_odds =
                (with_prior.probabilities["a"] / with_prior.probabilities["b"]).ln();
            assert!(
                ((post_log_odds - base_log_odds) - expected_delta).abs() < 1e-9,
                "T={temp}: log-odds delta mismatch: {} vs {expected_delta}",
                post_log_odds - base_log_odds
            );
        }
    }

    #[test]
    fn t0a_protocol_normalization_conflict_and_empty_rejected_as_schema_invalid() {
        let empty = DecisionEvaluateRequest {
            state: serde_json::Value::Null,
            questions: vec![],
            batch_items: vec![],
            language: "zh".to_string(),
            cancelled: false,
            priority: DecisionPriority::Background,
        };
        assert_eq!(
            empty.normalize_batch_items().unwrap_err().sub_reason(),
            "schema_invalid"
        );

        let q = DecisionQuestion {
            id: "q1".to_string(),
            kind: DecisionPrimitiveType::Noul,
            instructions: "check".to_string(),
            options: None,
            candidate_truncated: None,
            rubric: None,
            target_text: Some("target".to_string()),
            option_prior_logits: None,
        };
        let legacy = DecisionEvaluateRequest {
            state: serde_json::json!("doc summary"),
            questions: vec![q.clone()],
            batch_items: vec![],
            language: "zh".to_string(),
            cancelled: false,
            priority: DecisionPriority::Background,
        };
        let normalized = legacy.normalize_batch_items().unwrap();
        assert_eq!(normalized.len(), 1);
        assert_eq!(normalized[0].state_text, "doc summary");

        let conflict = DecisionEvaluateRequest {
            state: serde_json::json!("doc"),
            questions: vec![q.clone()],
            batch_items: vec![DecisionBatchEvalItem {
                item_id: "i1".to_string(),
                state_text: "s".to_string(),
                questions: vec![q],
            }],
            language: "zh".to_string(),
            cancelled: false,
            priority: DecisionPriority::Background,
        };
        assert_eq!(
            conflict.normalize_batch_items().unwrap_err().sub_reason(),
            "schema_invalid"
        );
    }

    #[tokio::test]
    async fn t0b_interactive_try_acquire_returns_engine_slot_busy_immediately_under_background_load() {
        use std::sync::Barrier;

        struct SlowBackgroundBackend {
            entered: Arc<Barrier>,
            release: Arc<AtomicBool>,
        }
        impl DecisionBackend for SlowBackgroundBackend {
            fn evaluate(
                &self,
                req: &DecisionEvaluateRequest,
                _cancel: &AtomicBool,
            ) -> Result<DecisionBatchResult, DecisionError> {
                if req.priority == DecisionPriority::Background {
                    self.entered.wait();
                    while !self.release.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                Ok(DecisionBatchResult {
                    tier: DecisionRuntimeTier::Tier2CpuOnnx,
                    degrade_chain: vec![],
                    answers: HashMap::new(),
                })
            }
        }

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(AtomicBool::new(false));
        let mgr = Arc::new(DecisionRuntimeManager::new(DecisionRuntimeConfig {
            max_concurrency: 1,
            queue_wait_timeout_ms: 500,
            unload_drain_timeout_ms: 1000,
        }));
        mgr.install_backend(Box::new(SlowBackgroundBackend {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        }));

        // 启动 16 题后台满载请求占据单并发槽位
        let bg_questions: Vec<DecisionQuestion> = (0..16)
            .map(|i| DecisionQuestion {
                id: format!("bg_q_{i}"),
                kind: DecisionPrimitiveType::Noul,
                instructions: "bg".to_string(),
                options: None,
                candidate_truncated: None,
                rubric: None,
                target_text: Some(format!("candidate_{i}")),
                option_prior_logits: None,
            })
            .collect();
        let mgr_bg = Arc::clone(&mgr);
        let bg_handle = tokio::spawn(async move {
            mgr_bg
                .evaluate(
                    DecisionEvaluateRequest {
                        state: serde_json::json!("bg file card"),
                        questions: bg_questions,
                        batch_items: vec![],
                        language: "zh".to_string(),
                        cancelled: false,
                        priority: DecisionPriority::Background,
                    },
                    Arc::new(AtomicBool::new(false)),
                )
                .await
        });

        // 等待后台请求真正进入槽位
        tokio::task::spawn_blocking(move || entered.wait())
            .await
            .unwrap();

        // 发起 interactive 快车道请求：必须零 500ms 等待，瞬退 ENGINE_SLOT_BUSY_OR_TIMEOUT
        let t0 = std::time::Instant::now();
        let fast_res = mgr
            .evaluate(
                DecisionEvaluateRequest {
                    state: serde_json::json!("search query"),
                    questions: vec![DecisionQuestion {
                        id: "fast_q_0".to_string(),
                        kind: DecisionPrimitiveType::Noul,
                        instructions: "search".to_string(),
                        options: None,
                        candidate_truncated: None,
                        rubric: None,
                        target_text: Some("doc".to_string()),
                        option_prior_logits: None,
                    }],
                    batch_items: vec![],
                    language: "zh".to_string(),
                    cancelled: false,
                    priority: DecisionPriority::Interactive,
                },
                Arc::new(AtomicBool::new(false)),
            )
            .await;
        let elapsed_ms = t0.elapsed().as_millis();

        assert_eq!(fast_res.tier, DecisionRuntimeTier::Tier3DeterministicFallback);
        assert_eq!(
            fast_res.degrade_chain.first().map(|s| s.reason),
            Some(DecisionDegradeReason::EngineSlotBusyOrTimeout)
        );
        assert_eq!(
            fast_res.degrade_chain.first().and_then(|s| s.sub_reason.as_deref()),
            Some(ENGINE_SLOT_BUSY_OR_TIMEOUT)
        );
        assert!(
            elapsed_ms < 150,
            "interactive try_acquire must return immediately without 500ms wait, got {elapsed_ms}ms"
        );

        // 释放后台任务后，interactive 快车道应立刻恢复正常执行
        release.store(true, Ordering::Release);
        let bg_res = bg_handle.await.unwrap();
        assert_eq!(bg_res.tier, DecisionRuntimeTier::Tier2CpuOnnx);

        let fast_ok = mgr
            .evaluate(
                DecisionEvaluateRequest {
                    state: serde_json::json!("search query"),
                    questions: vec![DecisionQuestion {
                        id: "fast_q_1".to_string(),
                        kind: DecisionPrimitiveType::Noul,
                        instructions: "search".to_string(),
                        options: None,
                        candidate_truncated: None,
                        rubric: None,
                        target_text: Some("doc".to_string()),
                        option_prior_logits: None,
                    }],
                    batch_items: vec![],
                    language: "zh".to_string(),
                    cancelled: false,
                    priority: DecisionPriority::Interactive,
                },
                Arc::new(AtomicBool::new(false)),
            )
            .await;
        assert_eq!(fast_ok.tier, DecisionRuntimeTier::Tier2CpuOnnx);
    }

    #[tokio::test]
    async fn t0b_background_multi_item_yields_slot_to_interactive_between_runs() {
        use std::sync::Mutex as StdMutex;

        struct RecordingBackend {
            log: Arc<StdMutex<Vec<String>>>,
        }
        impl DecisionBackend for RecordingBackend {
            fn evaluate(
                &self,
                req: &DecisionEvaluateRequest,
                _cancel: &AtomicBool,
            ) -> Result<DecisionBatchResult, DecisionError> {
                let items = req.normalize_batch_items()?;
                let mut answers = HashMap::new();
                for item in &items {
                    self.log
                        .lock()
                        .unwrap()
                        .push(format!("{:?}:{}", req.priority, item.item_id));
                    if req.priority == DecisionPriority::Background {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    for q in &item.questions {
                        answers.insert(
                            q.id.clone(),
                            DecisionAnswer {
                                question_id: q.id.clone(),
                                kind: DecisionPrimitiveType::Noul,
                                choice_key: None,
                                noul_probability: Some(0.8),
                                noul_logit_margin: Some(1.2),
                                expected_score: None,
                                probabilities: HashMap::from([
                                    ("true".to_string(), 0.8),
                                    ("false".to_string(), 0.2),
                                ]),
                                confidence: 0.8,
                                route: DecisionRouteAction::Auto,
                                candidate_truncated: None,
                                state_truncated: Some(false),
                                degraded_reason: None,
                                base_selected_id: None,
                                base_route: None,
                                base_probability: None,
                                base_probabilities: None,
                            },
                        );
                    }
                }
                Ok(DecisionBatchResult {
                    tier: DecisionRuntimeTier::Tier2CpuOnnx,
                    degrade_chain: vec![],
                    answers,
                })
            }
        }

        let log = Arc::new(StdMutex::new(Vec::new()));
        let mgr = Arc::new(DecisionRuntimeManager::new(DecisionRuntimeConfig {
            max_concurrency: 1,
            queue_wait_timeout_ms: 500,
            unload_drain_timeout_ms: 1000,
        }));
        mgr.install_backend(Box::new(RecordingBackend {
            log: Arc::clone(&log),
        }));

        let batch_items: Vec<DecisionBatchEvalItem> = (0..4)
            .map(|i| DecisionBatchEvalItem {
                item_id: format!("bg_{i}"),
                state_text: format!("file_{i}"),
                questions: vec![DecisionQuestion {
                    id: format!("bg_{i}:q0"),
                    kind: DecisionPrimitiveType::Noul,
                    instructions: "bg".to_string(),
                    options: None,
                    candidate_truncated: None,
                    rubric: None,
                    target_text: Some("target".to_string()),
                    option_prior_logits: None,
                }],
            })
            .collect();

        let mgr_bg = Arc::clone(&mgr);
        let bg_task = tokio::spawn(async move {
            mgr_bg
                .evaluate(
                    DecisionEvaluateRequest {
                        state: serde_json::Value::Null,
                        questions: vec![],
                        batch_items,
                        language: "zh".to_string(),
                        cancelled: false,
                        priority: DecisionPriority::Background,
                    },
                    Arc::new(AtomicBool::new(false)),
                )
                .await
        });

        // 后台 4 个 item 逐 item 释放槽位，合并后仍返回完整 4 个答案
        let bg_res = bg_task.await.unwrap();
        assert_eq!(bg_res.tier, DecisionRuntimeTier::Tier2CpuOnnx);
        assert_eq!(bg_res.answers.len(), 4);
        assert_eq!(log.lock().unwrap().len(), 4);
    }

    #[test]
    fn ce_fallback_without_pro_scorer_is_none_and_reports_requires_omni_pro() {
        assert!(pro_decision_scorer().is_none());
        assert_eq!(
            PRO_V2_REQUIRED_ERROR,
            "v2.0 CrossEncoder/ListwiseSchema requires omni-pro"
        );
        assert_eq!(
            ScorerArchitecture::parse_manifest_value(None).unwrap(),
            ScorerArchitecture::Siamese
        );
        assert_eq!(
            ScorerArchitecture::parse_manifest_value(Some("cross_encoder")).unwrap(),
            ScorerArchitecture::CrossEncoder
        );
        assert_eq!(
            ScorerArchitecture::parse_manifest_value(Some("listwise_schema")).unwrap(),
            ScorerArchitecture::ListwiseSchema
        );
        assert!(ScorerArchitecture::parse_manifest_value(Some("unknown_arch")).is_err());
    }

    #[test]
    fn calibrations_json_accepts_embedded_group_crc_object_and_legacy_array() {
        let model_sha = "a".repeat(64);
        let tok_sha = "b".repeat(64);
        let cal_sha = "c".repeat(64);
        let manifest = sample_manifest(&model_sha, &tok_sha, &cal_sha);
        let bucket = DecisionCalibration {
            model_asset_hash: model_sha.clone(),
            tokenizer_sha256: tok_sha.clone(),
            quant_variant: QuantVariant::SelectiveInt8,
            template_version: "tpl-v1".to_string(),
            language: "zh".to_string(),
            primitive: DecisionPrimitiveType::Choice,
            bucket_spec: DECISION_BUCKET_SPEC_CHOICE.to_string(),
            schema_version: DECISION_CALIBRATION_SCHEMA_VERSION,
            calibration_version: 1,
            temperature: 1.25,
            bias_oos: Some(0.1),
            reject_threshold: 0.35,
            accept_threshold: 0.85,
        };

        // 1) 历史纯数组格式兼容
        let array_bytes = serde_json::to_vec(&vec![bucket.clone()]).unwrap();
        let (parsed_arr, sha_arr) =
            parse_and_verify_calibrations_array(&array_bytes, &manifest, &model_sha).unwrap();
        assert_eq!(parsed_arr.len(), 1);
        assert_eq!(sha_arr.len(), 64);
        assert_eq!(sha_arr, sha_arr.to_ascii_lowercase());

        // 2) T05 方案 A：内嵌 4 张 Group CRC 分位表对象格式解析不拒
        let obj_bytes = serde_json::to_vec(&serde_json::json!({
            "buckets": [bucket],
            "group_crc": {
                "k2": { "n": 40, "q_hat": 0.12 },
                "k3_5": { "n": 55, "q_hat": 0.15 },
                "k6_8": { "n": 48, "q_hat": 0.18 },
                "k9_12": { "n": 32, "q_hat": 0.21 }
            }
        }))
        .unwrap();
        let (parsed_obj, sha_obj) =
            parse_and_verify_calibrations_array(&obj_bytes, &manifest, &model_sha).unwrap();
        assert_eq!(parsed_obj.len(), 1);
        assert_eq!(parsed_obj[0].temperature, 1.25);
        assert_eq!(sha_obj.len(), 64);
        assert_eq!(sha_obj, sha_obj.to_ascii_lowercase());
        assert_ne!(sha_arr, sha_obj);
    }

    #[test]
    fn verify_manifest_integrity_fail_closed_on_onnx_mismatch_and_tampered_gate() {
        let dir = make_temp_dir("decision_manifest_integrity");
        let actual_model_sha = "1".repeat(64);
        let tok_sha = "2".repeat(64);
        let cal_sha = "3".repeat(64);

        let mut manifest = sample_manifest(&actual_model_sha, &tok_sha, &cal_sha);
        manifest.onnx_sha256 = Some(actual_model_sha.clone());
        manifest.calibrations_sha256 = Some(cal_sha.clone());
        manifest.max_seq_len = Some(512);
        manifest.review_adoption_gate_passed = true;
        let sig = hex::encode(Sha256::digest(manifest.canonical_manifest_payload().as_bytes()));
        manifest.signature = Some(sig.clone());

        // 正常：签名与 onnx_sha256 均匹配
        let (gate_ok, integrity_ok) =
            verify_manifest_integrity_for_load(&dir, &manifest, &actual_model_sha);
        assert!(integrity_ok);
        assert!(gate_ok);

        // 篡改 onnx_sha256：fail-closed
        let mut bad_onnx = manifest.clone();
        bad_onnx.onnx_sha256 = Some("9".repeat(64));
        let (gate_bad_onnx, int_bad_onnx) =
            verify_manifest_integrity_for_load(&dir, &bad_onnx, &actual_model_sha);
        assert!(!int_bad_onnx);
        assert!(!gate_bad_onnx);

        // 篡改 review_adoption_gate_passed（保留旧签名）：fail-closed
        let mut base_false = manifest.clone();
        base_false.review_adoption_gate_passed = false;
        let false_sig = hex::encode(Sha256::digest(
            base_false.canonical_manifest_payload().as_bytes(),
        ));
        let mut tampered_gate = base_false;
        tampered_gate.signature = Some(false_sig);
        tampered_gate.review_adoption_gate_passed = true;
        let (gate_tampered, int_tampered) =
            verify_manifest_integrity_for_load(&dir, &tampered_gate, &actual_model_sha);
        assert!(!int_tampered);
        assert!(!gate_tampered);

        // manifest.sig 文件校验同样 fail-closed
        let mut file_sig_manifest = manifest.clone();
        file_sig_manifest.signature = None;
        fs::write(dir.join("manifest.sig"), "deadbeef").unwrap();
        let (gate_file_sig, int_file_sig) =
            verify_manifest_integrity_for_load(&dir, &file_sig_manifest, &actual_model_sha);
        assert!(!int_file_sig);
        assert!(!gate_file_sig);

        // 缺少内联 signature 与 manifest.sig 且开启 review_adoption_gate_passed 或 supports_shared_option_embs：fail-closed
        let _ = fs::remove_file(dir.join("manifest.sig"));
        let mut unsigned_gate = manifest.clone();
        unsigned_gate.signature = None;
        unsigned_gate.review_adoption_gate_passed = true;
        unsigned_gate.supports_shared_option_embs = false;
        let (gate_unsigned_1, int_unsigned_1) =
            verify_manifest_integrity_for_load(&dir, &unsigned_gate, &actual_model_sha);
        assert!(!int_unsigned_1);
        assert!(!gate_unsigned_1);

        let mut unsigned_shared = manifest.clone();
        unsigned_shared.signature = None;
        unsigned_shared.review_adoption_gate_passed = false;
        unsigned_shared.supports_shared_option_embs = true;
        let (gate_unsigned_2, int_unsigned_2) =
            verify_manifest_integrity_for_load(&dir, &unsigned_shared, &actual_model_sha);
        assert!(!int_unsigned_2);
        assert!(!gate_unsigned_2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn canonical_manifest_payload_changes_when_security_fields_change() {
        let m = sample_manifest(&"a".repeat(64), &"b".repeat(64), &"c".repeat(64));
        let base = m.canonical_manifest_payload();

        let mut m1 = m.clone();
        m1.review_adoption_gate_passed = true;
        assert_ne!(base, m1.canonical_manifest_payload());

        let mut m2 = m.clone();
        m2.onnx_sha256 = Some("d".repeat(64));
        assert_ne!(base, m2.canonical_manifest_payload());

        let mut m3 = m.clone();
        m3.calibrations_sha256 = Some("e".repeat(64));
        assert_ne!(base, m3.canonical_manifest_payload());

        let mut m4 = m.clone();
        m4.template_version = "tpl-v2".to_string();
        assert_ne!(base, m4.canonical_manifest_payload());

        let mut m5 = m.clone();
        m5.max_seq_len = Some(1024);
        assert_ne!(base, m5.canonical_manifest_payload());
    }

    #[test]
    fn ffdm_frame_roundtrip_and_strict_bounds_validation() {
        let onnx = b"FAKE_ONNX_PAYLOAD_123456";
        let tok = br#"{"version":"1.0","model":{}}"#;
        let frame = encode_ffdm_frame(onnx, tok).expect("encode_ffdm_frame should succeed");
        let (parsed_onnx, parsed_tok) = parse_ffdm_frame(&frame).expect("parse_ffdm_frame ok");
        assert_eq!(parsed_onnx, onnx);
        assert_eq!(parsed_tok, tok);

        // 坏 magic
        let mut bad_magic = frame.clone();
        bad_magic[0] = b'X';
        assert_eq!(
            parse_ffdm_frame(&bad_magic).unwrap_err(),
            DecisionError::FfpcDecryptFailed(FfpcDecryptFailureReason::FfdmFrameCorrupt)
        );

        // 坏 version
        let mut bad_ver = frame.clone();
        bad_ver[4] = 9;
        assert_eq!(
            parse_ffdm_frame(&bad_ver).unwrap_err(),
            DecisionError::FfpcDecryptFailed(FfpcDecryptFailureReason::FfdmFrameCorrupt)
        );

        // 尾部多余字节
        let mut trailing = frame.clone();
        trailing.push(0x00);
        assert_eq!(
            parse_ffdm_frame(&trailing).unwrap_err(),
            DecisionError::FfpcDecryptFailed(FfpcDecryptFailureReason::FfdmFrameCorrupt)
        );

        // 零长 payload 拒收
        assert_eq!(
            encode_ffdm_frame(&[], tok).unwrap_err(),
            DecisionError::FfpcDecryptFailed(FfpcDecryptFailureReason::FfdmFrameCorrupt)
        );
        assert_eq!(
            encode_ffdm_frame(onnx, &[]).unwrap_err(),
            DecisionError::FfpcDecryptFailed(FfpcDecryptFailureReason::FfdmFrameCorrupt)
        );
    }

    #[test]
    fn canonical_manifest_payload_preserves_ce_plain_bytes_and_extends_ffpc_v2() {
        let base_ce = sample_manifest(&"a".repeat(64), &"b".repeat(64), &"c".repeat(64));
        let ce_payload = base_ce.canonical_manifest_payload();
        assert!(!ce_payload.contains("asset_format"));
        assert!(!ce_payload.contains("ffpc_file"));
        assert!(!ce_payload.contains("ffpc_sha256"));

        let mut plain_explicit = base_ce.clone();
        plain_explicit.asset_format = Some("plain_onnx".to_string());
        assert_eq!(ce_payload, plain_explicit.canonical_manifest_payload());

        let mut ffpc = base_ce.clone();
        ffpc.asset_format = Some("ffpc_v2".to_string());
        ffpc.ffpc_file = Some("decision-model.ffpc".to_string());
        ffpc.ffpc_sha256 = Some("d".repeat(64));
        ffpc.resource_id_hash = Some("e".repeat(32));
        ffpc.key_epoch = Some(1);
        let ffpc_payload = ffpc.canonical_manifest_payload();
        assert_ne!(ce_payload, ffpc_payload);
        assert!(ffpc_payload.contains("\"asset_format\":\"ffpc_v2\""));
        assert!(ffpc_payload.contains("\"ffpc_file\":\"decision-model.ffpc\""));
        assert!(ffpc_payload.contains("\"key_epoch\":1"));
    }

    #[tokio::test]
    async fn decision_runtime_manager_six_state_machine_invariants() {
        struct DummyBackend {
            dropped: Arc<AtomicBool>,
        }
        impl Drop for DummyBackend {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::Release);
            }
        }
        impl DecisionBackend for DummyBackend {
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

        let sample_req = || DecisionEvaluateRequest {
            state: serde_json::json!({"file": "a.pdf"}),
            questions: vec![DecisionQuestion {
                id: "q1".to_string(),
                kind: DecisionPrimitiveType::Noul,
                instructions: "test".to_string(),
                options: None,
                target_text: Some("target".to_string()),
                candidate_truncated: None,
                rubric: None,
                option_prior_logits: None,
            }],
            batch_items: vec![],
            language: "zh".to_string(),
            cancelled: false,
            priority: DecisionPriority::Interactive,
        };

        // 1. NotMounted -> HTTP 200 tier3_fallback
        let mgr = Arc::new(DecisionRuntimeManager::new(DecisionRuntimeConfig::default()));
        assert_eq!(mgr.load_state(), DecisionLoadState::NotMounted);
        assert_eq!(mgr.load_state_wire(), "not_mounted");
        let res = mgr
            .evaluate_with_status(sample_req(), Arc::new(AtomicBool::new(false)))
            .await;
        assert!(matches!(res, DecisionEvaluateOutcome::Ok(ref b) if b.tier == DecisionRuntimeTier::Tier3DeterministicFallback));

        // 2. Loading -> HTTP 503 (Loading)
        let gen1 = mgr.begin_background_load();
        assert_eq!(mgr.load_state_wire(), "loading");
        let res_loading = mgr
            .evaluate_with_status(sample_req(), Arc::new(AtomicBool::new(false)))
            .await;
        assert!(matches!(res_loading, DecisionEvaluateOutcome::Loading));

        // 3. Concurrent unload preempts Loading -> stale backend dropped, state stays Unloaded
        let unload_resp = mgr.unload(Some(Duration::from_millis(200))).await;
        assert!(unload_resp.unloaded);
        assert_eq!(mgr.load_state(), DecisionLoadState::Unloaded);
        let stale_dropped = Arc::new(AtomicBool::new(false));
        let st = mgr.finish_background_load(
            gen1,
            Ok(Box::new(DummyBackend {
                dropped: Arc::clone(&stale_dropped),
            })),
            1,
        );
        assert_eq!(st, DecisionLoadState::Unloaded);
        assert!(stale_dropped.load(Ordering::Acquire), "stale backend must be dropped");
        assert!(!mgr.is_loaded());

        // 4. Unloaded evaluate returns HTTP 200 tier3_fallback and NEVER triggers implicit reload
        let res_unloaded = mgr
            .evaluate_with_status(sample_req(), Arc::new(AtomicBool::new(false)))
            .await;
        assert!(matches!(res_unloaded, DecisionEvaluateOutcome::Ok(ref b) if b.tier == DecisionRuntimeTier::Tier3DeterministicFallback));
        assert_eq!(mgr.load_state(), DecisionLoadState::Unloaded);

        // 5. Panic inside background load converges to Failed (never stuck in Loading)
        let gen_panic = mgr.begin_background_load();
        let terminal_seen = Arc::new(Mutex::new(None::<&'static str>));
        let terminal_seen_cb = Arc::clone(&terminal_seen);
        let handle = mgr.spawn_background_load_with_loader(
            gen_panic,
            Duration::from_millis(5),
            3,
            || panic!("simulated loader panic"),
            move |wire| {
                *terminal_seen_cb.lock().unwrap() = Some(wire);
            },
        );
        handle.await.unwrap();
        assert_eq!(mgr.load_state_wire(), "failed");
        assert_eq!(*terminal_seen.lock().unwrap(), Some("failed"));
        let res_failed = mgr
            .evaluate_with_status(sample_req(), Arc::new(AtomicBool::new(false)))
            .await;
        assert!(matches!(res_failed, DecisionEvaluateOutcome::Failed));

        // 6. Transient IO retries 3x then converges to Failed
        let attempts_counter = Arc::new(AtomicUsize::new(0));
        let attempts_clone = Arc::clone(&attempts_counter);
        let gen_retry = mgr.begin_background_load();
        let handle_retry = mgr.spawn_background_load_with_loader(
            gen_retry,
            Duration::from_millis(5),
            3,
            move || {
                attempts_clone.fetch_add(1, Ordering::AcqRel);
                Err(DecisionError::AssetIo("simulated sharing violation".to_string()))
            },
            |_wire| {},
        );
        handle_retry.await.unwrap();
        assert_eq!(attempts_counter.load(Ordering::Acquire), 3);
        assert!(matches!(
            mgr.load_state(),
            DecisionLoadState::Failed { attempts: 3, retryable: true, .. }
        ));
    }
}
