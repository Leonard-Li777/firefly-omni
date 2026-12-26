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
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub mod profile;
pub use profile::{
    profile_directory, profile_fast_walk, FsProfileCandidateFile, FsProfileOptions,
    FsProfileResponse,
};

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

/// 统一双轨搜索入口（Windows 优先通过 Everything IPC WM_COPYDATA QUERY2W 检索，不可用或空结果时限频告警并无缝降轨至 fast_walk）
pub fn search_fs(dir: &str, keyword: &str, limit: usize) -> FsSearchResponse {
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

    #[cfg(windows)]
    {
        if is_everything_available() {
            match query_everything_ipc(dir, keyword, limit) {
                Some(items) if !items.is_empty() => {
                    let returned = items.len();
                    return FsSearchResponse {
                        items,
                        total: returned,
                        returned,
                        duration_ms: start.elapsed().as_millis() as u64,
                        source: "everything".to_string(),
                        error: None,
                    };
                }
                Some(_) => {
                    // 空结果时仍降轨 fast_walk，避免目录未被 Everything 索引时漏检
                    warn_everything_fallback_rate_limited("everything_ipc_empty_result");
                }
                None => {
                    warn_everything_fallback_rate_limited("everything_ipc_failed_or_timeout");
                }
            }
        } else {
            warn_everything_fallback_rate_limited("everything_window_not_found");
        }
    }
    #[cfg(not(windows))]
    {
        warn_everything_fallback_rate_limited("non_windows_platform");
    }

    search_fast_walk(dir, keyword, limit)
}

/// 探测本地 Windows 环境中 Everything 进程是否正处于运行状态
pub fn is_everything_available() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;
        let class_name: Vec<u16> = "EVERYTHING_TASKBAR_NOTIFICATION\0"
            .encode_utf16()
            .collect();
        // SAFETY: 静态 NUL 结尾 UTF-16 类名，只读探测窗口句柄，无特权需求
        let hwnd = unsafe { FindWindowW(class_name.as_ptr(), std::ptr::null()) };
        !hwnd.is_null()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Windows Everything IPC 查询（WM_COPYDATA QUERY2W）；非 Windows 或失败返回 None
pub fn query_everything_ipc(
    search_dir: &str,
    keyword: &str,
    limit: usize,
) -> Option<Vec<FsSearchItem>> {
    query_everything_ipc_with_timeout(search_dir, keyword, limit, Duration::from_millis(1500))
}

/// Windows Everything IPC 带自定义超时的查询（WM_COPYDATA QUERY2W）；非 Windows 或失败返回 None
pub fn query_everything_ipc_with_timeout(
    search_dir: &str,
    keyword: &str,
    limit: usize,
    timeout: Duration,
) -> Option<Vec<FsSearchItem>> {
    #[cfg(windows)]
    {
        everything_ipc::query_with_timeout(search_dir, keyword, limit, timeout)
    }
    #[cfg(not(windows))]
    {
        let _ = (search_dir, keyword, limit, timeout);
        None
    }
}

/// Everything IPC 协议实现（仅 Windows）
/// 常量与结构布局严格对齐 voidtools Everything-SDK everything_ipc.h
#[cfg(windows)]
pub mod everything_ipc {
    use super::{build_everything_search, path_is_under_dir, FsSearchItem};
    use std::ffi::c_void;
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{HWND, LRESULT, WPARAM};
    use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetMessageW,
        KillTimer, PostQuitMessage, RegisterClassExW, SendMessageTimeoutW, SetTimer,
        TranslateMessage, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, MSG, SMTO_ABORTIFHUNG,
        WM_COPYDATA, WM_DESTROY, WM_TIMER, WM_USER, WNDCLASSEXW,
    };

    const EVERYTHING_IPC_WNDCLASS: &[u16] = &[
        b'E' as u16, b'V' as u16, b'E' as u16, b'R' as u16, b'Y' as u16, b'T' as u16,
        b'H' as u16, b'I' as u16, b'N' as u16, b'G' as u16, b'_' as u16, b'T' as u16,
        b'A' as u16, b'S' as u16, b'K' as u16, b'B' as u16, b'A' as u16, b'R' as u16,
        b'_' as u16, b'N' as u16, b'O' as u16, b'T' as u16, b'I' as u16, b'F' as u16,
        b'I' as u16, b'C' as u16, b'A' as u16, b'T' as u16, b'I' as u16, b'O' as u16,
        b'N' as u16, 0,
    ];

    const EVERYTHING_WM_IPC: u32 = WM_USER;
    const EVERYTHING_IPC_COPYDATA_QUERY2W: usize = 18;
    const REQ_NAME: u32 = 0x0000_0001;
    const REQ_PATH: u32 = 0x0000_0002;
    const REQ_SIZE: u32 = 0x0000_0010;
    const REQ_DATE_MODIFIED: u32 = 0x0000_0040;
    const SORT_NAME_ASC: u32 = 1;
    const ITEM_FOLDER: u32 = 0x0000_0001;
    const REPLY_COPYDATA_ID: u32 = 0x0FF1_CE01;
    const REPLY_TIMER_ID: usize = 0x0FF1_CE02;
    const IPC_TIMEOUT: Duration = Duration::from_millis(1500);

    const REPLY_CLASS_NAME: &[u16] = &[
        b'F' as u16, b'i' as u16, b'r' as u16, b'e' as u16, b'f' as u16, b'l' as u16,
        b'y' as u16, b'O' as u16, b'm' as u16, b'n' as u16, b'i' as u16, b'R' as u16,
        b'e' as u16, b'p' as u16, b'l' as u16, b'y' as u16, 0,
    ];

    struct ReplyState {
        items: Vec<FsSearchItem>,
        dir: String,
        keyword: String,
        limit: usize,
        done: bool,
    }

    pub fn query(search_dir: &str, keyword: &str, limit: usize) -> Option<Vec<FsSearchItem>> {
        query_with_timeout(search_dir, keyword, limit, IPC_TIMEOUT)
    }

    pub fn query_with_timeout(
        search_dir: &str,
        keyword: &str,
        limit: usize,
        timeout: Duration,
    ) -> Option<Vec<FsSearchItem>> {
        let (tx, rx) = mpsc::channel::<Option<Vec<FsSearchItem>>>();
        let dir = search_dir.to_string();
        let kw = keyword.to_string();

        let handle = std::thread::spawn(move || {
            let result = run_ipc_query(&dir, &kw, limit, timeout);
            let _ = tx.send(result);
        });

        // 子线程内部已由 SendMessageTimeoutW + SetTimer 严格限定自退出时间，
        // 留 100ms 缓冲等待线程完成 DestroyWindow 后再回收 JoinHandle，杜绝 HWND/线程泄漏。
        match rx.recv_timeout(timeout + Duration::from_millis(100)) {
            Ok(items) => {
                let _ = handle.join();
                items
            }
            Err(_) => None,
        }
    }

    unsafe extern "system" fn reply_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: isize,
    ) -> LRESULT {
        if msg == WM_COPYDATA {
            let cds = lparam as *const COPYDATASTRUCT;
            if !cds.is_null() {
                let cds = &*cds;
                if cds.dwData as u32 == REPLY_COPYDATA_ID
                    && !cds.lpData.is_null()
                    && cds.cbData > 0
                {
                    let state_ptr = THREAD_STATE.with(|s| s.get());
                    if !state_ptr.is_null() {
                        let state = &mut *state_ptr;
                        parse_everything_list2(
                            cds.lpData as *const u8,
                            cds.cbData as usize,
                            &state.dir,
                            &state.keyword,
                            state.limit,
                            &mut state.items,
                        );
                        state.done = true;
                        PostQuitMessage(0);
                        return 1;
                    }
                }
            }
            return 1;
        }
        if msg == WM_TIMER || msg == WM_DESTROY {
            PostQuitMessage(0);
            return 0;
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    thread_local! {
        static THREAD_STATE: std::cell::Cell<*mut ReplyState> =
            const { std::cell::Cell::new(std::ptr::null_mut()) };
    }

    fn run_ipc_query(
        search_dir: &str,
        keyword: &str,
        limit: usize,
        timeout: Duration,
    ) -> Option<Vec<FsSearchItem>> {
        let start = std::time::Instant::now();
        let timeout_ms = timeout.as_millis().clamp(20, u32::MAX as u128) as u32;

        let everything_hwnd =
            unsafe { FindWindowW(EVERYTHING_IPC_WNDCLASS.as_ptr(), std::ptr::null()) };
        if everything_hwnd.is_null() {
            return None;
        }

        let mut db_loaded: usize = 0;
        let db_ok = unsafe {
            SendMessageTimeoutW(
                everything_hwnd,
                EVERYTHING_WM_IPC,
                401,
                0,
                SMTO_ABORTIFHUNG,
                timeout_ms.min(200),
                &mut db_loaded,
            )
        };
        if db_ok == 0 || db_loaded == 0 {
            return None;
        }

        let mut state = Box::new(ReplyState {
            items: Vec::new(),
            dir: search_dir.to_string(),
            keyword: keyword.to_string(),
            limit,
            done: false,
        });
        let state_ptr: *mut ReplyState = &mut *state;

        unsafe {
            THREAD_STATE.with(|s| s.set(state_ptr));

            let hinstance = GetModuleHandleW(std::ptr::null());
            let wnd_class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(reply_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: REPLY_CLASS_NAME.as_ptr(),
                hIconSm: std::ptr::null_mut(),
            };
            let _ = RegisterClassExW(&wnd_class);

            let reply_hwnd = CreateWindowExW(
                0,
                REPLY_CLASS_NAME.as_ptr(),
                REPLY_CLASS_NAME.as_ptr(),
                0,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null_mut(),
            );
            if reply_hwnd.is_null() {
                THREAD_STATE.with(|s| s.set(std::ptr::null_mut()));
                return None;
            }

            let search = build_everything_search(search_dir, keyword);
            let search_utf16: Vec<u16> = search.encode_utf16().chain(std::iter::once(0)).collect();
            let header_len = 28usize;
            let total_len = header_len + search_utf16.len() * 2;
            let mut payload: Vec<u8> = vec![0u8; total_len];

            let reply_hwnd_u32 = reply_hwnd as u32;
            write_u32_le(&mut payload[0..4], reply_hwnd_u32);
            write_u32_le(&mut payload[4..8], REPLY_COPYDATA_ID);
            write_u32_le(&mut payload[8..12], 0);
            write_u32_le(&mut payload[12..16], 0);
            write_u32_le(&mut payload[16..20], limit as u32);
            write_u32_le(
                &mut payload[20..24],
                REQ_NAME | REQ_PATH | REQ_SIZE | REQ_DATE_MODIFIED,
            );
            write_u32_le(&mut payload[24..28], SORT_NAME_ASC);
            for (i, unit) in search_utf16.iter().enumerate() {
                let off = header_len + i * 2;
                payload[off] = (*unit & 0xFF) as u8;
                payload[off + 1] = (*unit >> 8) as u8;
            }

            let cds = COPYDATASTRUCT {
                dwData: EVERYTHING_IPC_COPYDATA_QUERY2W,
                cbData: payload.len() as u32,
                lpData: payload.as_mut_ptr() as *mut c_void,
            };

            let remaining_ms = timeout
                .saturating_sub(start.elapsed())
                .as_millis()
                .clamp(10, u32::MAX as u128) as u32;
            let mut sent_result: usize = 0;
            let sent = SendMessageTimeoutW(
                everything_hwnd,
                WM_COPYDATA,
                reply_hwnd as WPARAM,
                &cds as *const COPYDATASTRUCT as isize,
                SMTO_ABORTIFHUNG,
                remaining_ms,
                &mut sent_result,
            );
            if sent == 0 || sent_result == 0 {
                DestroyWindow(reply_hwnd);
                THREAD_STATE.with(|s| s.set(std::ptr::null_mut()));
                return None;
            }

            let wait_ms = timeout
                .saturating_sub(start.elapsed())
                .as_millis()
                .clamp(10, u32::MAX as u128) as u32;
            let timer_id = SetTimer(reply_hwnd, REPLY_TIMER_ID, wait_ms, None);

            let mut msg: MSG = std::mem::zeroed();
            loop {
                let ret = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
                if ret == 0 || ret == -1 {
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
                if state.done {
                    break;
                }
            }

            if timer_id != 0 {
                let _ = KillTimer(reply_hwnd, REPLY_TIMER_ID);
            }
            DestroyWindow(reply_hwnd);
            THREAD_STATE.with(|s| s.set(std::ptr::null_mut()));
        }

        if state.done {
            Some(state.items)
        } else {
            None
        }
    }

    fn write_u32_le(buf: &mut [u8], v: u32) {
        buf[0] = (v & 0xFF) as u8;
        buf[1] = ((v >> 8) & 0xFF) as u8;
        buf[2] = ((v >> 16) & 0xFF) as u8;
        buf[3] = ((v >> 24) & 0xFF) as u8;
    }

    fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
        if off + 4 > buf.len() {
            return None;
        }
        Some(u32::from_le_bytes([
            buf[off],
            buf[off + 1],
            buf[off + 2],
            buf[off + 3],
        ]))
    }

    fn read_u64_le(buf: &[u8], off: usize) -> Option<u64> {
        if off + 8 > buf.len() {
            return None;
        }
        Some(u64::from_le_bytes([
            buf[off],
            buf[off + 1],
            buf[off + 2],
            buf[off + 3],
            buf[off + 4],
            buf[off + 5],
            buf[off + 6],
            buf[off + 7],
        ]))
    }

    pub fn parse_everything_list2(
        data: *const u8,
        len: usize,
        dir: &str,
        keyword: &str,
        limit: usize,
        out: &mut Vec<FsSearchItem>,
    ) {
        if data.is_null() || len < 20 {
            return;
        }
        let buf = unsafe { std::slice::from_raw_parts(data, len) };
        let numitems = read_u32_le(buf, 4).unwrap_or(0) as usize;
        let request_flags = read_u32_le(buf, 12).unwrap_or(0);
        if numitems == 0 {
            return;
        }

        let kw_lower = keyword.to_lowercase();
        let mut cursor = 20usize;

        for _ in 0..numitems {
            if cursor + 8 > buf.len() {
                break;
            }
            let item_flags = read_u32_le(buf, cursor).unwrap_or(0);
            let data_offset = read_u32_le(buf, cursor + 4).unwrap_or(0) as usize;
            cursor += 8;

            if data_offset >= buf.len() {
                continue;
            }

            let mut p = data_offset;
            let mut name = String::new();
            let mut path = String::new();
            let mut size = 0u64;
            let mut mtime = None;

            if request_flags & REQ_NAME != 0 {
                if let Some((s, next)) = read_ipc_wstring(buf, p) {
                    name = s;
                    p = next;
                }
            }
            if request_flags & REQ_PATH != 0 {
                if let Some((s, next)) = read_ipc_wstring(buf, p) {
                    path = s;
                    p = next;
                }
            }
            if request_flags & REQ_SIZE != 0 {
                size = read_u64_le(buf, p).unwrap_or(0);
                p += 8;
            }
            if request_flags & REQ_DATE_MODIFIED != 0 {
                if let Some(ft) = read_u64_le(buf, p) {
                    mtime = filetime_to_unix_secs(ft);
                }
            }

            let full = if !path.is_empty() && !name.is_empty() {
                let sep = if path.ends_with('\\') || path.ends_with('/') {
                    String::new()
                } else {
                    "\\".to_string()
                };
                format!("{path}{sep}{name}")
            } else if !path.is_empty() {
                path.clone()
            } else {
                name.clone()
            };

            if full.is_empty() || name.is_empty() {
                continue;
            }
            if !kw_lower.is_empty() && !name.to_lowercase().contains(&kw_lower) {
                continue;
            }
            if !path_is_under_dir(&full, dir) {
                continue;
            }

            let is_directory = item_flags & ITEM_FOLDER != 0;
            let extension = if is_directory {
                None
            } else {
                Path::new(&name)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_lowercase())
            };

            out.push(FsSearchItem {
                name,
                path: full,
                size: if is_directory { 0 } else { size },
                is_directory,
                extension,
                mtime,
            });

            if out.len() >= limit {
                break;
            }
        }
    }

    fn read_ipc_wstring(buf: &[u8], off: usize) -> Option<(String, usize)> {
        let char_len = read_u32_le(buf, off)? as usize;
        let text_start = off + 4;
        let byte_len = (char_len + 1) * 2;
        if text_start + byte_len > buf.len() {
            return None;
        }
        let units: Vec<u16> = (0..char_len)
            .map(|i| {
                let o = text_start + i * 2;
                u16::from_le_bytes([buf[o], buf[o + 1]])
            })
            .collect();
        let s = String::from_utf16_lossy(&units);
        Some((s, text_start + byte_len))
    }

    fn filetime_to_unix_secs(ft: u64) -> Option<u64> {
        if ft == 0 {
            return None;
        }
        const EPOCH_DIFF: u64 = 11_644_473_600;
        Some((ft / 10_000_000).saturating_sub(EPOCH_DIFF))
    }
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
