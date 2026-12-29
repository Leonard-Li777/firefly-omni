//! Thin Windows memory probe registry for `omni-core`.
//!
//! Full Win32 / DXGI / D3D12 / PDH topology probe lives in `omni-pro`.
//! In CE builds (or before `omni_pro::register_all_vault_slots()` runs),
//! calls fall back safely without waking GPUs or linking proprietary logic.

use std::sync::OnceLock;

use super::HostSystemMemorySnapshot;

pub trait ProWindowsMemoryProbe: Send + Sync {
    fn invalidate_topology_cache(&self);
    fn probe_host_system_memory_windows(&self) -> HostSystemMemorySnapshot;
}

static PRO_WINDOWS_MEMORY_PROBE: OnceLock<&'static dyn ProWindowsMemoryProbe> = OnceLock::new();

pub fn register_pro_windows_memory_probe(probe: &'static dyn ProWindowsMemoryProbe) {
    let _ = PRO_WINDOWS_MEMORY_PROBE.set(probe);
}

#[inline]
pub fn pro_windows_memory_probe() -> Option<&'static dyn ProWindowsMemoryProbe> {
    PRO_WINDOWS_MEMORY_PROBE.get().copied()
}

pub fn invalidate_topology_cache() {
    if let Some(probe) = pro_windows_memory_probe() {
        probe.invalidate_topology_cache();
    }
}

pub fn probe_host_system_memory_windows() -> HostSystemMemorySnapshot {
    if let Some(probe) = pro_windows_memory_probe() {
        return probe.probe_host_system_memory_windows();
    }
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
        source: "windows_probe_unregistered".to_string(),
    }
}
