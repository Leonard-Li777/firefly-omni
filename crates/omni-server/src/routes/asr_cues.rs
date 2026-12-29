//! routes/asr_cues.rs — 实时视频双语字幕轻量 ASR Cues 端点与全局 ASR 优先级门控
//!
//! 对应规格：`docs/specs/realtime-video-bilingual-subtitles-spec.md` (v1.6.1)
//! 对应工单：`docs/issues/realtime-video-bilingual-subtitles/01-omni-asr-cues-and-priority-gate.md`
//!
//! 核心职责：
//! 1. `AsrPriorityGate`：统一单席优先级调度门控（`P0_REALTIME > P1_USER_IMMEDIATE > MAIN_QUEUE > P2_BACKGROUND`），
//!    彻底替代 `perceive_file_handler` 内的局部静态 `AUDIO_ASR_PIPELINE_SEMAPHORE`，防止后台分析阻塞实时字幕。
//! 2. `POST /api/audio/asr-cues`：轻量 VAD + sherpa-onnx 字幕识别端点（跳过 GTCRN 降噪与 CED-mini 打标），
//!    按 `session_id` 复用解码缓存窗口，按中心点去重返回绝对视频时间戳 `cues`，绝不伪造 `confidence`。
//! 3. `POST /api/audio/asr-cues/cancel`：按 `request_id` 立即取消排队中或执行中的 ASR 任务并释放门控。

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch};

use crate::AppState;

/// `P0_REALTIME` / `P1_USER_IMMEDIATE` 默认排队等待超时（毫秒）
pub const DEFAULT_REALTIME_WAIT_TIMEOUT_MS: u64 = 15_000;
/// `MAIN_QUEUE` / `P2_BACKGROUND` 默认排队等待超时（毫秒）
pub const DEFAULT_BACKGROUND_WAIT_TIMEOUT_MS: u64 = 120_000;
/// `POST /api/audio/asr-cues` 单窗口推理默认执行超时（毫秒）
pub const DEFAULT_ASR_CUES_EXEC_TIMEOUT_MS: u64 = 30_000;
/// `padding_ms` 防御上限（避免恶意或异常超大窗口导致 OOM）
const MAX_PADDING_MS: u64 = 30_000;
/// 单次窗口最大跨度（120 秒）
const MAX_WINDOW_SPAN_MS: u64 = 120_000;

/// 全局 ASR 调度优先级（严格序：`P0Realtime > P1UserImmediate > MainQueue > P2Background`）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AsrPriority {
    P0Realtime,
    P1UserImmediate,
    MainQueue,
    P2Background,
}

impl AsrPriority {
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim() {
            "P0_REALTIME" => Some(Self::P0Realtime),
            "P1_USER_IMMEDIATE" => Some(Self::P1UserImmediate),
            "MAIN_QUEUE" => Some(Self::MainQueue),
            "P2_BACKGROUND" => Some(Self::P2Background),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::P0Realtime => "P0_REALTIME",
            Self::P1UserImmediate => "P1_USER_IMMEDIATE",
            Self::MainQueue => "MAIN_QUEUE",
            Self::P2Background => "P2_BACKGROUND",
        }
    }

    #[inline]
    fn rank(&self) -> u8 {
        match self {
            Self::P0Realtime => 3,
            Self::P1UserImmediate => 2,
            Self::MainQueue => 1,
            Self::P2Background => 0,
        }
    }
}

/// 零外部依赖的协作式取消令牌：同时支持异步 `watch` 唤醒与同步 `AtomicBool` 轮询。
#[derive(Clone)]
pub struct AsrCancelToken {
    tx: Arc<watch::Sender<bool>>,
    flag: Arc<AtomicBool>,
}

impl AsrCancelToken {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self {
            tx: Arc::new(tx),
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn cancel(&self) {
        self.flag.store(true, AtomicOrdering::Release);
        let _ = self.tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(AtomicOrdering::Acquire)
    }

    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
    }

    pub async fn cancelled_async(&self) {
        if self.is_cancelled() {
            return;
        }
        let mut rx = self.tx.subscribe();
        let _ = rx.wait_for(|&v| v).await;
    }
}

impl Default for AsrCancelToken {
    fn default() -> Self {
        Self::new()
    }
}

/// 门控获取失败原因
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AsrGateAcquireError {
    Cancelled,
    Timeout,
}

struct WaiterEntry {
    priority: AsrPriority,
    seq: u64,
    tx: oneshot::Sender<AsrGatePermit>,
}

impl PartialEq for WaiterEntry {
    fn eq(&self, other: &Self) -> bool {
        self.priority.rank() == other.priority.rank() && self.seq == other.seq
    }
}

impl Eq for WaiterEntry {}

impl PartialOrd for WaiterEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WaiterEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // 高优先级先出堆；同优先级按 seq 升序（FIFO）出堆
        self.priority
            .rank()
            .cmp(&other.priority.rank())
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

struct GateInner {
    in_use: bool,
    next_seq: u64,
    waiters: BinaryHeap<WaiterEntry>,
}

/// 全局统一 ASR 单席优先级门控（挂于 `AppState`，供所有 `state.sherpa` 入口共享）
pub struct AsrPriorityGate {
    inner: Mutex<GateInner>,
    active_requests: Mutex<HashMap<String, AsrCancelToken>>,
    realtime_wait_timeout: Duration,
    background_wait_timeout: Duration,
    exec_timeout: Duration,
    pub session_cache: Arc<omni_pro::audio::AudioWindowSessionCache>,
}

/// 持有的门控席位许可；析构时自动将席位交给堆顶最高优先级等待者，或在队列为空时释放。
pub struct AsrGatePermit {
    gate: Arc<AsrPriorityGate>,
    active: bool,
}

impl AsrGatePermit {
    fn new(gate: Arc<AsrPriorityGate>) -> Self {
        Self { gate, active: true }
    }

    /// 供交接失败（对端已取消/超时关闭）时解除析构副作用，避免在锁内递归触发 `Drop`。
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for AsrGatePermit {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        self.gate.release_slot();
    }
}

/// 请求注册表 RAII 守卫：任务结束时仅清理自身对应的 `AsrCancelToken`（按 `Arc::ptr_eq` 防误删同 ID 新请求）
pub struct ActiveRequestGuard {
    gate: Arc<AsrPriorityGate>,
    request_id: String,
    token_flag: Arc<AtomicBool>,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        let mut map = match self.gate.active_requests.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let should_remove = map
            .get(&self.request_id)
            .is_some_and(|existing| Arc::ptr_eq(&existing.flag, &self.token_flag));
        if should_remove {
            map.remove(&self.request_id);
        }
    }
}

impl AsrPriorityGate {
    pub fn new() -> Self {
        Self::with_timeouts(
            Duration::from_millis(DEFAULT_REALTIME_WAIT_TIMEOUT_MS),
            Duration::from_millis(DEFAULT_BACKGROUND_WAIT_TIMEOUT_MS),
            Duration::from_millis(DEFAULT_ASR_CUES_EXEC_TIMEOUT_MS),
        )
    }

    pub fn with_timeouts(
        realtime_wait_timeout: Duration,
        background_wait_timeout: Duration,
        exec_timeout: Duration,
    ) -> Self {
        Self {
            inner: Mutex::new(GateInner {
                in_use: false,
                next_seq: 0,
                waiters: BinaryHeap::new(),
            }),
            active_requests: Mutex::new(HashMap::new()),
            realtime_wait_timeout,
            background_wait_timeout,
            exec_timeout,
            session_cache: Arc::new(omni_pro::audio::AudioWindowSessionCache::new()),
        }
    }

    pub fn default_wait_timeout_for(&self, priority: AsrPriority) -> Duration {
        match priority {
            AsrPriority::P0Realtime | AsrPriority::P1UserImmediate => self.realtime_wait_timeout,
            AsrPriority::MainQueue | AsrPriority::P2Background => self.background_wait_timeout,
        }
    }

    pub fn exec_timeout(&self) -> Duration {
        self.exec_timeout
    }

    /// 注册 `request_id` 对应的取消令牌；若存在同 ID 旧请求，先取消旧请求再覆盖。
    pub fn register_request(
        self: &Arc<Self>,
        request_id: &str,
    ) -> (AsrCancelToken, ActiveRequestGuard) {
        let token = AsrCancelToken::new();
        let flag = token.flag();
        {
            let mut map = match self.active_requests.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(prev) = map.insert(request_id.to_string(), token.clone()) {
                prev.cancel();
            }
        }
        let guard = ActiveRequestGuard {
            gate: Arc::clone(self),
            request_id: request_id.to_string(),
            token_flag: flag,
        };
        (token, guard)
    }

    /// 触发指定 `request_id` 的取消信号（排队中或执行中均立即生效）。
    /// 返回是否命中了在途请求。
    pub fn cancel_request(&self, request_id: &str) -> bool {
        let token = {
            let map = match self.active_requests.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.get(request_id).cloned()
        };
        if let Some(t) = token {
            t.cancel();
            true
        } else {
            false
        }
    }

    /// 查询当前门控是否空闲（仅供单元测试与诊断观测）
    pub fn is_idle(&self) -> bool {
        let inner = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        !inner.in_use && inner.waiters.is_empty()
    }

    /// 申请全局 ASR 单席许可：
    /// - 严格按 `AsrPriority` 出队（同级 FIFO）；
    /// - 等待阶段严格绑定 `cancel` 与 `wait_timeout`，取消或超时绝不泄漏席位。
    pub async fn acquire(
        self: &Arc<Self>,
        priority: AsrPriority,
        cancel: Option<&AsrCancelToken>,
        wait_timeout: Option<Duration>,
    ) -> Result<AsrGatePermit, AsrGateAcquireError> {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(AsrGateAcquireError::Cancelled);
        }

        let rx_opt = {
            let mut inner = match self.inner.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if !inner.in_use {
                inner.in_use = true;
                None
            } else {
                let seq = inner.next_seq;
                inner.next_seq = inner.next_seq.wrapping_add(1);
                let (tx, rx) = oneshot::channel();
                inner.waiters.push(WaiterEntry { priority, seq, tx });
                Some(rx)
            }
        };

        let Some(rx) = rx_opt else {
            return Ok(AsrGatePermit::new(Arc::clone(self)));
        };

        let deadline = wait_timeout.and_then(|d| tokio::time::Instant::now().checked_add(d));
        tokio::select! {
            biased;
            _ = async {
                match cancel {
                    Some(c) => c.cancelled_async().await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                // rx 随本分支退出被 drop；若恰在此时收到 permit，oneshot::Receiver::drop 会自动析构该 permit 并归还席位
                Err(AsrGateAcquireError::Cancelled)
            }
            _ = async {
                match deadline {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                Err(AsrGateAcquireError::Timeout)
            }
            res = rx => {
                match res {
                    Ok(permit) => {
                        if cancel.is_some_and(|c| c.is_cancelled()) {
                            drop(permit);
                            Err(AsrGateAcquireError::Cancelled)
                        } else {
                            Ok(permit)
                        }
                    }
                    Err(_) => Err(AsrGateAcquireError::Cancelled),
                }
            }
        }
    }

    fn release_slot(self: &Arc<Self>) {
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        while let Some(waiter) = inner.waiters.pop() {
            if waiter.tx.is_closed() {
                continue;
            }
            let permit = AsrGatePermit::new(Arc::clone(self));
            match waiter.tx.send(permit) {
                Ok(()) => {
                    // 席位已成功移交给下一等待者，保持 in_use = true
                    return;
                }
                Err(mut returned_permit) => {
                    // 对端刚被取消/超时关闭：先 disarm 再丢弃，避免在持锁时递归触发 Drop
                    returned_permit.disarm();
                }
            }
        }
        inner.in_use = false;
    }
}

impl Default for AsrPriorityGate {
    fn default() -> Self {
        Self::new()
    }
}

/// `POST /api/audio/asr-cues` 原始反序列化载体（将所有字段设为 `Option` 以便将缺失/非法字段统一映射为 HTTP 400）
#[derive(Debug, Deserialize)]
pub struct AsrCuesRequestRaw {
    pub file_path: Option<String>,
    pub start_ms: Option<u64>,
    pub end_ms: Option<u64>,
    #[serde(default)]
    pub padding_ms: Option<u64>,
    pub request_id: Option<String>,
    pub priority: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub language_hint: Option<String>,
}

/// `POST /api/audio/asr-cues` 成功响应体
#[derive(Debug, Serialize, Deserialize)]
pub struct AsrCuesResponse {
    pub request_id: String,
    pub cues: Vec<omni_pro::audio::AsrCueItem>,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

/// `POST /api/audio/asr-cues` / `cancel` 错误响应体
#[derive(Debug, Serialize, Deserialize)]
pub struct AsrCuesErrorResponse {
    pub error: String,
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// `POST /api/audio/asr-cues/cancel` 请求体
#[derive(Debug, Deserialize)]
pub struct AsrCuesCancelRequestRaw {
    pub request_id: Option<String>,
}

/// `POST /api/audio/asr-cues/cancel` 响应体
#[derive(Debug, Serialize, Deserialize)]
pub struct AsrCuesCancelResponse {
    pub request_id: String,
    pub cancelled: bool,
}

fn error_json(
    status: StatusCode,
    code: &str,
    error: impl Into<String>,
    request_id: Option<String>,
) -> (StatusCode, Json<AsrCuesErrorResponse>) {
    (
        status,
        Json(AsrCuesErrorResponse {
            error: error.into(),
            code: code.to_string(),
            request_id,
        }),
    )
}

/// `POST /api/audio/asr-cues`
///
/// 轻量 VAD + sherpa-onnx 字幕识别端点：
/// - 缺失或非法 `priority` 严格返回 HTTP 400；
/// - 走全局 `AppState.asr_gate` 优先级调度（`P0_REALTIME` 优先抢占）；
/// - 跳过 GTCRN 降噪与 CED-mini 打标；
/// - 返回绝对视频时间戳并按中心点去重，不伪造 `confidence`。
pub async fn post_asr_cues_handler(
    State(state): State<AppState>,
    payload: Result<Json<AsrCuesRequestRaw>, JsonRejection>,
) -> Result<Json<AsrCuesResponse>, (StatusCode, Json<AsrCuesErrorResponse>)> {
    let t_start = Instant::now();
    let Json(req) = payload.map_err(|rej| {
        error_json(
            StatusCode::BAD_REQUEST,
            "INVALID_JSON",
            format!("Invalid request JSON: {}", rej.body_text()),
            None,
        )
    })?;

    let request_id = req
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            error_json(
                StatusCode::BAD_REQUEST,
                "MISSING_REQUEST_ID",
                "request_id is required and must be non-empty",
                None,
            )
        })?;

    let priority_raw = req.priority.as_deref().ok_or_else(|| {
        error_json(
            StatusCode::BAD_REQUEST,
            "MISSING_PRIORITY",
            "priority is required (one of P0_REALTIME, P1_USER_IMMEDIATE, MAIN_QUEUE, P2_BACKGROUND)",
            Some(request_id.clone()),
        )
    })?;
    let priority = AsrPriority::parse_str(priority_raw).ok_or_else(|| {
        error_json(
            StatusCode::BAD_REQUEST,
            "INVALID_PRIORITY",
            format!(
                "Invalid priority '{}': expected one of P0_REALTIME, P1_USER_IMMEDIATE, MAIN_QUEUE, P2_BACKGROUND",
                priority_raw
            ),
            Some(request_id.clone()),
        )
    })?;

    let file_path = req
        .file_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            error_json(
                StatusCode::BAD_REQUEST,
                "MISSING_FILE_PATH",
                "file_path is required and must be non-empty",
                Some(request_id.clone()),
            )
        })?;

    let start_ms = req.start_ms.ok_or_else(|| {
        error_json(
            StatusCode::BAD_REQUEST,
            "MISSING_WINDOW",
            "start_ms is required",
            Some(request_id.clone()),
        )
    })?;
    let end_ms = req.end_ms.ok_or_else(|| {
        error_json(
            StatusCode::BAD_REQUEST,
            "MISSING_WINDOW",
            "end_ms is required",
            Some(request_id.clone()),
        )
    })?;
    if end_ms <= start_ms {
        return Err(error_json(
            StatusCode::BAD_REQUEST,
            "INVALID_WINDOW",
            format!("end_ms ({}) must be strictly greater than start_ms ({})", end_ms, start_ms),
            Some(request_id),
        ));
    }
    if end_ms.saturating_sub(start_ms) > MAX_WINDOW_SPAN_MS {
        return Err(error_json(
            StatusCode::BAD_REQUEST,
            "WINDOW_TOO_LARGE",
            format!("window span exceeds maximum {} ms", MAX_WINDOW_SPAN_MS),
            Some(request_id),
        ));
    }

    let raw_padding_ms = req.padding_ms.unwrap_or(0);
    if raw_padding_ms > MAX_PADDING_MS {
        tracing::warn!(
            "[asr_cues] request_id={} padding_ms={} exceeds max {}, clamping",
            request_id,
            raw_padding_ms,
            MAX_PADDING_MS
        );
    }
    let padding_ms = raw_padding_ms.min(MAX_PADDING_MS);
    let decode_start_ms = start_ms.saturating_sub(padding_ms);
    let decode_end_ms = end_ms.saturating_add(padding_ms);

    // 在入队门控前做轻量存在性校验，避免非法路径占用优先级队列席位
    if !Path::new(&file_path).exists() {
        return Err(error_json(
            StatusCode::BAD_REQUEST,
            "FILE_NOT_FOUND",
            format!("Audio/video file does not exist: {}", file_path),
            Some(request_id),
        ));
    }

    let (cancel_token, _active_guard) = state.asr_gate.register_request(&request_id);
    let wait_timeout = state.asr_gate.default_wait_timeout_for(priority);
    let permit = state
        .asr_gate
        .acquire(priority, Some(&cancel_token), Some(wait_timeout))
        .await
        .map_err(|err| match err {
            AsrGateAcquireError::Cancelled => error_json(
                StatusCode::from_u16(499).unwrap_or(StatusCode::REQUEST_TIMEOUT),
                "CANCELLED",
                "ASR cue request cancelled while waiting in priority gate",
                Some(request_id.clone()),
            ),
            AsrGateAcquireError::Timeout => error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "GATE_WAIT_TIMEOUT",
                format!(
                    "Timed out waiting for ASR priority gate (priority={})",
                    priority.as_str()
                ),
                Some(request_id.clone()),
            ),
        })?;

    let sherpa = Arc::clone(&state.sherpa);
    let session_cache = Arc::clone(&state.asr_gate.session_cache);
    let cancel_flag = cancel_token.flag();
    let session_id = req.session_id.clone();
    let language_hint = req.language_hint.clone();
    let file_path_c = file_path.clone();
    let request_id_c = request_id.clone();

    let mut blocking_handle = tokio::task::spawn_blocking(move || {
        // 许可移入 blocking 线程，直到推理真正退出才释放，杜绝双跑
        let _permit = permit;
        if cancel_flag.load(AtomicOrdering::Acquire) {
            return Err(omni_pro::audio::AsrCueError::Cancelled);
        }

        let path = Path::new(&file_path_c);
        if !path.exists() {
            return Err(omni_pro::audio::AsrCueError::DecodeFailed(format!(
                "Audio/video file does not exist: {}",
                file_path_c
            )));
        }

        let samples = match session_cache.decode_window_cancellable(
            session_id.as_deref(),
            path,
            decode_start_ms,
            decode_end_ms,
            Some(cancel_flag.as_ref()),
        ) {
            Some(s) => s,
            None => {
                if cancel_flag.load(AtomicOrdering::Acquire) {
                    return Err(omni_pro::audio::AsrCueError::Cancelled);
                }
                return Err(omni_pro::audio::AsrCueError::DecodeFailed(format!(
                    "Failed to decode audio window [{}, {}] from {}",
                    decode_start_ms, decode_end_ms, file_path_c
                )));
            }
        };

        if cancel_flag.load(AtomicOrdering::Acquire) {
            return Err(omni_pro::audio::AsrCueError::Cancelled);
        }

        if samples.len() < 1600 {
            return Ok(omni_pro::audio::AsrCuesRunResult {
                cues: Vec::new(),
                backend: omni_pro::audio::AsrBackendKind::SenseVoiceSmallInt8,
            });
        }

        let mut run_result = sherpa.transcribe_asr_cues_lightweight_cancellable(
            &samples,
            16000,
            decode_start_ms,
            language_hint.as_deref(),
            Some(cancel_flag.as_ref()),
        )?;
        // 按 Core Window [start_ms, end_ms) 中点归属确定性去重，防止相邻切片边界重复或丢句
        let filtered_cues = omni_pro::audio::filter_cues_by_core_window(
            run_result.cues,
            start_ms,
            end_ms,
        );
        // 路由出口二次单调非重叠夹紧，杜绝跨 30s 窗口拼接产生残余重叠或零时长碎片
        let (sanitized_cues, clamped_overlaps) =
            omni_pro::audio::sanitize_monotonic_non_overlapping_cues_with_stats(filtered_cues);
        let max_units = sanitized_cues
            .iter()
            .map(|c| omni_pro::audio::text_visual_units(&c.text))
            .fold(0.0_f32, f32::max);
        let max_duration_ms = sanitized_cues
            .iter()
            .map(|c| c.end_ms.saturating_sub(c.start_ms))
            .max()
            .unwrap_or(0);
        tracing::debug!(
            request_id = %request_id_c,
            start_ms,
            end_ms,
            sub_cues = sanitized_cues.len(),
            clamped_overlaps,
            max_units = %format!("{:.2}", max_units),
            max_duration_ms,
            "asr_cues route core-window filter and monotonic clamp completed"
        );
        run_result.cues = sanitized_cues;
        Ok(run_result)
    });

    let exec_timeout = state.asr_gate.exec_timeout();
    let run_res = tokio::select! {
        biased;
        _ = cancel_token.cancelled_async() => {
            return Err(error_json(
                StatusCode::from_u16(499).unwrap_or(StatusCode::REQUEST_TIMEOUT),
                "CANCELLED",
                "ASR cue request cancelled during execution",
                Some(request_id),
            ));
        }
        _ = tokio::time::sleep(exec_timeout) => {
            cancel_token.cancel();
            return Err(error_json(
                StatusCode::GATEWAY_TIMEOUT,
                "EXEC_TIMEOUT",
                "ASR cue inference timed out",
                Some(request_id),
            ));
        }
        res = &mut blocking_handle => {
            res.map_err(|e| {
                error_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "TASK_PANIC",
                    format!("ASR cue worker panicked: {}", e),
                    Some(request_id.clone()),
                )
            })?
        }
    };

    match run_res {
        Ok(result) => Ok(Json(AsrCuesResponse {
            request_id,
            cues: result.cues,
            elapsed_ms: t_start.elapsed().as_millis() as u64,
            backend: Some(result.backend.as_str().to_string()),
        })),
        Err(omni_pro::audio::AsrCueError::Cancelled) => Err(error_json(
            StatusCode::from_u16(499).unwrap_or(StatusCode::REQUEST_TIMEOUT),
            "CANCELLED",
            "ASR cue request cancelled",
            Some(request_id),
        )),
        Err(err @ omni_pro::audio::AsrCueError::UnsupportedLanguage { .. }) => {
            Err(error_json(
                StatusCode::UNPROCESSABLE_ENTITY,
                "UNSUPPORTED_LANGUAGE",
                err.to_string(),
                Some(request_id),
            ))
        }
        Err(omni_pro::audio::AsrCueError::ModelNotReady(msg)) => Err(error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "MODEL_NOT_READY",
            msg,
            Some(request_id),
        )),
        Err(omni_pro::audio::AsrCueError::DecodeFailed(msg)) => Err(error_json(
            StatusCode::BAD_REQUEST,
            "DECODE_FAILED",
            msg,
            Some(request_id),
        )),
    }
}

/// `POST /api/audio/asr-cues/cancel`
///
/// 取消排队中或执行中的字幕 ASR 请求并立即释放门控。
pub async fn post_asr_cues_cancel_handler(
    State(state): State<AppState>,
    payload: Result<Json<AsrCuesCancelRequestRaw>, JsonRejection>,
) -> Result<Json<AsrCuesCancelResponse>, (StatusCode, Json<AsrCuesErrorResponse>)> {
    let Json(req) = payload.map_err(|rej| {
        error_json(
            StatusCode::BAD_REQUEST,
            "INVALID_JSON",
            format!("Invalid cancel JSON: {}", rej.body_text()),
            None,
        )
    })?;
    let request_id = req
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            error_json(
                StatusCode::BAD_REQUEST,
                "MISSING_REQUEST_ID",
                "request_id is required and must be non-empty",
                None,
            )
        })?;

    let cancelled = state.asr_gate.cancel_request(&request_id);
    Ok(Json(AsrCuesCancelResponse {
        request_id,
        cancelled,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    #[tokio::test]
    async fn test_priority_gate_preempts_main_queue_and_background() {
        let gate = Arc::new(AsrPriorityGate::new());
        let holder = gate
            .acquire(AsrPriority::MainQueue, None, Some(Duration::from_secs(2)))
            .await
            .expect("initial permit");

        let order = Arc::new(StdMutex::new(Vec::<&'static str>::new()));

        let g1 = Arc::clone(&gate);
        let o1 = Arc::clone(&order);
        let t_bg = tokio::spawn(async move {
            let _p = g1
                .acquire(AsrPriority::P2Background, None, Some(Duration::from_secs(2)))
                .await
                .unwrap();
            o1.lock().unwrap().push("P2_BACKGROUND");
        });

        let g2 = Arc::clone(&gate);
        let o2 = Arc::clone(&order);
        let t_main = tokio::spawn(async move {
            let _p = g2
                .acquire(AsrPriority::MainQueue, None, Some(Duration::from_secs(2)))
                .await
                .unwrap();
            o2.lock().unwrap().push("MAIN_QUEUE");
        });

        let g3 = Arc::clone(&gate);
        let o3 = Arc::clone(&order);
        let t_p1 = tokio::spawn(async move {
            let _p = g3
                .acquire(
                    AsrPriority::P1UserImmediate,
                    None,
                    Some(Duration::from_secs(2)),
                )
                .await
                .unwrap();
            o3.lock().unwrap().push("P1_USER_IMMEDIATE");
        });

        let g4 = Arc::clone(&gate);
        let o4 = Arc::clone(&order);
        let t_p0 = tokio::spawn(async move {
            let _p = g4
                .acquire(AsrPriority::P0Realtime, None, Some(Duration::from_secs(2)))
                .await
                .unwrap();
            o4.lock().unwrap().push("P0_REALTIME");
        });

        // 确保四个等待者都已入堆
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(holder);

        let _ = tokio::join!(t_bg, t_main, t_p1, t_p0);
        let actual = order.lock().unwrap().clone();
        assert_eq!(
            actual,
            vec![
                "P0_REALTIME",
                "P1_USER_IMMEDIATE",
                "MAIN_QUEUE",
                "P2_BACKGROUND"
            ]
        );
        assert!(gate.is_idle(), "全部任务结束后门控必须归于空闲");
    }

    #[tokio::test]
    async fn test_priority_gate_fifo_within_same_priority() {
        let gate = Arc::new(AsrPriorityGate::new());
        let holder = gate
            .acquire(AsrPriority::MainQueue, None, Some(Duration::from_secs(2)))
            .await
            .unwrap();

        let order = Arc::new(StdMutex::new(Vec::<u32>::new()));
        let mut handles = Vec::new();
        for idx in 1..=3 {
            let g = Arc::clone(&gate);
            let o = Arc::clone(&order);
            handles.push(tokio::spawn(async move {
                let _p = g
                    .acquire(AsrPriority::P0Realtime, None, Some(Duration::from_secs(2)))
                    .await
                    .unwrap();
                o.lock().unwrap().push(idx);
            }));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        drop(holder);
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec![1, 2, 3]);
        assert!(gate.is_idle());
    }

    #[tokio::test]
    async fn test_cancel_while_waiting_releases_cleanly_without_permit_leak() {
        let gate = Arc::new(AsrPriorityGate::new());
        let holder = gate
            .acquire(AsrPriority::MainQueue, None, Some(Duration::from_secs(2)))
            .await
            .unwrap();

        let (cancel_tok, _guard) = gate.register_request("req-cancel-wait");
        let g1 = Arc::clone(&gate);
        let c1 = cancel_tok.clone();
        let waiting_task = tokio::spawn(async move {
            g1.acquire(
                AsrPriority::P0Realtime,
                Some(&c1),
                Some(Duration::from_secs(5)),
            )
            .await
        });

        let g2 = Arc::clone(&gate);
        let next_task = tokio::spawn(async move {
            let _p = g2
                .acquire(AsrPriority::MainQueue, None, Some(Duration::from_secs(2)))
                .await
                .unwrap();
            "next_ok"
        });

        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(gate.cancel_request("req-cancel-wait"));
        let res = waiting_task.await.unwrap();
        assert!(matches!(res, Err(AsrGateAcquireError::Cancelled)));

        drop(holder);
        assert_eq!(next_task.await.unwrap(), "next_ok");
        assert!(gate.is_idle(), "取消等待者后严禁泄漏门控席位");
    }

    #[tokio::test]
    async fn test_wait_timeout_contract() {
        let gate = Arc::new(AsrPriorityGate::with_timeouts(
            Duration::from_millis(40),
            Duration::from_millis(40),
            Duration::from_secs(1),
        ));
        let holder = gate
            .acquire(AsrPriority::MainQueue, None, Some(Duration::from_secs(1)))
            .await
            .unwrap();

        let res = gate
            .acquire(
                AsrPriority::P0Realtime,
                None,
                Some(gate.default_wait_timeout_for(AsrPriority::P0Realtime)),
            )
            .await;
        assert!(matches!(res, Err(AsrGateAcquireError::Timeout)));

        drop(holder);
        assert!(gate.is_idle());
    }

    #[tokio::test]
    async fn test_segmented_perceive_yield_allows_p0_preemption_between_chunks() {
        let gate = Arc::new(AsrPriorityGate::new());
        let timeline = Arc::new(StdMutex::new(Vec::<String>::new()));

        let g_perceive = Arc::clone(&gate);
        let t_perceive = Arc::clone(&timeline);
        let perceive_task = tokio::spawn(async move {
            for chunk_idx in 0..3 {
                let permit = g_perceive
                    .acquire(AsrPriority::MainQueue, None, Some(Duration::from_secs(2)))
                    .await
                    .unwrap();
                t_perceive
                    .lock()
                    .unwrap()
                    .push(format!("perceive_chunk_{}", chunk_idx));
                tokio::time::sleep(Duration::from_millis(30)).await;
                drop(permit);
                // 块间主动让步，模拟 `/api/perceive` 12s 边界释放
                tokio::task::yield_now().await;
            }
        });

        // 在 chunk 0 执行中途注入 P0_REALTIME
        tokio::time::sleep(Duration::from_millis(12)).await;
        let g_p0 = Arc::clone(&gate);
        let t_p0 = Arc::clone(&timeline);
        let p0_task = tokio::spawn(async move {
            let permit = g_p0
                .acquire(AsrPriority::P0Realtime, None, Some(Duration::from_secs(2)))
                .await
                .unwrap();
            t_p0.lock().unwrap().push("p0_realtime".to_string());
            drop(permit);
        });

        let _ = tokio::join!(perceive_task, p0_task);
        let events = timeline.lock().unwrap().clone();
        let p0_pos = events.iter().position(|e| e == "p0_realtime").unwrap();
        let chunk2_pos = events.iter().position(|e| e == "perceive_chunk_2").unwrap();
        assert!(
            p0_pos < chunk2_pos,
            "P0_REALTIME 必须在 perceive 后续分段之前抢占完成，实际顺序: {:?}",
            events
        );
        assert!(gate.is_idle());
    }

    #[test]
    fn test_priority_parse_validation() {
        assert_eq!(
            AsrPriority::parse_str("P0_REALTIME"),
            Some(AsrPriority::P0Realtime)
        );
        assert_eq!(
            AsrPriority::parse_str("P1_USER_IMMEDIATE"),
            Some(AsrPriority::P1UserImmediate)
        );
        assert_eq!(
            AsrPriority::parse_str("MAIN_QUEUE"),
            Some(AsrPriority::MainQueue)
        );
        assert_eq!(
            AsrPriority::parse_str("P2_BACKGROUND"),
            Some(AsrPriority::P2Background)
        );
        assert_eq!(AsrPriority::parse_str(""), None);
        assert_eq!(AsrPriority::parse_str("LOW"), None);
        assert_eq!(AsrPriority::parse_str("p0_realtime"), None);
    }

    #[test]
    fn ac5_dual_window_core_filter_and_monotonic_clamp_has_zero_overlap_and_zero_duplicates() {
        // 模拟 30s core + 1.5s padding 双相邻窗口：
        // Window 1: core [0, 30_000), decode [0, 31_500]
        // Window 2: core [30_000, 60_000), decode [28_500, 61_500]
        let win1_raw = vec![
            omni_pro::audio::AsrCueItem {
                start_ms: 25_000,
                end_ms: 28_600,
                text: "第一窗口倒数第二句。".into(),
                confidence: None,
            },
            // 轻微重叠 150ms，且中点 = 29_425 ∈ [0, 30_000) -> 归属 Window 1
            omni_pro::audio::AsrCueItem {
                start_ms: 28_450,
                end_ms: 30_400,
                text: "跨界第一句应归属窗口一。".into(),
                confidence: None,
            },
            // 中点 = 30_800 >= 30_000 -> 不归属 Window 1
            omni_pro::audio::AsrCueItem {
                start_ms: 30_200,
                end_ms: 31_400,
                text: "跨界第二句应归属窗口二。".into(),
                confidence: None,
            },
        ];

        let win2_raw = vec![
            // 在 Window 2 padding 区再次识别到的边界句：中点 = 29_425 < 30_000 -> 被 Window 2 过滤
            omni_pro::audio::AsrCueItem {
                start_ms: 28_450,
                end_ms: 30_400,
                text: "跨界第一句应归属窗口一。".into(),
                confidence: None,
            },
            // 中点 = 30_800 ∈ [30_000, 60_000) -> 归属 Window 2
            omni_pro::audio::AsrCueItem {
                start_ms: 30_200,
                end_ms: 31_400,
                text: "跨界第二句应归属窗口二。".into(),
                confidence: None,
            },
            // 零时长退化碎片（end_ms <= start_ms），必须被过滤
            omni_pro::audio::AsrCueItem {
                start_ms: 31_400,
                end_ms: 31_400,
                text: "退化碎片".into(),
                confidence: None,
            },
            // 后续正常句
            omni_pro::audio::AsrCueItem {
                start_ms: 31_300,
                end_ms: 34_200,
                text: "窗口二后续正常字幕。".into(),
                confidence: None,
            },
        ];

        let (w1, _) = omni_pro::audio::sanitize_monotonic_non_overlapping_cues_with_stats(
            omni_pro::audio::filter_cues_by_core_window(win1_raw, 0, 30_000),
        );
        let (w2, _) = omni_pro::audio::sanitize_monotonic_non_overlapping_cues_with_stats(
            omni_pro::audio::filter_cues_by_core_window(win2_raw, 30_000, 60_000),
        );

        // 合并两个窗口输出后再经一次全局夹紧，验证跨窗口零重叠、零重复、零逆序、零退化碎片
        let mut combined = Vec::new();
        combined.extend(w1);
        combined.extend(w2);
        let (final_cues, _) =
            omni_pro::audio::sanitize_monotonic_non_overlapping_cues_with_stats(combined);

        let texts: Vec<&str> = final_cues.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "第一窗口倒数第二句。",
                "跨界第一句应归属窗口一。",
                "跨界第二句应归属窗口二。",
                "窗口二后续正常字幕。",
            ]
        );

        for (i, cue) in final_cues.iter().enumerate() {
            assert!(cue.end_ms > cue.start_ms, "不得残留 end_ms <= start_ms 碎片");
            if i + 1 < final_cues.len() {
                assert!(
                    final_cues[i + 1].start_ms >= cue.end_ms,
                    "相邻字幕严禁重叠: prev={:?}, next={:?}",
                    cue,
                    final_cues[i + 1]
                );
                assert!(
                    final_cues[i + 1].start_ms >= cue.start_ms,
                    "字幕起始时间必须单调递增"
                );
            }
        }
    }
}
