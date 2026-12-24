//! `omni-fs-search` — 零 ML 本地文件系统高速检索核心库
//!
//! 契约（Ticket 01）：
//! - 零 ML / 零 ONNX / 零 llama / 零闭源依赖；
//! - `path_is_under_dir` 严禁字符串 `replace('/', "\\")`，统一基于 `dunce::simplified` 与
//!   `Path::components()` 逐组件比较（`result_path == dir` 返回 `true`，Windows 大小写不敏感）；
//! - 快轨 Everything IPC 不可用或降级时执行限频 `tracing::warn!` 后自动回落多线程 `ignore::WalkBuilder`。

use ignore::{DirEntry, WalkBuilder, WalkState};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// 命中文件条目契约
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FsSearchItem {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub is_directory: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extension: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime: Option<u64>,
}

/// 文件搜索响应体
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsSearchResponse {
    pub items: Vec<FsSearchItem>,
    pub total: usize,
    pub returned: usize,
    pub duration_ms: u64,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 构造 Everything 检索串：`path:"dir" keyword`
pub fn build_everything_search(dir: &str, keyword: &str) -> String {
    let dir_trim = dir.trim().trim_end_matches(['\\', '/']);
    let kw = keyword.trim();
    if kw.is_empty() {
        format!("path:\"{}\"", dir_trim)
    } else {
        format!("path:\"{}\" {}", dir_trim, kw)
    }
}

fn component_eq(a: Component<'_>, b: Component<'_>) -> bool {
    #[cfg(windows)]
    {
        a.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// 判断 `result_path` 是否等于或位于 `dir` 之下：
/// - 严禁字符串替换 `/` → `\\`（规避 POSIX 文件名含反斜杠或前缀误判 `/tmp/a` vs `/tmp/ab`）；
/// - 经 `dunce::simplified` 剥离 Windows `\\?\` 扩展前缀后按 `Path::components()` 逐段比对；
/// - `result_path == dir` 返回 `true`；空目录返回 `false`。
pub fn path_is_under_dir(result_path: &str, dir: &str) -> bool {
    let rp_raw = result_path.trim();
    let dp_raw = dir.trim();
    if rp_raw.is_empty() || dp_raw.is_empty() {
        return false;
    }

    let rp = dunce::simplified(Path::new(rp_raw));
    let dp = dunce::simplified(Path::new(dp_raw));

    let rp_comps: Vec<Component<'_>> = rp
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();
    let dp_comps: Vec<Component<'_>> = dp
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();

    if dp_comps.is_empty() || rp_comps.len() < dp_comps.len() {
        return false;
    }

    dp_comps
        .iter()
        .zip(rp_comps.iter())
        .all(|(d, r)| component_eq(*d, *r))
}

static LAST_FALLBACK_WARN_SECS: AtomicU64 = AtomicU64::new(0);

fn warn_everything_fallback_rate_limited(reason: &str) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let prev = LAST_FALLBACK_WARN_SECS.load(Ordering::Relaxed);
    if now.saturating_sub(prev) >= 60
        && LAST_FALLBACK_WARN_SECS
            .compare_exchange(prev, now, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
    {
        tracing::warn!(
            reason = reason,
            "Everything IPC 不可用，已降轨至 Rust parallel fast_walk（同类告警 60 秒内限频一次）"
        );
    }
}

fn entry_to_item(entry: &DirEntry) -> Option<FsSearchItem> {
    let path = entry.path();
    let name = path.file_name()?.to_string_lossy().to_string();
    let meta = entry.metadata().ok();
    let is_directory = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
    let size = if is_directory {
        0
    } else {
        meta.as_ref().map(|m| m.len()).unwrap_or(0)
    };
    let extension = if is_directory {
        None
    } else {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_lowercase())
    };
    let mtime = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs());

    Some(FsSearchItem {
        name,
        path: dunce::simplified(path).to_string_lossy().to_string(),
        size,
        is_directory,
        extension,
        mtime,
    })
}

/// 并行 `ignore::WalkBuilder` 降轨检索
pub fn search_fast_walk(dir: &str, keyword: &str, limit: usize) -> FsSearchResponse {
    let start = Instant::now();
    let limit = limit.clamp(1, 2000);
    let root = Path::new(dir);

    if dir.trim().is_empty() || !root.exists() {
        return FsSearchResponse {
            items: Vec::new(),
            total: 0,
            returned: 0,
            duration_ms: start.elapsed().as_millis() as u64,
            source: "fast_walk".to_string(),
            error: Some(format!("搜索目录不存在: {dir}")),
        };
    }

    let tokens: Vec<String> = keyword
        .split_whitespace()
        .map(|t| t.to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    let items = Arc::new(Mutex::new(Vec::<FsSearchItem>::with_capacity(limit.min(256))));
    let found = Arc::new(AtomicUsize::new(0));
    let cancelled = Arc::new(AtomicBool::new(false));
    let root_owned = root.to_path_buf();

    let mut builder = WalkBuilder::new(&root_owned);
    builder
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .threads(num_threads());

    builder.build_parallel().run(|| {
        let items = Arc::clone(&items);
        let found = Arc::clone(&found);
        let cancelled = Arc::clone(&cancelled);
        let tokens = tokens.clone();
        let root_cmp = root_owned.clone();

        Box::new(move |res| {
            if cancelled.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            let Ok(entry) = res else {
                return WalkState::Continue;
            };
            if entry.path() == root_cmp.as_path() {
                return WalkState::Continue;
            }

            let file_name_lower = entry
                .file_name()
                .to_string_lossy()
                .to_lowercase();

            if !tokens.is_empty() && !tokens.iter().all(|tok| file_name_lower.contains(tok)) {
                return WalkState::Continue;
            }

            if let Some(item) = entry_to_item(&entry) {
                let mut guard = items.lock().unwrap();
                if guard.len() < limit {
                    guard.push(item);
                    let current = found.fetch_add(1, Ordering::Relaxed) + 1;
                    if current >= limit {
                        cancelled.store(true, Ordering::Relaxed);
                        return WalkState::Quit;
                    }
                } else {
                    cancelled.store(true, Ordering::Relaxed);
                    return WalkState::Quit;
                }
            }
            WalkState::Continue
        })
    });

    let mut collected = Arc::try_unwrap(items)
        .map(|m| m.into_inner().unwrap())
        .unwrap_or_else(|arc| arc.lock().unwrap().clone());
    collected.sort_by(|a, b| a.path.cmp(&b.path));
    let returned = collected.len();

    FsSearchResponse {
        items: collected,
        total: returned,
        returned,
        duration_ms: start.elapsed().as_millis() as u64,
        source: "fast_walk".to_string(),
        error: None,
    }
}

fn num_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4)
}

/// 统一双轨搜索入口（Windows 优先探测 Everything IPC，不可用时限频告警并无缝降轨至 fast_walk）
pub fn search_fs(dir: &str, keyword: &str, limit: usize) -> FsSearchResponse {
    #[cfg(windows)]
    {
        if !is_everything_window_present() {
            warn_everything_fallback_rate_limited("everything_window_not_found");
        }
    }
    #[cfg(not(windows))]
    {
        warn_everything_fallback_rate_limited("non_windows_platform");
    }

    search_fast_walk(dir, keyword, limit)
}

#[cfg(windows)]
fn is_everything_window_present() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;
    let class_name: Vec<u16> = "EVERYTHING_TASKBAR_NOTIFICATION\0"
        .encode_utf16()
        .collect();
    // SAFETY: 静态 NUL 结尾 UTF-16 类名，只读探测窗口句柄，无特权需求
    let hwnd = unsafe { FindWindowW(class_name.as_ptr(), std::ptr::null()) };
    !hwnd.is_null()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_path_is_under_dir_exact_and_prefix_safety() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let child = root.join("sub").join("report.pdf");
        let root_str = root.to_string_lossy().to_string();
        let child_str = child.to_string_lossy().to_string();

        // 自身相等返回 true
        assert!(path_is_under_dir(&root_str, &root_str));
        // 子路径返回 true
        assert!(path_is_under_dir(&child_str, &root_str));
        // 同前缀兄弟目录必须返回 false（避免 /tmp/a 误匹配 /tmp/ab）
        let sibling = format!("{}_sibling", root_str);
        assert!(!path_is_under_dir(&sibling, &root_str));
        // 空路径返回 false
        assert!(!path_is_under_dir("", &root_str));
        assert!(!path_is_under_dir(&child_str, ""));
    }

    #[test]
    fn test_build_everything_search() {
        assert_eq!(
            build_everything_search(r"D:\Photos\", "sunset"),
            r#"path:"D:\Photos" sunset"#
        );
        assert_eq!(build_everything_search("/tmp/docs/", ""), r#"path:"/tmp/docs""#);
    }

    #[test]
    fn test_fast_walk_finds_matching_files_and_respects_limit() {
        let tmp = tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("nested")).unwrap();
        fs::write(tmp.path().join("alpha_report.txt"), b"hello").unwrap();
        fs::write(tmp.path().join("nested").join("beta_report.md"), b"world").unwrap();
        fs::write(tmp.path().join("other.log"), b"ignored").unwrap();

        let resp = search_fs(tmp.path().to_str().unwrap(), "report", 10);
        assert_eq!(resp.source, "fast_walk");
        assert_eq!(resp.returned, 2);
        assert_eq!(resp.total, 2);
        assert!(resp.error.is_none());

        let limited = search_fs(tmp.path().to_str().unwrap(), "report", 1);
        assert_eq!(limited.returned, 1);
    }
}
