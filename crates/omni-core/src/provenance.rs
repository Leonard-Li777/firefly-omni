//! OS Provenance protocol DTOs, OSS `.lnk` / PE `VS_VERSIONINFO` extractors,
//! Win32 four-stage safety guards, independent bounded worker pool, and `ProProvenanceProvider` registry.
//!
//! Basic `.lnk` parsing (`parse_lnk_bytes`) and local `.exe` one-hop `VS_VERSIONINFO`
//! (`safe_extract_pe_version_info`, producing `targetKind = "pe_exe"`) live in OSS `omni-core`
//! so they work identically with or without `omni-pro`.
//! Pro-only enhancements (ADS `:Zone.Identifier`, macOS `WhereFroms`, screenshot heuristics, etc.)
//! are supplied via `pro_provenance_provider()`.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, OnceLock};
use std::time::Duration;

pub const ADS_READ_LIMIT_BYTES: usize = 16 * 1024;
pub const PROVENANCE_BINARY_READ_LIMIT_BYTES: usize = 64 * 1024;
pub const PE_RSRC_MAX_DEPTH: usize = 8;
pub const DEFAULT_PROVENANCE_IO_TIMEOUT_MS: u64 = 200;
pub const PROVENANCE_WORKER_SLOTS: usize = 4;

pub const WIN32_FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
pub const WIN32_FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
pub const WIN32_FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
pub const WIN32_FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

pub const WIN32_DRIVE_UNKNOWN: u32 = 0;
pub const WIN32_DRIVE_NO_ROOT_DIR: u32 = 1;
pub const WIN32_DRIVE_REMOVABLE: u32 = 2;
pub const WIN32_DRIVE_FIXED: u32 = 3;
pub const WIN32_DRIVE_REMOTE: u32 = 4;

static PROVENANCE_IO_TIMEOUT_COUNT: AtomicU64 = AtomicU64::new(0);
static PROVENANCE_ACTIVE_SLOTS: AtomicUsize = AtomicUsize::new(0);

pub fn provenance_io_timeout_count() -> u64 {
    PROVENANCE_IO_TIMEOUT_COUNT.load(Ordering::Relaxed)
}

pub fn record_provenance_io_timeout() -> u64 {
    PROVENANCE_IO_TIMEOUT_COUNT.fetch_add(1, Ordering::Relaxed) + 1
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FileProvenanceMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_program: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shortcut_description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_creator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exif_make: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exif_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_likely_screenshot: Option<bool>,
    pub provenance_status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SafeReadOutcome<T> {
    Ok(T),
    NotFound,
    Rejected(&'static str),
    Timeout,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShortcutInfo {
    pub target_program: Option<String>,
    pub target_path: Option<String>,
    pub shortcut_description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeVersionInfo {
    pub file_description: Option<String>,
    pub product_name: Option<String>,
    pub bytes_read: usize,
    pub budget_tripped: bool,
}

/// Trait implemented by `omni-pro` to supply Pro-enhanced provenance capabilities
/// (ADS `Zone.Identifier` reader, macOS `WhereFroms`, screenshot heuristics, URL domain sanitizer).
pub trait ProProvenanceProvider: Send + Sync + 'static {
    fn safe_read_file_bounded(
        &self,
        path: &Path,
        limit_bytes: usize,
        trusted_root: Option<&str>,
        timeout_ms: u64,
    ) -> SafeReadOutcome<Vec<u8>>;

    fn safe_read_zone_identifier(
        &self,
        path: &Path,
        trusted_root: Option<&str>,
        timeout_ms: u64,
    ) -> SafeReadOutcome<String>;

    fn safe_extract_pe_version_info(
        &self,
        path: &Path,
        trusted_root: Option<&str>,
        timeout_ms: u64,
    ) -> SafeReadOutcome<PeVersionInfo>;

    fn sanitize_source_url_domain(&self, raw: &str) -> Option<String>;

    fn parse_zone_identifier_content(&self, content: &str) -> (bool, Option<String>);

    fn parse_lnk_bytes(&self, data: &[u8]) -> Option<ShortcutInfo>;

    fn extract_where_froms_domain_from_bplist(&self, bytes: &[u8]) -> Option<String>;

    fn detect_is_likely_screenshot(
        &self,
        file_name: &str,
        exif_make: Option<&str>,
        exif_model: Option<&str>,
        exif_software: Option<&str>,
    ) -> bool;
}

static PRO_PROVENANCE_PROVIDER: OnceLock<&'static dyn ProProvenanceProvider> = OnceLock::new();

/// Register the global Pro provenance provider (idempotent first-writer-wins).
pub fn register_pro_provenance_provider(provider: &'static dyn ProProvenanceProvider) {
    let _ = PRO_PROVENANCE_PROVIDER.set(provider);
}

/// Fetch the registered Pro provenance provider, if any.
pub fn pro_provenance_provider() -> Option<&'static dyn ProProvenanceProvider> {
    PRO_PROVENANCE_PROVIDER.get().copied()
}

// ---------------------------------------------------------------------------
// Stage ①–④ pure validation helpers (unit-testable on all platforms)
// ---------------------------------------------------------------------------

/// Stage ①: Validate that `raw_path` is a strict local drive-letter `.exe` path.
/// Rejects UNC (`\\server\share`), extended/device prefixes (`\\?\`, `\\.\`, `\??\`, `//?/`),
/// environment variable expansion (`%VAR%`), and non-absolute / non-`.exe` paths.
pub fn validate_local_exe_path_syntax(raw_path: &str) -> Result<String, &'static str> {
    let trimmed = raw_path.trim().trim_matches('"');
    if trimmed.is_empty() {
        return Err("empty_path");
    }
    if trimmed.contains('%') {
        return Err("env_var_path_rejected");
    }
    if trimmed.starts_with(r"\\") || trimmed.starts_with("//") || trimmed.starts_with(r"\??\") {
        return Err("unc_or_device_prefix_rejected");
    }
    let normalized = trimmed.replace('/', "\\");
    let bytes = normalized.as_bytes();
    if bytes.len() < 7
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || bytes[2] != b'\\'
    {
        return Err("non_local_drive_path_rejected");
    }
    if !normalized.to_ascii_lowercase().ends_with(".exe") {
        return Err("non_exe_extension_rejected");
    }
    // Canonicalize drive letter to uppercase for consistent comparisons
    let mut out = String::with_capacity(normalized.len());
    out.push((bytes[0] as char).to_ascii_uppercase());
    out.push_str(&normalized[1..]);
    Ok(out)
}

/// Extract normalized drive root (`X:\`) from a local drive-letter path.
pub fn extract_local_drive_root(path_str: &str) -> Option<String> {
    let stripped = path_str
        .trim()
        .strip_prefix(r"\\?\")
        .or_else(|| path_str.trim().strip_prefix(r"\??\"))
        .unwrap_or(path_str.trim());
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(format!("{}:\\", (bytes[0] as char).to_ascii_uppercase()))
    } else {
        None
    }
}

/// Stage ②: Return true ONLY for `DRIVE_FIXED` (`3`).
/// Rejects `DRIVE_UNKNOWN`, `DRIVE_NO_ROOT_DIR`, `DRIVE_REMOVABLE`, `DRIVE_REMOTE`, etc.
#[inline]
pub fn is_drive_fixed_type(drive_type: u32) -> bool {
    drive_type == WIN32_DRIVE_FIXED
}

/// Strip `\\?\` prefix from `GetFinalPathNameByHandleW` output and explicitly reject `\\?\UNC\`.
pub fn strip_extended_prefix_and_reject_unc(raw_path: &str) -> Result<String, &'static str> {
    let trimmed = raw_path.trim();
    let upper = trimmed.to_ascii_uppercase();
    if upper.starts_with(r"\\?\UNC\")
        || upper.starts_with(r"\??\UNC\")
        || upper.starts_with("//?/UNC/")
    {
        return Err("final_path_unc_rejected");
    }
    if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        return Ok(rest.replace('/', "\\"));
    }
    if let Some(rest) = trimmed.strip_prefix(r"\??\") {
        return Ok(rest.replace('/', "\\"));
    }
    if trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        return Err("final_path_unc_rejected");
    }
    Ok(trimmed.replace('/', "\\"))
}

/// Normalize a path string for strict case-insensitive equality after long-path expansion.
pub fn normalize_for_strict_equality(p: &str) -> String {
    let s = p.trim().replace('/', "\\");
    let stripped = s
        .strip_prefix(r"\\?\")
        .or_else(|| s.strip_prefix(r"\??\"))
        .unwrap_or(&s);
    stripped.trim_end_matches('\\').to_lowercase()
}

/// Compare pre-checked path and handle final path after stripping extended prefix
/// and applying dual-side long-path normalization (case-insensitive).
pub fn paths_match_after_normalization(
    prechecked_long: &str,
    final_path_raw: &str,
) -> Result<(), &'static str> {
    let final_stripped = strip_extended_prefix_and_reject_unc(final_path_raw)?;
    let lhs = normalize_for_strict_equality(prechecked_long);
    let rhs = normalize_for_strict_equality(&final_stripped);
    if lhs.is_empty() || lhs != rhs {
        return Err("final_path_mismatch_toctou");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Independent bounded provenance worker pool with timeout cancellation
// ---------------------------------------------------------------------------

struct SlotGuard<'a>(&'a AtomicUsize);
impl<'a> Drop for SlotGuard<'a> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_slot(slots: &AtomicUsize, max_slots: usize) -> bool {
    let mut cur = slots.load(Ordering::Acquire);
    loop {
        if cur >= max_slots {
            return false;
        }
        match slots.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
}

/// Execute `task` on an independent bounded worker slot with `timeout_ms` budget.
/// Fast-rejects with `SafeReadOutcome::Timeout` when saturated or when the timeout expires,
/// without blocking the caller or Tokio's `spawn_blocking` pool.
pub fn run_with_bounded_slots<T, F>(
    slots: &'static AtomicUsize,
    max_slots: usize,
    timeout_ms: u64,
    task: F,
) -> SafeReadOutcome<T>
where
    T: Send + 'static,
    F: FnOnce() -> SafeReadOutcome<T> + Send + 'static,
{
    if !try_acquire_slot(slots, max_slots) {
        record_provenance_io_timeout();
        return SafeReadOutcome::Timeout;
    }

    let (tx, rx) = mpsc::channel::<SafeReadOutcome<T>>();
    #[cfg(windows)]
    let (tid_tx, tid_rx) = mpsc::channel::<usize>();

    let spawn_res = std::thread::Builder::new()
        .name("omni-provenance-io".to_string())
        .spawn(move || {
            let _slot_guard = SlotGuard(slots);
            #[cfg(windows)]
            {
                let h = win32_guards::open_current_thread_for_cancel();
                if tid_tx.send(h).is_err() {
                    win32_guards::close_thread_handle(h);
                }
            }
            let out = task();
            let _ = tx.send(out);
        });

    if spawn_res.is_err() {
        slots.fetch_sub(1, Ordering::AcqRel);
        record_provenance_io_timeout();
        return SafeReadOutcome::Timeout;
    }

    #[cfg(windows)]
    let worker_thread_handle = tid_rx.recv_timeout(Duration::from_millis(20)).unwrap_or(0);

    let outcome = match rx.recv_timeout(Duration::from_millis(timeout_ms.max(1))) {
        Ok(res) => res,
        Err(_) => {
            #[cfg(windows)]
            if worker_thread_handle != 0 {
                win32_guards::cancel_worker_thread_io(worker_thread_handle);
            }
            record_provenance_io_timeout();
            SafeReadOutcome::Timeout
        }
    };

    #[cfg(windows)]
    if worker_thread_handle != 0 {
        win32_guards::close_thread_handle(worker_thread_handle);
    }

    outcome
}

pub fn run_with_provenance_timeout<T, F>(timeout_ms: u64, task: F) -> SafeReadOutcome<T>
where
    T: Send + 'static,
    F: FnOnce() -> SafeReadOutcome<T> + Send + 'static,
{
    run_with_bounded_slots(
        &PROVENANCE_ACTIVE_SLOTS,
        PROVENANCE_WORKER_SLOTS,
        timeout_ms,
        task,
    )
}

// ---------------------------------------------------------------------------
// Win32 four-stage safe handle opener (Windows only)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win32_guards {
    use super::*;
    use std::ffi::OsStr;
    use std::fs::File;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FileAttributeTagInfo, GetDriveTypeW, GetFileInformationByHandleEx,
        GetFinalPathNameByHandleW, GetLongPathNameW, FILE_ATTRIBUTE_TAG_INFO,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::CancelSynchronousIo;
    use windows_sys::Win32::System::Threading::{GetCurrentThreadId, OpenThread, THREAD_TERMINATE};

    const FILE_NAME_NORMALIZED: u32 = 0x0;
    const VOLUME_NAME_DOS: u32 = 0x0;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    pub fn open_current_thread_for_cancel() -> usize {
        unsafe { OpenThread(THREAD_TERMINATE, 0, GetCurrentThreadId()) as usize }
    }

    pub fn cancel_worker_thread_io(thread_handle: usize) {
        unsafe {
            let _ = CancelSynchronousIo(thread_handle as HANDLE);
        }
    }

    pub fn close_thread_handle(handle: usize) {
        unsafe {
            let _ = CloseHandle(handle as HANDLE);
        }
    }

    /// Call `GetLongPathNameW` to expand 8.3 short names (e.g. `PROGRA~1` -> `Program Files`).
    pub fn to_long_path(path: &str) -> String {
        let wide = to_wide_null(path);
        let mut buf = vec![0u16; 1024];
        let len = unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if len == 0 {
            return path.to_string();
        }
        if (len as usize) >= buf.len() {
            buf.resize(len as usize + 1, 0);
            let len2 =
                unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
            if len2 == 0 || (len2 as usize) >= buf.len() {
                return path.to_string();
            }
            return String::from_utf16_lossy(&buf[..len2 as usize]);
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }

    fn get_attribute_tag_info(h: HANDLE) -> Option<FILE_ATTRIBUTE_TAG_INFO> {
        let mut info: FILE_ATTRIBUTE_TAG_INFO = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            GetFileInformationByHandleEx(
                h,
                FileAttributeTagInfo,
                &mut info as *mut _ as *mut core::ffi::c_void,
                std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        };
        if ok != 0 { Some(info) } else { None }
    }

    fn get_final_path(h: HANDLE) -> Option<String> {
        let mut buf = vec![0u16; 1024];
        let len = unsafe {
            GetFinalPathNameByHandleW(
                h,
                buf.as_mut_ptr(),
                buf.len() as u32,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        };
        if len == 0 {
            return None;
        }
        if (len as usize) >= buf.len() {
            buf.resize(len as usize + 1, 0);
            let len2 = unsafe {
                GetFinalPathNameByHandleW(
                    h,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
                )
            };
            if len2 == 0 || (len2 as usize) >= buf.len() {
                return None;
            }
            return Some(String::from_utf16_lossy(&buf[..len2 as usize]));
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }

    /// Stage ③: Walk every ancestor directory from root (`X:\`) down to parent without
    /// following reparse points; immediately reject if any component has `FILE_ATTRIBUTE_REPARSE_POINT`.
    fn verify_no_reparse_points_root_to_leaf(normalized_path: &str) -> Result<(), &'static str> {
        let path = Path::new(normalized_path);
        let mut ancestors: Vec<std::path::PathBuf> = Vec::new();
        let mut cur = path.parent();
        while let Some(p) = cur {
            if p.as_os_str().is_empty() {
                break;
            }
            ancestors.push(p.to_path_buf());
            cur = p.parent();
            if ancestors.len() > 64 {
                return Err("ancestor_depth_exceeded");
            }
        }
        ancestors.reverse();

        for dir in ancestors {
            let dir_str = dir.to_string_lossy();
            let wide = to_wide_null(&dir_str);
            let h_raw = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    FILE_READ_ATTRIBUTES,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS
                        | FILE_FLAG_OPEN_REPARSE_POINT
                        | FILE_FLAG_OPEN_NO_RECALL,
                    std::ptr::null_mut(),
                )
            };
            if h_raw == INVALID_HANDLE_VALUE || h_raw.is_null() {
                let err = unsafe { GetLastError() };
                if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
                    return Err("ancestor_not_found");
                }
                return Err("ancestor_open_failed");
            }
            // RAII OwnedHandle guarantees release on all paths
            let owned = unsafe { OwnedHandle::from_raw_handle(h_raw as _) };
            let attr_info =
                get_attribute_tag_info(owned.as_raw_handle() as HANDLE).ok_or("ancestor_attr_query_failed")?;
            if (attr_info.FileAttributes & WIN32_FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                return Err("ancestor_reparse_point_rejected");
            }
        }
        Ok(())
    }

    /// Execute the full Win32 four-stage safety chain and return the verified `File`
    /// wrapping the single RAII `OwnedHandle` (never reopen by path).
    pub fn open_safe_local_exe(raw_path: &Path) -> SafeReadOutcome<File> {
        let raw_str = raw_path.to_string_lossy();

        // Stage ①: Strict local drive-letter `.exe` syntax pre-check
        let normalized = match validate_local_exe_path_syntax(&raw_str) {
            Ok(p) => p,
            Err(r) => return SafeReadOutcome::Rejected(r),
        };

        // Stage ②: Volume type check — allow ONLY DRIVE_FIXED
        let root = match extract_local_drive_root(&normalized) {
            Some(r) => r,
            None => return SafeReadOutcome::Rejected("invalid_drive_root"),
        };
        let root_wide = to_wide_null(&root);
        let drive_type = unsafe { GetDriveTypeW(root_wide.as_ptr()) };
        if !is_drive_fixed_type(drive_type) {
            return SafeReadOutcome::Rejected("non_fixed_drive_rejected");
        }

        // Stage ③: Root-to-leaf ancestor reparse point check
        if let Err(reason) = verify_no_reparse_points_root_to_leaf(&normalized) {
            if reason == "ancestor_not_found" {
                return SafeReadOutcome::NotFound;
            }
            return SafeReadOutcome::Rejected(reason);
        }

        // Stage ④: Controlled RAII OwnedHandle open + final-path dual-side long-path equality
        let wide = to_wide_null(&normalized);
        let h_raw = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL,
                std::ptr::null_mut(),
            )
        };
        if h_raw == INVALID_HANDLE_VALUE || h_raw.is_null() {
            let err = unsafe { GetLastError() };
            if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
                return SafeReadOutcome::NotFound;
            }
            return SafeReadOutcome::Rejected("create_file_failed");
        }
        let owned = unsafe { OwnedHandle::from_raw_handle(h_raw as _) };
        let handle = owned.as_raw_handle() as HANDLE;

        let attr_info = match get_attribute_tag_info(handle) {
            Some(v) => v,
            None => return SafeReadOutcome::Rejected("attr_tag_query_failed"),
        };
        let forbidden = WIN32_FILE_ATTRIBUTE_REPARSE_POINT
            | WIN32_FILE_ATTRIBUTE_OFFLINE
            | WIN32_FILE_ATTRIBUTE_RECALL_ON_OPEN
            | WIN32_FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
        if (attr_info.FileAttributes & forbidden) != 0 {
            return SafeReadOutcome::Rejected("leaf_reparse_or_offline_rejected");
        }

        let final_raw = match get_final_path(handle) {
            Some(p) => p,
            None => return SafeReadOutcome::Rejected("final_path_query_failed"),
        };
        let final_stripped = match strip_extended_prefix_and_reject_unc(&final_raw) {
            Ok(p) => p,
            Err(r) => return SafeReadOutcome::Rejected(r),
        };

        // Dual-side long-path normalization (expands 8.3 names like PROGRA~1) + case-insensitive equality
        let prechecked_long = to_long_path(&normalized);
        let final_long = to_long_path(&final_stripped);
        if let Err(r) = paths_match_after_normalization(&prechecked_long, &final_long) {
            return SafeReadOutcome::Rejected(r);
        }

        // Reuse the exact same opened handle (RAII transferred into File)
        SafeReadOutcome::Ok(File::from(owned))
    }
}

// ---------------------------------------------------------------------------
// OSS `.lnk` parser (MS-SHLLINK) & PE `.rsrc` (`VS_VERSIONINFO`) reader
// ---------------------------------------------------------------------------

pub fn parse_lnk_bytes_core(data: &[u8]) -> Option<ShortcutInfo> {
    let slice = if data.len() > PROVENANCE_BINARY_READ_LIMIT_BYTES {
        &data[..PROVENANCE_BINARY_READ_LIMIT_BYTES]
    } else {
        data
    };
    if slice.len() < 76 {
        return None;
    }
    if u32::from_le_bytes(slice[0..4].try_into().ok()?) != 0x4C {
        return None;
    }
    const LNK_CLSID: [u8; 16] = [
        0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x46,
    ];
    if slice[4..20] != LNK_CLSID {
        return None;
    }
    let link_flags = u32::from_le_bytes(slice[20..24].try_into().ok()?);
    let mut offset = 76usize;
    let mut info = ShortcutInfo::default();

    // HasLinkTargetIDList
    if (link_flags & (1 << 0)) != 0 {
        if offset + 2 > slice.len() {
            return Some(info);
        }
        let id_size = u16::from_le_bytes(slice[offset..offset + 2].try_into().ok()?) as usize;
        offset = offset.saturating_add(2).saturating_add(id_size);
        if offset > slice.len() {
            return Some(info);
        }
    }

    // HasLinkInfo
    if (link_flags & (1 << 1)) != 0 {
        if offset + 4 > slice.len() {
            return Some(info);
        }
        let li_size = u32::from_le_bytes(slice[offset..offset + 4].try_into().ok()?) as usize;
        if li_size >= 28 && offset.saturating_add(li_size) <= slice.len() {
            let li = &slice[offset..offset + li_size];
            let li_hdr = u32::from_le_bytes(li[4..8].try_into().ok()?) as usize;
            let li_flags = u32::from_le_bytes(li[8..12].try_into().ok()?);
            // VolumeIDAndLocalBasePath
            if (li_flags & 1) != 0 {
                if li_hdr >= 0x24 && li.len() >= 32 {
                    let u_off = u32::from_le_bytes(li[28..32].try_into().ok()?) as usize;
                    if u_off > 0 && u_off < li.len() {
                        if let Some(s) = read_utf16le_cstring(&li[u_off..]) {
                            let cleaned = s.trim().trim_matches('"');
                            if !cleaned.is_empty() {
                                info.target_path = Some(cleaned.to_string());
                                info.target_program = extract_program_basename(cleaned);
                            }
                        }
                    }
                }
                if info.target_program.is_none() {
                    let a_off = u32::from_le_bytes(li[16..20].try_into().ok()?) as usize;
                    if a_off > 0 && a_off < li.len() {
                        if let Some(s) = read_ascii_cstring(&li[a_off..]) {
                            let cleaned = s.trim().trim_matches('"');
                            if !cleaned.is_empty() {
                                info.target_path = Some(cleaned.to_string());
                                info.target_program = extract_program_basename(cleaned);
                            }
                        }
                    }
                }
            }
        }
        offset = offset.saturating_add(li_size);
        if offset > slice.len() {
            return Some(info);
        }
    }

    let is_unicode = (link_flags & (1 << 7)) != 0;
    // HasName (description)
    if (link_flags & (1 << 2)) != 0 {
        if let Some((name, next_off)) = read_counted_string(slice, offset, is_unicode) {
            let t = name.trim();
            if !t.is_empty() {
                info.shortcut_description = Some(t.to_string());
            }
            offset = next_off;
        } else {
            return Some(info);
        }
    }
    // HasRelativePath
    if (link_flags & (1 << 3)) != 0 {
        if let Some((rel, _)) = read_counted_string(slice, offset, is_unicode) {
            if info.target_program.is_none() {
                info.target_program = extract_program_basename(&rel);
            }
        }
    }
    Some(info)
}

fn read_counted_string(slice: &[u8], offset: usize, is_unicode: bool) -> Option<(String, usize)> {
    if offset + 2 > slice.len() {
        return None;
    }
    let count = u16::from_le_bytes(slice[offset..offset + 2].try_into().ok()?) as usize;
    let start = offset + 2;
    let byte_len = if is_unicode { count.checked_mul(2)? } else { count };
    let end = start.checked_add(byte_len)?;
    if end > slice.len() {
        return None;
    }
    let text = if is_unicode {
        let u16s: Vec<u16> = slice[start..end]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else {
        String::from_utf8_lossy(&slice[start..end]).into_owned()
    };
    Some((text, end))
}

fn read_utf16le_cstring(slice: &[u8]) -> Option<String> {
    let mut u16s = Vec::new();
    for chunk in slice.chunks_exact(2) {
        let v = u16::from_le_bytes([chunk[0], chunk[1]]);
        if v == 0 {
            break;
        }
        u16s.push(v);
    }
    if u16s.is_empty() {
        None
    } else {
        Some(String::from_utf16_lossy(&u16s))
    }
}

fn read_ascii_cstring(slice: &[u8]) -> Option<String> {
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    if end == 0 {
        None
    } else {
        Some(String::from_utf8_lossy(&slice[..end]).into_owned())
    }
}

fn extract_program_basename(raw: &str) -> Option<String> {
    let cleaned = raw.trim().trim_matches('"');
    if cleaned.is_empty() {
        return None;
    }
    let name = cleaned
        .rsplit(|c| c == '\\' || c == '/')
        .next()
        .unwrap_or(cleaned)
        .trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

struct BudgetedReader<R> {
    inner: R,
    bytes_read: usize,
    max_bytes: usize,
    tripped: bool,
}

impl<R: Read + Seek> BudgetedReader<R> {
    fn new(inner: R, max_bytes: usize) -> Self {
        Self {
            inner,
            bytes_read: 0,
            max_bytes,
            tripped: false,
        }
    }
    fn read_at(&mut self, offset: u64, len: usize) -> Option<Vec<u8>> {
        if len == 0 {
            return Some(Vec::new());
        }
        if self.bytes_read.saturating_add(len) > self.max_bytes {
            self.tripped = true;
            return None;
        }
        self.inner.seek(SeekFrom::Start(offset)).ok()?;
        let mut buf = vec![0u8; len];
        self.inner.read_exact(&mut buf).ok()?;
        self.bytes_read += len;
        Some(buf)
    }
}

pub fn extract_pe_version_info_from_reader<R: Read + Seek>(reader: R) -> PeVersionInfo {
    let mut br = BudgetedReader::new(reader, PROVENANCE_BINARY_READ_LIMIT_BYTES);
    let mut out = PeVersionInfo::default();
    let dos = match br.read_at(0, 64) {
        Some(b) => b,
        None => {
            out.bytes_read = br.bytes_read;
            out.budget_tripped = br.tripped;
            return out;
        }
    };
    if &dos[0..2] != b"MZ" {
        out.bytes_read = br.bytes_read;
        return out;
    }
    let e_lfanew = u32::from_le_bytes(dos[60..64].try_into().unwrap()) as u64;
    let pe_hdr = match br.read_at(e_lfanew, 24) {
        Some(b) => b,
        None => {
            out.bytes_read = br.bytes_read;
            out.budget_tripped = br.tripped;
            return out;
        }
    };
    if &pe_hdr[0..4] != b"PE\0\0" {
        out.bytes_read = br.bytes_read;
        return out;
    }
    let num_sections = u16::from_le_bytes(pe_hdr[6..8].try_into().unwrap()) as usize;
    let opt_hdr_size = u16::from_le_bytes(pe_hdr[20..22].try_into().unwrap()) as u64;
    if num_sections == 0 || num_sections > 96 {
        out.bytes_read = br.bytes_read;
        return out;
    }
    let sec_table_off = e_lfanew.saturating_add(24).saturating_add(opt_hdr_size);
    let sec_table = match br.read_at(sec_table_off, num_sections * 40) {
        Some(b) => b,
        None => {
            out.bytes_read = br.bytes_read;
            out.budget_tripped = br.tripped;
            return out;
        }
    };
    let mut rsrc_section: Option<(u32, u64, u64)> = None;
    for idx in 0..num_sections {
        let entry = &sec_table[idx * 40..(idx + 1) * 40];
        let name = &entry[0..8];
        if name.starts_with(b".rsrc\0") || name == b".rsrc\0\0\0" {
            let vaddr = u32::from_le_bytes(entry[12..16].try_into().unwrap());
            let raw_size = u32::from_le_bytes(entry[16..20].try_into().unwrap()) as u64;
            let raw_ptr = u32::from_le_bytes(entry[20..24].try_into().unwrap()) as u64;
            rsrc_section = Some((vaddr, raw_ptr, raw_size));
            break;
        }
    }
    let (rsrc_vaddr, rsrc_raw_ptr, rsrc_raw_size) = match rsrc_section {
        Some(s) if s.2 >= 16 => s,
        _ => {
            out.bytes_read = br.bytes_read;
            return out;
        }
    };
    let mut visited_dirs: HashSet<u64> = HashSet::new();
    if let Some((data_rva, data_size)) = find_rt_version_data_entry(
        &mut br,
        rsrc_raw_ptr,
        rsrc_raw_size,
        0,
        0,
        true,
        &mut visited_dirs,
    ) {
        if data_rva >= rsrc_vaddr && data_size > 0 {
            let rel_off = (data_rva - rsrc_vaddr) as u64;
            let rem = PROVENANCE_BINARY_READ_LIMIT_BYTES.saturating_sub(br.bytes_read);
            if (data_size as usize) > rem {
                br.tripped = true;
            }
            let clamped = (data_size as usize).min(rem);
            if rel_off < rsrc_raw_size && clamped > 0 {
                if let Some(version_bytes) =
                    br.read_at(rsrc_raw_ptr.saturating_add(rel_off), clamped)
                {
                    let (fd, pn) = parse_vs_version_info_strings(&version_bytes);
                    out.file_description = fd;
                    out.product_name = pn;
                }
            }
        }
    }
    out.bytes_read = br.bytes_read;
    out.budget_tripped = br.tripped;
    out
}

fn find_rt_version_data_entry<R: Read + Seek>(
    br: &mut BudgetedReader<R>,
    rsrc_base: u64,
    rsrc_size: u64,
    dir_rel_off: u64,
    depth: usize,
    require_rt_version_id: bool,
    visited: &mut HashSet<u64>,
) -> Option<(u32, u32)> {
    const RT_VERSION_ID: u32 = 16;
    if depth >= PE_RSRC_MAX_DEPTH || dir_rel_off >= rsrc_size {
        br.tripped = true;
        return None;
    }
    if !visited.insert(dir_rel_off) {
        br.tripped = true;
        return None;
    }
    let hdr = br.read_at(rsrc_base.saturating_add(dir_rel_off), 16)?;
    let num_named = u16::from_le_bytes(hdr[12..14].try_into().unwrap()) as usize;
    let num_id = u16::from_le_bytes(hdr[14..16].try_into().unwrap()) as usize;
    let total = num_named.saturating_add(num_id).min(256);
    if total == 0 {
        return None;
    }
    let entries_buf =
        br.read_at(rsrc_base.saturating_add(dir_rel_off).saturating_add(16), total * 8)?;
    for i in 0..total {
        let name_or_id = u32::from_le_bytes(entries_buf[i * 8..i * 8 + 4].try_into().unwrap());
        let off_to_data = u32::from_le_bytes(entries_buf[i * 8 + 4..i * 8 + 8].try_into().unwrap());
        if require_rt_version_id && name_or_id != RT_VERSION_ID {
            continue;
        }
        let is_subdir = (off_to_data & 0x8000_0000) != 0;
        let child_off = (off_to_data & 0x7FFF_FFFF) as u64;
        if is_subdir {
            if let Some(found) = find_rt_version_data_entry(
                br,
                rsrc_base,
                rsrc_size,
                child_off,
                depth + 1,
                false,
                visited,
            ) {
                return Some(found);
            }
        } else if child_off + 16 <= rsrc_size {
            if let Some(de) = br.read_at(rsrc_base.saturating_add(child_off), 16) {
                let rva = u32::from_le_bytes(de[0..4].try_into().unwrap());
                let size = u32::from_le_bytes(de[4..8].try_into().unwrap());
                return Some((rva, size));
            }
        }
    }
    None
}

pub fn parse_vs_version_info_strings(bytes: &[u8]) -> (Option<String>, Option<String>) {
    (
        find_utf16le_version_kv(bytes, "FileDescription"),
        find_utf16le_version_kv(bytes, "ProductName"),
    )
}

fn find_utf16le_version_kv(bytes: &[u8], key: &str) -> Option<String> {
    let mut pattern = Vec::with_capacity((key.len() + 1) * 2);
    for ch in key.encode_utf16() {
        pattern.extend_from_slice(&ch.to_le_bytes());
    }
    pattern.extend_from_slice(&[0u8, 0u8]);
    let pos = bytes.windows(pattern.len()).position(|w| w == pattern.as_slice())?;
    let mut val_start = pos + pattern.len();
    let mut skipped = 0usize;
    while val_start + 1 < bytes.len()
        && bytes[val_start] == 0
        && bytes[val_start + 1] == 0
        && skipped < 4
    {
        val_start += 2;
        skipped += 2;
    }
    if val_start >= bytes.len() {
        return None;
    }
    let text = read_utf16le_cstring(&bytes[val_start..])?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

// ---------------------------------------------------------------------------
// Public entrypoints (OSS core for `.lnk`/PE; Pro provider for enhancements)
// ---------------------------------------------------------------------------

pub fn sanitize_source_url_domain(raw: &str) -> Option<String> {
    pro_provenance_provider().and_then(|p| p.sanitize_source_url_domain(raw))
}

pub fn safe_read_file_bounded(
    path: &Path,
    limit_bytes: usize,
    trusted_root: Option<&str>,
    timeout_ms: u64,
) -> SafeReadOutcome<Vec<u8>> {
    if let Some(p) = pro_provenance_provider() {
        return p.safe_read_file_bounded(path, limit_bytes, trusted_root, timeout_ms);
    }
    let owned_path = path.to_path_buf();
    run_with_provenance_timeout(timeout_ms, move || {
        let raw = owned_path.to_string_lossy();
        if raw.starts_with(r"\\") || raw.starts_with("//") || raw.starts_with(r"\??\") {
            return SafeReadOutcome::Rejected("unc_or_device_prefix_rejected");
        }
        let file = match std::fs::File::open(&owned_path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return SafeReadOutcome::NotFound,
            Err(_) => return SafeReadOutcome::Rejected("open_failed"),
        };
        let mut buf = Vec::with_capacity(limit_bytes.min(4096));
        match file.take(limit_bytes as u64).read_to_end(&mut buf) {
            Ok(_) => SafeReadOutcome::Ok(buf),
            Err(_) => SafeReadOutcome::Rejected("read_failed"),
        }
    })
}

pub fn safe_read_zone_identifier(
    path: &Path,
    trusted_root: Option<&str>,
    timeout_ms: u64,
) -> SafeReadOutcome<String> {
    match pro_provenance_provider() {
        Some(p) => p.safe_read_zone_identifier(path, trusted_root, timeout_ms),
        None => SafeReadOutcome::NotFound,
    }
}

pub fn parse_zone_identifier_content(content: &str) -> (bool, Option<String>) {
    match pro_provenance_provider() {
        Some(p) => p.parse_zone_identifier_content(content),
        None => (false, None),
    }
}

/// OSS `.lnk` parser (always available without `omni-pro`).
pub fn parse_lnk_bytes(data: &[u8]) -> Option<ShortcutInfo> {
    parse_lnk_bytes_core(data).or_else(|| pro_provenance_provider().and_then(|p| p.parse_lnk_bytes(data)))
}

/// OSS safe local `.exe` PE `VS_VERSIONINFO` extractor running the Win32 four-stage
/// safety chain inside the independent bounded provenance worker pool (always available without `omni-pro`).
pub fn safe_extract_pe_version_info(
    path: &Path,
    _trusted_root: Option<&str>,
    timeout_ms: u64,
) -> SafeReadOutcome<PeVersionInfo> {
    let owned_path = path.to_path_buf();
    run_with_provenance_timeout(timeout_ms, move || {
        #[cfg(windows)]
        {
            match win32_guards::open_safe_local_exe(&owned_path) {
                SafeReadOutcome::Ok(file) => {
                    SafeReadOutcome::Ok(extract_pe_version_info_from_reader(file))
                }
                SafeReadOutcome::NotFound => SafeReadOutcome::NotFound,
                SafeReadOutcome::Rejected(r) => SafeReadOutcome::Rejected(r),
                SafeReadOutcome::Timeout => SafeReadOutcome::Timeout,
            }
        }
        #[cfg(not(windows))]
        {
            let raw = owned_path.to_string_lossy();
            if let Err(r) = validate_local_exe_path_syntax(&raw) {
                return SafeReadOutcome::Rejected(r);
            }
            match std::fs::File::open(&owned_path) {
                Ok(file) => SafeReadOutcome::Ok(extract_pe_version_info_from_reader(file)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => SafeReadOutcome::NotFound,
                Err(_) => SafeReadOutcome::Rejected("open_failed"),
            }
        }
    })
}

pub fn extract_where_froms_domain_from_bplist(bytes: &[u8]) -> Option<String> {
    pro_provenance_provider().and_then(|p| p.extract_where_froms_domain_from_bplist(bytes))
}

pub fn detect_is_likely_screenshot(
    file_name: &str,
    exif_make: Option<&str>,
    exif_model: Option<&str>,
    exif_software: Option<&str>,
) -> bool {
    match pro_provenance_provider() {
        Some(p) => p.detect_is_likely_screenshot(file_name, exif_make, exif_model, exif_software),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn ce_fallback_keeps_pro_enhancements_safe_without_provider() {
        assert_eq!(FileProvenanceMeta::default().provenance_status, "");
        assert_eq!(
            safe_read_zone_identifier(
                Path::new("C:\\dummy.txt"),
                None,
                DEFAULT_PROVENANCE_IO_TIMEOUT_MS
            ),
            SafeReadOutcome::NotFound
        );
        assert_eq!(
            safe_read_file_bounded(
                Path::new("C:\\dummy.txt"),
                1024,
                None,
                DEFAULT_PROVENANCE_IO_TIMEOUT_MS
            ),
            SafeReadOutcome::NotFound
        );
        assert_eq!(
            safe_extract_pe_version_info(
                Path::new("C:\\dummy.exe"),
                None,
                DEFAULT_PROVENANCE_IO_TIMEOUT_MS
            ),
            SafeReadOutcome::NotFound
        );
        assert_eq!(
            parse_zone_identifier_content("ZoneId=3\nHostUrl=https://example.com"),
            (false, None)
        );
        assert!(parse_lnk_bytes(&[]).is_none());
        assert!(sanitize_source_url_domain("https://example.com/a").is_none());
        assert!(!detect_is_likely_screenshot("screenshot.png", None, None, None));
    }

    #[test]
    fn stage1_syntax_precheck_accepts_local_exe_and_rejects_unc_env_relative() {
        assert_eq!(
            validate_local_exe_path_syntax(r"c:\Program Files\App\app.EXE"),
            Ok(r"C:\Program Files\App\app.EXE".to_string())
        );
        for bad in [
            "",
            r"\\server\share\a.exe",
            r"\\?\UNC\server\share\a.exe",
            r"\\?\C:\Windows\notepad.exe",
            r"\\.\pipe\foo.exe",
            r"\??\C:\Windows\notepad.exe",
            "//server/share/a.exe",
            r"%WINDIR%\system32\notepad.exe",
            r"relative\path\a.exe",
            r"C:\Windows\readme.txt",
            r"C:foo.exe",
        ] {
            assert!(
                validate_local_exe_path_syntax(bad).is_err(),
                "expected rejection for: {}",
                bad
            );
        }
    }

    #[test]
    fn stage2_drive_type_allows_only_drive_fixed() {
        assert!(is_drive_fixed_type(WIN32_DRIVE_FIXED));
        assert!(!is_drive_fixed_type(WIN32_DRIVE_UNKNOWN));
        assert!(!is_drive_fixed_type(WIN32_DRIVE_NO_ROOT_DIR));
        assert!(!is_drive_fixed_type(WIN32_DRIVE_REMOVABLE));
        assert!(!is_drive_fixed_type(WIN32_DRIVE_REMOTE));
        assert!(!is_drive_fixed_type(5)); // DRIVE_CDROM
        assert!(!is_drive_fixed_type(6)); // DRIVE_RAMDISK
    }

    #[test]
    fn stage4_extended_prefix_strip_unc_reject_and_long_path_case_insensitive_compare() {
        assert_eq!(
            strip_extended_prefix_and_reject_unc(r"\\?\C:\Program Files\App\app.exe"),
            Ok(r"C:\Program Files\App\app.exe".to_string())
        );
        assert_eq!(
            strip_extended_prefix_and_reject_unc(r"\\?\UNC\nas\share\app.exe"),
            Err("final_path_unc_rejected")
        );
        assert_eq!(
            strip_extended_prefix_and_reject_unc(r"\??\UNC\nas\share\app.exe"),
            Err("final_path_unc_rejected")
        );
        assert!(
            paths_match_after_normalization(
                r"C:\Program Files\MyApp\app.exe",
                r"\\?\c:\program files\myapp\APP.EXE"
            )
            .is_ok()
        );
        // Mismatch detects same-volume junction TOCTOU
        assert_eq!(
            paths_match_after_normalization(
                r"C:\Program Files\MyApp\app.exe",
                r"\\?\C:\Users\attacker\evil.exe"
            ),
            Err("final_path_mismatch_toctou")
        );
    }

    #[cfg(windows)]
    #[test]
    fn stage4_win32_8_3_short_name_expands_to_long_path_for_equality() {
        let short_path = r"C:\PROGRA~1";
        let expanded = win32_guards::to_long_path(short_path);
        assert!(
            expanded.to_ascii_lowercase().contains("program files"),
            "expected PROGRA~1 to expand to Program Files, got: {}",
            expanded
        );
        assert!(paths_match_after_normalization(&expanded, r"\\?\c:\program files").is_ok());
    }

    #[test]
    fn bounded_worker_pool_fast_rejects_when_saturated() {
        static TEST_SLOTS: AtomicUsize = AtomicUsize::new(0);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let b_clone = barrier.clone();

        // Fill the single slot with a blocking task
        let handle = std::thread::spawn(move || {
            run_with_bounded_slots(&TEST_SLOTS, 1, 500, move || {
                b_clone.wait();
                std::thread::sleep(Duration::from_millis(80));
                SafeReadOutcome::Ok(42u32)
            })
        });

        barrier.wait();
        let before = provenance_io_timeout_count();
        let rejected = run_with_bounded_slots(&TEST_SLOTS, 1, 50, || SafeReadOutcome::Ok(99u32));
        assert_eq!(rejected, SafeReadOutcome::Timeout);
        assert!(provenance_io_timeout_count() > before);

        let ok = handle.join().unwrap();
        assert_eq!(ok, SafeReadOutcome::Ok(42));
    }

    #[test]
    fn oss_parse_lnk_bytes_extracts_target_path_program_and_description() {
        let mut buf = vec![0u8; 76];
        buf[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
        buf[4..20].copy_from_slice(&[
            0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x46,
        ]);
        // HasLinkInfo (1<<1) | HasName (1<<2) | IsUnicode (1<<7)
        let flags: u32 = (1 << 1) | (1 << 2) | (1 << 7);
        buf[20..24].copy_from_slice(&flags.to_le_bytes());

        // Minimal LinkInfo with ANSI LocalBasePath
        let target = b"C:\\Program Files\\Demo\\demo.exe\0";
        let li_hdr_size = 28u32;
        let li_size = li_hdr_size + target.len() as u32;
        let mut li = vec![0u8; li_size as usize];
        li[0..4].copy_from_slice(&li_size.to_le_bytes());
        li[4..8].copy_from_slice(&li_hdr_size.to_le_bytes());
        li[8..12].copy_from_slice(&1u32.to_le_bytes()); // VolumeIDAndLocalBasePath
        li[16..20].copy_from_slice(&li_hdr_size.to_le_bytes());
        li[li_hdr_size as usize..].copy_from_slice(target);
        buf.extend_from_slice(&li);

        // NAME_STRING (UTF-16LE)
        let desc = "Demo App Shortcut";
        let desc_u16: Vec<u16> = desc.encode_utf16().collect();
        buf.extend_from_slice(&(desc_u16.len() as u16).to_le_bytes());
        for ch in desc_u16 {
            buf.extend_from_slice(&ch.to_le_bytes());
        }

        let sc = parse_lnk_bytes(&buf).expect("should parse valid .lnk");
        assert_eq!(sc.target_path.as_deref(), Some(r"C:\Program Files\Demo\demo.exe"));
        assert_eq!(sc.target_program.as_deref(), Some("demo.exe"));
        assert_eq!(sc.shortcut_description.as_deref(), Some("Demo App Shortcut"));
    }

    #[test]
    fn oss_pe_version_info_reader_extracts_strings_without_pro_provider() {
        let rsrc_offset = 128 * 1024usize;
        let rsrc_vaddr = 0x0003_0000u32;
        let mut vs_payload = Vec::new();
        for (k, v) in [
            ("FileDescription", "OSS Code Editor"),
            ("ProductName", "OpenEditor"),
        ] {
            for ch in k.encode_utf16() {
                vs_payload.extend_from_slice(&ch.to_le_bytes());
            }
            vs_payload.extend_from_slice(&[0, 0, 0, 0]);
            for ch in v.encode_utf16() {
                vs_payload.extend_from_slice(&ch.to_le_bytes());
            }
            vs_payload.extend_from_slice(&[0, 0]);
        }
        let mut rsrc = vec![0u8; 88 + vs_payload.len()];
        rsrc[14..16].copy_from_slice(&1u16.to_le_bytes());
        rsrc[16..20].copy_from_slice(&16u32.to_le_bytes());
        rsrc[20..24].copy_from_slice(&(0x8000_0000u32 | 24u32).to_le_bytes());
        rsrc[24 + 14..24 + 16].copy_from_slice(&1u16.to_le_bytes());
        rsrc[24 + 16..24 + 20].copy_from_slice(&1u32.to_le_bytes());
        rsrc[24 + 20..24 + 24].copy_from_slice(&(0x8000_0000u32 | 48u32).to_le_bytes());
        rsrc[48 + 14..48 + 16].copy_from_slice(&1u16.to_le_bytes());
        rsrc[48 + 16..48 + 20].copy_from_slice(&1033u32.to_le_bytes());
        rsrc[48 + 20..48 + 24].copy_from_slice(&72u32.to_le_bytes());
        rsrc[72..76].copy_from_slice(&(rsrc_vaddr + 88).to_le_bytes());
        rsrc[76..80].copy_from_slice(&(vs_payload.len() as u32).to_le_bytes());
        rsrc[88..].copy_from_slice(&vs_payload);

        let mut pe = vec![0u8; rsrc_offset + rsrc.len()];
        pe[0..2].copy_from_slice(b"MZ");
        pe[60..64].copy_from_slice(&0x80u32.to_le_bytes());
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        pe[0x80 + 6..0x80 + 8].copy_from_slice(&1u16.to_le_bytes());
        pe[0x80 + 20..0x80 + 22].copy_from_slice(&0u16.to_le_bytes());
        let sec_off = 0x80 + 24;
        pe[sec_off..sec_off + 8].copy_from_slice(b".rsrc\0\0\0");
        pe[sec_off + 12..sec_off + 16].copy_from_slice(&rsrc_vaddr.to_le_bytes());
        pe[sec_off + 16..sec_off + 20].copy_from_slice(&(rsrc.len() as u32).to_le_bytes());
        pe[sec_off + 20..sec_off + 24].copy_from_slice(&(rsrc_offset as u32).to_le_bytes());
        pe[rsrc_offset..].copy_from_slice(&rsrc);

        let info = extract_pe_version_info_from_reader(Cursor::new(&pe));
        assert_eq!(info.file_description.as_deref(), Some("OSS Code Editor"));
        assert_eq!(info.product_name.as_deref(), Some("OpenEditor"));
        assert!(info.bytes_read <= PROVENANCE_BINARY_READ_LIMIT_BYTES);
        assert!(!info.budget_tripped);
    }
}
