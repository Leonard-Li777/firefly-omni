//! Deep Module 2: OmniSessionVault — 统一跨槽位会话托管与可证伪物理释放底座（Slice 3 · v1.8）
//!
//! 职责边界：
//! - 作为 `omni-core` 唯一驻留会话注册表与驱逐执行器（ResourceArbiter 拥有策略，OmniSessionVault 只做执行）。
//! - 严格按槽位独立锁（禁止全局大锁跨加载/卸载），用 `epoch` 单调代际 + `expected_epoch` 围栏杜绝误杀新加载会话。
//! - 原子状态迁移 `Ready -> Evicting` 前强校验 `strong_refs == 0`，在途推理持有引用时返回 `SkippedBusy`。
//! - 真实 OS 进程内存采样（Windows `GetProcessMemoryInfo` / Linux `smaps_rollup` / macOS fallback）+ `reclaim_os_memory()`，
//!   彻底取代静态常数谎报释放字节数。
//! - @pitfall: 任何驱逐路径严禁重置进程级粘滞门（`RUNTIME_INIT` / `DIRECTML_DISABLE_REASON` / `PINNED_DIRECTML` / `BIND_FAILED`），
//!   以守住 ADR-0091 / DEC-01 不变量。

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// 拓扑特权卸载永不放行的核心常驻槽位（即使调用方将其写入 allowed_slot_ids 也必须硬拒）
pub const NEVER_TOPOLOGY_EVICT_SLOTS: &[&str] = &["decision_student_cpu", "vision_gemma_aux"];

static MONOTONIC_ANCHOR: OnceLock<(u64, Instant)> = OnceLock::new();

/// 统一单调锚定时间源（毫秒级 Unix 时间戳，不受系统时钟回拨/NTP 跳变影响）
#[inline]
pub fn monotonic_anchor_now_ms() -> u64 {
    let (base_unix_ms, base_instant) = *MONOTONIC_ANCHOR.get_or_init(|| {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        (now_ms, Instant::now())
    });
    base_unix_ms.saturating_add(base_instant.elapsed().as_millis() as u64)
}

/// 槽位生命周期 4 态（与 Spec v1.8 §3.3 严格对齐）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VaultSlotState {
    Absent,
    Loading,
    Ready,
    Evicting,
}

/// 单槽位驱逐结果状态码
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvictSlotStatus {
    Evicted,
    SkippedBusy,
    AlreadyAbsent,
    EpochMismatch,
    NotFound,
}

/// 真实进程内存快照（单位：字节）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessMemorySnapshot {
    /// 进程常驻物理内存（Windows: WorkingSetSize, Linux: Rss, macOS: resident_size）
    pub rss_bytes: u64,
    /// 进程私有提交字节（Windows: PrivateUsage / PagefileUsage, Linux: Private_Dirty+Anon, macOS: 0）
    pub private_bytes: u64,
    /// 采样来源标识（用于观测与审计）
    pub source: &'static str,
}

/// 单槽位快照（返回给 `/v1/runtime/memory`）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultSlotSnapshot {
    pub slot_id: String,
    pub tier: String,
    pub ep: String,
    pub state: VaultSlotState,
    pub epoch: u64,
    pub strong_refs: usize,
    pub last_used_ms: u64,
    pub approx_mb: u64,
    pub can_evict: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protected_by: Option<String>,
}

/// 全进程运行时内存与槽位快照（`GET /v1/runtime/memory` 载荷）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeMemorySnapshot {
    pub process_rss_bytes: u64,
    pub process_private_bytes: u64,
    pub memory_source: String,
    pub sample_epoch: u64,
    pub sampled_at_ms: u64,
    pub in_flight_requests: u64,
    pub slots: Vec<VaultSlotSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_system: Option<crate::memory::HostSystemMemorySnapshot>,
}

/// 单槽位驱逐回执（`POST /v1/runtime/evict` 载荷）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvictSlotResult {
    pub slot_id: String,
    pub status: EvictSlotStatus,
    pub prev_epoch: u64,
    pub new_epoch: u64,
    pub before_rss_bytes: u64,
    pub after_rss_bytes: u64,
    pub released_bytes: u64,
    pub sample_epoch: u64,
    pub reason: String,
}

/// 槽位适配器接口：供 `VaultSlot<T>` 与 `GenericWatchdog<T>` 统一接入 `OmniSessionVault`
pub trait VaultSlotAdapter: Send + Sync {
    fn slot_id(&self) -> &str;
    fn tier(&self) -> &str;
    fn ep(&self) -> String;
    fn approx_mb(&self) -> u64;
    fn state(&self) -> VaultSlotState;
    fn epoch(&self) -> u64;
    fn strong_refs(&self) -> usize;
    fn last_used_ms(&self) -> u64;
    /// 是否允许常规内存压力驱逐（默认 tier1 不可驱逐，可由具体槽位覆写）
    fn is_evictable(&self) -> bool {
        self.tier() != "tier1"
    }
    /// 不可驱逐保护原因标识（如 `"tier1"` / `"decision_phase1"` / `"resident_aux"`）
    fn protected_by(&self) -> Option<&'static str> {
        if self.tier() == "tier1" {
            Some("tier1")
        } else {
            None
        }
    }
    /// 仅当 `current_epoch == expected_epoch` 且 `strong_refs == 0` 时原子释放底层 Session；
    /// 严禁在槽位锁内执行重型 Drop。
    fn try_evict(&self, expected_epoch: u64) -> (EvictSlotStatus, u64, u64, String);
}

#[inline]
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 真实跨平台进程内存采样（零静态常数谎报）
pub fn measure_process_memory_bytes() -> ProcessMemorySnapshot {
    #[cfg(target_os = "windows")]
    {
        use std::mem::{size_of, zeroed};
        use windows_sys::Win32::System::ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        unsafe {
            let mut counters: PROCESS_MEMORY_COUNTERS_EX = zeroed();
            counters.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            let ok = GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                counters.cb,
            );
            if ok != 0 {
                return ProcessMemorySnapshot {
                    rss_bytes: counters.WorkingSetSize as u64,
                    private_bytes: counters.PrivateUsage as u64,
                    source: "win32_get_process_memory_info",
                };
            }
        }
        ProcessMemorySnapshot {
            rss_bytes: 0,
            private_bytes: 0,
            source: "win32_probe_failed",
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(content) = std::fs::read_to_string("/proc/self/smaps_rollup") {
            let mut rss_kb: u64 = 0;
            let mut private_kb: u64 = 0;
            for line in content.lines() {
                if let Some(rest) = line.strip_prefix("Rss:") {
                    rss_kb = rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("Private_Dirty:") {
                    private_kb += rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("Private_Clean:") {
                    private_kb += rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0);
                }
            }
            if rss_kb > 0 {
                return ProcessMemorySnapshot {
                    rss_bytes: rss_kb * 1024,
                    private_bytes: private_kb * 1024,
                    source: "linux_smaps_rollup",
                };
            }
        }
        ProcessMemorySnapshot {
            rss_bytes: 0,
            private_bytes: 0,
            source: "linux_probe_failed",
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        ProcessMemorySnapshot {
            rss_bytes: 0,
            private_bytes: 0,
            source: "unsupported_platform",
        }
    }
}

/// 主动向 OS 归还空闲物理页（在 Session Drop 之后调用）
pub fn reclaim_os_memory() {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::ProcessStatus::EmptyWorkingSet;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        unsafe {
            let _ = EmptyWorkingSet(GetCurrentProcess());
        }
    }
}

/// 通用可重置托管槽位：替代永驻 `OnceLock<T>`，支持按需加载、代际围栏与安全驱逐
struct VaultSlotInner<T> {
    item: Option<Arc<T>>,
    state: VaultSlotState,
    epoch: u64,
    last_used_ms: u64,
    ep: String,
}

pub struct VaultSlot<T> {
    slot_id: String,
    tier: String,
    approx_mb: u64,
    evictable: bool,
    protected_by: Option<&'static str>,
    inner: Mutex<VaultSlotInner<T>>,
}

impl<T: Send + Sync + 'static> VaultSlot<T> {
    pub fn new(
        slot_id: impl Into<String>,
        tier: impl Into<String>,
        ep: impl Into<String>,
        approx_mb: u64,
    ) -> Arc<Self> {
        let tier_str = tier.into();
        let evictable = tier_str != "tier1";
        let protected_by = if !evictable { Some("tier1") } else { None };
        Self::new_with_policy(slot_id, tier_str, ep, approx_mb, evictable, protected_by)
    }

    pub fn new_with_policy(
        slot_id: impl Into<String>,
        tier: impl Into<String>,
        ep: impl Into<String>,
        approx_mb: u64,
        evictable: bool,
        protected_by: Option<&'static str>,
    ) -> Arc<Self> {
        let slot = Arc::new(Self {
            slot_id: slot_id.into(),
            tier: tier.into(),
            approx_mb,
            evictable,
            protected_by,
            inner: Mutex::new(VaultSlotInner {
                item: None,
                state: VaultSlotState::Absent,
                epoch: 0,
                last_used_ms: 0,
                ep: ep.into(),
            }),
        });
        global_session_vault().register_slot(slot.clone());
        slot
    }

    /// 获取已加载实例，或执行 `loader` 装载并原子推进 `epoch`；
    /// `loader` 在释放槽位锁后调用（或短临界区），避免跨重型加载阻塞状态查询。
    pub fn get_or_try_init<E, F>(&self, loader: F) -> Result<Arc<T>, E>
    where
        F: FnOnce() -> Result<T, E>,
    {
        // 快路径：已就绪直接克隆 Arc 并刷新 last_used_ms
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cloned) = guard.item.as_ref().map(Arc::clone) {
                guard.last_used_ms = monotonic_anchor_now_ms();
                return Ok(cloned);
            }
            guard.state = VaultSlotState::Loading;
        }

        // 锁外构造，避免阻塞 /v1/runtime/memory 快照
        match loader() {
            Ok(val) => {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(cloned) = guard.item.as_ref().map(Arc::clone) {
                    // 并发双加载竞态：保留先到者，旧 val 在锁外析构
                    guard.state = VaultSlotState::Ready;
                    guard.last_used_ms = monotonic_anchor_now_ms();
                    drop(guard);
                    drop(val);
                    return Ok(cloned);
                }
                let arc = Arc::new(val);
                guard.item = Some(Arc::clone(&arc));
                guard.state = VaultSlotState::Ready;
                guard.epoch = guard.epoch.saturating_add(1);
                guard.last_used_ms = monotonic_anchor_now_ms();
                Ok(arc)
            }
            Err(err) => {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if guard.item.is_none() {
                    guard.state = VaultSlotState::Absent;
                } else {
                    guard.state = VaultSlotState::Ready;
                }
                Err(err)
            }
        }
    }

    /// 若已加载则返回 `Some(Arc<T>)`，否则返回 `None`（不触发加载）
    pub fn get_if_loaded(&self) -> Option<Arc<T>> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cloned) = guard.item.as_ref().map(Arc::clone) {
            guard.last_used_ms = monotonic_anchor_now_ms();
            Some(cloned)
        } else {
            None
        }
    }

    /// 显式更新该槽位实际生效的 EP 标签（如 DirectML 降级到 CPU 后同步）
    pub fn set_ep(&self, ep: impl Into<String>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.ep = ep.into();
    }
}

impl<T: Send + Sync + 'static> VaultSlotAdapter for VaultSlot<T> {
    fn slot_id(&self) -> &str {
        &self.slot_id
    }

    fn tier(&self) -> &str {
        &self.tier
    }

    fn ep(&self) -> String {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).ep.clone()
    }

    fn approx_mb(&self) -> u64 {
        self.approx_mb
    }

    fn state(&self) -> VaultSlotState {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).state
    }

    fn epoch(&self) -> u64 {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).epoch
    }

    fn strong_refs(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .item
            .as_ref()
            .map(|a| Arc::strong_count(a).saturating_sub(1))
            .unwrap_or(0)
    }

    fn last_used_ms(&self) -> u64 {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.item.is_some() {
            guard.last_used_ms
        } else {
            0
        }
    }

    fn is_evictable(&self) -> bool {
        self.evictable
    }

    fn protected_by(&self) -> Option<&'static str> {
        self.protected_by
    }

    fn try_evict(&self, expected_epoch: u64) -> (EvictSlotStatus, u64, u64, String) {
        let (dropped, prev_epoch, new_epoch) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let prev = guard.epoch;
            if prev != expected_epoch {
                return (
                    EvictSlotStatus::EpochMismatch,
                    prev,
                    prev,
                    format!(
                        "epoch mismatch: expected {}, actual {}",
                        expected_epoch, prev
                    ),
                );
            }
            if guard.state == VaultSlotState::Loading {
                return (
                    EvictSlotStatus::SkippedBusy,
                    prev,
                    prev,
                    "slot is currently loading".to_string(),
                );
            }
            let Some(ref arc) = guard.item else {
                guard.state = VaultSlotState::Absent;
                return (
                    EvictSlotStatus::AlreadyAbsent,
                    prev,
                    prev,
                    "slot already absent".to_string(),
                );
            };
            let ext_refs = Arc::strong_count(arc).saturating_sub(1);
            if ext_refs > 0 {
                return (
                    EvictSlotStatus::SkippedBusy,
                    prev,
                    prev,
                    format!("slot busy with {} active strong refs", ext_refs),
                );
            }
            // 原子迁移 Ready -> Evicting 并摘除 payload
            guard.state = VaultSlotState::Evicting;
            let payload = guard.item.take();
            guard.epoch = guard.epoch.saturating_add(1);
            let next_epoch = guard.epoch;
            (payload, prev, next_epoch)
        };

        // 关键：在槽位锁外析构重型 Session，防止阻塞并发状态查询
        drop(dropped);
        reclaim_os_memory();

        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.item.is_none() {
                guard.state = VaultSlotState::Absent;
            }
        }

        (
            EvictSlotStatus::Evicted,
            prev_epoch,
            new_epoch,
            "evicted".to_string(),
        )
    }
}

/// 将既有 `GenericWatchdog<T>` 桥接到 `OmniSessionVault` 的轻量适配器
pub struct WatchdogVaultBridge<T: Send + Sync + 'static> {
    slot_id: String,
    tier: String,
    ep: String,
    approx_mb: u64,
    evictable: bool,
    protected_by: Option<&'static str>,
    watchdog: &'static crate::ort_runtime::GenericWatchdog<T>,
    epoch: AtomicU64,
}

impl<T: Send + Sync + 'static> WatchdogVaultBridge<T> {
    pub fn register(
        slot_id: impl Into<String>,
        tier: impl Into<String>,
        ep: impl Into<String>,
        approx_mb: u64,
        watchdog: &'static crate::ort_runtime::GenericWatchdog<T>,
    ) -> Arc<Self> {
        let tier_str = tier.into();
        let evictable = tier_str != "tier1";
        let protected_by = if !evictable { Some("tier1") } else { None };
        Self::register_with_policy(
            slot_id,
            tier_str,
            ep,
            approx_mb,
            watchdog,
            evictable,
            protected_by,
        )
    }

    pub fn register_with_policy(
        slot_id: impl Into<String>,
        tier: impl Into<String>,
        ep: impl Into<String>,
        approx_mb: u64,
        watchdog: &'static crate::ort_runtime::GenericWatchdog<T>,
        evictable: bool,
        protected_by: Option<&'static str>,
    ) -> Arc<Self> {
        let bridge = Arc::new(Self {
            slot_id: slot_id.into(),
            tier: tier.into(),
            ep: ep.into(),
            approx_mb,
            evictable,
            protected_by,
            watchdog,
            epoch: AtomicU64::new(0),
        });
        global_session_vault().register_slot(bridge.clone());
        bridge
    }
}

impl<T: Send + Sync + 'static> VaultSlotAdapter for WatchdogVaultBridge<T> {
    fn slot_id(&self) -> &str {
        &self.slot_id
    }

    fn tier(&self) -> &str {
        &self.tier
    }

    fn ep(&self) -> String {
        self.ep.clone()
    }

    fn approx_mb(&self) -> u64 {
        self.approx_mb
    }

    fn state(&self) -> VaultSlotState {
        if self.watchdog.is_loaded_fast() {
            VaultSlotState::Ready
        } else {
            VaultSlotState::Absent
        }
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    fn strong_refs(&self) -> usize {
        self.watchdog.active_external_refs()
    }

    fn last_used_ms(&self) -> u64 {
        self.watchdog.last_used_unix_ms()
    }

    fn is_evictable(&self) -> bool {
        self.evictable
    }

    fn protected_by(&self) -> Option<&'static str> {
        self.protected_by
    }

    fn try_evict(&self, expected_epoch: u64) -> (EvictSlotStatus, u64, u64, String) {
        let prev = self.epoch.load(Ordering::Acquire);
        if prev != expected_epoch {
            return (
                EvictSlotStatus::EpochMismatch,
                prev,
                prev,
                format!(
                    "epoch mismatch: expected {}, actual {}",
                    expected_epoch, prev
                ),
            );
        }
        match self.watchdog.try_evict_now() {
            Ok(true) => {
                reclaim_os_memory();
                let next = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
                (
                    EvictSlotStatus::Evicted,
                    prev,
                    next,
                    "evicted_watchdog".to_string(),
                )
            }
            Ok(false) => (
                EvictSlotStatus::AlreadyAbsent,
                prev,
                prev,
                "watchdog slot already absent".to_string(),
            ),
            Err(refs) => (
                EvictSlotStatus::SkippedBusy,
                prev,
                prev,
                format!("watchdog busy with {} active refs", refs),
            ),
        }
    }
}

/// 将 `Arc<GenericWatchdog<T>>`（例如 `EmbeddingGemmaEngine` 内嵌三塔看门狗）桥接到 `OmniSessionVault`
pub struct WatchdogArcVaultBridge<T: Send + Sync + 'static> {
    slot_id: String,
    tier: String,
    ep: String,
    approx_mb: u64,
    evictable: bool,
    protected_by: Option<&'static str>,
    watchdog: Arc<crate::ort_runtime::GenericWatchdog<T>>,
    epoch: AtomicU64,
}

impl<T: Send + Sync + 'static> WatchdogArcVaultBridge<T> {
    pub fn register(
        slot_id: impl Into<String>,
        tier: impl Into<String>,
        ep: impl Into<String>,
        approx_mb: u64,
        watchdog: Arc<crate::ort_runtime::GenericWatchdog<T>>,
    ) -> Arc<Self> {
        let tier_str = tier.into();
        let evictable = tier_str != "tier1";
        let protected_by = if !evictable { Some("tier1") } else { None };
        Self::register_with_policy(
            slot_id,
            tier_str,
            ep,
            approx_mb,
            watchdog,
            evictable,
            protected_by,
        )
    }

    pub fn register_with_policy(
        slot_id: impl Into<String>,
        tier: impl Into<String>,
        ep: impl Into<String>,
        approx_mb: u64,
        watchdog: Arc<crate::ort_runtime::GenericWatchdog<T>>,
        evictable: bool,
        protected_by: Option<&'static str>,
    ) -> Arc<Self> {
        let bridge = Arc::new(Self {
            slot_id: slot_id.into(),
            tier: tier.into(),
            ep: ep.into(),
            approx_mb,
            evictable,
            protected_by,
            watchdog,
            epoch: AtomicU64::new(0),
        });
        global_session_vault().register_slot(bridge.clone());
        bridge
    }
}

impl<T: Send + Sync + 'static> VaultSlotAdapter for WatchdogArcVaultBridge<T> {
    fn slot_id(&self) -> &str {
        &self.slot_id
    }
    fn tier(&self) -> &str {
        &self.tier
    }
    fn ep(&self) -> String {
        self.ep.clone()
    }
    fn approx_mb(&self) -> u64 {
        self.approx_mb
    }
    fn state(&self) -> VaultSlotState {
        if self.watchdog.is_loaded_fast() {
            VaultSlotState::Ready
        } else {
            VaultSlotState::Absent
        }
    }
    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
    fn strong_refs(&self) -> usize {
        self.watchdog.active_external_refs()
    }
    fn last_used_ms(&self) -> u64 {
        self.watchdog.last_used_unix_ms()
    }
    fn is_evictable(&self) -> bool {
        self.evictable
    }
    fn protected_by(&self) -> Option<&'static str> {
        self.protected_by
    }
    fn try_evict(&self, expected_epoch: u64) -> (EvictSlotStatus, u64, u64, String) {
        let prev = self.epoch.load(Ordering::Acquire);
        if prev != expected_epoch {
            return (
                EvictSlotStatus::EpochMismatch,
                prev,
                prev,
                format!("epoch mismatch: expected {}, actual {}", expected_epoch, prev),
            );
        }
        match self.watchdog.try_evict_now() {
            Ok(true) => {
                reclaim_os_memory();
                let next = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
                (EvictSlotStatus::Evicted, prev, next, "evicted_watchdog".to_string())
            }
            Ok(false) => (
                EvictSlotStatus::AlreadyAbsent,
                prev,
                prev,
                "watchdog slot already absent".to_string(),
            ),
            Err(refs) => (
                EvictSlotStatus::SkippedBusy,
                prev,
                prev,
                format!("watchdog busy with {} active refs", refs),
            ),
        }
    }
}

/// 将既有 `Mutex<Option<...>>` 静态缓存（如 `DET_SESSION`、`CLIP_ZH_SESSION`、`BEKKO_SESSION`）
/// 零侵入桥接到 `OmniSessionVault` 的闭包适配器
pub struct ClosureVaultSlot {
    slot_id: String,
    tier: String,
    ep: String,
    approx_mb: u64,
    evictable: bool,
    protected_by: Option<&'static str>,
    epoch: AtomicU64,
    last_used_ms: AtomicU64,
    inspect_fn: Box<dyn Fn() -> (bool, usize) + Send + Sync>,
    evict_fn: Box<dyn Fn() -> Result<bool, usize> + Send + Sync>,
}

impl ClosureVaultSlot {
    pub fn register<I, E>(
        slot_id: impl Into<String>,
        tier: impl Into<String>,
        ep: impl Into<String>,
        approx_mb: u64,
        inspect_fn: I,
        evict_fn: E,
    ) -> Arc<Self>
    where
        I: Fn() -> (bool, usize) + Send + Sync + 'static,
        E: Fn() -> Result<bool, usize> + Send + Sync + 'static,
    {
        let tier_str = tier.into();
        let evictable = tier_str != "tier1";
        let protected_by = if !evictable { Some("tier1") } else { None };
        Self::register_with_policy(
            slot_id,
            tier_str,
            ep,
            approx_mb,
            evictable,
            protected_by,
            inspect_fn,
            evict_fn,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register_with_policy<I, E>(
        slot_id: impl Into<String>,
        tier: impl Into<String>,
        ep: impl Into<String>,
        approx_mb: u64,
        evictable: bool,
        protected_by: Option<&'static str>,
        inspect_fn: I,
        evict_fn: E,
    ) -> Arc<Self>
    where
        I: Fn() -> (bool, usize) + Send + Sync + 'static,
        E: Fn() -> Result<bool, usize> + Send + Sync + 'static,
    {
        let adapter = Arc::new(Self {
            slot_id: slot_id.into(),
            tier: tier.into(),
            ep: ep.into(),
            approx_mb,
            evictable,
            protected_by,
            epoch: AtomicU64::new(0),
            last_used_ms: AtomicU64::new(0),
            inspect_fn: Box::new(inspect_fn),
            evict_fn: Box::new(evict_fn),
        });
        global_session_vault().register_slot(adapter.clone());
        adapter
    }

    /// 记录最近一次推理访问时间（统一走单调锚定时间源）
    pub fn touch_used(&self) {
        self.last_used_ms
            .store(monotonic_anchor_now_ms(), Ordering::Release);
    }
}

impl VaultSlotAdapter for ClosureVaultSlot {
    fn slot_id(&self) -> &str {
        &self.slot_id
    }
    fn tier(&self) -> &str {
        &self.tier
    }
    fn ep(&self) -> String {
        self.ep.clone()
    }
    fn approx_mb(&self) -> u64 {
        self.approx_mb
    }
    fn state(&self) -> VaultSlotState {
        if (self.inspect_fn)().0 {
            VaultSlotState::Ready
        } else {
            VaultSlotState::Absent
        }
    }
    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
    fn strong_refs(&self) -> usize {
        (self.inspect_fn)().1
    }
    fn last_used_ms(&self) -> u64 {
        if (self.inspect_fn)().0 {
            let cur = self.last_used_ms.load(Ordering::Acquire);
            if cur > 0 {
                cur
            } else {
                let now = monotonic_anchor_now_ms();
                let _ = self.last_used_ms.compare_exchange(
                    0,
                    now,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                self.last_used_ms.load(Ordering::Acquire)
            }
        } else {
            self.last_used_ms.store(0, Ordering::Release);
            0
        }
    }
    fn is_evictable(&self) -> bool {
        self.evictable
    }
    fn protected_by(&self) -> Option<&'static str> {
        self.protected_by
    }
    fn try_evict(&self, expected_epoch: u64) -> (EvictSlotStatus, u64, u64, String) {
        let prev = self.epoch.load(Ordering::Acquire);
        if prev != expected_epoch {
            return (
                EvictSlotStatus::EpochMismatch,
                prev,
                prev,
                format!("epoch mismatch: expected {}, actual {}", expected_epoch, prev),
            );
        }
        match (self.evict_fn)() {
            Ok(true) => {
                self.last_used_ms.store(0, Ordering::Release);
                reclaim_os_memory();
                let next = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
                (EvictSlotStatus::Evicted, prev, next, "evicted".to_string())
            }
            Ok(false) => (
                EvictSlotStatus::AlreadyAbsent,
                prev,
                prev,
                "slot already absent".to_string(),
            ),
            Err(refs) => (
                EvictSlotStatus::SkippedBusy,
                prev,
                prev,
                format!("slot busy with {} active refs", refs),
            ),
        }
    }
}

const MAX_IDEMPOTENCY_CACHE: usize = 128;

/// 全局会话仓库（单进程单例，供 `omni-core` / `omni-vision` / `omni-text` / `omni-server` 共享）
pub struct OmniSessionVault {
    slots: RwLock<HashMap<String, Arc<dyn VaultSlotAdapter>>>,
    sample_epoch: AtomicU64,
    in_flight_requests: AtomicU64,
    /** 按 slot_id 分槽串行化驱逐临界区：不同目标互不阻塞，同槽查缓存→校验 epoch→驱逐→自增 epoch→写缓存原子一致 */
    slot_evict_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    idempotency_cache: Mutex<(HashMap<String, EvictSlotResult>, VecDeque<String>)>,
}

impl OmniSessionVault {
    pub fn new() -> Self {
        Self {
            slots: RwLock::new(HashMap::new()),
            sample_epoch: AtomicU64::new(1),
            in_flight_requests: AtomicU64::new(0),
            slot_evict_locks: Mutex::new(HashMap::new()),
            idempotency_cache: Mutex::new((HashMap::new(), VecDeque::new())),
        }
    }

    fn slot_lock(&self, slot_id: &str) -> Arc<Mutex<()>> {
        let mut map = self
            .slot_evict_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.entry(slot_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// 注册或覆盖槽位适配器
    pub fn register_slot(&self, adapter: Arc<dyn VaultSlotAdapter>) {
        let mut map = self.slots.write().unwrap_or_else(|e| e.into_inner());
        map.insert(adapter.slot_id().to_string(), adapter);
    }

    /// 在途 HTTP/推理请求计数 +1，返回 RAII 守卫
    pub fn enter_request(&self) -> InFlightRequestGuard<'_> {
        self.in_flight_requests.fetch_add(1, Ordering::AcqRel);
        InFlightRequestGuard { vault: self }
    }

    pub fn in_flight_requests(&self) -> u64 {
        self.in_flight_requests.load(Ordering::Acquire)
    }

    /// 生成最新运行时内存与槽位快照（递增 `sample_epoch`）
    pub fn snapshot(&self) -> RuntimeMemorySnapshot {
        let mem = measure_process_memory_bytes();
        let sample_epoch = self.sample_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let adapters: Vec<Arc<dyn VaultSlotAdapter>> = {
            let map = self.slots.read().unwrap_or_else(|e| e.into_inner());
            map.values().cloned().collect()
        };

        let mut slots: Vec<VaultSlotSnapshot> = adapters
            .into_iter()
            .map(|a| {
                let state = a.state();
                let strong_refs = a.strong_refs();
                let evictable = a.is_evictable();
                VaultSlotSnapshot {
                    slot_id: a.slot_id().to_string(),
                    tier: a.tier().to_string(),
                    ep: a.ep(),
                    state,
                    epoch: a.epoch(),
                    strong_refs,
                    last_used_ms: a.last_used_ms(),
                    approx_mb: a.approx_mb(),
                    can_evict: evictable && state == VaultSlotState::Ready && strong_refs == 0,
                    protected_by: a.protected_by().map(str::to_string),
                }
            })
            .collect();
        slots.sort_by(|a, b| a.slot_id.cmp(&b.slot_id));

        RuntimeMemorySnapshot {
            process_rss_bytes: mem.rss_bytes,
            process_private_bytes: mem.private_bytes,
            memory_source: mem.source.to_string(),
            sample_epoch,
            sampled_at_ms: monotonic_anchor_now_ms(),
            in_flight_requests: self.in_flight_requests(),
            slots,
            host_system: Some(crate::memory::probe_host_system_memory()),
        }
    }

    /// 精确按 `slot_id` + `expected_epoch` 执行常规压力驱逐（不支持 `all_idle`）
    pub fn evict_slot(
        &self,
        slot_id: &str,
        expected_epoch: u64,
        request_id: Option<&str>,
    ) -> EvictSlotResult {
        self.evict_slot_with_options(slot_id, expected_epoch, request_id, false, &[])
    }

    /// 精确按 `slot_id` + `expected_epoch` 执行驱逐，支持拓扑特权卸载白名单门控：
    /// - 常规压力驱逐 (`force_topology = false`)：硬拒 `!is_evictable()` 返 `SkippedBusy` + `"non_evictable_slot"`
    /// - 拓扑特权卸载 (`force_topology = true`)：必须同时满足不在 `NEVER_TOPOLOGY_EVICT_SLOTS` 且命中 `allowed_slot_ids` 白名单
    pub fn evict_slot_with_options(
        &self,
        slot_id: &str,
        expected_epoch: u64,
        request_id: Option<&str>,
        force_topology: bool,
        allowed_slot_ids: &[String],
    ) -> EvictSlotResult {
        let slot_mutex = self.slot_lock(slot_id);
        let _evict_guard = slot_mutex.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(req_id) = request_id {
            let cache_key = format!(
                "{}:{}:{}:{}",
                req_id, slot_id, expected_epoch, force_topology
            );
            let cache = self.idempotency_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = cache.0.get(&cache_key) {
                return cached.clone();
            }
        }

        let before = measure_process_memory_bytes();
        let adapter = {
            let map = self.slots.read().unwrap_or_else(|e| e.into_inner());
            map.get(slot_id).cloned()
        };

        let result = match adapter {
            None => {
                let sample_epoch = self.sample_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                EvictSlotResult {
                    slot_id: slot_id.to_string(),
                    status: EvictSlotStatus::NotFound,
                    prev_epoch: 0,
                    new_epoch: 0,
                    before_rss_bytes: before.rss_bytes,
                    after_rss_bytes: before.rss_bytes,
                    released_bytes: 0,
                    sample_epoch,
                    reason: format!("slot '{}' not registered", slot_id),
                }
            }
            Some(slot) => {
                if force_topology {
                    if NEVER_TOPOLOGY_EVICT_SLOTS.contains(&slot_id) {
                        let cur_epoch = slot.epoch();
                        let sample_epoch = self.sample_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                        EvictSlotResult {
                            slot_id: slot_id.to_string(),
                            status: EvictSlotStatus::SkippedBusy,
                            prev_epoch: cur_epoch,
                            new_epoch: cur_epoch,
                            before_rss_bytes: before.rss_bytes,
                            after_rss_bytes: before.rss_bytes,
                            released_bytes: 0,
                            sample_epoch,
                            reason: "non_evictable_slot".to_string(),
                        }
                    } else if !allowed_slot_ids.iter().any(|s| s == slot_id) {
                        let cur_epoch = slot.epoch();
                        let sample_epoch = self.sample_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                        EvictSlotResult {
                            slot_id: slot_id.to_string(),
                            status: EvictSlotStatus::SkippedBusy,
                            prev_epoch: cur_epoch,
                            new_epoch: cur_epoch,
                            before_rss_bytes: before.rss_bytes,
                            after_rss_bytes: before.rss_bytes,
                            released_bytes: 0,
                            sample_epoch,
                            reason: "slot_not_in_allowed_topology_whitelist".to_string(),
                        }
                    } else {
                        let (status, prev_epoch, new_epoch, reason) =
                            slot.try_evict(expected_epoch);
                        let after = measure_process_memory_bytes();
                        let released_bytes = before.rss_bytes.saturating_sub(after.rss_bytes);
                        let sample_epoch = self.sample_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                        EvictSlotResult {
                            slot_id: slot_id.to_string(),
                            status,
                            prev_epoch,
                            new_epoch,
                            before_rss_bytes: before.rss_bytes,
                            after_rss_bytes: after.rss_bytes,
                            released_bytes,
                            sample_epoch,
                            reason,
                        }
                    }
                } else if !slot.is_evictable() {
                    let cur_epoch = slot.epoch();
                    let sample_epoch = self.sample_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                    EvictSlotResult {
                        slot_id: slot_id.to_string(),
                        status: EvictSlotStatus::SkippedBusy,
                        prev_epoch: cur_epoch,
                        new_epoch: cur_epoch,
                        before_rss_bytes: before.rss_bytes,
                        after_rss_bytes: before.rss_bytes,
                        released_bytes: 0,
                        sample_epoch,
                        reason: "non_evictable_slot".to_string(),
                    }
                } else {
                    let (status, prev_epoch, new_epoch, reason) = slot.try_evict(expected_epoch);
                    let after = measure_process_memory_bytes();
                    let released_bytes = before.rss_bytes.saturating_sub(after.rss_bytes);
                    let sample_epoch = self.sample_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                    EvictSlotResult {
                        slot_id: slot_id.to_string(),
                        status,
                        prev_epoch,
                        new_epoch,
                        before_rss_bytes: before.rss_bytes,
                        after_rss_bytes: after.rss_bytes,
                        released_bytes,
                        sample_epoch,
                        reason,
                    }
                }
            }
        };

        if let Some(req_id) = request_id {
            let cache_key = format!(
                "{}:{}:{}:{}",
                req_id, slot_id, expected_epoch, force_topology
            );
            let mut cache = self.idempotency_cache.lock().unwrap_or_else(|e| e.into_inner());
            if !cache.0.contains_key(&cache_key) {
                if cache.1.len() >= MAX_IDEMPOTENCY_CACHE {
                    if let Some(old) = cache.1.pop_front() {
                        cache.0.remove(&old);
                    }
                }
                cache.1.push_back(cache_key.clone());
                cache.0.insert(cache_key, result.clone());
            }
        }

        result
    }
}

impl Default for OmniSessionVault {
    fn default() -> Self {
        Self::new()
    }
}

pub struct InFlightRequestGuard<'a> {
    vault: &'a OmniSessionVault,
}

impl<'a> Drop for InFlightRequestGuard<'a> {
    fn drop(&mut self) {
        self.vault.in_flight_requests.fetch_sub(1, Ordering::AcqRel);
    }
}

static GLOBAL_SESSION_VAULT: OnceLock<OmniSessionVault> = OnceLock::new();

pub fn global_session_vault() -> &'static OmniSessionVault {
    GLOBAL_SESSION_VAULT.get_or_init(OmniSessionVault::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn test_vault_slot_lifecycle_busy_epoch_idempotency() {
        let vault = OmniSessionVault::new();
        let slot = Arc::new(VaultSlot::<Vec<u8>> {
            slot_id: "test_heavy_slot".to_string(),
            tier: "tier2".to_string(),
            approx_mb: 16,
            evictable: true,
            protected_by: None,
            inner: Mutex::new(VaultSlotInner {
                item: None,
                state: VaultSlotState::Absent,
                epoch: 0,
                last_used_ms: 0,
                ep: "cpu".to_string(),
            }),
        });
        vault.register_slot(slot.clone());

        // 1. 初始 Absent
        assert_eq!(slot.state(), VaultSlotState::Absent);
        assert_eq!(slot.epoch(), 0);

        // 2. 加载 -> Ready, epoch = 1
        let handle = slot
            .get_or_try_init(|| Ok::<Vec<u8>, ()>(vec![42u8; 1024 * 1024]))
            .expect("load ok");
        assert_eq!(slot.state(), VaultSlotState::Ready);
        assert_eq!(slot.epoch(), 1);
        assert_eq!(slot.strong_refs(), 1);

        // 3. 在途引用 > 0 时驱逐返回 SkippedBusy
        let busy = vault.evict_slot("test_heavy_slot", 1, None);
        assert_eq!(busy.status, EvictSlotStatus::SkippedBusy);
        assert_eq!(slot.state(), VaultSlotState::Ready);

        // 4. 释放句柄后用错误 epoch 驱逐返回 EpochMismatch
        drop(handle);
        assert_eq!(slot.strong_refs(), 0);
        let mismatch = vault.evict_slot("test_heavy_slot", 99, None);
        assert_eq!(mismatch.status, EvictSlotStatus::EpochMismatch);

        // 5. 用正确 epoch 驱逐 -> Evicted, epoch = 2, Absent
        let evicted = vault.evict_slot("test_heavy_slot", 1, Some("req-001"));
        assert_eq!(evicted.status, EvictSlotStatus::Evicted);
        assert_eq!(evicted.prev_epoch, 1);
        assert_eq!(evicted.new_epoch, 2);
        assert_eq!(slot.state(), VaultSlotState::Absent);

        // 6. 相同 request_id 重放幂等返回缓存结果
        let replay = vault.evict_slot("test_heavy_slot", 1, Some("req-001"));
        assert_eq!(replay.status, EvictSlotStatus::Evicted);
        assert_eq!(replay.new_epoch, 2);

        // 7. 新 request_id 再次驱逐已空槽位 -> AlreadyAbsent
        let again = vault.evict_slot("test_heavy_slot", 2, Some("req-002"));
        assert_eq!(again.status, EvictSlotStatus::AlreadyAbsent);

        // 8. 再次加载 -> epoch = 3
        let handle2 = slot
            .get_or_try_init(|| Ok::<Vec<u8>, ()>(vec![7u8; 64]))
            .expect("reload ok");
        assert_eq!(slot.epoch(), 3);
        drop(handle2);
    }

    #[test]
    fn test_generic_watchdog_drop_joins_immediately_via_condvar() {
        let start = Instant::now();
        {
            let wd = crate::ort_runtime::GenericWatchdog::new(Duration::from_secs(60), || {
                Some(123usize)
            });
            let _ = wd.get_or_load();
        }
        // Condvar 唤醒应远快于 1000ms 巡检周期
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "GenericWatchdog Drop took {:?}, expected immediate Condvar wakeup",
            start.elapsed()
        );
    }

    #[test]
    fn test_measure_process_memory_returns_real_value() {
        let snap = measure_process_memory_bytes();
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        assert!(
            snap.rss_bytes > 0,
            "expected positive rss_bytes, got {:?}",
            snap
        );
    }

    #[test]
    fn test_watchdog_last_used_unix_ms_and_non_evictable_whitelist() {
        let wd = crate::ort_runtime::GenericWatchdog::new_passive(None, || Some(99usize));
        // 未加载时必须返回 0
        assert_eq!(wd.last_used_unix_ms(), 0);
        let h = wd.get_or_load().expect("loaded");
        let ts = wd.last_used_unix_ms();
        assert!(ts > 0, "expected positive monotonic unix ms, got {}", ts);
        drop(h);

        let vault = OmniSessionVault::new();
        let tier1_slot = Arc::new(VaultSlot::<Vec<u8>> {
            slot_id: "gemma_text".to_string(),
            tier: "tier1".to_string(),
            approx_mb: 32,
            evictable: false,
            protected_by: Some("tier1"),
            inner: Mutex::new(VaultSlotInner {
                item: None,
                state: VaultSlotState::Absent,
                epoch: 0,
                last_used_ms: 0,
                ep: "cpu".to_string(),
            }),
        });
        let aux_slot = Arc::new(VaultSlot::<Vec<u8>> {
            slot_id: "vision_gemma_aux".to_string(),
            tier: "tier2".to_string(),
            approx_mb: 8,
            evictable: false,
            protected_by: Some("resident_aux"),
            inner: Mutex::new(VaultSlotInner {
                item: None,
                state: VaultSlotState::Absent,
                epoch: 0,
                last_used_ms: 0,
                ep: "cpu".to_string(),
            }),
        });
        let decision_slot = Arc::new(VaultSlot::<Vec<u8>> {
            slot_id: "decision_student_cpu".to_string(),
            tier: "tier2".to_string(),
            approx_mb: 16,
            evictable: false,
            protected_by: Some("decision_phase1"),
            inner: Mutex::new(VaultSlotInner {
                item: None,
                state: VaultSlotState::Absent,
                epoch: 0,
                last_used_ms: 0,
                ep: "cpu".to_string(),
            }),
        });
        vault.register_slot(tier1_slot.clone());
        vault.register_slot(aux_slot.clone());
        vault.register_slot(decision_slot.clone());

        let _ = tier1_slot.get_or_try_init(|| Ok::<Vec<u8>, ()>(vec![1u8; 8]));
        let _ = aux_slot.get_or_try_init(|| Ok::<Vec<u8>, ()>(vec![2u8; 8]));
        let _ = decision_slot.get_or_try_init(|| Ok::<Vec<u8>, ()>(vec![3u8; 8]));

        let snap = vault.snapshot();
        for s in &snap.slots {
            assert!(!s.can_evict, "protected slot {} must have can_evict=false", s.slot_id);
            assert!(s.protected_by.is_some());
        }

        // 常规压力驱逐硬拒
        let pressure_res = vault.evict_slot("gemma_text", 1, None);
        assert_eq!(pressure_res.status, EvictSlotStatus::SkippedBusy);
        assert_eq!(pressure_res.reason, "non_evictable_slot");

        // 拓扑特权卸载：不在白名单内必须硬拒
        let denied = vault.evict_slot_with_options(
            "gemma_text",
            1,
            None,
            true,
            &["other_slot".to_string()],
        );
        assert_eq!(denied.status, EvictSlotStatus::SkippedBusy);
        assert_eq!(denied.reason, "slot_not_in_allowed_topology_whitelist");

        // 即使写入白名单，NEVER_TOPOLOGY_EVICT_SLOTS 也必须硬拒
        let never_list = vec![
            "vision_gemma_aux".to_string(),
            "decision_student_cpu".to_string(),
            "gemma_text".to_string(),
        ];
        let aux_res =
            vault.evict_slot_with_options("vision_gemma_aux", 1, None, true, &never_list);
        assert_eq!(aux_res.status, EvictSlotStatus::SkippedBusy);
        assert_eq!(aux_res.reason, "non_evictable_slot");

        let dec_res = vault.evict_slot_with_options(
            "decision_student_cpu",
            1,
            None,
            true,
            &never_list,
        );
        assert_eq!(dec_res.status, EvictSlotStatus::SkippedBusy);
        assert_eq!(dec_res.reason, "non_evictable_slot");

        // 合法白名单内的 tier1 槽位允许拓扑特权卸载
        let ok_res = vault.evict_slot_with_options("gemma_text", 1, None, true, &never_list);
        assert_eq!(ok_res.status, EvictSlotStatus::Evicted);
    }
}
