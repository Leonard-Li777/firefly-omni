//! 后台异步 SQLite 主库健康体检端点：`POST /api/v1/db/quick-check`
//!
//! 对齐 Spec §2.3 Slice 3A / §3.3 / Ticket 02：
//! - 注册于 Open-Core 基础路由（非 Pro 也可调用，不返回 404）；
//! - 严格 Windows 路径安全守卫：白名单基准目录与目标路径统一 `canonicalize()` ➔ 剥离 `\\?\` / 转换 `\\?\UNC\` ➔ `\\`
//!   （拒绝其他设备/Volume GUID 命名空间），显式组件级比对防相邻目录前缀欺骗 + `.db` 后缀与普通文件校验；
//! - 同一次规范化产出 `lock_key`（单飞去重）与 `real_path`（保真大小写用于只读连接、缓存键与响应回显）；
//! - 单飞互斥 + 10 分钟 `(real_path, mtime, size)` 结果短缓存；
//! - `tokio::task::spawn_blocking` 短生命周期只读连接执行 `PRAGMA quick_check(1)` 后立即 drop，
//!   FTS 专属错误追加 `PRAGMA quick_check(100)` 分级为 `fts_index_corrupt`，未知错误一律保守映射为 `busy_or_unavailable`。

use crate::routes::taxonomy::connection::open_omni_readonly_connection;
use crate::AppState;
use axum::{extract::State, Json};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// 10 分钟结果短缓存默认 TTL（Spec §3.3）
pub const DEFAULT_QUICK_CHECK_CACHE_TTL: Duration = Duration::from_secs(600);
/// 缓存条目上限（防异常多库场景无界增长）
const MAX_CACHE_ENTRIES: usize = 64;
/// FTS 专属错误复核上限（Spec §3.3 / Ticket 02 #5）
const FTS_RECHECK_LIMIT: usize = 100;

/// 请求体：`POST /api/v1/db/quick-check`
#[derive(Debug, Deserialize)]
pub struct DbQuickCheckRequest {
    pub db_path: String,
}

/// 体检状态枚举（保守映射：默认分支严禁判 `corrupt`）
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DbQuickCheckStatus {
    Ok,
    FtsIndexCorrupt,
    Corrupt,
    BusyOrUnavailable,
}

/// 响应体：`POST /api/v1/db/quick-check`
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbQuickCheckResponse {
    pub status: DbQuickCheckStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub real_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<String>,
}

impl DbQuickCheckResponse {
    fn rejected() -> Self {
        Self {
            status: DbQuickCheckStatus::BusyOrUnavailable,
            real_path: None,
            error_detail: None,
        }
    }

    fn busy(real_path: String, detail: impl Into<String>) -> Self {
        Self {
            status: DbQuickCheckStatus::BusyOrUnavailable,
            real_path: Some(real_path),
            error_detail: Some(detail.into()),
        }
    }
}

/// 规范化后的受控路径对：
/// - `lock_key`：仅用于单飞锁去重（Windows 下组件级转小写）
/// - `real_path`：保留规范化原始大小写，用于只读连接、缓存键与响应回显
#[derive(Debug, Clone)]
pub(crate) struct ValidatedDbPath {
    pub lock_key: String,
    pub real_path: PathBuf,
    pub real_path_str: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FileFingerprint {
    mtime: Option<SystemTime>,
    size: u64,
    wal_mtime: Option<SystemTime>,
    wal_size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    /// 使用归一化 `lock_key` 作为内部缓存路径维度，确保 Windows UNC 大小写变体稳定命中
    lock_key: String,
    mtime: SystemTime,
    size: u64,
    wal_mtime: Option<SystemTime>,
    wal_size: Option<u64>,
}

impl CacheKey {
    fn from_parts(lock_key: &str, fp: &FileFingerprint) -> Option<Self> {
        // 主库 mtime 不可用时禁止写入/读取缓存，防止原地覆写页导致假命中
        let mtime = fp.mtime?;
        Some(Self {
            lock_key: lock_key.to_string(),
            mtime,
            size: fp.size,
            wal_mtime: fp.wal_mtime,
            wal_size: fp.wal_size,
        })
    }
}

#[derive(Debug, Clone)]
struct CacheEntry {
    response: DbQuickCheckResponse,
    cached_at: Instant,
}

#[derive(Default)]
struct CoordinatorInner {
    in_flight: HashSet<String>,
    cache: HashMap<CacheKey, CacheEntry>,
}

/// RAII 单飞守卫：必须 move 进 `spawn_blocking` 闭包内，防止异步请求被客户端取消时提前释放单飞锁
struct InFlightGuard {
    inner: Arc<Mutex<CoordinatorInner>>,
    lock_key: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.in_flight.remove(&self.lock_key);
    }
}

/// 单飞互斥 + 10 分钟元数据指纹（含 WAL）结果短缓存协调器
pub struct DbQuickCheckCoordinator {
    inner: Arc<Mutex<CoordinatorInner>>,
    cache_ttl: Duration,
}

impl DbQuickCheckCoordinator {
    pub fn new(cache_ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(CoordinatorInner::default())),
            cache_ttl,
        }
    }

    /// 获取进程级默认协调器单例
    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<DbQuickCheckCoordinator> = OnceLock::new();
        GLOBAL.get_or_init(|| DbQuickCheckCoordinator::new(DEFAULT_QUICK_CHECK_CACHE_TTL))
    }

    /// 执行受单飞锁与结果短缓存保护的异步数据库体检（允许单测注入自定义扫描函数）
    pub async fn check_with_runner<F>(
        &self,
        allowed_bases: &[PathBuf],
        raw_db_path: &str,
        runner: F,
    ) -> DbQuickCheckResponse
    where
        F: FnOnce(&Path) -> DbQuickCheckResponse + Send + 'static,
    {
        // 1. 将同步文件系统路径规范化与初始指纹采集放入阻塞线程池，避免阻塞 Tokio async worker
        let bases_owned = allowed_bases.to_vec();
        let raw_owned = raw_db_path.to_string();
        let precheck = tokio::task::spawn_blocking(move || {
            let validated = validate_and_normalize_db_path(&bases_owned, &raw_owned)?;
            let fp = read_file_fingerprint(&validated.real_path)?;
            Some((validated, fp))
        })
        .await;

        let Some((validated, initial_fp)) = (match precheck {
            Ok(Some(v)) => Some(v),
            Ok(None) | Err(_) => None,
        }) else {
            return DbQuickCheckResponse::rejected();
        };

        let cache_key = CacheKey::from_parts(&validated.lock_key, &initial_fp);

        // 2. 单飞检查 + 短缓存命中检查
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.in_flight.contains(&validated.lock_key) {
                return DbQuickCheckResponse::busy(
                    validated.real_path_str,
                    "quick_check already in flight",
                );
            }
            if let Some(ref ck) = cache_key {
                if let Some(entry) = guard.cache.get(ck) {
                    if entry.cached_at.elapsed() < self.cache_ttl {
                        return entry.response.clone();
                    }
                    guard.cache.remove(ck);
                }
            }
            guard.in_flight.insert(validated.lock_key.clone());
        }

        // 将 RAII 守卫 move 进 spawn_blocking 闭包，确保客户端断开取消 Future 时锁仍维持至 SQLite 扫描真正结束
        let in_flight_guard = InFlightGuard {
            inner: Arc::clone(&self.inner),
            lock_key: validated.lock_key.clone(),
        };

        // 3. 在阻塞线程池中执行短生命周期只读 quick_check，并在同一阻塞线程内复核扫描后文件指纹（含 WAL）
        let real_path_for_task = validated.real_path.clone();
        let real_path_str_for_err = validated.real_path_str.clone();
        let scan_result = tokio::task::spawn_blocking(move || {
            let _guard = in_flight_guard;
            let resp = runner(&real_path_for_task);
            let post_fp = if resp.status != DbQuickCheckStatus::BusyOrUnavailable {
                read_file_fingerprint(&real_path_for_task)
            } else {
                None
            };
            (resp, post_fp)
        })
        .await;

        let (response, post_fp) = match scan_result {
            Ok((mut resp, post_fp)) => {
                if resp.real_path.is_none() {
                    resp.real_path = Some(validated.real_path_str.clone());
                }
                (resp, post_fp)
            }
            Err(join_err) => {
                tracing::warn!("[db_quick_check] 后台体检任务异常终止: {}", join_err);
                (
                    DbQuickCheckResponse::busy(
                        real_path_str_for_err,
                        format!("JoinError: {}", join_err),
                    ),
                    None,
                )
            }
        };

        // 4. 仅缓存确定性结果（Ok / FtsIndexCorrupt / Corrupt），且确认扫描期间主库与 WAL 指纹均未变动
        if response.status != DbQuickCheckStatus::BusyOrUnavailable {
            if let (Some(ck), Some(after_fp)) = (cache_key, post_fp) {
                if after_fp == initial_fp {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let ttl = self.cache_ttl;
                    guard.cache.retain(|_, v| v.cached_at.elapsed() < ttl);
                    if guard.cache.len() >= MAX_CACHE_ENTRIES {
                        if let Some(oldest_key) = guard
                            .cache
                            .iter()
                            .min_by_key(|(_, v)| v.cached_at)
                            .map(|(k, _)| k.clone())
                        {
                            guard.cache.remove(&oldest_key);
                        }
                    }
                    guard.cache.insert(
                        ck,
                        CacheEntry {
                            response: response.clone(),
                            cached_at: Instant::now(),
                        },
                    );
                }
            }
        }

        response
    }
}

/// Axum 路由入口：`POST /api/v1/db/quick-check`
pub async fn db_quick_check_handler(
    State(state): State<AppState>,
    Json(req): Json<DbQuickCheckRequest>,
) -> Json<DbQuickCheckResponse> {
    let allowed_bases = collect_allowed_base_dirs(&state);
    let resp = DbQuickCheckCoordinator::global()
        .check_with_runner(&allowed_bases, &req.db_path, run_quick_check_on_path)
        .await;
    Json(resp)
}

/// 从 `AppState` 收集允许的白名单基准目录（`user_data_dir` 与当前 `master_db_path` 所在目录）
fn collect_allowed_base_dirs(state: &AppState) -> Vec<PathBuf> {
    let mut bases = Vec::new();
    if let Some(ref ud) = state.user_data_dir {
        bases.push(ud.clone());
    }
    if let Ok(guard) = state.master_db_path.lock() {
        if let Some(ref db_path) = *guard {
            if let Some(parent) = db_path.parent() {
                if !parent.as_os_str().is_empty() {
                    bases.push(parent.to_path_buf());
                }
            }
        }
    }
    bases
}

fn read_file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut wal_os = path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_meta = std::fs::metadata(PathBuf::from(wal_os)).ok();
    Some(FileFingerprint {
        mtime: meta.modified().ok(),
        size: meta.len(),
        wal_mtime: wal_meta.as_ref().and_then(|m| m.modified().ok()),
        wal_size: wal_meta.as_ref().map(|m| m.len()),
    })
}

/// 剥离 Windows `\\?\` verbatim 前缀并转换 `\\?\UNC\` ➔ `\\`；
/// 显式拒绝设备命名空间（`\\.\...`）与 Volume GUID / GLOBALROOT 等非常规命名空间。
pub(crate) fn strip_windows_verbatim_prefix(raw: &str) -> Option<PathBuf> {
    // 拒绝 Win32 设备命名空间（如 \\.\PhysicalDrive0）
    if raw.starts_with(r"\\.\") {
        return None;
    }

    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        // UNC 路径：\\?\UNC\server\share\... ➔ \\server\share\...
        if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(r"UNC\") {
            let unc_tail = &rest[4..];
            if unc_tail.is_empty() {
                return None;
            }
            return Some(PathBuf::from(format!(r"\\{}", unc_tail)));
        }

        // 标准盘符路径：必须形如 `<ASCII Letter>:\...`；拒绝 `Volume{...}\`、`GLOBALROOT\` 等
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            return Some(PathBuf::from(rest));
        }

        return None;
    }

    Some(PathBuf::from(raw))
}

/// 对磁盘上实际存在的路径执行 `canonicalize()` 并统一剥离 Windows verbatim 前缀
fn canonicalize_and_strip(path: &Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(path).ok()?;
    let canonical_str = canonical.to_str()?;
    strip_windows_verbatim_prefix(canonical_str)
}

/// 通过显式路径组件迭代器校验 `target` 是否位于 `base` 目录之下（防相邻目录前缀欺骗）
/// - Windows 下逐组件执行大小写不敏感比对；
/// - 非 Windows 下执行精确组件比对。
pub(crate) fn is_path_under_base(target: &Path, base: &Path) -> bool {
    let mut base_comps = base.components();
    let mut target_comps = target.components();

    let mut base_has_any = false;
    for b_comp in &mut base_comps {
        base_has_any = true;
        let Some(t_comp) = target_comps.next() else {
            return false;
        };
        if !components_equal(&b_comp, &t_comp) {
            return false;
        }
    }

    // 基准目录不能为空，且目标必须是目录内的具体文件（至少比基准多 1 个组件）
    base_has_any && target_comps.next().is_some()
}

fn components_equal(a: &Component<'_>, b: &Component<'_>) -> bool {
    #[cfg(windows)]
    {
        match (a, b) {
            (Component::Prefix(pa), Component::Prefix(pb)) => pa
                .as_os_str()
                .to_string_lossy()
                .to_lowercase()
                == pb.as_os_str().to_string_lossy().to_lowercase(),
            (Component::RootDir, Component::RootDir) => true,
            (Component::CurDir, Component::CurDir) => true,
            (Component::ParentDir, Component::ParentDir) => true,
            (Component::Normal(na), Component::Normal(nb)) => {
                na.to_string_lossy().to_lowercase() == nb.to_string_lossy().to_lowercase()
            }
            _ => false,
        }
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// 生成单飞锁键：Windows 下按组件级转小写归一化，防止 `C:\DB\a.db` 与 `c:\db\a.db` 绕过单飞并发扫描
pub(crate) fn build_lock_key(real_path: &Path) -> String {
    #[cfg(windows)]
    {
        real_path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect::<Vec<_>>()
            .join("|")
    }
    #[cfg(not(windows))]
    {
        real_path.to_string_lossy().into_owned()
    }
}

/// 严格路径守卫：双方 `canonicalize()` ➔ 剥离 verbatim 前缀 ➔ 组件级白名单校验 ➔ `.db` 后缀与文件校验
pub(crate) fn validate_and_normalize_db_path(
    allowed_bases: &[PathBuf],
    raw_db_path: &str,
) -> Option<ValidatedDbPath> {
    let trimmed = raw_db_path.trim();
    if trimmed.is_empty() || allowed_bases.is_empty() {
        return None;
    }

    // 原始入参若已包含非法设备命名空间，前置直接拒绝
    if trimmed.starts_with(r"\\.\") {
        return None;
    }

    let real_path = canonicalize_and_strip(Path::new(trimmed))?;

    // 必须是普通文件且扩展名为 .db（大小写不敏感）
    if !real_path.is_file() {
        return None;
    }
    let has_db_ext = real_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("db"))
        .unwrap_or(false);
    if !has_db_ext {
        return None;
    }

    // 逐一规范化白名单基准目录并执行组件级前缀比对
    let mut matched = false;
    for base in allowed_bases {
        if let Some(norm_base) = canonicalize_and_strip(base) {
            if is_path_under_base(&real_path, &norm_base) {
                matched = true;
                break;
            }
        }
    }
    if !matched {
        return None;
    }

    let real_path_str = real_path.to_string_lossy().into_owned();
    let lock_key = build_lock_key(&real_path);
    Some(ValidatedDbPath {
        lock_key,
        real_path,
        real_path_str,
    })
}

fn is_fts_table_or_index_token(token: &str) -> bool {
    // 覆盖：files_fts / files_fts_data / files_body_fts / files_body_fts_data /
    // sqlite_autoindex_files_body_fts_data_1 等带边界的 FTS 虚表、影子表与索引名，
    // 明确排除普通表如 files_drafts（无 _fts 边界）
    token == "files_fts"
        || token.starts_with("files_fts_")
        || token.contains("_fts_")
        || token.ends_with("_fts")
}

/// 判定单条 `PRAGMA quick_check` 错误消息是否仅指向 `files_*_fts*` 虚表或影子表：
/// - 消息中必须至少包含 1 个合法 FTS 标识符；
/// - 消息中出现的所有 `files_*` 标识符必须全部满足 FTS 边界规则；
/// - 若消息同时提及核心主表 `main.files` / `table files`（非 FTS），保守返回 `false`。
pub(crate) fn is_fts_only_quick_check_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("main.files ")
        || lower.ends_with("main.files")
        || lower.contains("table files ")
        || lower.ends_with("table files")
    {
        return false;
    }

    let mut found_fts = false;
    for token in lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|s| !s.is_empty())
    {
        if token.contains("files_") {
            if is_fts_table_or_index_token(token) {
                found_fts = true;
            } else {
                // 同一条消息中混入非 FTS 的 files_* 表或索引（如 files_drafts / idx_files_fingerprint）
                return false;
            }
        }
    }
    found_fts
}

/// 判定单条 `PRAGMA quick_check` 返回消息是否属于非损坏类的运行期/只读/锁竞争/I/O 错误
/// （例如 SQLite FTS5 在只读连接下校验 `contentless_delete=1` 返回 `attempt to write a readonly database`），
/// 此类消息严禁误判为 `corrupt` 或 `fts_index_corrupt`，必须保守映射为 `busy_or_unavailable`。
fn is_non_corrupt_runtime_quick_check_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("attempt to write a readonly database")
        || lower.contains("database is locked")
        || lower.contains("database table is locked")
        || lower.contains("disk i/o error")
        || lower.contains("out of memory")
}

/// 将 `PRAGMA quick_check(1)` 及其按需追加的 `PRAGMA quick_check(100)` 结果映射为保守状态
pub(crate) fn classify_quick_check_rows<F>(
    real_path_str: String,
    first_rows: Vec<String>,
    recheck_100: F,
) -> DbQuickCheckResponse
where
    F: FnOnce() -> anyhow::Result<Vec<String>>,
{
    if first_rows.len() == 1 && first_rows[0].eq_ignore_ascii_case("ok") {
        return DbQuickCheckResponse {
            status: DbQuickCheckStatus::Ok,
            real_path: Some(real_path_str),
            error_detail: None,
        };
    }

    if first_rows.is_empty() {
        return DbQuickCheckResponse::busy(
            real_path_str,
            "PRAGMA quick_check(1) returned empty rows",
        );
    }

    if first_rows
        .iter()
        .any(|r| is_non_corrupt_runtime_quick_check_message(r))
    {
        return DbQuickCheckResponse::busy(real_path_str, first_rows.join("; "));
    }

    // 若首次错误均指向 files_*_fts*，追加执行 quick_check(100) 核验是否纯 FTS 损坏
    if first_rows.iter().all(|r| is_fts_only_quick_check_message(r)) {
        return match recheck_100() {
            Ok(rows_100) => {
                if rows_100
                    .iter()
                    .any(|r| is_non_corrupt_runtime_quick_check_message(r))
                {
                    DbQuickCheckResponse::busy(real_path_str, rows_100.join("; "))
                } else if rows_100.len() == 1 && rows_100[0].eq_ignore_ascii_case("ok") {
                    // 并发修复或 checkpoint 导致瞬态恢复：保守返回 busy_or_unavailable（不误判 corrupt 且不缓存）
                    DbQuickCheckResponse::busy(
                        real_path_str,
                        "PRAGMA quick_check(100) returned ok after quick_check(1) reported FTS error",
                    )
                } else if rows_100.len() >= FTS_RECHECK_LIMIT {
                    DbQuickCheckResponse::busy(
                        real_path_str,
                        format!(
                            "PRAGMA quick_check({}) reached error cap ({}); refusing to classify conservatively",
                            FTS_RECHECK_LIMIT,
                            rows_100.len()
                        ),
                    )
                } else if !rows_100.is_empty()
                    && rows_100.iter().all(|r| is_fts_only_quick_check_message(r))
                {
                    DbQuickCheckResponse {
                        status: DbQuickCheckStatus::FtsIndexCorrupt,
                        real_path: Some(real_path_str),
                        error_detail: Some(rows_100.join("; ")),
                    }
                } else if rows_100.is_empty() {
                    DbQuickCheckResponse::busy(
                        real_path_str,
                        "PRAGMA quick_check(100) returned empty rows",
                    )
                } else {
                    DbQuickCheckResponse {
                        status: DbQuickCheckStatus::Corrupt,
                        real_path: Some(real_path_str),
                        error_detail: Some(rows_100.join("; ")),
                    }
                }
            }
            Err(err) => map_anyhow_error_to_response(real_path_str, &err),
        };
    }

    DbQuickCheckResponse {
        status: DbQuickCheckStatus::Corrupt,
        real_path: Some(real_path_str),
        error_detail: Some(first_rows.join("; ")),
    }
}

/// 将 `rusqlite::ErrorCode` 保守映射为状态：
/// 仅 `DatabaseCorrupt | NotADatabase` 判 `corrupt`，其余一律判 `busy_or_unavailable`。
pub(crate) fn map_sqlite_error_code(code: rusqlite::ErrorCode) -> DbQuickCheckStatus {
    match code {
        rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase => {
            DbQuickCheckStatus::Corrupt
        }
        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked => {
            DbQuickCheckStatus::BusyOrUnavailable
        }
        _ => DbQuickCheckStatus::BusyOrUnavailable,
    }
}

fn map_anyhow_error_to_response(real_path_str: String, err: &anyhow::Error) -> DbQuickCheckResponse {
    for cause in err.chain() {
        if let Some(rusqlite::Error::SqliteFailure(ffi_err, _)) =
            cause.downcast_ref::<rusqlite::Error>()
        {
            let status = map_sqlite_error_code(ffi_err.code);
            return DbQuickCheckResponse {
                status,
                real_path: Some(real_path_str),
                error_detail: Some(format!("{:?}: {}", ffi_err.code, err)),
            };
        }
    }
    DbQuickCheckResponse::busy(real_path_str, format!("{:#}", err))
}

fn query_pragma_quick_check(conn: &rusqlite::Connection, max_errors: usize) -> anyhow::Result<Vec<String>> {
    let sql = format!("PRAGMA quick_check({})", max_errors);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// 打开 `PRAGMA quick_check` 专用短生命周期连接：
/// 1. 优先以 `SQLITE_OPEN_READ_WRITE | SQLITE_OPEN_NO_MUTEX`（不含 `SQLITE_OPEN_CREATE`，绝不新建文件）
///    打开且不设 `PRAGMA query_only = ON`：SQLite 3.45+ 在执行 `PRAGMA quick_check` 校验
///    `contentless_delete=1` FTS5 虚表时，其内部 `fts5Integrity` 校验会受 `SQLITE_READONLY` / `query_only`
///    拦截而报 `attempt to write a readonly database`。本连接仅执行只读 `PRAGMA quick_check(...)` 后立即 Drop，
///    绝不执行任何业务写 SQL，同时允许 SQLite 正常映射 WAL `-shm` 并完成 FTS5 完整性校验；
/// 2. 若底层文件为 OS 只读权限导致 `READ_WRITE` 打开失败，自动回退 `open_omni_readonly_connection`。
fn open_quick_check_connection(real_path: &Path) -> anyhow::Result<rusqlite::Connection> {
    let rw_flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    match rusqlite::Connection::open_with_flags(real_path, rw_flags) {
        Ok(conn) => {
            conn.busy_timeout(std::time::Duration::from_millis(5000))?;
            Ok(conn)
        }
        Err(_) => open_omni_readonly_connection(real_path),
    }
}

/// 在短生命周期只读连接上执行 `PRAGMA quick_check(1)` 并立即 Drop 连接
pub fn run_quick_check_on_path(real_path: &Path) -> DbQuickCheckResponse {
    let real_path_str = real_path.to_string_lossy().into_owned();
    let conn = match open_quick_check_connection(real_path) {
        Ok(c) => c,
        Err(err) => return map_anyhow_error_to_response(real_path_str, &err),
    };

    let first_rows = match query_pragma_quick_check(&conn, 1) {
        Ok(rows) => rows,
        Err(err) => {
            drop(conn);
            return map_anyhow_error_to_response(real_path_str, &err);
        }
    };

    let resp = classify_quick_check_rows(real_path_str, first_rows, || {
        query_pragma_quick_check(&conn, FTS_RECHECK_LIMIT)
    });

    // 显式立即释放只读连接，绝不在 Windows 上滞留文件句柄
    drop(conn);
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempTestDir(PathBuf);
    impl TempTestDir {
        fn new(prefix: &str) -> Self {
            let unique = format!(
                "omni_qc_{}_{}_{}",
                prefix,
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let dir = std::env::temp_dir().join(unique);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn create_healthy_sqlite_db(path: &Path) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE system_config (key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO system_config (key, value) VALUES ('genesis_complete', '1');",
        )
        .unwrap();
    }

    #[test]
    fn test_windows_verbatim_prefix_normalization_and_device_rejection() {
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\Users\Dev\Firefly\main.db"),
            Some(PathBuf::from(r"C:\Users\Dev\Firefly\main.db"))
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\fileserver\share\Firefly\main.db"),
            Some(PathBuf::from(r"\\fileserver\share\Firefly\main.db"))
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\unc\fileserver\share\a.db"),
            Some(PathBuf::from(r"\\fileserver\share\a.db"))
        );
        // Volume GUID / GLOBALROOT / Win32 设备命名空间必须拒绝
        assert_eq!(
            strip_windows_verbatim_prefix(
                r"\\?\Volume{12345678-1234-1234-1234-1234567890ab}\a.db"
            ),
            None
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\GLOBALROOT\Device\HarddiskVolume1\a.db"),
            None
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\.\PhysicalDrive0"),
            None
        );
    }

    #[test]
    fn test_path_guard_case_variation_adjacent_prefix_and_non_db() {
        let root = TempTestDir::new("guard");
        let allowed_dir = root.path().join("Firefly");
        let evil_dir = root.path().join("Firefly-evil");
        std::fs::create_dir_all(&allowed_dir).unwrap();
        std::fs::create_dir_all(&evil_dir).unwrap();

        let good_db = allowed_dir.join("master.db");
        create_healthy_sqlite_db(&good_db);

        let evil_db = evil_dir.join("master.db");
        create_healthy_sqlite_db(&evil_db);

        let txt_file = allowed_dir.join("notes.txt");
        std::fs::write(&txt_file, b"not a db").unwrap();

        let bases = vec![allowed_dir.clone()];

        // 1. 合法路径通过
        let ok = validate_and_normalize_db_path(&bases, &good_db.to_string_lossy());
        assert!(ok.is_some(), "白名单内合法 .db 必须通过");

        // 2. Windows 盘符/目录大小写变体通过，且 lock_key 归一化一致
        #[cfg(windows)]
        {
            let upper_path = good_db.to_string_lossy().to_uppercase();
            let lower_path = good_db.to_string_lossy().to_lowercase();
            let v1 = validate_and_normalize_db_path(&bases, &upper_path)
                .expect("Windows 大小写变体路径必须通过");
            let v2 = validate_and_normalize_db_path(&bases, &lower_path)
                .expect("Windows 小写变体路径必须通过");
            assert_eq!(v1.lock_key, v2.lock_key, "同文件大小写变体必须生成一致 lock_key");
            assert!(
                !v1.real_path_str.starts_with(r"\\?\"),
                "real_path 必须剥离 \\\\?\\ 前缀: {}",
                v1.real_path_str
            );
        }

        // 3. 相邻目录前缀欺骗（Firefly vs Firefly-evil）必须拒绝
        assert!(
            validate_and_normalize_db_path(&bases, &evil_db.to_string_lossy()).is_none(),
            "相邻目录前缀欺骗 Firefly-evil 必须拒绝"
        );

        // 4. 非 .db 文件必须拒绝
        assert!(
            validate_and_normalize_db_path(&bases, &txt_file.to_string_lossy()).is_none(),
            "非 .db 后缀文件必须拒绝"
        );

        // 5. 不存在的文件必须拒绝（返回 None -> handler 返回 busy_or_unavailable 且不泄露路径）
        let missing = allowed_dir.join("does_not_exist.db");
        assert!(validate_and_normalize_db_path(&bases, &missing.to_string_lossy()).is_none());
    }

    #[tokio::test]
    async fn test_single_flight_and_metadata_fingerprint_cache() {
        let root = TempTestDir::new("single_flight");
        let db_path = root.path().join("app.db");
        create_healthy_sqlite_db(&db_path);
        let bases = vec![root.path().to_path_buf()];
        let db_str = db_path.to_string_lossy().into_owned();

        let coord = Arc::new(DbQuickCheckCoordinator::new(Duration::from_secs(600)));
        let call_count = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        // 1. 发起首个长耗时扫描
        let coord1 = Arc::clone(&coord);
        let bases1 = bases.clone();
        let db_str1 = db_str.clone();
        let calls1 = Arc::clone(&call_count);
        let task1 = tokio::spawn(async move {
            coord1
                .check_with_runner(&bases1, &db_str1, move |p| {
                    calls1.fetch_add(1, Ordering::SeqCst);
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    run_quick_check_on_path(p)
                })
                .await
        });

        // 等待 task1 进入扫描区
        entered_rx.await.unwrap();

        // 2. 并发重复请求（含大小写变体）必须立即返回 busy_or_unavailable
        let concurrent_path = {
            #[cfg(windows)]
            {
                db_str.to_uppercase()
            }
            #[cfg(not(windows))]
            {
                db_str.clone()
            }
        };
        let calls_dup = Arc::clone(&call_count);
        let resp_busy = coord
            .check_with_runner(&bases, &concurrent_path, move |p| {
                calls_dup.fetch_add(1, Ordering::SeqCst);
                run_quick_check_on_path(p)
            })
            .await;
        assert_eq!(resp_busy.status, DbQuickCheckStatus::BusyOrUnavailable);
        assert_eq!(call_count.load(Ordering::SeqCst), 1, "单飞拦截时不得重复进入扫描");

        // 放行 task1 完成
        release_tx.send(()).unwrap();
        let resp1 = task1.await.unwrap();
        assert_eq!(resp1.status, DbQuickCheckStatus::Ok);
        assert_eq!(call_count.load(Ordering::SeqCst), 1);

        // 3. 10 分钟内相同 (real_path, mtime, size) 命中短缓存，不重复执行 runner
        let calls2 = Arc::clone(&call_count);
        let resp2 = coord
            .check_with_runner(&bases, &db_str, move |p| {
                calls2.fetch_add(1, Ordering::SeqCst);
                run_quick_check_on_path(p)
            })
            .await;
        assert_eq!(resp2.status, DbQuickCheckStatus::Ok);
        assert_eq!(call_count.load(Ordering::SeqCst), 1, "命中 10 分钟结果短缓存后不得重复扫描");

        // 4. 修改文件改变 size/mtime 后必须自动穿透缓存重新扫描
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let big_payload = "x".repeat(32_768);
            conn.execute(
                "INSERT INTO system_config (key, value) VALUES ('bust_cache', ?1)",
                [big_payload],
            )
            .unwrap();
        }
        let calls3 = Arc::clone(&call_count);
        let resp3 = coord
            .check_with_runner(&bases, &db_str, move |p| {
                calls3.fetch_add(1, Ordering::SeqCst);
                run_quick_check_on_path(p)
            })
            .await;
        assert_eq!(resp3.status, DbQuickCheckStatus::Ok);
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            2,
            "文件变更导致 (mtime, size) 变化后必须穿透缓存重新体检"
        );
    }

    #[test]
    fn test_conservative_error_mapping_and_fts_grading() {
        // 1. 错误码保守映射：仅 DatabaseCorrupt / NotADatabase 判 corrupt
        assert_eq!(
            map_sqlite_error_code(rusqlite::ErrorCode::DatabaseCorrupt),
            DbQuickCheckStatus::Corrupt
        );
        assert_eq!(
            map_sqlite_error_code(rusqlite::ErrorCode::NotADatabase),
            DbQuickCheckStatus::Corrupt
        );
        assert_eq!(
            map_sqlite_error_code(rusqlite::ErrorCode::DatabaseBusy),
            DbQuickCheckStatus::BusyOrUnavailable
        );
        assert_eq!(
            map_sqlite_error_code(rusqlite::ErrorCode::DatabaseLocked),
            DbQuickCheckStatus::BusyOrUnavailable
        );
        assert_eq!(
            map_sqlite_error_code(rusqlite::ErrorCode::CannotOpen),
            DbQuickCheckStatus::BusyOrUnavailable
        );
        assert_eq!(
            map_sqlite_error_code(rusqlite::ErrorCode::SystemIoFailure),
            DbQuickCheckStatus::BusyOrUnavailable
        );

        // 2. 正常 ok
        let ok_resp = classify_quick_check_rows(
            "C:\\db\\main.db".into(),
            vec!["ok".into()],
            || unreachable!("ok 时不应调用 quick_check(100)"),
        );
        assert_eq!(ok_resp.status, DbQuickCheckStatus::Ok);

        // 3. 仅 FTS 影子表损坏 -> fts_index_corrupt
        let fts_resp = classify_quick_check_rows(
            "C:\\db\\main.db".into(),
            vec!["malformed inverted index for FTS5 table main.files_body_fts".into()],
            || {
                Ok(vec![
                    "malformed inverted index for FTS5 table main.files_body_fts".into(),
                    "wrong # of entries in index sqlite_autoindex_files_body_fts_data_1".into(),
                ])
            },
        );
        assert_eq!(fts_resp.status, DbQuickCheckStatus::FtsIndexCorrupt);

        // 4. FTS 复核触达 100 条上限 -> 保守返回 busy_or_unavailable
        let cap_resp = classify_quick_check_rows(
            "C:\\db\\main.db".into(),
            vec!["malformed inverted index for FTS5 table main.files_body_fts".into()],
            || {
                Ok((0..100)
                    .map(|i| format!("files_body_fts_data error #{i}"))
                    .collect())
            },
        );
        assert_eq!(cap_resp.status, DbQuickCheckStatus::BusyOrUnavailable);

        // 5. FTS 复核中混入核心表错误 -> corrupt
        let mixed_resp = classify_quick_check_rows(
            "C:\\db\\main.db".into(),
            vec!["files_body_fts_data error".into()],
            || {
                Ok(vec![
                    "files_body_fts_data error".into(),
                    "row 42 missing from index idx_files_fingerprint".into(),
                ])
            },
        );
        assert_eq!(mixed_resp.status, DbQuickCheckStatus::Corrupt);

        // 5b. FTS 标识符边界核验：files_fts_data 必须识别，files_drafts / 混杂表消息必须拒绝
        assert!(is_fts_only_quick_check_message(
            "wrong # of entries in index sqlite_autoindex_files_fts_data_1"
        ));
        assert!(!is_fts_only_quick_check_message(
            "row 1 missing from index idx_files_drafts"
        ));
        assert!(!is_fts_only_quick_check_message(
            "corrupt link between table files and files_body_fts"
        ));

        // 5c. FTS 复核因并发恢复返回 ["ok"] -> 保守返回 busy_or_unavailable，绝不误判 corrupt
        let transient_ok_resp = classify_quick_check_rows(
            "C:\\db\\main.db".into(),
            vec!["malformed inverted index for FTS5 table main.files_body_fts".into()],
            || Ok(vec!["ok".into()]),
        );
        assert_eq!(transient_ok_resp.status, DbQuickCheckStatus::BusyOrUnavailable);

        // 6. 核心表直接损坏（非 SQLite 垃圾字节文件）-> corrupt
        let root = TempTestDir::new("corrupt_file");
        let corrupt_db = root.path().join("corrupt.db");
        std::fs::write(&corrupt_db, b"this is definitely not a valid sqlite database header!!").unwrap();
        let corrupt_resp = run_quick_check_on_path(&corrupt_db);
        assert_eq!(corrupt_resp.status, DbQuickCheckStatus::Corrupt);
    }

    /// 跨内核版本零误报单测（Spec §4 #4 / Ticket 02 AC-4）：
    /// 构造启用 `content='', contentless_delete=1` 并执行插入/删除/`merge` 后的 FTS5 数据库，
    /// 经 rusqlite (3.45.1) 执行 `PRAGMA quick_check(1)` 断言恒返回 `"ok"`。
    #[test]
    fn test_contentless_delete_fts5_quick_check_zero_false_positive() {
        let root = TempTestDir::new("fts5_contentless");
        let db_path = root.path().join("v411_fts5.db");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE files (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     file_fingerprint TEXT NOT NULL UNIQUE
                 );
                 CREATE VIRTUAL TABLE files_body_fts USING fts5(
                     file_fingerprint UNINDEXED,
                     content,
                     multimodal_content,
                     ocr,
                     lrc,
                     asr,
                     tokenize='trigram',
                     content='',
                     contentless_delete=1
                 );",
            )
            .unwrap();

            for i in 1..=30 {
                conn.execute(
                    "INSERT INTO files (id, file_fingerprint) VALUES (?1, ?2)",
                    rusqlite::params![i, format!("fp_{i}")],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO files_body_fts(rowid, file_fingerprint, content, multimodal_content, ocr, lrc, asr)
                     VALUES (?1, ?2, ?3, '', '', '', '')",
                    rusqlite::params![
                        i,
                        format!("fp_{i}"),
                        format!("第{i}份季度财务审计报告与合同正文内容检索测试文档")
                    ],
                )
                .unwrap();
            }

            // 按 rowid 删除部分行并执行增量 merge（复刻 Slice 2 真实写入与合并路径）
            conn.execute("DELETE FROM files_body_fts WHERE rowid IN (3, 7, 15, 22)", [])
                .unwrap();
            conn.execute(
                "INSERT INTO files_body_fts(files_body_fts, rank) VALUES('merge', -4)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO files_body_fts(files_body_fts, rank) VALUES('merge', 4)",
                [],
            )
            .unwrap();
        }

        let resp = run_quick_check_on_path(&db_path);
        assert_eq!(
            resp.status,
            DbQuickCheckStatus::Ok,
            "contentless_delete=1 FTS5 经插入/删除/merge 后 quick_check 必须返回 ok，实际: {:?}",
            resp
        );
    }
}
