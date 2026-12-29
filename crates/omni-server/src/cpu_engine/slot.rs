use super::active_guard::ActiveTaskGuard;
use super::circuit_breaker::{get_default_run_dir, get_os_boot_id, CircuitBreakerManager};
use super::generator::{CpuGenerator, CpuGeneratorConfig, GenerationOutput, PocketCpuGenerator};
use super::memory::{preflight_cold_load, preflight_hot_infer, MemoryGateError};
use super::types::{
    AdmissionState, CpuSessionSnapshot, SessionDrainResponse,
    SessionLifecycle, SessionPreheatResponse, TokenizeResponse,
};
use axum::http::StatusCode;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Notify};
use tracing::{error, info, warn};

/// 全局生成活跃计数（核心生命线检索侧读取此计数：> 0 时生成侧主动让出 CPU）
pub static GLOBAL_GENERATION_ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// 查询当前是否处于生成式活跃状态
pub fn is_generation_active() -> bool {
    GLOBAL_GENERATION_ACTIVE.load(Ordering::Relaxed) > 0
}

/// 单飞加载等待队列上限 (8 个等待请求)
pub const MAX_WAIT_QUEUE_CAPACITY: usize = 8;

/// 单会话预估内存开销（~380MB 驻留，峰值 ~450MB）
pub const ESTIMATED_RESIDENT_BYTES: u64 = 380 * 1024 * 1024;
pub const ESTIMATED_PEAK_RSS_BYTES: u64 = 450 * 1024 * 1024;

pub struct CpuSlot {
    lifecycle: Arc<RwLock<SessionLifecycle>>,
    admission: Arc<RwLock<AdmissionState>>,
    active_tasks: Arc<AtomicUsize>,
    session_epoch: Arc<AtomicU64>,
    last_active_at: Arc<RwLock<Instant>>,
    last_active_timestamp: Arc<AtomicU64>,
    notify_drain: Arc<Notify>,
    circuit_breaker: Arc<CircuitBreakerManager>,
    generator: Arc<RwLock<Option<Arc<dyn CpuGenerator>>>>,
    // 独立常驻分词器（保证 POST /v1/tokenize 绝不触发模型加载）；
    // None 表示分词资产尚未装载：此时分词端点必须显式报未就绪，严禁回退假词表。
    standalone_tokenizer: Arc<RwLock<Option<Arc<dyn CpuGenerator>>>>,
    // 单飞加载信道与并发排队计数
    load_tx: Arc<Mutex<Option<broadcast::Sender<Result<(), String>>>>>,
    wait_queue_count: Arc<AtomicUsize>,
    model_dir: Arc<RwLock<Option<PathBuf>>>,
    // 注入 Panic 触发器（仅测试构建可用；生产构建不得存在可触发的 panic 注入点）
    #[cfg(test)]
    pub inject_panic: AtomicBool,
}

impl CpuSlot {
    pub fn new(run_dir: Option<PathBuf>, model_dir: Option<PathBuf>) -> Self {
        let run_dir = run_dir.unwrap_or_else(get_default_run_dir);
        let circuit_breaker = Arc::new(CircuitBreakerManager::new(run_dir));
        let boot_id = get_os_boot_id();
        let pid = std::process::id();
        
        // 启动时崩溃标记交叉核验与对账
        let crash_count = circuit_breaker.check_and_recover_on_startup(&boot_id, pid);
        let initial_lifecycle = if crash_count >= 2 {
            warn!("启动检查：检测到底层连续崩溃 2 次，CPU 会话直接锁定为 Failed(CRASH_LOOP)");
            SessionLifecycle::Failed("CRASH_LOOP".to_string())
        } else if model_dir.is_none() {
            // 依赖前置化：模型未配置/未挂载属确定性失败，严禁进入假 Ready
            SessionLifecycle::Failed("MODEL_UNMOUNTED".to_string())
        } else {
            SessionLifecycle::Unloaded
        };

        let now_ms = omni_core::monotonic_anchor_now_ms();

        Self {
            lifecycle: Arc::new(RwLock::new(initial_lifecycle)),
            admission: Arc::new(RwLock::new(AdmissionState::Accepting)),
            active_tasks: Arc::new(AtomicUsize::new(0)),
            session_epoch: Arc::new(AtomicU64::new(1)),
            last_active_at: Arc::new(RwLock::new(Instant::now())),
            last_active_timestamp: Arc::new(AtomicU64::new(now_ms)),
            notify_drain: Arc::new(Notify::new()),
            circuit_breaker,
            generator: Arc::new(RwLock::new(None)),
            standalone_tokenizer: Arc::new(RwLock::new(None)),
            load_tx: Arc::new(Mutex::new(None)),
            wait_queue_count: Arc::new(AtomicUsize::new(0)),
            model_dir: Arc::new(RwLock::new(model_dir)),
            #[cfg(test)]
            inject_panic: AtomicBool::new(false),
        }
    }

    /// 返回单调锚定毫秒级最后活跃时间戳（供 OmniSessionVault LRU 排序）
    pub fn last_active_ms(&self) -> u64 {
        self.last_active_timestamp.load(Ordering::Relaxed)
    }

    /// 将当前 CpuSlot 桥接注册到全局 `OmniSessionVault` (`llm_pocket_cpu`, tier3, cpu, 380MB)
    pub fn register_vault_slot(self: &Arc<Self>) {
        let slot_inspect = Arc::clone(self);
        let slot_evict = Arc::clone(self);
        omni_core::ClosureVaultSlot::register(
            "llm_pocket_cpu",
            "tier3",
            "cpu",
            380,
            move || {
                let lc = slot_inspect
                    .lifecycle
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let loaded = matches!(lc, SessionLifecycle::Ready | SessionLifecycle::Evicting);
                let active = slot_inspect.active_tasks.load(Ordering::SeqCst);
                (loaded, active)
            },
            move || slot_evict.try_evict_if_idle(),
        );
    }

    /// 获取状态快照（GET /v1/health 消费）
    pub fn get_snapshot(&self) -> CpuSessionSnapshot {
        let lifecycle = self
            .lifecycle
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let admission = *self.admission.read().unwrap_or_else(|e| e.into_inner());
        let active_tasks = self.active_tasks.load(Ordering::SeqCst);
        let session_epoch = self.session_epoch.load(Ordering::SeqCst);
        let last_active = self.last_active_timestamp.load(Ordering::Relaxed);
        let crash_count = self.circuit_breaker.load_state().crash_count;
        let is_loaded = matches!(lifecycle, SessionLifecycle::Ready);

        CpuSessionSnapshot {
            lifecycle,
            admission,
            model_id: "pocket-cpu-int8".to_string(),
            resident_bytes: if is_loaded { ESTIMATED_RESIDENT_BYTES } else { 0 },
            peak_rss_bytes: if is_loaded { ESTIMATED_PEAK_RSS_BYTES } else { 0 },
            active_tasks,
            last_active_timestamp: last_active,
            crash_count,
            session_epoch,
        }
    }

    /// 尝试准入任务并获取租约守卫（同锁临界区核验；Evicting/Loading 期间有界等待复位/发布）
    pub fn try_begin_task(&self) -> Result<ActiveTaskGuard, (StatusCode, &'static str)> {
        let deadline = Instant::now() + Duration::from_millis(150);
        loop {
            // 统一锁序：先 lifecycle 再 admission，防止与 Evicting 切态竞态
            let lc_guard = self.lifecycle.read().map_err(|_| {
                (StatusCode::INTERNAL_SERVER_ERROR, "ENGINE_FAILED")
            })?;
            let adm_guard = self.admission.read().map_err(|_| {
                (StatusCode::INTERNAL_SERVER_ERROR, "ENGINE_FAILED")
            })?;

            if *adm_guard != AdmissionState::Accepting {
                return Err((StatusCode::SERVICE_UNAVAILABLE, "ENGINE_NOT_READY"));
            }

            match &*lc_guard {
                SessionLifecycle::Ready => {
                    if preflight_hot_infer().is_err() {
                        return Err((StatusCode::SERVICE_UNAVAILABLE, "LOW_MEMORY"));
                    }
                    let epoch = self.session_epoch.load(Ordering::SeqCst);
                    let guard = ActiveTaskGuard::new(
                        Arc::clone(&self.active_tasks),
                        Arc::clone(&self.notify_drain),
                        epoch,
                    );
                    drop(adm_guard);
                    drop(lc_guard);
                    self.touch_active();
                    return Ok(guard);
                }
                SessionLifecycle::Evicting | SessionLifecycle::Loading => {
                    drop(adm_guard);
                    drop(lc_guard);
                    if Instant::now() >= deadline {
                        return Err((StatusCode::SERVICE_UNAVAILABLE, "MODEL_UNLOADED"));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                SessionLifecycle::Failed(reason) => {
                    if reason == "CRASH_LOOP" {
                        return Err((StatusCode::INTERNAL_SERVER_ERROR, "ENGINE_CRASHED"));
                    } else {
                        return Err((StatusCode::INTERNAL_SERVER_ERROR, "ENGINE_FAILED"));
                    }
                }
                _ => return Err((StatusCode::SERVICE_UNAVAILABLE, "MODEL_UNLOADED")),
            }
        }
    }

    fn touch_active(&self) {
        if let Ok(mut t) = self.last_active_at.write() {
            *t = Instant::now();
        }
        self.last_active_timestamp
            .store(omni_core::monotonic_anchor_now_ms(), Ordering::Relaxed);
    }

    /// 显式预热或单飞按需加载 (POST /v1/engines/cpu/session)
    pub async fn preheat(&self, reset_crash: bool) -> Result<SessionPreheatResponse, (StatusCode, String)> {
        // 1. 如果处于 CRASH_LOOP，只有显式重置才允许解除熔断
        if self.circuit_breaker.is_crash_loop() {
            if reset_crash {
                self.circuit_breaker.clear_crash_count_on_preheat();
                *self.lifecycle.write().unwrap() = SessionLifecycle::Unloaded;
            } else {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "引擎处于 CRASH_LOOP 熔断状态；必须确认重置后方可预热".to_string(),
                ));
            }
        }

        // 2. 检查当前生命周期
        {
            let current = self.lifecycle.read().unwrap().clone();
            if let SessionLifecycle::Ready = current {
                return Ok(SessionPreheatResponse {
                    ok: true,
                    lifecycle: SessionLifecycle::Ready,
                    admission: *self.admission.read().unwrap(),
                    resident_bytes: ESTIMATED_RESIDENT_BYTES,
                    model_id: "pocket-cpu-int8".to_string(),
                });
            }
        }

        // 3. 单飞排队机制 (Single-Flight Load)
        let mut rx = {
            let mut guard = self.load_tx.lock().unwrap();
            if let Some(ref tx) = *guard {
                // 队列容量满载保护 (超过 8 个等待者拒绝并返回 QUEUE_FULL)
                let current_waiters = self.wait_queue_count.fetch_add(1, Ordering::SeqCst);
                if current_waiters >= MAX_WAIT_QUEUE_CAPACITY {
                    self.wait_queue_count.fetch_sub(1, Ordering::SeqCst);
                    return Err((StatusCode::TOO_MANY_REQUESTS, "QUEUE_FULL".to_string()));
                }
                Some(tx.subscribe())
            } else {
                // 当前是首个请求，发起加载
                let (tx, _rx) = broadcast::channel(16);
                *guard = Some(tx);
                None
            }
        };

        if let Some(ref mut receiver) = rx {
            // 排队等待首个加载完成
            let result = receiver.recv().await;
            self.wait_queue_count.fetch_sub(1, Ordering::SeqCst);
            match result {
                Ok(Ok(())) => {
                    return Ok(SessionPreheatResponse {
                        ok: true,
                        lifecycle: SessionLifecycle::Ready,
                        admission: *self.admission.read().unwrap(),
                        resident_bytes: ESTIMATED_RESIDENT_BYTES,
                        model_id: "pocket-cpu-int8".to_string(),
                    });
                }
                Ok(Err(err)) => return Err((StatusCode::INTERNAL_SERVER_ERROR, err)),
                Err(_) => {
                    return Err((
                        StatusCode::SERVICE_UNAVAILABLE,
                        "等待模型加载时信道中断".to_string(),
                    ))
                }
            }
        }

        // 4. 执行底层实际加载流程
        let load_res = self.perform_actual_load().await;

        // 广播通知等待队列并清理 sender
        {
            let mut guard = self.load_tx.lock().unwrap();
            if let Some(tx) = guard.take() {
                let _ = tx.send(load_res.clone());
            }
        }

        match load_res {
            Ok(()) => Ok(SessionPreheatResponse {
                ok: true,
                lifecycle: SessionLifecycle::Ready,
                admission: *self.admission.read().unwrap(),
                resident_bytes: ESTIMATED_RESIDENT_BYTES,
                model_id: "pocket-cpu-int8".to_string(),
            }),
            Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e)),
        }
    }

    async fn perform_actual_load(&self) -> Result<(), String> {
        // 冷启动内存门限核验：探测失败必须显式失败，严禁按假 4GB 放行
        match preflight_cold_load(ESTIMATED_PEAK_RSS_BYTES, ESTIMATED_RESIDENT_BYTES) {
            Ok(_) => {}
            Err(MemoryGateError::Insufficient { available, floor }) => {
                let msg = format!(
                    "可用物理内存不足 (当前: {}MB, 门限: {}MB)",
                    available / 1024 / 1024,
                    floor / 1024 / 1024
                );
                *self.lifecycle.write().unwrap() =
                    SessionLifecycle::Failed("LOW_MEMORY".to_string());
                return Err(msg);
            }
            Err(MemoryGateError::ProbeFailed(reason)) => {
                *self.lifecycle.write().unwrap() =
                    SessionLifecycle::Failed("MEMORY_PROBE_FAILED".to_string());
                return Err(format!("MEMORY_PROBE_FAILED: {reason}"));
            }
        }

        let target_dir = {
            let dir_guard = self.model_dir.read().unwrap_or_else(|e| e.into_inner());
            dir_guard.clone()
        };
        let start_epoch = {
            let mut lc = self.lifecycle.write().unwrap_or_else(|e| e.into_inner());
            *lc = SessionLifecycle::Loading;
            self.session_epoch.fetch_add(1, Ordering::SeqCst) + 1
        };
        let boot_id = get_os_boot_id();
        let pid = std::process::id();

        // 写入 .inflight 崩溃标记
        let _ = self.circuit_breaker.write_inflight(pid, &boot_id, start_epoch);

        // 加载模型与分词器 (受控 1~4 线程)，阻塞权重加载下沉 spawn_blocking（锁外加载）
        let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let num_threads = std::cmp::min(std::cmp::max(cpus.saturating_sub(1), 1), 4);
        let gen: Arc<dyn CpuGenerator> = match target_dir.clone() {
            Some(dir_owned) => {
                match tokio::task::spawn_blocking(move || {
                    PocketCpuGenerator::load_from_dir(&dir_owned, num_threads)
                })
                .await
                {
                    Ok(Ok(g)) => Arc::new(g),
                    Ok(Err(e)) => {
                        self.circuit_breaker.remove_inflight();
                        *self.lifecycle.write().unwrap_or_else(|p| p.into_inner()) =
                            SessionLifecycle::Failed(e.clone());
                        return Err(e);
                    }
                    Err(join_err) => {
                        let msg = format!("Pocket CPU 加载任务异常: {}", join_err);
                        self.circuit_breaker.remove_inflight();
                        *self.lifecycle.write().unwrap_or_else(|p| p.into_inner()) =
                            SessionLifecycle::Failed(msg.clone());
                        return Err(msg);
                    }
                }
            }
            None => {
                // 模型未配置/未挂载：确定性失败，严禁以测试桩冒充就绪
                self.circuit_breaker.remove_inflight();
                *self.lifecycle.write().unwrap_or_else(|p| p.into_inner()) =
                    SessionLifecycle::Failed("MODEL_UNMOUNTED".to_string());
                return Err("MODEL_UNMOUNTED: CPU 模型目录未挂载".to_string());
            }
        };

        // 短写锁复核发布：若在途期间 session_epoch 变更（如 refresh_mount_dir / 并发卸载），
        // 严禁把旧代会话发布为 Ready，必须复位 Unloaded 并向 load_tx 广播 Err("LOAD_SUPERSEDED")。
        let superseded = {
            let mut lc = self.lifecycle.write().unwrap_or_else(|e| e.into_inner());
            let current_dir = self.model_dir.read().unwrap_or_else(|e| e.into_inner()).clone();
            if self.session_epoch.load(Ordering::SeqCst) != start_epoch || current_dir != target_dir {
                if matches!(*lc, SessionLifecycle::Loading) {
                    *lc = if current_dir.is_none() {
                        SessionLifecycle::Failed("MODEL_UNMOUNTED".to_string())
                    } else {
                        SessionLifecycle::Unloaded
                    };
                }
                true
            } else {
                *self.generator.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&gen));
                *self.standalone_tokenizer.write().unwrap_or_else(|e| e.into_inner()) =
                    Some(Arc::clone(&gen));
                *lc = SessionLifecycle::Ready;
                *self.admission.write().unwrap_or_else(|e| e.into_inner()) =
                    AdmissionState::Accepting;
                false
            }
        };

        if superseded {
            // 锁外析构过期会话
            let _ = gen.drop_session();
            drop(gen);
            self.circuit_breaker.remove_inflight();
            warn!(
                "Pocket CPU preheat 被并发目录切换/卸载取代 (start_epoch={})，复位 Unloaded 并广播 Err",
                start_epoch
            );
            return Err("LOAD_SUPERSEDED: 模型挂载目录或会话代际已在加载期间变更".to_string());
        }

        self.touch_active();
        info!("Pocket CPU Session 已成功进入 Ready 状态 (epoch: {})", start_epoch);
        Ok(())
    }

    /// 非破坏性空闲休眠卸载（供 OmniSessionVault 与 DELETE /v1/modules/pocket-cpu-int8-onnx/session 调用）：
    /// - 写锁切 `Evicting` 并校验 `active_tasks == 0`，取出 `generator`；
    /// - 锁外执行 `gen.drop_session()` 并挂载 `Drop` RAII 守卫：
    ///   - 正常返回 `true`：置 `Unloaded`、递增 `session_epoch`、CAS 保留 `Accepting`（不覆盖 `Draining`/`Closed`）；
    ///   - 返回 `false`：放回 `Arc` 复位 `Ready`、不增 `session_epoch`、返 `Err(1)` (`SkippedBusy`)；
    ///   - 发生 panic 或锁中毒：置 `Failed`、清 `generator`、绝不回落 `Accepting`。
    pub fn try_evict_if_idle(&self) -> Result<bool, usize> {
        let taken: Arc<dyn CpuGenerator> = {
            let mut lc = match self.lifecycle.write() {
                Ok(g) => g,
                Err(poisoned) => {
                    let mut g = poisoned.into_inner();
                    *g = SessionLifecycle::Failed("LIFECYCLE_LOCK_POISONED".to_string());
                    if let Ok(mut gen_g) = self.generator.write() {
                        *gen_g = None;
                    }
                    if let Ok(mut adm) = self.admission.write() {
                        *adm = AdmissionState::Closed;
                    }
                    return Err(0);
                }
            };
            if !matches!(*lc, SessionLifecycle::Ready) {
                return Ok(false);
            }
            let active = self.active_tasks.load(Ordering::SeqCst);
            if active > 0 {
                return Err(active);
            }
            let gen_opt = match self.generator.write() {
                Ok(mut g) => g.take(),
                Err(poisoned) => {
                    let mut g = poisoned.into_inner();
                    *g = None;
                    *lc = SessionLifecycle::Failed("GENERATOR_LOCK_POISONED".to_string());
                    if let Ok(mut adm) = self.admission.write() {
                        *adm = AdmissionState::Closed;
                    }
                    return Err(0);
                }
            };
            let Some(gen_arc) = gen_opt else {
                *lc = SessionLifecycle::Unloaded;
                return Ok(false);
            };
            *lc = SessionLifecycle::Evicting;
            gen_arc
        };

        struct CpuSlotEvictGuard<'a> {
            slot: &'a CpuSlot,
            committed: bool,
        }
        impl Drop for CpuSlotEvictGuard<'_> {
            fn drop(&mut self) {
                if self.committed {
                    return;
                }
                // 异常 unwind / panic 路径：严禁回落 Accepting，必须置 Failed 并清空 generator
                error!("CpuSlot 卸载守卫触发异常恢复：置 Failed 并封闭准入，禁止静默回落 Accepting");
                let mut lc = self
                    .slot
                    .lifecycle
                    .write()
                    .unwrap_or_else(|p| p.into_inner());
                *lc = SessionLifecycle::Failed("EVICT_PANIC_OR_POISONED".to_string());
                let mut gen_g = self
                    .slot
                    .generator
                    .write()
                    .unwrap_or_else(|p| p.into_inner());
                *gen_g = None;
                let mut adm = self
                    .slot
                    .admission
                    .write()
                    .unwrap_or_else(|p| p.into_inner());
                *adm = AdmissionState::Closed;
                self.slot.circuit_breaker.remove_inflight();
            }
        }

        let mut guard = CpuSlotEvictGuard {
            slot: self,
            committed: false,
        };

        // 锁外执行底层会话释放
        let dropped = taken.drop_session();

        // 复核锁健康并提交状态
        let lc_res = self.lifecycle.write();
        let gen_res = self.generator.write();
        let adm_res = self.admission.write();
        if lc_res.is_err() || gen_res.is_err() || adm_res.is_err() {
            // 锁中毒路径：交由 guard Drop（或直接置 Failed + Closed）
            return Err(0);
        }
        let mut lc = lc_res.unwrap();
        let mut gen_g = gen_res.unwrap();
        let adm = adm_res.unwrap();

        if dropped {
            // 仅当未进入 Draining/Closed 时保持既有准入态（不覆盖 Draining/Closed）
            let _ = *adm;
            if matches!(*lc, SessionLifecycle::Evicting) {
                *lc = SessionLifecycle::Unloaded;
            }
            drop(adm);
            drop(gen_g);
            drop(lc);
            drop(taken);
            omni_core::reclaim_os_memory();
            self.circuit_breaker.remove_inflight();
            self.session_epoch.fetch_add(1, Ordering::SeqCst);
            guard.committed = true;
            Ok(true)
        } else {
            // drop_session 返回 false（正忙或拒释）：放回 Arc 复位 Ready，不增 epoch，不覆盖 Draining/Closed
            *gen_g = Some(taken);
            if matches!(*lc, SessionLifecycle::Evicting) {
                *lc = SessionLifecycle::Ready;
            }
            let _ = *adm;
            guard.committed = true;
            Err(1)
        }
    }

    /// 休眠式卸载（供 `DELETE /v1/modules/pocket-cpu-int8-onnx/session` 调用）：
    /// 有界等待在途任务清零后执行 `try_evict_if_idle()`，保持 `AdmissionState::Accepting` 以便后续按需重新预热。
    pub async fn hibernate(
        &self,
        wait_drain_ms: u64,
    ) -> Result<SessionDrainResponse, (StatusCode, String)> {
        let start = Instant::now();
        let timeout = Duration::from_millis(wait_drain_ms);
        let mut drained = false;

        loop {
            if self.active_tasks.load(Ordering::SeqCst) == 0 {
                drained = true;
                break;
            }
            if start.elapsed() >= timeout {
                warn!(
                    "Hibernate 排空超时 ({}ms)，当前仍有 {} 个任务在途",
                    wait_drain_ms,
                    self.active_tasks.load(Ordering::SeqCst)
                );
                break;
            }
            tokio::select! {
                _ = self.notify_drain.notified() => {},
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }

        match self.try_evict_if_idle() {
            Ok(evicted) => Ok(SessionDrainResponse {
                ok: true,
                lifecycle: self
                    .lifecycle
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
                drained,
                released_bytes: if evicted { ESTIMATED_RESIDENT_BYTES } else { 0 },
            }),
            Err(busy) => Ok(SessionDrainResponse {
                ok: false,
                lifecycle: self
                    .lifecycle
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
                drained: busy == 0,
                released_bytes: 0,
            }),
        }
    }

    /// 热切槽挂载目录刷新（供 `/api/v1/assets/reload` 调用）：
    /// - 无论当前是否 Ready，只要目录变更即递增 `session_epoch`（使在途 `preheat` 失效复位 `Unloaded` 并广播 `Err`）；
    /// - 清空 `standalone_tokenizer`；
    /// - 若当前 `Ready` 且目录变更，先执行休眠卸载释放旧目录权重句柄。
    pub fn refresh_mount_dir(&self, new_dir: Option<PathBuf>) -> bool {
        let changed = {
            let mut dir_g = self.model_dir.write().unwrap_or_else(|e| e.into_inner());
            if *dir_g != new_dir {
                *dir_g = new_dir.clone();
                true
            } else {
                false
            }
        };

        // 无论目录是否变更，刷新均清理独立分词器缓存避免读到旧挂载目录分词器
        *self
            .standalone_tokenizer
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;

        if !changed {
            return false;
        }

        // 先递增 session_epoch，确保在途 preheat 写回阶段必定触发 LOAD_SUPERSEDED
        self.session_epoch.fetch_add(1, Ordering::SeqCst);

        let cur_lc = self
            .lifecycle
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if matches!(cur_lc, SessionLifecycle::Ready) {
            let _ = self.try_evict_if_idle();
        }

        let mut lc = self.lifecycle.write().unwrap_or_else(|e| e.into_inner());
        if new_dir.is_none() {
            if !matches!(*lc, SessionLifecycle::Loading | SessionLifecycle::Draining) {
                *lc = SessionLifecycle::Failed("MODEL_UNMOUNTED".to_string());
            }
        } else if matches!(*lc, SessionLifecycle::Failed(ref r) if r == "MODEL_UNMOUNTED") {
            *lc = SessionLifecycle::Unloaded;
        }

        true
    }

    /// 资源销毁与排空 (DELETE /v1/engines/cpu/session?wait_drain_ms=N)
    pub async fn drain(&self, wait_drain_ms: u64) -> Result<SessionDrainResponse, (StatusCode, String)> {
        // 1. 关闭准入，转入 Draining
        *self.admission.write().unwrap() = AdmissionState::Draining;
        *self.lifecycle.write().unwrap() = SessionLifecycle::Draining;

        // 2. 等待活跃任务清零或超时
        let start = Instant::now();
        let timeout = Duration::from_millis(wait_drain_ms);
        let mut drained = false;

        loop {
            if self.active_tasks.load(Ordering::SeqCst) == 0 {
                drained = true;
                break;
            }
            if start.elapsed() >= timeout {
                warn!("Drain 排空超时 ({}ms)，当前仍有 {} 个任务在途", wait_drain_ms, self.active_tasks.load(Ordering::SeqCst));
                break;
            }
            tokio::select! {
                _ = self.notify_drain.notified() => {},
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }

        // 3. 释放底层资源并删除 inflight
        *self.generator.write().unwrap() = None;
        *self.lifecycle.write().unwrap() = SessionLifecycle::Unloaded;
        *self.admission.write().unwrap() = AdmissionState::Closed;
        self.circuit_breaker.remove_inflight();
        self.session_epoch.fetch_add(1, Ordering::SeqCst);

        Ok(SessionDrainResponse {
            ok: true,
            lifecycle: SessionLifecycle::Unloaded,
            drained,
            released_bytes: ESTIMATED_RESIDENT_BYTES,
        })
    }

    /// TTL 自动回收检查：active_tasks == 0 && Accepting && 超时 -> 安全卸载
    pub fn check_ttl_eviction(&self, timeout: Duration) -> bool {
        if self.active_tasks.load(Ordering::SeqCst) > 0 {
            return false;
        }
        if *self.admission.read().unwrap() != AdmissionState::Accepting {
            return false;
        }
        if !matches!(*self.lifecycle.read().unwrap(), SessionLifecycle::Ready) {
            return false;
        }

        let elapsed = self.last_active_at.read().unwrap().elapsed();
        if elapsed >= timeout {
            info!("CPU Session 空闲超出 TTL ({:?})，执行自动卸载释放内存", timeout);
            *self.generator.write().unwrap() = None;
            *self.lifecycle.write().unwrap() = SessionLifecycle::Unloaded;
            self.circuit_breaker.remove_inflight();
            self.session_epoch.fetch_add(1, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    /// 独立分词处理 (POST /v1/tokenize)：常驻轻量分词器，绝不隐式加载模型
    pub fn tokenize(&self, texts: &[String]) -> Result<TokenizeResponse, (StatusCode, String)> {
        // 请求体大小硬门限：条目 <= 100，总字符数 <= 65536
        if texts.len() > 100 {
            return Err((StatusCode::PAYLOAD_TOO_LARGE, "分词文本条目数超出限制 (最大 100)".to_string()));
        }
        let total_chars: usize = texts.iter().map(|s| s.len()).sum();
        if total_chars > 64 * 1024 {
            return Err((StatusCode::PAYLOAD_TOO_LARGE, "分词文本总长度超出 64KB 上限".to_string()));
        }

        let mut all_tokens = Vec::with_capacity(texts.len());
        let mut counts = Vec::with_capacity(texts.len());
        let mut total_tokens = 0;

        let tok_gen: Arc<dyn CpuGenerator> =
            if let Some(gen) = self.generator.read().unwrap().as_ref() {
                Arc::clone(gen)
            } else if let Some(dir) = self.model_dir.read().unwrap_or_else(|e| e.into_inner()).clone() {
                // 惰性装载：只加载分词器，绝不隐式加载模型；装载失败必须显式报未就绪
                let mut guard = self.standalone_tokenizer.write().unwrap();
                if guard.is_none() {
                    if let Some(tok) = PocketCpuGenerator::load_tokenizer_only(&dir) {
                        *guard = Some(Arc::new(PocketCpuGenerator::new_with_tokenizer(tok)));
                    }
                }
                match guard.as_ref() {
                    Some(g) => Arc::clone(g),
                    None => {
                        return Err((
                            StatusCode::CONFLICT,
                            "ENGINE_NOT_READY: 分词器资产缺失或解析失败，禁止回退假词表"
                                .to_string(),
                        ))
                    }
                }
            } else {
                return Err((
                    StatusCode::CONFLICT,
                    "ENGINE_NOT_READY: CPU 模型目录未挂载，分词器不可用".to_string(),
                ));
            };

        for text in texts {
            let tokens = tok_gen
                .tokenize(text)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
            total_tokens += tokens.len();
            counts.push(tokens.len());
            all_tokens.push(tokens);
        }

        Ok(TokenizeResponse {
            tokens: all_tokens,
            counts,
            total_tokens,
        })
    }

    /// 对话生成执行 (带 catch_unwind 隔离)
    pub fn execute_generate(
        &self,
        prompt_tokens: &[u32],
        config: &CpuGeneratorConfig,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<GenerationOutput, (StatusCode, String)> {
        let gen = {
            let guard = self.generator.read().unwrap();
            guard.as_ref().cloned()
        };

        let generator = match gen {
            Some(g) => g,
            None => return Err((StatusCode::SERVICE_UNAVAILABLE, "MODEL_UNLOADED".to_string())),
        };

        // G-06: 强制使用 std::panic::catch_unwind 进行 Panic 隔离
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            #[cfg(test)]
            if self.inject_panic.load(Ordering::SeqCst) {
                panic!("Simulated critical Rust panic inside execute_generate");
            }
            generator.generate(prompt_tokens, config, cancel)
        }));

        match result {
            Ok(Ok(output)) => {
                self.touch_active();
                Ok(output)
            }
            Ok(Err(err)) => Err((StatusCode::BAD_REQUEST, err)),
            Err(panic_err) => {
                error!("捕获到底层算子 Rust Panic，正在隔离释放 Session: {:?}", panic_err);
                // 彻底释放 Slot
                *self.generator.write().unwrap() = None;
                *self.lifecycle.write().unwrap() = SessionLifecycle::Failed("RUST_PANIC".to_string());
                self.circuit_breaker.remove_inflight();
                Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "底层推理算子发生 Panic，已安全隔离".to_string(),
                ))
            }
        }
    }

    /// 注入 Panic 触发（仅测试构建可用）
    #[cfg(test)]
    pub fn set_inject_panic_for_test(&self, inject: bool) {
        self.inject_panic.store(inject, Ordering::SeqCst);
    }

    /// 仅测试构建：直接注入桩生成器并置 Ready，用于验证 Drain/TTL/Panic 等会话语义。
    /// 生产构建不存在此入口，也不存在任何桩生成器。
    #[cfg(test)]
    pub fn new_test_ready(run_dir: Option<PathBuf>) -> Self {
        let slot = Self::new(run_dir, None);
        let stub: Arc<dyn CpuGenerator> = Arc::new(PocketCpuGenerator::new_test_stub());
        *slot.generator.write().unwrap() = Some(Arc::clone(&stub));
        *slot.standalone_tokenizer.write().unwrap() = Some(stub);
        *slot.lifecycle.write().unwrap() = SessionLifecycle::Ready;
        *slot.admission.write().unwrap() = AdmissionState::Accepting;
        slot
    }

    #[cfg(test)]
    pub fn new_test_with_custom_generator(
        run_dir: Option<PathBuf>,
        gen: Arc<dyn CpuGenerator>,
    ) -> Self {
        let slot = Self::new(run_dir, Some(PathBuf::from("/tmp/test-cpu-model")));
        *slot.generator.write().unwrap() = Some(Arc::clone(&gen));
        *slot.standalone_tokenizer.write().unwrap() = Some(gen);
        *slot.lifecycle.write().unwrap() = SessionLifecycle::Ready;
        *slot.admission.write().unwrap() = AdmissionState::Accepting;
        slot
    }
}

#[cfg(test)]
mod fault_injection_tests {
    use super::*;
    use crate::cpu_engine::types::FinishReason;

    struct FaultGen {
        drop_result: bool,
        panic_on_drop: bool,
    }

    impl CpuGenerator for FaultGen {
        fn model_id(&self) -> &str {
            "fault-test-gen"
        }
        fn tokenize(&self, _text: &str) -> Result<Vec<u32>, String> {
            Ok(vec![1])
        }
        fn decode(&self, _tokens: &[u32]) -> Result<String, String> {
            Ok("ok".to_string())
        }
        fn generate(
            &self,
            _prompt_tokens: &[u32],
            _config: &CpuGeneratorConfig,
            _cancel: &AtomicBool,
        ) -> Result<GenerationOutput, String> {
            Ok(GenerationOutput {
                completion_tokens: vec![1],
                text: "ok".to_string(),
                finish_reason: FinishReason::Stop,
                prompt_tokens_count: 1,
                completion_tokens_count: 1,
            })
        }
        fn drop_session(&self) -> bool {
            if self.panic_on_drop {
                panic!("injected drop_session panic");
            }
            self.drop_result
        }
    }

    #[test]
    fn test_cpu_slot_drop_session_false_restores_ready_and_accepting() {
        let tmp = tempfile::tempdir().unwrap();
        let slot = CpuSlot::new_test_with_custom_generator(
            Some(tmp.path().to_path_buf()),
            Arc::new(FaultGen {
                drop_result: false,
                panic_on_drop: false,
            }),
        );
        let epoch_before = slot.get_snapshot().session_epoch;
        let res = slot.try_evict_if_idle();
        assert_eq!(res, Err(1), "drop_session()==false 应返回 SkippedBusy(Err(1))");
        let snap = slot.get_snapshot();
        assert_eq!(snap.lifecycle, SessionLifecycle::Ready, "必须复位 Ready");
        assert_eq!(snap.admission, AdmissionState::Accepting, "必须保持 Accepting");
        assert_eq!(snap.session_epoch, epoch_before, "失败卸载不得递增 session_epoch");
        assert!(slot.generator.read().unwrap().is_some(), "generator Arc 必须放回");
    }

    #[test]
    fn test_cpu_slot_drop_session_panic_marks_failed_and_closes_admission() {
        let tmp = tempfile::tempdir().unwrap();
        let slot = CpuSlot::new_test_with_custom_generator(
            Some(tmp.path().to_path_buf()),
            Arc::new(FaultGen {
                drop_result: true,
                panic_on_drop: true,
            }),
        );
        let panic_res = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let _ = slot.try_evict_if_idle();
        }));
        assert!(panic_res.is_err(), "注入 panic 应发生 unwind");
        let snap = slot.get_snapshot();
        assert!(
            matches!(snap.lifecycle, SessionLifecycle::Failed(_)),
            "panic 守卫必须置 Failed，实际: {:?}",
            snap.lifecycle
        );
        assert_eq!(
            snap.admission,
            AdmissionState::Closed,
            "panic 后严禁回落 Accepting"
        );
        assert!(
            slot.generator.read().unwrap().is_none(),
            "panic 后必须清空 generator"
        );
    }

    #[test]
    fn test_cpu_slot_refresh_mount_dir_bumps_epoch_and_clears_tokenizer() {
        let tmp = tempfile::tempdir().unwrap();
        let slot = CpuSlot::new_test_with_custom_generator(
            Some(tmp.path().to_path_buf()),
            Arc::new(FaultGen {
                drop_result: true,
                panic_on_drop: false,
            }),
        );
        let epoch_before = slot.get_snapshot().session_epoch;
        let changed = slot.refresh_mount_dir(Some(PathBuf::from("/tmp/new-cpu-model")));
        assert!(changed);
        let snap = slot.get_snapshot();
        assert!(
            snap.session_epoch > epoch_before,
            "目录变更必须递增 session_epoch"
        );
        assert_eq!(snap.lifecycle, SessionLifecycle::Unloaded);
        assert!(
            slot.standalone_tokenizer.read().unwrap().is_none(),
            "目录变更必须清空 standalone_tokenizer"
        );
    }
}
