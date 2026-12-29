//! Ticket 02 (`T11`): OS Provenance protocol DTOs, `ProProvenanceProvider` trait & registry.
//!
//! Full Win32 single-handle safe opener, `AncestorReparseCache`, ADS `Zone.Identifier` 16KB reader,
//! PE `.rsrc` parser, and 200ms worker timeout cancellation live in `omni-pro/src/provenance.rs`.
//! In CE / open-core builds without a registered Pro provider, entrypoints return safe empty/default
//! values without touching Win32 reparse points or alternate data streams.

use serde::{Deserialize, Serialize};
use std::io::{Read, Seek};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

pub const ADS_READ_LIMIT_BYTES: usize = 16 * 1024;
pub const PROVENANCE_BINARY_READ_LIMIT_BYTES: usize = 64 * 1024;
pub const PE_RSRC_MAX_DEPTH: usize = 8;
pub const DEFAULT_PROVENANCE_IO_TIMEOUT_MS: u64 = 200;

static PROVENANCE_IO_TIMEOUT_COUNT: AtomicU64 = AtomicU64::new(0);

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
    pub shortcut_description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeVersionInfo {
    pub file_description: Option<String>,
    pub product_name: Option<String>,
    pub bytes_read: usize,
    pub budget_tripped: bool,
}

/// Trait implemented by `omni-pro` to supply the Win32 single-handle safe provenance opener,
/// ADS `Zone.Identifier` reader, PE `.rsrc` parser, and URL domain sanitizer.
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

pub fn sanitize_source_url_domain(raw: &str) -> Option<String> {
    pro_provenance_provider().and_then(|p| p.sanitize_source_url_domain(raw))
}

pub fn safe_read_file_bounded(
    path: &Path,
    limit_bytes: usize,
    trusted_root: Option<&str>,
    timeout_ms: u64,
) -> SafeReadOutcome<Vec<u8>> {
    match pro_provenance_provider() {
        Some(p) => p.safe_read_file_bounded(path, limit_bytes, trusted_root, timeout_ms),
        None => SafeReadOutcome::NotFound,
    }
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

pub fn parse_lnk_bytes(data: &[u8]) -> Option<ShortcutInfo> {
    pro_provenance_provider().and_then(|p| p.parse_lnk_bytes(data))
}

pub fn extract_pe_version_info_from_reader<R: Read + Seek>(_reader: R) -> PeVersionInfo {
    PeVersionInfo::default()
}

pub fn safe_extract_pe_version_info(
    path: &Path,
    trusted_root: Option<&str>,
    timeout_ms: u64,
) -> SafeReadOutcome<PeVersionInfo> {
    match pro_provenance_provider() {
        Some(p) => p.safe_extract_pe_version_info(path, trusted_root, timeout_ms),
        None => SafeReadOutcome::NotFound,
    }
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

    #[test]
    fn ce_fallback_returns_safe_defaults_without_pro_provider() {
        assert_eq!(FileProvenanceMeta::default().provenance_status, "");
        assert_eq!(
            safe_read_zone_identifier(Path::new("C:\\dummy.txt"), None, DEFAULT_PROVENANCE_IO_TIMEOUT_MS),
            SafeReadOutcome::NotFound
        );
        assert_eq!(
            safe_read_file_bounded(Path::new("C:\\dummy.txt"), 1024, None, DEFAULT_PROVENANCE_IO_TIMEOUT_MS),
            SafeReadOutcome::NotFound
        );
        assert_eq!(
            safe_extract_pe_version_info(Path::new("C:\\dummy.exe"), None, DEFAULT_PROVENANCE_IO_TIMEOUT_MS),
            SafeReadOutcome::NotFound
        );
        assert_eq!(parse_zone_identifier_content("ZoneId=3\nHostUrl=https://example.com"), (false, None));
        assert!(parse_lnk_bytes(&[]).is_none());
        assert!(sanitize_source_url_domain("https://example.com/a").is_none());
        assert!(!detect_is_likely_screenshot("screenshot.png", None, None, None));
    }
}
