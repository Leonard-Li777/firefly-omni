//! 内存聚类预热会话状态机 (`ClusterPrewarmSession`)
//!
//! 实现 `docs/specs/organize-unbounded-batch-pipeline-and-virtualization-spec.md` (v1.7) Slice 3 契约：
//! - 四段式端点：`POST /api/search/cluster/session/{create,append,run}` + `DELETE /api/search/cluster/session/:id`；
//! - 显式状态机：`Appending -> Running -> Completed | Deleted`；
//! - 严格以 `file_id` 为唯一键（`HashMap<i64, SessionEntry>`），`text_hash` 仅决定跳过或原地覆盖重编码；
//! - `Box<[i8]>` + `scale: f32` 量化驻留，严禁回写 `zvec` 检索主槽；
//! - 进程级单飞 `run` 互斥锁与 `in_flight_ops` RAII Guard 随 `spawn_blocking` 闭包存活；
//! - 建树完成后先 `drop(docs)` 再置 `Completed`；
//! - 300s 空闲清理器仅清扫 `in_flight_ops == 0 && status ∈ {Appending, Completed}`，叠加 1800s (30min) 硬上限兜底。

use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant};

use crate::{
    fit_embedding_to_dim, normalize_embedding_dim, AppState, SearchClusterResponse,
};

/// 单会话最大文件条目数硬上限
pub const MAX_SESSION_ITEMS: usize = 100_000;
/// 单会话最大估算常驻内存硬上限（80MB，先到先拒）
pub const MAX_SESSION_BYTES: usize = 80 * 1024 * 1024;
/// 空闲 TTL（300s）
pub const SESSION_IDLE_TTL_SECS: u64 = 300;
/// 无条件最大生命周期硬上限（30min = 1800s）
pub const MAX_SESSION_LIFETIME_SECS: u64 = 1800;
/// 会话内 JIT 编码微批大小
pub const SESSION_JIT_CHUNK_SIZE: usize = 16;

/// Rust 端唯一 JIT 文本派生函数（供 `/api/search/cluster` 与 `/api/search/cluster/session/append` 共用）
pub fn derive_jit_text(doc: &omni_pro::search::ClusterDocument) -> String {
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

pub fn hash_jit_text(profile: &str, dim: usize, text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    profile.hash(&mut hasher);
    dim.hash(&mut hasher);
    text.hash(&mut hasher);
    hasher.finish()
}

/// 对称线性量化 `f32 -> (Box<[i8]>, scale)`；零向量安全归零无 NaN
pub fn quantize_f32_to_i8(vec: &[f32]) -> (Box<[i8]>, f32) {
    let mut max_abs = 0.0f32;
    for &v in vec {
        if v.is_finite() {
            let a = v.abs();
            if a > max_abs {
                max_abs = a;
            }
        }
    }
    if max_abs <= 1e-12 {
        return (vec![0i8; vec.len()].into_boxed_slice(), 0.0);
    }
    let scale = max_abs / 127.0;
    let inv_scale = 127.0 / max_abs;
    let quantized: Vec<i8> = vec
        .iter()
        .map(|&v| {
            if !v.is_finite() {
                0i8
            } else {
                (v * inv_scale).round().clamp(-127.0, 127.0) as i8
            }
        })
        .collect();
    (quantized.into_boxed_slice(), scale)
}

/// 反量化 `(Box<[i8]>, scale) -> Vec<f32>`
pub fn dequantize_i8_to_f32(quantized: &[i8], scale: f32) -> Vec<f32> {
    if scale == 0.0 || !scale.is_finite() {
        return vec![0.0f32; quantized.len()];
    }
    quantized.iter().map(|&q| (q as f32) * scale).collect()
}

fn estimate_entry_bytes(doc: &omni_pro::search::ClusterDocument, quantized_len: usize) -> usize {
    let kw_bytes: usize = doc.keywords.iter().map(|s| s.len() + 24).sum();
    let attr_bytes: usize = doc.attribute_keywords.iter().map(|s| s.len() + 24).sum();
    let fp_bytes = doc.fingerprint.len();
    let text_bytes = doc.embedding_text.as_ref().map(|s| s.len()).unwrap_or(0);
    // 量化向量 + 结构元数据开销（~96 bytes）
    quantized_len + fp_bytes + text_bytes + kw_bytes + attr_bytes + 96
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
    pub doc_meta: omni_pro::search::ClusterDocument,
    pub text_hash: u64,
    pub quantized_vec: Box<[i8]>,
    pub scale: f32,
    pub approx_bytes: usize,
}

pub struct ActivePrewarmSession {
    pub session_id: String,
    pub epoch: u64,
    pub status: SessionStatus,
    pub profile: String,
    pub target_dim: usize,
    pub entries: HashMap<i64, SessionEntry>,
    pub approx_bytes: usize,
    pub created_at: Instant,
    pub last_active_at: Instant,
    pub in_flight_ops: Arc<AtomicUsize>,
    pub cancel_flag: Arc<AtomicBool>,
}

pub struct CompletedSessionSlot {
    pub session_id: String,
    pub epoch: u64,
    pub response: SearchClusterResponse,
    pub created_at: Instant,
    pub completed_at: Instant,
}

/// RAII 在途操作守卫：构造时 +1，Drop 时 -1（可移入 spawn_blocking 闭包随计算线程存活）
#[derive(Debug)]
pub struct InFlightGuard {
    counter: Arc<AtomicUsize>,
}

impl InFlightGuard {
    pub fn acquire(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self { counter }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    Expired,
    Mismatch,
    CapacityExceeded { current_items: usize, current_bytes: usize },
    RunInProgress,
    RunBusy,
    ExpectedCountMismatch { expected: usize, actual: usize },
    Cancelled,
}

struct SessionStoreInner {
    active: Option<ActivePrewarmSession>,
    completed_slots: HashMap<String, CompletedSessionSlot>,
    max_items: usize,
    max_bytes: usize,
    idle_ttl: Duration,
    max_lifetime: Duration,
}

pub struct ClusterPrewarmSessionManager {
    inner: Mutex<SessionStoreInner>,
    /// 进程级单飞 run 互斥锁（可移入 spawn_blocking 闭包，防止并发 50k 聚类峰值叠加）
    run_lock: Arc<Mutex<()>>,
    epoch_counter: AtomicU64,
    id_counter: AtomicU64,
}

impl ClusterPrewarmSessionManager {
    pub fn new() -> Self {
        Self::with_limits(
            MAX_SESSION_ITEMS,
            MAX_SESSION_BYTES,
            Duration::from_secs(SESSION_IDLE_TTL_SECS),
            Duration::from_secs(MAX_SESSION_LIFETIME_SECS),
        )
    }

    pub fn with_limits(
        max_items: usize,
        max_bytes: usize,
        idle_ttl: Duration,
        max_lifetime: Duration,
    ) -> Self {
        Self {
            inner: Mutex::new(SessionStoreInner {
                active: None,
                completed_slots: HashMap::new(),
                max_items,
                max_bytes,
                idle_ttl,
                max_lifetime,
            }),
            run_lock: Arc::new(Mutex::new(())),
            epoch_counter: AtomicU64::new(0),
            id_counter: AtomicU64::new(0),
        }
    }

    pub fn run_lock(&self) -> Arc<Mutex<()>> {
        self.run_lock.clone()
    }

    /// 清理过期会话：
    /// - 300s 空闲清理仅清扫 `in_flight_ops == 0 && status ∈ {Appending, Completed}`；
    /// - 1800s (30min) 硬上限无条件强制回收并记 warn。
    pub fn sweep_expired_at(&self, now: Instant) -> usize {
        let mut store = self.inner.lock().unwrap();
        let idle_ttl = store.idle_ttl;
        let max_lifetime = store.max_lifetime;
        let mut reaped = 0usize;

        if let Some(ref active) = store.active {
            let lifetime_exceeded = now.saturating_duration_since(active.created_at) >= max_lifetime;
            let in_flight = active.in_flight_ops.load(Ordering::SeqCst);
            let idle_exceeded = in_flight == 0
                && matches!(active.status, SessionStatus::Appending | SessionStatus::Completed)
                && now.saturating_duration_since(active.last_active_at) >= idle_ttl;

            if lifetime_exceeded {
                tracing::warn!(
                    "[ClusterPrewarmSession] 会话 {} 超过最大生命周期 {}s，强制回收释放内存 (in_flight={})",
                    active.session_id,
                    max_lifetime.as_secs(),
                    in_flight
                );
                active.cancel_flag.store(true, Ordering::SeqCst);
                store.active = None;
                reaped += 1;
            } else if idle_exceeded {
                active.cancel_flag.store(true, Ordering::SeqCst);
                store.active = None;
                reaped += 1;
            }
        }

        let before = store.completed_slots.len();
        store.completed_slots.retain(|_, slot| {
            let lifetime_ok = now.saturating_duration_since(slot.created_at) < max_lifetime;
            let idle_ok = now.saturating_duration_since(slot.completed_at) < idle_ttl;
            lifetime_ok && idle_ok
        });
        reaped += before.saturating_sub(store.completed_slots.len());
        reaped
    }

    /// 创建新预热会话：原子抢占旧 `Appending/Running`，绝不抢占仍在 300s TTL 内的轻量 `Completed` 结果槽
    pub fn create_session(&self, profile: String, target_dim: usize) -> (String, u64) {
        let now = Instant::now();
        self.sweep_expired_at(now);

        let mut store = self.inner.lock().unwrap();
        if let Some(old) = store.active.take() {
            old.cancel_flag.store(true, Ordering::SeqCst);
        }
        let epoch = self.epoch_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let seq = self.id_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let session_id = format!("cps-{}-{}", epoch, seq);

        store.active = Some(ActivePrewarmSession {
            session_id: session_id.clone(),
            epoch,
            status: SessionStatus::Appending,
            profile,
            target_dim,
            entries: HashMap::new(),
            approx_bytes: 0,
            created_at: now,
            last_active_at: now,
            in_flight_ops: Arc::new(AtomicUsize::new(0)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
        });
        (session_id, epoch)
    }

    /// 校验并获取 append 所需的会话上下文与 RAII in_flight_ops 守卫
    pub fn begin_append(
        &self,
        session_id: &str,
        expected_epoch: Option<u64>,
    ) -> Result<(String, usize, u64, InFlightGuard, Arc<AtomicBool>, HashMap<i64, u64>), SessionError>
    {
        let now = Instant::now();
        self.sweep_expired_at(now);

        let mut store = self.inner.lock().unwrap();
        let Some(ref mut active) = store.active else {
            return Err(SessionError::Expired);
        };
        if active.session_id != session_id {
            return Err(SessionError::Expired);
        }
        if let Some(ep) = expected_epoch {
            if active.epoch != ep {
                return Err(SessionError::Mismatch);
            }
        }
        if active.status != SessionStatus::Appending {
            return Err(SessionError::Mismatch);
        }
        active.last_active_at = now;
        let guard = InFlightGuard::acquire(active.in_flight_ops.clone());
        let cancel_flag = active.cancel_flag.clone();
        let existing_hashes: HashMap<i64, u64> = active
            .entries
            .iter()
            .map(|(&fid, e)| (fid, e.text_hash))
            .collect();
        Ok((
            active.profile.clone(),
            active.target_dim,
            active.epoch,
            guard,
            cancel_flag,
            existing_hashes,
        ))
    }

    /// 原子提交已编码的量化条目；先到先拒 `MAX_SESSION_ITEMS` / `MAX_SESSION_BYTES`
    pub fn commit_append_entries(
        &self,
        session_id: &str,
        expected_epoch: u64,
        entries: Vec<SessionEntry>,
    ) -> Result<(usize, usize, usize), SessionError> {
        let now = Instant::now();
        let mut store = self.inner.lock().unwrap();
        let max_items = store.max_items;
        let max_bytes = store.max_bytes;

        let Some(ref mut active) = store.active else {
            return Err(SessionError::Expired);
        };
        if active.session_id != session_id {
            return Err(SessionError::Expired);
        }
        if active.epoch != expected_epoch || active.status != SessionStatus::Appending {
            return Err(SessionError::Mismatch);
        }
        if active.cancel_flag.load(Ordering::SeqCst) {
            return Err(SessionError::Cancelled);
        }

        let mut appended = 0usize;
        for entry in entries {
            let existing_bytes = active
                .entries
                .get(&entry.file_id)
                .map(|e| e.approx_bytes)
                .unwrap_or(0);
            let is_new = !active.entries.contains_key(&entry.file_id);
            let next_items = active.entries.len() + if is_new { 1 } else { 0 };
            let next_bytes = active.approx_bytes.saturating_sub(existing_bytes) + entry.approx_bytes;

            if next_items > max_items || next_bytes > max_bytes {
                return Err(SessionError::CapacityExceeded {
                    current_items: active.entries.len(),
                    current_bytes: active.approx_bytes,
                });
            }
            active.approx_bytes = next_bytes;
            active.entries.insert(entry.file_id, entry);
            appended += 1;
        }
        active.last_active_at = now;
        Ok((appended, active.entries.len(), active.approx_bytes))
    }

    /// 尝试直接命中已完成结果槽（幂等重取）
    pub fn get_completed_result(&self, session_id: &str) -> Option<SearchClusterResponse> {
        let now = Instant::now();
        self.sweep_expired_at(now);
        let store = self.inner.lock().unwrap();
        store
            .completed_slots
            .get(session_id)
            .map(|slot| slot.response.clone())
    }

    /// 将会话从 `Appending` 原子推进至 `Running` 并提取快照（返回 RAII `InFlightGuard` 移入 `spawn_blocking`）
    pub fn begin_run(
        &self,
        session_id: &str,
        expected_epoch: Option<u64>,
        expected_count: Option<usize>,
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
        let now = Instant::now();
        self.sweep_expired_at(now);

        let mut store = self.inner.lock().unwrap();
        let Some(ref mut active) = store.active else {
            return Err(SessionError::Expired);
        };
        if active.session_id != session_id {
            return Err(SessionError::Expired);
        }
        if let Some(ep) = expected_epoch {
            if active.epoch != ep {
                return Err(SessionError::Mismatch);
            }
        }
        if active.status == SessionStatus::Running {
            return Err(SessionError::RunInProgress);
        }
        if active.status != SessionStatus::Appending {
            return Err(SessionError::Mismatch);
        }
        if let Some(exp) = expected_count {
            if active.entries.len() != exp {
                return Err(SessionError::ExpectedCountMismatch {
                    expected: exp,
                    actual: active.entries.len(),
                });
            }
        }

        active.status = SessionStatus::Running;
        active.last_active_at = now;
        let guard = InFlightGuard::acquire(active.in_flight_ops.clone());
        let cancel_flag = active.cancel_flag.clone();
        let mut entries: Vec<SessionEntry> = active.entries.values().cloned().collect();
        entries.sort_by_key(|e| e.file_id);
        Ok((
            active.epoch,
            active.profile.clone(),
            active.target_dim,
            entries,
            guard,
            cancel_flag,
        ))
    }

    /// 建树完毕且调用方已 `drop(docs)` 后调用：置 `Completed` 并将轻量结果移入 `completed_slots`，释放活跃大向量表
    pub fn finish_run_completed(
        &self,
        session_id: &str,
        expected_epoch: u64,
        response: SearchClusterResponse,
    ) {
        let now = Instant::now();
        let mut store = self.inner.lock().unwrap();
        let created_at = if let Some(ref active) = store.active {
            if active.session_id == session_id && active.epoch == expected_epoch {
                let c = active.created_at;
                store.active = None;
                c
            } else {
                now
            }
        } else {
            now
        };

        store.completed_slots.insert(
            session_id.to_string(),
            CompletedSessionSlot {
                session_id: session_id.to_string(),
                epoch: expected_epoch,
                response,
                created_at,
                completed_at: now,
            },
        );
    }

    /// 运行失败或取消时回滚活跃会话状态
    pub fn finish_run_failed(&self, session_id: &str, expected_epoch: u64, cancelled: bool) {
        let mut store = self.inner.lock().unwrap();
        if let Some(ref mut active) = store.active {
            if active.session_id == session_id && active.epoch == expected_epoch {
                if cancelled {
                    active.status = SessionStatus::Deleted;
                    store.active = None;
                } else {
                    active.status = SessionStatus::Appending;
                    active.last_active_at = Instant::now();
                }
            }
        }
    }

    /// 显式删除会话并触发取消令牌释放内存
    pub fn delete_session(&self, session_id: &str) -> bool {
        let mut store = self.inner.lock().unwrap();
        let mut removed = false;
        if let Some(ref active) = store.active {
            if active.session_id == session_id {
                active.cancel_flag.store(true, Ordering::SeqCst);
                store.active = None;
                removed = true;
            }
        }
        if store.completed_slots.remove(session_id).is_some() {
            removed = true;
        }
        removed
    }

    #[cfg(test)]
    pub fn active_status(&self) -> Option<(String, SessionStatus, usize, usize)> {
        let store = self.inner.lock().unwrap();
        store.active.as_ref().map(|a| {
            (
                a.session_id.clone(),
                a.status,
                a.entries.len(),
                a.approx_bytes,
            )
        })
    }
}

static GLOBAL_SESSION_MANAGER: OnceLock<ClusterPrewarmSessionManager> = OnceLock::new();

pub fn global_session_manager() -> &'static ClusterPrewarmSessionManager {
    GLOBAL_SESSION_MANAGER.get_or_init(ClusterPrewarmSessionManager::new)
}

// ============================================================================
// HTTP DTOs & Axum Handlers
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCreateRequest {
    #[serde(default)]
    pub embedding_profile: Option<String>,
    #[serde(default)]
    pub embedding_dim: Option<usize>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCreateResponse {
    pub success: bool,
    pub session_id: String,
    pub epoch: u64,
    pub embedding_profile: String,
    pub embedding_dim: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterSessionAppendItem {
    pub file_id: i64,
    #[serde(flatten)]
    pub document: omni_pro::search::ClusterDocument,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionAppendRequest {
    pub session_id: String,
    #[serde(default)]
    pub epoch: Option<u64>,
    pub items: Vec<ClusterSessionAppendItem>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionAppendResponse {
    pub success: bool,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub epoch: Option<u64>,
    pub appended_count: usize,
    pub total_count: usize,
    pub approx_bytes: usize,
    pub unprocessed_file_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRunRequest {
    pub session_id: String,
    #[serde(default)]
    pub epoch: Option<u64>,
    #[serde(default)]
    pub expected_count: Option<usize>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub prompt_embedding: Option<Vec<f32>>,
    #[serde(default)]
    pub max_depth: Option<usize>,
    #[serde(default)]
    pub max_root_directories: Option<usize>,
    #[serde(default)]
    pub max_subdirectories: Option<usize>,
    #[serde(default)]
    pub distance_threshold: Option<f32>,
    #[serde(default)]
    pub coarse_distance_threshold: Option<f32>,
    #[serde(default)]
    pub max_leaf_size: Option<usize>,
    #[serde(default)]
    pub similarity_floor: Option<f32>,
    #[serde(default)]
    pub similarity_step: Option<f32>,
    #[serde(default)]
    pub clustering_mode: Option<omni_pro::search::ClusteringMode>,
    #[serde(default)]
    pub include_attribute_keywords: bool,
    #[serde(default)]
    pub banned_naming_lemmas: Vec<String>,
    #[serde(default)]
    pub min_cluster_size: Option<usize>,
    #[serde(default)]
    pub disable_keyword_jaccard: bool,
    #[serde(default)]
    pub allow_single_fallback_cluster: bool,
    #[serde(default)]
    pub enable_mean_centering: bool,
    #[serde(default)]
    pub naming_strategy: Option<String>,
    #[serde(default)]
    pub constraints: Option<omni_pro::search::ClusterConstraints>,
    #[serde(default)]
    pub enable_guarded_absorption: bool,
    #[serde(default)]
    pub guarded_absorption_min_similarity: Option<f32>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDeleteResponse {
    pub success: bool,
    pub deleted: bool,
}

/// POST /api/search/cluster/session/create
pub async fn cluster_session_create_handler(
    State(state): State<AppState>,
    Json(req): Json<SessionCreateRequest>,
) -> (StatusCode, Json<SessionCreateResponse>) {
    let (configured_profile, configured_mrl) = {
        let cfg = state.config.lock().unwrap();
        (cfg.embedding_profile.clone(), cfg.mrl_dimension)
    };
    let active_profile = req
        .embedding_profile
        .filter(|p| !p.trim().is_empty())
        .unwrap_or(configured_profile);
    let target_dim = normalize_embedding_dim(&active_profile, req.embedding_dim, configured_mrl);

    let (session_id, epoch) =
        global_session_manager().create_session(active_profile.clone(), target_dim);

    (
        StatusCode::OK,
        Json(SessionCreateResponse {
            success: true,
            session_id,
            epoch,
            embedding_profile: active_profile,
            embedding_dim: target_dim,
        }),
    )
}

/// POST /api/search/cluster/session/append
pub async fn cluster_session_append_handler(
    State(state): State<AppState>,
    Json(req): Json<SessionAppendRequest>,
) -> (StatusCode, Json<SessionAppendResponse>) {
    // @pitfall: 聚类会话预热向量严禁写回 zvec 检索主槽 | 禁改后果：无正文文件标题向量污染混合检索排序 | 详见 docs/specs/organize-unbounded-batch-pipeline-and-virtualization-spec.md
    let mgr = global_session_manager();
    let session_id = req.session_id.clone();

    let (profile, target_dim, epoch, in_flight_guard, cancel_flag, existing_hashes) =
        match mgr.begin_append(&session_id, req.epoch) {
            Ok(ctx) => ctx,
            Err(SessionError::Expired) => {
                return (
                    StatusCode::GONE,
                    Json(SessionAppendResponse {
                        success: false,
                        session_id,
                        epoch: req.epoch,
                        appended_count: 0,
                        total_count: 0,
                        approx_bytes: 0,
                        unprocessed_file_ids: req.items.iter().map(|i| i.file_id).collect(),
                        error_code: Some("SESSION_EXPIRED".to_string()),
                        error: Some("聚类会话已过期或不存在".to_string()),
                    }),
                );
            }
            Err(_) => {
                return (
                    StatusCode::CONFLICT,
                    Json(SessionAppendResponse {
                        success: false,
                        session_id,
                        epoch: req.epoch,
                        appended_count: 0,
                        total_count: 0,
                        approx_bytes: 0,
                        unprocessed_file_ids: req.items.iter().map(|i| i.file_id).collect(),
                        error_code: Some("SESSION_MISMATCH".to_string()),
                        error: Some("聚类会话世代或状态不匹配".to_string()),
                    }),
                );
            }
        };

    let vector = state.vector.clone();
    let items = req.items;
    let is_gemma = profile.contains("gemma");
    let allowed_encoders: &[u8] = if is_gemma {
        omni_pro::vector_engine::encoder_id::GEMMA_ALLOWED
    } else {
        omni_pro::vector_engine::encoder_id::CLASSIC_384_ALLOWED
    };

    let work_res = tokio::task::spawn_blocking(move || {
        let _guard = in_flight_guard;
        let mut ready_entries: Vec<SessionEntry> = Vec::with_capacity(items.len());
        let mut jit_pending: Vec<(i64, omni_pro::search::ClusterDocument, String, u64)> = Vec::new();
        let mut unprocessed_file_ids: Vec<i64> = Vec::new();

        for item in items {
            if cancel_flag.load(Ordering::SeqCst) {
                unprocessed_file_ids.push(item.file_id);
                continue;
            }
            let mut doc = item.document;
            let text_to_embed = derive_jit_text(&doc);
            let text_hash = hash_jit_text(&profile, target_dim, &text_to_embed);

            // 若同 file_id 已存在且 text_hash 相同，跳过重编码
            if existing_hashes.get(&item.file_id).copied() == Some(text_hash) {
                continue;
            }

            let embedding_text = doc
                .embedding_text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let prefer_text = doc.prefer_embedding_text && embedding_text.is_some();

            let mut resolved_vec: Option<Vec<f32>> = None;
            if !prefer_text {
                if doc.embedding.len() == target_dim {
                    resolved_vec = Some(std::mem::take(&mut doc.embedding));
                } else if let Some(vec) =
                    vector.get_vector(&doc.fingerprint, target_dim, Some(allowed_encoders))
                {
                    resolved_vec = Some(vec);
                }
            }

            if let Some(vec) = resolved_vec {
                doc.embedding = Vec::new();
                let (qvec, scale) = quantize_f32_to_i8(&vec);
                let approx_bytes = estimate_entry_bytes(&doc, qvec.len());
                ready_entries.push(SessionEntry {
                    file_id: item.file_id,
                    doc_meta: doc,
                    text_hash,
                    quantized_vec: qvec,
                    scale,
                    approx_bytes,
                });
            } else {
                doc.embedding = Vec::new();
                jit_pending.push((item.file_id, doc, text_to_embed, text_hash));
            }
        }

        // 未命中 zvec 的文档按 SESSION_JIT_CHUNK_SIZE=16 切片编码，严禁回写 zvec
        let bekko = if !is_gemma && !jit_pending.is_empty() {
            Some(omni_pro::text::BekkoEmbedder::new())
        } else {
            None
        };

        for chunk in jit_pending.chunks(SESSION_JIT_CHUNK_SIZE) {
            if cancel_flag.load(Ordering::SeqCst) {
                for (fid, _, _, _) in chunk {
                    unprocessed_file_ids.push(*fid);
                }
                continue;
            }
            if is_gemma {
                let text_refs: Vec<&str> = chunk.iter().map(|(_, _, t, _)| t.as_str()).collect();
                match omni_pro::OmniVisionEngine::encode_gemma_sentences_cancellable(
                    &text_refs,
                    target_dim,
                    Some(cancel_flag.as_ref()),
                    None,
                ) {
                    Ok(vecs) if vecs.len() == chunk.len() => {
                        for ((fid, doc, _, text_hash), vec_opt) in chunk.iter().zip(vecs.into_iter()) {
                            if let Some(vec) = vec_opt {
                                let (qvec, scale) = quantize_f32_to_i8(&vec);
                                let approx_bytes = estimate_entry_bytes(doc, qvec.len());
                                ready_entries.push(SessionEntry {
                                    file_id: *fid,
                                    doc_meta: doc.clone(),
                                    text_hash: *text_hash,
                                    quantized_vec: qvec,
                                    scale,
                                    approx_bytes,
                                });
                            } else {
                                unprocessed_file_ids.push(*fid);
                            }
                        }
                    }
                    _ => {
                        for (fid, _, _, _) in chunk {
                            unprocessed_file_ids.push(*fid);
                        }
                    }
                }
            } else {
                for (fid, doc, text, text_hash) in chunk {
                    if cancel_flag.load(Ordering::SeqCst) {
                        unprocessed_file_ids.push(*fid);
                        continue;
                    }
                    match bekko.as_ref().and_then(|b| b.embed(text).ok()) {
                        Some(vec) => {
                            let (qvec, scale) = quantize_f32_to_i8(&vec);
                            let approx_bytes = estimate_entry_bytes(doc, qvec.len());
                            ready_entries.push(SessionEntry {
                                file_id: *fid,
                                doc_meta: doc.clone(),
                                text_hash: *text_hash,
                                quantized_vec: qvec,
                                scale,
                                approx_bytes,
                            });
                        }
                        None => {
                            unprocessed_file_ids.push(*fid);
                        }
                    }
                }
            }
        }

        (ready_entries, unprocessed_file_ids)
    })
    .await;

    let (ready_entries, unprocessed_file_ids) = match work_res {
        Ok(pair) => pair,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(SessionAppendResponse {
                    success: false,
                    session_id,
                    epoch: Some(epoch),
                    appended_count: 0,
                    total_count: 0,
                    approx_bytes: 0,
                    unprocessed_file_ids: Vec::new(),
                    error_code: Some("APPEND_INTERNAL_ERROR".to_string()),
                    error: Some(err.to_string()),
                }),
            );
        }
    };

    match mgr.commit_append_entries(&session_id, epoch, ready_entries) {
        Ok((appended_count, total_count, approx_bytes)) => (
            StatusCode::OK,
            Json(SessionAppendResponse {
                success: true,
                session_id,
                epoch: Some(epoch),
                appended_count,
                total_count,
                approx_bytes,
                unprocessed_file_ids,
                error_code: None,
                error: None,
            }),
        ),
        Err(SessionError::CapacityExceeded {
            current_items,
            current_bytes,
        }) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(SessionAppendResponse {
                success: false,
                session_id,
                epoch: Some(epoch),
                appended_count: 0,
                total_count: current_items,
                approx_bytes: current_bytes,
                unprocessed_file_ids,
                error_code: Some("SESSION_CAPACITY_EXCEEDED".to_string()),
                error: Some("超出单次聚类会话容量上限".to_string()),
            }),
        ),
        Err(SessionError::Expired) => (
            StatusCode::GONE,
            Json(SessionAppendResponse {
                success: false,
                session_id,
                epoch: Some(epoch),
                appended_count: 0,
                total_count: 0,
                approx_bytes: 0,
                unprocessed_file_ids,
                error_code: Some("SESSION_EXPIRED".to_string()),
                error: Some("聚类会话已过期".to_string()),
            }),
        ),
        Err(_) => (
            StatusCode::CONFLICT,
            Json(SessionAppendResponse {
                success: false,
                session_id,
                epoch: Some(epoch),
                appended_count: 0,
                total_count: 0,
                approx_bytes: 0,
                unprocessed_file_ids,
                error_code: Some("SESSION_MISMATCH".to_string()),
                error: Some("聚类会话世代或状态不匹配".to_string()),
            }),
        ),
    }
}

/// POST /api/search/cluster/session/run
pub async fn cluster_session_run_handler(
    State(state): State<AppState>,
    Json(req): Json<SessionRunRequest>,
) -> (StatusCode, Json<SearchClusterResponse>) {
    let mgr = global_session_manager();
    let session_id = req.session_id.clone();

    // 幂等重取：若已在 300s Completed 结果槽内则直接返回
    if let Some(cached_resp) = mgr.get_completed_result(&session_id) {
        return (StatusCode::OK, Json(cached_resp));
    }

    // 进程级单飞 run 互斥锁预探测：其他 session_id 正在 run 时返回 409 RUN_BUSY
    let run_lock_arc = mgr.run_lock();
    if run_lock_arc.try_lock().is_err() {
        // 先区分是否为同一 session_id 的重试 (202 RUN_IN_PROGRESS) 还是不同 session_id (409 RUN_BUSY)
        if let Err(SessionError::RunInProgress) =
            mgr.begin_run(&session_id, req.epoch, req.expected_count)
        {
            return (
                StatusCode::ACCEPTED,
                Json(SearchClusterResponse {
                    success: false,
                    result: None,
                    cache_key: None,
                    cache_hit: None,
                    cache_miss: None,
                    skipped: None,
                    reason: Some("RUN_IN_PROGRESS".to_string()),
                    gemma_text_state: None,
                    partial_timeout: None,
                    jit_progress: None,
                    error: Some("RUN_IN_PROGRESS".to_string()),
                }),
            );
        }
        return (
            StatusCode::CONFLICT,
            Json(SearchClusterResponse {
                success: false,
                result: None,
                cache_key: None,
                cache_hit: None,
                cache_miss: None,
                skipped: None,
                reason: Some("RUN_BUSY".to_string()),
                gemma_text_state: None,
                partial_timeout: None,
                jit_progress: None,
                error: Some("RUN_BUSY".to_string()),
            }),
        );
    }

    let (epoch, profile, target_dim, entries, in_flight_guard, cancel_flag) =
        match mgr.begin_run(&session_id, req.epoch, req.expected_count) {
            Ok(ctx) => ctx,
            Err(SessionError::Expired) => {
                return (
                    StatusCode::GONE,
                    Json(SearchClusterResponse {
                        success: false,
                        result: None,
                        cache_key: None,
                        cache_hit: None,
                        cache_miss: None,
                        skipped: None,
                        reason: Some("SESSION_EXPIRED".to_string()),
                        gemma_text_state: None,
                        partial_timeout: None,
                        jit_progress: None,
                        error: Some("SESSION_EXPIRED".to_string()),
                    }),
                );
            }
            Err(SessionError::RunInProgress) => {
                return (
                    StatusCode::ACCEPTED,
                    Json(SearchClusterResponse {
                        success: false,
                        result: None,
                        cache_key: None,
                        cache_hit: None,
                        cache_miss: None,
                        skipped: None,
                        reason: Some("RUN_IN_PROGRESS".to_string()),
                        gemma_text_state: None,
                        partial_timeout: None,
                        jit_progress: None,
                        error: Some("RUN_IN_PROGRESS".to_string()),
                    }),
                );
            }
            Err(err) => {
                return (
                    StatusCode::CONFLICT,
                    Json(SearchClusterResponse {
                        success: false,
                        result: None,
                        cache_key: None,
                        cache_hit: None,
                        cache_miss: None,
                        skipped: None,
                        reason: Some(format!("{:?}", err)),
                        gemma_text_state: None,
                        partial_timeout: None,
                        jit_progress: None,
                        error: Some("SESSION_MISMATCH".to_string()),
                    }),
                );
            }
        };

    let search = state.search.clone();
    let is_gemma = profile.contains("gemma");
    let session_id_for_task = session_id.clone();

    let run_res = tokio::task::spawn_blocking(move || -> anyhow::Result<SearchClusterResponse> {
        // 进程级单飞 run 互斥锁与 in_flight_ops RAII Guard 一并移入计算闭包，随计算线程存活
        let _run_guard = run_lock_arc.lock().unwrap();
        let _in_flight = in_flight_guard;

        if cancel_flag.load(Ordering::SeqCst) {
            anyhow::bail!("SESSION_CANCELLED");
        }

        let mut docs: Vec<omni_pro::search::ClusterDocument> = Vec::with_capacity(entries.len());
        for entry in entries {
            let mut doc = entry.doc_meta;
            doc.embedding = dequantize_i8_to_f32(&entry.quantized_vec, entry.scale);
            docs.push(doc);
        }

        if docs.len() < 2 {
            anyhow::bail!("有效向量文档不足 2 份，无法执行聚类");
        }

        let prompt_emb = match (req.prompt_embedding, req.prompt.as_deref()) {
            (Some(emb), _) => fit_embedding_to_dim(emb, target_dim),
            (None, Some(p)) if !p.trim().is_empty() => {
                let encoded = if is_gemma {
                    omni_pro::OmniVisionEngine::encode_gemma_text(p)
                } else {
                    omni_pro::text::BekkoEmbedder::new().embed(p)
                };
                encoded.ok().and_then(|v| fit_embedding_to_dim(v, target_dim))
            }
            _ => None,
        };

        let defaults = omni_pro::search::ClusterTreeOptions::default();
        let cluster_options = omni_pro::search::ClusterTreeOptions {
            max_depth: req.max_depth.unwrap_or(defaults.max_depth),
            max_root_directories: req
                .max_root_directories
                .unwrap_or(defaults.max_root_directories),
            max_subdirectories: req
                .max_subdirectories
                .unwrap_or(defaults.max_subdirectories),
            distance_threshold: req
                .distance_threshold
                .unwrap_or(defaults.distance_threshold),
            coarse_distance_threshold: req.coarse_distance_threshold,
            max_leaf_size: req.max_leaf_size.unwrap_or(defaults.max_leaf_size),
            similarity_floor: req.similarity_floor.unwrap_or(defaults.similarity_floor),
            similarity_step: req.similarity_step.unwrap_or(defaults.similarity_step),
            clustering_mode: req.clustering_mode.unwrap_or_default(),
            include_attribute_keywords: req.include_attribute_keywords,
            banned_naming_lemmas: req.banned_naming_lemmas,
            min_cluster_size: req.min_cluster_size,
            disable_keyword_jaccard: req.disable_keyword_jaccard,
            allow_single_fallback_cluster: req.allow_single_fallback_cluster,
            enable_mean_centering: req.enable_mean_centering,
            naming_strategy: req.naming_strategy,
            constraints: req.constraints,
            enable_guarded_absorption: req.enable_guarded_absorption,
            guarded_absorption_min_similarity: req.guarded_absorption_min_similarity,
        };

        let result = search.cluster_with_options(&docs, prompt_emb.as_deref(), cluster_options)?;

        // 显式先 drop(docs) 释放瞬时 f32 向量内存，再置 Completed
        drop(docs);

        let resp = SearchClusterResponse {
            success: true,
            result: Some(result),
            cache_key: None,
            cache_hit: Some(false),
            cache_miss: Some(false),
            skipped: None,
            reason: None,
            gemma_text_state: None,
            partial_timeout: None,
            jit_progress: None,
            error: None,
        };

        global_session_manager().finish_run_completed(&session_id_for_task, epoch, resp.clone());
        Ok(resp)
    })
    .await;

    match run_res {
        Ok(Ok(resp)) => (StatusCode::OK, Json(resp)),
        Ok(Err(err)) => {
            let cancelled = err.to_string().contains("SESSION_CANCELLED");
            mgr.finish_run_failed(&session_id, epoch, cancelled);
            (
                if cancelled {
                    StatusCode::GONE
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                },
                Json(SearchClusterResponse {
                    success: false,
                    result: None,
                    cache_key: None,
                    cache_hit: None,
                    cache_miss: None,
                    skipped: None,
                    reason: Some(if cancelled {
                        "SESSION_CANCELLED".to_string()
                    } else {
                        "CLUSTER_RUN_ERROR".to_string()
                    }),
                    gemma_text_state: None,
                    partial_timeout: None,
                    jit_progress: None,
                    error: Some(err.to_string()),
                }),
            )
        }
        Err(join_err) => {
            mgr.finish_run_failed(&session_id, epoch, false);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(SearchClusterResponse {
                    success: false,
                    result: None,
                    cache_key: None,
                    cache_hit: None,
                    cache_miss: None,
                    skipped: None,
                    reason: Some("CLUSTER_RUN_PANIC".to_string()),
                    gemma_text_state: None,
                    partial_timeout: None,
                    jit_progress: None,
                    error: Some(join_err.to_string()),
                }),
            )
        }
    }
}

/// DELETE /api/search/cluster/session/:id
pub async fn cluster_session_delete_handler(
    AxumPath(session_id): AxumPath<String>,
) -> (StatusCode, Json<SessionDeleteResponse>) {
    let deleted = global_session_manager().delete_session(&session_id);
    (
        StatusCode::OK,
        Json(SessionDeleteResponse {
            success: true,
            deleted,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_doc(fp: &str, text: Option<&str>) -> omni_pro::search::ClusterDocument {
        omni_pro::search::ClusterDocument {
            fingerprint: fp.to_string(),
            embedding: Vec::new(),
            keywords: vec!["合同".to_string(), "归档".to_string()],
            embedding_text: text.map(|s| s.to_string()),
            prefer_embedding_text: false,
            file_category: Some("document".to_string()),
            attribute_keywords: Vec::new(),
            hypernym_paths: Vec::new(),
            file_centroid_embedding: None,
            file_fingerprints: None,
        }
    }

    fn cosine_sim(a: &[f32], b: &[f32]) -> f32 {
        let mut dot = 0.0f32;
        let mut na = 0.0f32;
        let mut nb = 0.0f32;
        for (&x, &y) in a.iter().zip(b.iter()) {
            dot += x * y;
            na += x * x;
            nb += y * y;
        }
        let denom = na.sqrt() * nb.sqrt();
        if denom <= 1e-12 {
            0.0
        } else {
            dot / denom
        }
    }

    #[test]
    fn test_i8_quantization_cosine_fidelity_and_zero_vector_safety() {
        let vec: Vec<f32> = (0..768).map(|i| ((i as f32) * 0.137).sin()).collect();
        let (q, scale) = quantize_f32_to_i8(&vec);
        let restored = dequantize_i8_to_f32(&q, scale);
        let sim = cosine_sim(&vec, &restored);
        assert!(sim >= 0.995, "i8 cosine similarity {} < 0.995", sim);

        let zero = vec![0.0f32; 768];
        let (qz, scale_z) = quantize_f32_to_i8(&zero);
        let restored_z = dequantize_i8_to_f32(&qz, scale_z);
        assert!(restored_z.iter().all(|v| v.is_finite() && *v == 0.0));
    }

    #[test]
    fn test_file_id_unique_key_text_hash_overwrite_and_epoch_fencing() {
        let mgr = ClusterPrewarmSessionManager::new();
        let (sid, epoch) = mgr.create_session("gemma_unified".into(), 16);

        // 409 SESSION_MISMATCH on wrong epoch
        assert_eq!(
            mgr.begin_append(&sid, Some(epoch + 99)).unwrap_err(),
            SessionError::Mismatch
        );
        // 410 SESSION_EXPIRED on unknown session
        assert_eq!(
            mgr.begin_append("nonexistent", None).unwrap_err(),
            SessionError::Expired
        );

        let (_, _, _, _g1, _, _) = mgr.begin_append(&sid, Some(epoch)).unwrap();
        let doc1 = make_doc("fp-1", Some("初版文本"));
        let h1 = hash_jit_text("gemma_unified", 16, &derive_jit_text(&doc1));
        let (q1, s1) = quantize_f32_to_i8(&vec![0.5f32; 16]);
        let e1 = SessionEntry {
            file_id: 42,
            approx_bytes: estimate_entry_bytes(&doc1, q1.len()),
            doc_meta: doc1,
            text_hash: h1,
            quantized_vec: q1,
            scale: s1,
        };
        let (appended, total, _) = mgr.commit_append_entries(&sid, epoch, vec![e1]).unwrap();
        assert_eq!((appended, total), (1, 1));

        // 变更文本后同 file_id 原地覆盖，总条目数仍为 1
        let doc2 = make_doc("fp-1", Some("修改后文本"));
        let h2 = hash_jit_text("gemma_unified", 16, &derive_jit_text(&doc2));
        assert_ne!(h1, h2);
        let (q2, s2) = quantize_f32_to_i8(&vec![0.8f32; 16]);
        let e2 = SessionEntry {
            file_id: 42,
            approx_bytes: estimate_entry_bytes(&doc2, q2.len()),
            doc_meta: doc2,
            text_hash: h2,
            quantized_vec: q2,
            scale: s2,
        };
        let (_, total2, _) = mgr.commit_append_entries(&sid, epoch, vec![e2]).unwrap();
        assert_eq!(total2, 1);
    }

    #[test]
    fn test_in_flight_ops_exempts_idle_sweeper_and_30min_hard_reap() {
        let mgr = ClusterPrewarmSessionManager::with_limits(
            MAX_SESSION_ITEMS,
            MAX_SESSION_BYTES,
            Duration::from_secs(300),
            Duration::from_secs(1800),
        );
        let (sid, epoch) = mgr.create_session("gemma_unified".into(), 16);
        let (_, _, _, guard, cancel_flag, _) = mgr.begin_append(&sid, Some(epoch)).unwrap();

        // 400s (> 300s idle TTL) 但 in_flight_ops == 1：豁免清扫！
        let t_400s = Instant::now() + Duration::from_secs(400);
        assert_eq!(mgr.sweep_expired_at(t_400s), 0);
        assert!(!cancel_flag.load(Ordering::SeqCst));

        // 1900s (> 1800s 硬上限)：即使 in_flight_ops > 0 亦无条件强制回收！
        let t_1900s = Instant::now() + Duration::from_secs(1900);
        assert_eq!(mgr.sweep_expired_at(t_1900s), 1);
        assert!(cancel_flag.load(Ordering::SeqCst));
        drop(guard);
    }

    #[test]
    fn test_capacity_bytes_first_hit_wins_and_completed_slot_not_preempted_by_create() {
        // 设置极小字节上限验证先到先拒 MAX_SESSION_BYTES
        let mgr = ClusterPrewarmSessionManager::with_limits(
            100_000,
            512,
            Duration::from_secs(300),
            Duration::from_secs(1800),
        );
        let (sid1, ep1) = mgr.create_session("gemma_unified".into(), 768);
        let doc = make_doc("fp-big", Some("text"));
        let (q, s) = quantize_f32_to_i8(&vec![1.0f32; 768]);
        let entry = SessionEntry {
            file_id: 1,
            approx_bytes: estimate_entry_bytes(&doc, q.len()),
            doc_meta: doc,
            text_hash: 1,
            quantized_vec: q,
            scale: s,
        };
        assert!(matches!(
            mgr.commit_append_entries(&sid1, ep1, vec![entry]),
            Err(SessionError::CapacityExceeded { .. })
        ));

        // 模拟 sid1 完成进入 Completed 结果槽，随后 create 新会话不抢占 sid1 的 Completed 结果槽
        mgr.finish_run_completed(
            &sid1,
            ep1,
            SearchClusterResponse {
                success: true,
                result: None,
                cache_key: None,
                cache_hit: None,
                cache_miss: None,
                skipped: None,
                reason: None,
                gemma_text_state: None,
                partial_timeout: None,
                jit_progress: None,
                error: None,
            },
        );
        let (sid2, _ep2) = mgr.create_session("gemma_unified".into(), 768);
        assert_ne!(sid1, sid2);
        assert!(mgr.get_completed_result(&sid1).is_some());
    }

    #[test]
    fn test_50k_x_768d_synthetic_session_resident_under_48mb() {
        let mgr = ClusterPrewarmSessionManager::new();
        let (sid, epoch) = mgr.create_session("gemma_unified".into(), 768);
        let base_vec: Vec<f32> = (0..768).map(|i| ((i as f32) * 0.05).cos()).collect();
        let (base_q, base_s) = quantize_f32_to_i8(&base_vec);

        let batch_size = 500;
        let total_files = 50_000;
        let mut total_quantized_bytes = 0usize;
        for chunk_start in (0..total_files).step_by(batch_size) {
            let mut batch = Vec::with_capacity(batch_size);
            for i in chunk_start..(chunk_start + batch_size) {
                let doc = omni_pro::search::ClusterDocument {
                    fingerprint: format!("fp{:06}", i),
                    embedding: Vec::new(),
                    keywords: Vec::new(),
                    embedding_text: None,
                    prefer_embedding_text: false,
                    file_category: None,
                    attribute_keywords: Vec::new(),
                    hypernym_paths: Vec::new(),
                    file_centroid_embedding: None,
                    file_fingerprints: None,
                };
                let q = base_q.clone();
                total_quantized_bytes += q.len();
                batch.push(SessionEntry {
                    file_id: i as i64,
                    approx_bytes: estimate_entry_bytes(&doc, q.len()),
                    doc_meta: doc,
                    text_hash: i as u64,
                    quantized_vec: q,
                    scale: base_s,
                });
            }
            mgr.commit_append_entries(&sid, epoch, batch).unwrap();
        }

        let (_, status, count, approx_bytes) = mgr.active_status().unwrap();
        assert_eq!(status, SessionStatus::Appending);
        assert_eq!(count, 50_000);
        // 50,000 × 768 bytes = 38.4MB <= 48MB 常驻预算
        let resident_mb = (total_quantized_bytes as f64) / (1024.0 * 1024.0);
        let total_approx_mb = (approx_bytes as f64) / (1024.0 * 1024.0);
        assert!(
            resident_mb <= 48.0,
            "50k×768d i8 quantized resident {:.2}MB > 48MB",
            resident_mb
        );
        assert!(
            total_approx_mb <= 80.0,
            "50k×768d total session approx {:.2}MB > 80MB",
            total_approx_mb
        );
    }
}
