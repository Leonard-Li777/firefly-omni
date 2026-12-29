//! 跨平台主机内存与多适配器 VRAM/UMA 探测模块（Post-v1.8 Ticket 01）
//!
//! 职责边界：
//! - 为 `GET /v1/runtime/memory` 提供 `HostSystemMemorySnapshot`（含按 LUID 维度的 `per_adapter_vram`）。
//! - Windows 下经 `windows_probe` 枚举全部非软件硬件适配器，缓存 DXGI + D3D12 UMA 拓扑与常驻 PDH 句柄，
//!   避免每次采样唤醒 D3cold 独显或冷建 PDH。
//! - 严禁触碰进程级粘滞门（`RUNTIME_INIT` / `DIRECTML_DISABLE_REASON` / `BIND_FAILED`）。

use serde::{Deserialize, Serialize};

#[cfg(target_os = "windows")]
pub mod windows_probe;

/// 适配器 UMA 三态判据（绝不把驱动异常 `dedicated == 0` 误判为 UMA 免显存门）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UmaStatus {
    ConfirmedUma,
    ConfirmedDiscrete,
    Unknown,
}

/// 单个硬件显卡适配器的显存与 UMA 快照（按 LUID 维度隔离，绝不跨卡相加）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterVramSnapshot {
    pub luid: String,
    pub name: String,
    pub uma_status: UmaStatus,
    pub dedicated_total_mb: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dedicated_used_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dedicated_free_mb: Option<u64>,
    pub shared_total_mb: u64,
    pub source: String,
}

/// 主机级 RAM / Commit Charge / 多适配器 VRAM 快照
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostSystemMemorySnapshot {
    pub ram_total_mb: u64,
    pub ram_available_mb: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_total_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_free_mb: Option<u64>,
    pub unified_memory: bool,
    pub per_adapter_vram: Vec<AdapterVramSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vram_total_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vram_free_mb: Option<u64>,
    /// "live" | "unknown" | "unsupported"
    pub vram_freshness: String,
    pub source: String,
}

/// 三态 UMA 纯函数判据：
/// - 仅 `d3d12_uma == Some(true)` 判为 `ConfirmedUma`；
/// - `d3d12_uma == Some(false)` 且 `dedicated_bytes > 0` 判为 `ConfirmedDiscrete`；
/// - 其余（查询失败或驱动异常报 `dedicated == 0`）一律 `Unknown`（fail-closed 双保险）。
#[inline]
pub fn classify_adapter_uma(d3d12_uma: Option<bool>, dedicated_bytes: u64) -> UmaStatus {
    match d3d12_uma {
        Some(true) => UmaStatus::ConfirmedUma,
        Some(false) if dedicated_bytes > 0 => UmaStatus::ConfirmedDiscrete,
        _ => UmaStatus::Unknown,
    }
}

/// 全局 `unified_memory` 纯函数判据：
/// - 只要存在任意 `ConfirmedDiscrete` 或 `Unknown`（或适配器列表为空），全局 `unified_memory = false`；
/// - 仅当全机硬件适配器非空且全部为 `ConfirmedUma` 时返回 `true`。
#[inline]
pub fn compute_global_unified_memory(statuses: &[UmaStatus]) -> bool {
    !statuses.is_empty() && statuses.iter().all(|s| *s == UmaStatus::ConfirmedUma)
}

/// 解析 PDH `\GPU Adapter Memory(*)\Dedicated Usage` 实例列表，按目标 LUID 前缀精准汇总（绝不跨卡相加）。
///
/// Windows PDH 实例名通常形如 `luid_0x00000000_0x00012345_phys_0`（大小写可能不同）。
pub fn sum_pdh_usage_for_luid(entries: &[(String, u64)], target_luid_prefix: &str) -> Option<u64> {
    if target_luid_prefix.is_empty() {
        return None;
    }
    let needle = target_luid_prefix.to_ascii_lowercase();
    let mut matched = false;
    let mut sum: u64 = 0;
    for (instance_name, bytes) in entries {
        let lower = instance_name.to_ascii_lowercase();
        if lower.starts_with(&needle) && lower.contains("_phys_") {
            matched = true;
            sum = sum.saturating_add(*bytes);
        }
    }
    if matched {
        Some(sum)
    } else {
        None
    }
}

/// 格式化适配器 LUID 为 PDH 前缀（`luid_0x{high:08x}_0x{low:08x}`）
#[inline]
pub fn format_luid_prefix(high_part: i32, low_part: u32) -> String {
    format!("luid_0x{:08x}_0x{:08x}", high_part as u32, low_part)
}

/// 失效 GPU 拓扑缓存（收到 `display-changed` / TDR `device-lost` / PDH 连续无效句柄时调用）
pub fn invalidate_gpu_topology_cache() {
    #[cfg(target_os = "windows")]
    windows_probe::invalidate_topology_cache();
}

/// 采样当前主机 RAM / Commit Charge / 多适配器 VRAM 快照
pub fn probe_host_system_memory() -> HostSystemMemorySnapshot {
    #[cfg(target_os = "windows")]
    {
        windows_probe::probe_host_system_memory_windows()
    }

    #[cfg(target_os = "macos")]
    {
        probe_host_system_memory_macos()
    }

    #[cfg(target_os = "linux")]
    {
        probe_host_system_memory_linux()
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        HostSystemMemorySnapshot {
            ram_total_mb: 0,
            ram_available_mb: 0,
            commit_total_mb: None,
            commit_free_mb: None,
            unified_memory: false,
            per_adapter_vram: Vec::new(),
            vram_total_mb: None,
            vram_free_mb: None,
            vram_freshness: "unsupported".to_string(),
            source: "unsupported_platform".to_string(),
        }
    }
}

#[cfg(target_os = "macos")]
fn probe_host_system_memory_macos() -> HostSystemMemorySnapshot {
    let is_apple_silicon = cfg!(target_arch = "aarch64");
    // macOS wired 统一内存预算约取物理 RAM 的 75%
    let ram_total_mb = read_macos_total_mem_mb();
    let vram_total_mb = if is_apple_silicon && ram_total_mb > 0 {
        Some((ram_total_mb * 3) / 4)
    } else {
        None
    };
    let adapters = if is_apple_silicon {
        vec![AdapterVramSnapshot {
            luid: "apple_silicon_uma".to_string(),
            name: "Apple Silicon Unified GPU".to_string(),
            uma_status: UmaStatus::ConfirmedUma,
            dedicated_total_mb: vram_total_mb.unwrap_or(0),
            dedicated_used_mb: None,
            dedicated_free_mb: None,
            shared_total_mb: ram_total_mb,
            source: "macos_apple_silicon".to_string(),
        }]
    } else {
        Vec::new()
    };
    HostSystemMemorySnapshot {
        ram_total_mb,
        ram_available_mb: 0,
        commit_total_mb: None,
        commit_free_mb: None,
        unified_memory: is_apple_silicon,
        per_adapter_vram: adapters,
        vram_total_mb,
        vram_free_mb: None,
        vram_freshness: if is_apple_silicon {
            "unsupported".to_string()
        } else {
            "unsupported".to_string()
        },
        source: "macos_sysctl".to_string(),
    }
}

#[cfg(target_os = "macos")]
fn read_macos_total_mem_mb() -> u64 {
    0
}

#[cfg(target_os = "linux")]
fn probe_host_system_memory_linux() -> HostSystemMemorySnapshot {
    let mut total_kb: u64 = 0;
    let mut avail_kb: u64 = 0;
    if let Ok(content) = std::fs::read_to_string("/proc/meminfo") {
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                total_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                avail_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
            }
        }
    }
    HostSystemMemorySnapshot {
        ram_total_mb: total_kb / 1024,
        ram_available_mb: avail_kb / 1024,
        commit_total_mb: None,
        commit_free_mb: None,
        unified_memory: false,
        per_adapter_vram: Vec::new(),
        vram_total_mb: None,
        vram_free_mb: None,
        vram_freshness: "unsupported".to_string(),
        source: "linux_proc_meminfo".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_adapter_uma_three_states() {
        // 1. D3D12 UMA == true -> ConfirmedUma（即便 dedicated == 0 或 128MB BIOS 预留）
        assert_eq!(classify_adapter_uma(Some(true), 0), UmaStatus::ConfirmedUma);
        assert_eq!(
            classify_adapter_uma(Some(true), 128 * 1024 * 1024),
            UmaStatus::ConfirmedUma
        );
        // 2. D3D12 UMA == false 且 dedicated > 0 -> ConfirmedDiscrete
        assert_eq!(
            classify_adapter_uma(Some(false), 8192 * 1024 * 1024),
            UmaStatus::ConfirmedDiscrete
        );
        // 3. D3D12 UMA == false 但 dedicated == 0 -> Unknown（严禁误判 UMA）
        assert_eq!(classify_adapter_uma(Some(false), 0), UmaStatus::Unknown);
        // 4. D3D12 查询失败 -> Unknown
        assert_eq!(classify_adapter_uma(None, 0), UmaStatus::Unknown);
        assert_eq!(
            classify_adapter_uma(None, 4096 * 1024 * 1024),
            UmaStatus::Unknown
        );
    }

    #[test]
    fn test_compute_global_unified_memory_hybrid_and_pure_uma() {
        assert!(!compute_global_unified_memory(&[]));
        assert!(compute_global_unified_memory(&[UmaStatus::ConfirmedUma]));
        // 混合双卡（核显 UMA + 独显）全局必须为 false
        assert!(!compute_global_unified_memory(&[
            UmaStatus::ConfirmedUma,
            UmaStatus::ConfirmedDiscrete
        ]));
        // 存在 Unknown 时保守为 false
        assert!(!compute_global_unified_memory(&[
            UmaStatus::ConfirmedUma,
            UmaStatus::Unknown
        ]));
    }

    #[test]
    fn test_sum_pdh_usage_for_luid_isolates_adapters() {
        let luid_dgpu = format_luid_prefix(0, 0x0001_0a2b);
        let luid_igpu = format_luid_prefix(0, 0x0001_ffff);
        let entries = vec![
            ("luid_0x00000000_0x00010A2B_phys_0".to_string(), 1024 * 1024 * 1500),
            ("luid_0x00000000_0x00010a2b_phys_1".to_string(), 1024 * 1024 * 500),
            ("luid_0x00000000_0x0001ffff_phys_0".to_string(), 1024 * 1024 * 200),
        ];
        // 仅汇总目标独显 LUID，不把核显 200MB 混算进来
        assert_eq!(
            sum_pdh_usage_for_luid(&entries, &luid_dgpu),
            Some(1024 * 1024 * 2000)
        );
        assert_eq!(
            sum_pdh_usage_for_luid(&entries, &luid_igpu),
            Some(1024 * 1024 * 200)
        );
        assert_eq!(
            sum_pdh_usage_for_luid(&entries, "luid_0x00000000_0x99999999"),
            None
        );
    }
}
