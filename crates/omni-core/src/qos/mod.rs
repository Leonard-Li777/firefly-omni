//! Win11 分层对称掩码 EcoQoS 调度模块（Spec §2.4.3 / Ticket 03）
//!
//! 关键不变量：
//! 1. `EcoBackground`（`ControlMask = StateMask = PROCESS_POWER_THROTTLING_EXECUTION_SPEED` +
//!    `BELOW_NORMAL_PRIORITY_CLASS`）仅施加于独占后台进程，或共享进程 `active_high_priority_count == 0`
//!    持续 `>= 250ms` 迟滞之后；
//! 2. 迟滞回调与 `active_high_priority_count` 变更共用同一单调 `qos_epoch` 线性化校验，
//!    防止过期定时器覆盖刚进入的 `P0` 同步复位；
//! 3. 共享 `firefly-omni` 进程内严禁对与 `P0` 共享的 blocking pool 线程施加线程级 EcoQoS，
//!    仅允许专用回填线程通过 `BackfillThreadEcoGuard`（RAII Drop 复位 `StateMask = 0`）进入 EcoQoS；
//! 4. 低于 Win11 22H2（build < 22621）记单次 `tracing::debug!` 诊断日志后透明降级。

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Once};

/// 默认迟滞退出窗口：250ms（与 Spec §2.4.3 对齐）
pub const DEFAULT_ECO_HYSTERESIS_MS: u64 = 250;

/// Win11 22H2 最低构建号
pub const WIN11_22H2_MIN_BUILD: u32 = 22621;

static UNSUPPORTED_OS_LOG_ONCE: Once = Once::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QosMode {
    Normal,
    EcoBackground,
}

/// 探测当前 OS 是否支持 Win11 22H2+ EcoQoS（非 Windows 或旧版 Windows 返回 false 并记单次 debug）
pub fn is_win11_eco_qos_supported() -> bool {
    #[cfg(windows)]
    {
        let build = probe_windows_build_number();
        let supported = build >= WIN11_22H2_MIN_BUILD;
        if !supported {
            UNSUPPORTED_OS_LOG_ONCE.call_once(|| {
                tracing::debug!(
                    windows_build = build,
                    min_build = WIN11_22H2_MIN_BUILD,
                    "[EcoQoS] 当前系统版本低于 Win11 22H2，EcoQoS 透明降级为 no-op"
                );
            });
        }
        supported
    }
    #[cfg(not(windows))]
    {
        UNSUPPORTED_OS_LOG_ONCE.call_once(|| {
            tracing::debug!("[EcoQoS] 非 Windows 平台，Win11 EcoQoS 透明降级为 no-op");
        });
        false
    }
}

#[cfg(windows)]
fn probe_windows_build_number() -> u32 {
    // 通过 RtlGetVersion 或环境变量覆写（供单测/诊断）获取真实 Windows 构建号
    if let Ok(raw) = std::env::var("OMNI_TEST_WINDOWS_BUILD") {
        if let Ok(parsed) = raw.trim().parse::<u32>() {
            return parsed;
        }
    }
    static CACHED_BUILD: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *CACHED_BUILD.get_or_init(|| {
        #[repr(C)]
        #[allow(non_snake_case)]
        struct OSVERSIONINFOW {
            dwOSVersionInfoSize: u32,
            dwMajorVersion: u32,
            dwMinorVersion: u32,
            dwBuildNumber: u32,
            dwPlatformId: u32,
            szCSDVersion: [u16; 128],
        }

        type RtlGetVersionFn = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;
        unsafe {
            let lib = match libloading::Library::new("ntdll.dll") {
                Ok(l) => l,
                Err(_) => return 0,
            };
            let func: libloading::Symbol<'_, RtlGetVersionFn> = match lib.get(b"RtlGetVersion\0") {
                Ok(f) => f,
                Err(_) => return 0,
            };
            let mut info = OSVERSIONINFOW {
                dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
                dwMajorVersion: 0,
                dwMinorVersion: 0,
                dwBuildNumber: 0,
                dwPlatformId: 0,
                szCSDVersion: [0u16; 128],
            };
            if func(&mut info) == 0 {
                info.dwBuildNumber
            } else {
                0
            }
        }
    })
}

/// 进程级 EcoQoS 后端抽象（默认调用 Win32 API，测试可注入桩验证线性化语义）
pub trait ProcessQosBackend: Send + Sync {
    fn apply_process_mode(&self, mode: QosMode) -> bool;
}

/// 真实 Windows 进程级 EcoQoS 后端
#[derive(Debug, Default)]
pub struct Win32ProcessQosBackend;

impl ProcessQosBackend for Win32ProcessQosBackend {
    fn apply_process_mode(&self, mode: QosMode) -> bool {
        #[cfg(windows)]
        {
            if !is_win11_eco_qos_supported() {
                return false;
            }
            use windows_sys::Win32::System::Threading::{
                GetCurrentProcess, ProcessPowerThrottling, SetPriorityClass, SetProcessInformation,
                BELOW_NORMAL_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
                PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
            };
            let state = match mode {
                QosMode::EcoBackground => PROCESS_POWER_THROTTLING_STATE {
                    Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                    ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
                    StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
                },
                QosMode::Normal => PROCESS_POWER_THROTTLING_STATE {
                    Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                    ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
                    StateMask: 0,
                },
            };
            let prio = match mode {
                QosMode::EcoBackground => BELOW_NORMAL_PRIORITY_CLASS,
                QosMode::Normal => NORMAL_PRIORITY_CLASS,
            };
            unsafe {
                let proc_handle = GetCurrentProcess();
                let ok_throttle = SetProcessInformation(
                    proc_handle,
                    ProcessPowerThrottling,
                    &state as *const _ as *const std::ffi::c_void,
                    std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
                ) != 0;
                let ok_prio = SetPriorityClass(proc_handle, prio) != 0;
                ok_throttle && ok_prio
            }
        }
        #[cfg(not(windows))]
        {
            let _ = mode;
            is_win11_eco_qos_supported()
        }
    }
}

/// 基于 `qos_epoch` 单调线性化的进程级 EcoQoS 控制器（Spec §2.4.3）
///
/// - `enter_high_priority()`：递增 `qos_epoch` 与 `active_high_priority_count`，并同步立即复位为 `Normal`；
/// - `exit_high_priority()`：递减计数并递增 `qos_epoch`，当计数归零时返回 `Some(scheduled_epoch)`；
/// - `try_commit_eco_after_hysteresis(scheduled_epoch)`：仅当 `qos_epoch == scheduled_epoch`
///   且 `active_high_priority_count == 0` 时原子提交 `EcoBackground`（过期回调直接丢弃，杜绝覆盖刚进入的 P0）。
pub struct EcoQosController {
    qos_epoch: AtomicU64,
    active_high_priority_count: AtomicUsize,
    current_mode: std::sync::RwLock<QosMode>,
    hysteresis_ms: u64,
    backend: Arc<dyn ProcessQosBackend>,
}

impl EcoQosController {
    pub fn new(hysteresis_ms: u64, backend: Arc<dyn ProcessQosBackend>) -> Self {
        Self {
            qos_epoch: AtomicU64::new(0),
            active_high_priority_count: AtomicUsize::new(0),
            current_mode: std::sync::RwLock::new(QosMode::Normal),
            hysteresis_ms: hysteresis_ms.max(DEFAULT_ECO_HYSTERESIS_MS),
            backend,
        }
    }

    pub fn with_default_backend() -> Self {
        Self::new(DEFAULT_ECO_HYSTERESIS_MS, Arc::new(Win32ProcessQosBackend))
    }

    pub fn hysteresis_ms(&self) -> u64 {
        self.hysteresis_ms
    }

    pub fn qos_epoch(&self) -> u64 {
        self.qos_epoch.load(Ordering::SeqCst)
    }

    pub fn active_high_priority_count(&self) -> usize {
        self.active_high_priority_count.load(Ordering::SeqCst)
    }

    pub fn current_mode(&self) -> QosMode {
        *self.current_mode.read().unwrap_or_else(|e| e.into_inner())
    }

    /// P0 入口：同步递增 `qos_epoch` 与活跃计数，并立即复位至 `Normal`
    pub fn enter_high_priority(&self) -> u64 {
        let mut mode_guard = self.current_mode.write().unwrap_or_else(|e| e.into_inner());
        self.active_high_priority_count
            .fetch_add(1, Ordering::SeqCst);
        let epoch = self.qos_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        if *mode_guard != QosMode::Normal {
            let _ = self.backend.apply_process_mode(QosMode::Normal);
            *mode_guard = QosMode::Normal;
        }
        epoch
    }

    /// P0 退出：递减活跃计数并递增 `qos_epoch`；若计数归零返回待延迟 `>= 250ms` 校验的 `scheduled_epoch`
    pub fn exit_high_priority(&self) -> Option<u64> {
        let _mode_guard = self.current_mode.write().unwrap_or_else(|e| e.into_inner());
        let prev = self
            .active_high_priority_count
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                Some(v.saturating_sub(1))
            })
            .unwrap_or(0);
        let epoch = self.qos_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        if prev == 1 {
            Some(epoch)
        } else {
            None
        }
    }

    /// 迟滞定时器（`>= 250ms`）到期回调：按 `qos_epoch` 线性化校验，仅在无新 P0 闯入时切入 `EcoBackground`
    pub fn try_commit_eco_after_hysteresis(&self, scheduled_epoch: u64) -> bool {
        let mut mode_guard = self.current_mode.write().unwrap_or_else(|e| e.into_inner());
        if self.qos_epoch.load(Ordering::SeqCst) != scheduled_epoch {
            return false;
        }
        if self.active_high_priority_count.load(Ordering::SeqCst) != 0 {
            return false;
        }
        let applied = self.backend.apply_process_mode(QosMode::EcoBackground);
        if applied {
            *mode_guard = QosMode::EcoBackground;
        }
        applied
    }
}

/// 专用回填线程级 EcoQoS RAII 守卫（Spec §2.4.3）：
/// - **严禁**用于与 `P0` 共享的 Tokio `spawn_blocking` 池线程；仅用于独立专用回填 OS 线程；
/// - 构造时对当前线程施加 `SetThreadInformation(ThreadPowerThrottling, ControlMask = StateMask = EXECUTION_SPEED)`；
/// - `Drop` 时无条件复位 `StateMask = 0`，避免线程复用残留节流态。
pub struct BackfillThreadEcoGuard {
    active: bool,
}

impl BackfillThreadEcoGuard {
    pub fn enter_dedicated_backfill_thread() -> Self {
        let active = apply_current_thread_eco_qos(true);
        Self { active }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }
}

impl Drop for BackfillThreadEcoGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = apply_current_thread_eco_qos(false);
            self.active = false;
        }
    }
}

fn apply_current_thread_eco_qos(enable: bool) -> bool {
    #[cfg(windows)]
    {
        if !is_win11_eco_qos_supported() {
            return false;
        }
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadInformation, ThreadPowerThrottling,
            THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            THREAD_POWER_THROTTLING_STATE,
        };
        let state = THREAD_POWER_THROTTLING_STATE {
            Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: if enable {
                THREAD_POWER_THROTTLING_EXECUTION_SPEED
            } else {
                0
            },
        };
        unsafe {
            SetThreadInformation(
                GetCurrentThread(),
                ThreadPowerThrottling,
                &state as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
            ) != 0
        }
    }
    #[cfg(not(windows))]
    {
        let _ = enable;
        is_win11_eco_qos_supported()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct RecordingBackend {
        transitions: Mutex<Vec<QosMode>>,
    }

    impl RecordingBackend {
        fn new() -> Self {
            Self {
                transitions: Mutex::new(Vec::new()),
            }
        }
    }

    impl ProcessQosBackend for RecordingBackend {
        fn apply_process_mode(&self, mode: QosMode) -> bool {
            self.transitions.lock().unwrap().push(mode);
            true
        }
    }

    #[test]
    fn test_eco_qos_epoch_linearization_rejects_stale_timer() {
        let backend = Arc::new(RecordingBackend::new());
        let ctrl = EcoQosController::new(250, backend.clone());

        // P0 进入后退出，拿到 scheduled_epoch
        ctrl.enter_high_priority();
        let scheduled = ctrl.exit_high_priority().expect("计数归零应返回 scheduled_epoch");
        assert_eq!(ctrl.active_high_priority_count(), 0);

        // 在 250ms 迟滞到期前，新 P0 闯入
        ctrl.enter_high_priority();
        assert_eq!(ctrl.current_mode(), QosMode::Normal);

        // 过期定时器回调到来：qos_epoch 已失配，必须拒绝切入 EcoBackground
        assert!(!ctrl.try_commit_eco_after_hysteresis(scheduled));
        assert_eq!(ctrl.current_mode(), QosMode::Normal);

        // 新 P0 退出后，拿到最新 scheduled_epoch 才允许提交 EcoBackground
        let scheduled2 = ctrl.exit_high_priority().unwrap();
        assert!(ctrl.try_commit_eco_after_hysteresis(scheduled2));
        assert_eq!(ctrl.current_mode(), QosMode::EcoBackground);

        // 再次进入 P0 立即同步复位 Normal
        ctrl.enter_high_priority();
        assert_eq!(ctrl.current_mode(), QosMode::Normal);
        let log = backend.transitions.lock().unwrap().clone();
        assert_eq!(log, vec![QosMode::EcoBackground, QosMode::Normal]);
    }

    #[test]
    fn test_backfill_thread_eco_guard_raii_drop() {
        let guard = BackfillThreadEcoGuard::enter_dedicated_backfill_thread();
        // 在任何平台均可安全构造与 Drop（Win11 22H2+ 激活，其余透明降级）
        let _active = guard.is_active();
        drop(guard);
    }
}
