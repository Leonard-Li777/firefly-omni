//! Windows 安全主库只读连接池 + 防 ABA 有界 LRU 树缓存（Ticket 02 / Spec §2.1 & §3.3）。
//!
//! 四条安全护栏：
//! 1. 严禁跨请求持有 `Statement`（查询闭环内即建即毁，确保 0 残留 WAL read-mark）；
//! 2. 空闲 TTL（默认 45s）自动 `Drop` 关闭连接，释放 Windows 文件映射与句柄；
//! 3. 暴露 `release(Option<&Path>)` 供 `POST /api/v1/taxonomy/release-db` 立即释放句柄；
//! 4. 遇 `SQLITE_READONLY_DBMOVED` 或 I/O 错误驱逐连接并重连一次（单调 `conn_epoch += 1`）。

use rusqlite::Connection;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use super::connection::open_omni_readonly_connection;
use super::types::{NodeSemanticMeta, TaxonomyTreeResponse};

/// 语义包与主库批量 `IN (...)` 查询单批上限（远低于 SQLite 32,766 变量上限，显著减少 `prepare` 次数）
pub const PACK_SQL_IN_CHUNK_SIZE: usize = 800;

/// 进程内语义包查表缓存最多保留的快照身份数（防止热切换/多包路径无限增长）
const SEMANTIC_PACK_CACHE_MAX_IDENTITIES: usize = 4;

/// 单个缓存分表/元数据映射最大条目上限（防异常输入导致负缓存无限膨胀）
const SEMANTIC_PACK_CACHE_MAX_ENTRIES_PER_MAP: usize = 65_536;

/// 判断标签编码是否属于业务主库独占的开放自由标签（不在语义包 `tag_aliases_*` / `file_tags` 中）。
#[inline]
pub fn is_private_free_tag(code: &str) -> bool {
    code.starts_with("_ext.") || code.starts_with("user.")
}

/// 默认连接空闲回收 TTL（Spec §2.1：30s~60s，取中位 45s）
pub const DEFAULT_READ_POOL_IDLE_TTL: Duration = Duration::from_secs(45);

/// 服务端分类树响应有界 LRU 缓存上限（Spec §2.1：64 条）
pub const TAXONOMY_TREE_CACHE_CAPACITY: usize = 64;

/// 规范化主库路径为连接池与缓存索引键（对齐 Windows 大小写与斜杠差异）
pub fn normalize_db_path_key<P: AsRef<Path>>(path: P) -> String {
    let raw = path.as_ref().to_string_lossy();
    let trimmed = raw.trim();
    #[cfg(windows)]
    {
        let mut norm = trimmed.replace('/', "\\");
        while norm.len() > 3 && norm.ends_with('\\') {
            norm.pop();
        }
        norm.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        let mut norm = trimmed.replace('\\', "/");
        while norm.len() > 1 && norm.ends_with('/') {
            norm.pop();
        }
        norm
    }
}

/// 规范化目录前缀为缓存键片段
pub fn normalize_dir_prefix_key(prefix: Option<&str>) -> Option<String> {
    let trimmed = prefix?.trim();
    if trimmed.is_empty() {
        return None;
    }
    #[cfg(windows)]
    {
        let mut norm = trimmed.replace('/', "\\");
        while norm.len() > 3 && norm.ends_with('\\') {
            norm.pop();
        }
        Some(norm.to_lowercase())
    }
    #[cfg(not(windows))]
    {
        let mut norm = trimmed.replace('\\', "/");
        while norm.len() > 1 && norm.ends_with('/') {
            norm.pop();
        }
        Some(norm)
    }
}

/// 判定错误是否属于可恢复的 SQLite DBMOVED / I/O 类错误（触发驱逐并重连一次）
pub fn is_recoverable_sqlite_io_or_moved_error(err: &anyhow::Error) -> bool {
    if let Some(rusqlite::Error::SqliteFailure(ffi_err, _)) = err.downcast_ref::<rusqlite::Error>() {
        if ffi_err.extended_code.get() == rusqlite::ffi::SQLITE_READONLY_DBMOVED {
            return true;
        }
        if matches!(
            ffi_err.code,
            rusqlite::ErrorCode::SystemIoFailure | rusqlite::ErrorCode::CannotOpen
        ) {
            return true;
        }
    }
    false
}

/// 池化只读连接条目（仅存连接本体、单调代际与最近访问时间，严禁存储 Statement）
struct PooledReadConn {
    conn: Connection,
    conn_epoch: u64,
    last_used: Instant,
}

/// Windows 安全只读连接池：按规范化 `master_db_path` 索引，单调 `conn_epoch` 防 ABA
pub struct TaxonomyReadPool {
    conns: Mutex<HashMap<String, PooledReadConn>>,
    next_epoch: AtomicU64,
    idle_ttl: Duration,
}

impl Default for TaxonomyReadPool {
    fn default() -> Self {
        Self::new()
    }
}

impl TaxonomyReadPool {
    /// 创建默认配置（45s 空闲 TTL）的只读连接池
    pub fn new() -> Self {
        Self::with_ttl(DEFAULT_READ_POOL_IDLE_TTL)
    }

    /// 创建指定空闲 TTL 的只读连接池（供单测加速验证 TTL 回收与 ABA 防护）
    pub fn with_ttl(idle_ttl: Duration) -> Self {
        Self {
            conns: Mutex::new(HashMap::new()),
            next_epoch: AtomicU64::new(0),
            idle_ttl,
        }
    }

    /// 清理所有超过空闲 TTL 的连接并立即 `Drop` 释放文件句柄
    pub fn evict_expired(&self) -> usize {
        let mut guard = match self.conns.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                tracing::warn!("[TaxonomyReadPool] 连接池锁已 poisoned，执行恢复清理");
                poisoned.into_inner()
            }
        };
        evict_expired_locked(&mut guard, self.idle_ttl)
    }

    /// 主动释放并 `Drop` 指定（或全部）缓存的只读连接，返回释放数量
    pub fn release(&self, db_path: Option<&Path>) -> usize {
        let mut guard = match self.conns.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                tracing::warn!("[TaxonomyReadPool] 释放连接时锁已 poisoned，执行恢复释放");
                poisoned.into_inner()
            }
        };
        match db_path {
            Some(path) => {
                let key = normalize_db_path_key(path);
                if guard.remove(&key).is_some() { 1 } else { 0 }
            }
            None => {
                let count = guard.len();
                guard.clear();
                count
            }
        }
    }

    /// 当前池内活跃缓存连接数（供单测与诊断使用）
    pub fn active_count(&self) -> usize {
        match self.conns.lock() {
            Ok(g) => g.len(),
            Err(poisoned) => {
                tracing::warn!("[TaxonomyReadPool] 读取连接数时锁已 poisoned");
                poisoned.into_inner().len()
            }
        }
    }

    /// 借用指定主库的只读连接执行查询闭包；自动清理超时连接，遇 DBMOVED/IO 错误驱逐重连一次。
    ///
    /// 回调签名 `f(&Connection, conn_epoch, master_data_version)`，确保查询与 `PRAGMA data_version`
    /// 处于同一次连接租约内，且函数返回前 `Statement` 已完全释放。
    pub fn with_readonly_conn<T, F>(&self, db_path: &Path, mut f: F) -> anyhow::Result<T>
    where
        F: FnMut(&Connection, u64, i64) -> anyhow::Result<T>,
    {
        let key = normalize_db_path_key(db_path);
        let mut guard = match self.conns.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                tracing::warn!("[TaxonomyReadPool] 获取连接时锁已 poisoned，执行恢复");
                poisoned.into_inner()
            }
        };

        // 每次查询前自动清理空闲超时连接
        let evicted = evict_expired_locked(&mut guard, self.idle_ttl);
        if evicted > 0 {
            tracing::debug!(
                "[TaxonomyReadPool] 查询前已自动回收 {} 条空闲超时主库只读连接",
                evicted
            );
        }

        for attempt in 0..2 {
            if !guard.contains_key(&key) {
                let conn = open_omni_readonly_connection(db_path)?;
                let conn_epoch = self.next_epoch.fetch_add(1, Ordering::SeqCst) + 1;
                guard.insert(
                    key.clone(),
                    PooledReadConn {
                        conn,
                        conn_epoch,
                        last_used: Instant::now(),
                    },
                );
            }

            let exec_res = {
                let entry = guard
                    .get_mut(&key)
                    .ok_or_else(|| anyhow::anyhow!("[TaxonomyReadPool] 内部状态异常：刚插入的连接缺失"))?;
                let data_version_res: anyhow::Result<i64> = entry
                    .conn
                    .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
                    .map_err(anyhow::Error::from);
                match data_version_res {
                    Ok(data_version) => {
                        let res = f(&entry.conn, entry.conn_epoch, data_version);
                        if res.is_ok() {
                            entry.last_used = Instant::now();
                        }
                        res
                    }
                    Err(e) => Err(e),
                }
            };

            match exec_res {
                Ok(val) => return Ok(val),
                Err(err) => {
                    let recoverable = is_recoverable_sqlite_io_or_moved_error(&err);
                    if recoverable {
                        // 驱逐失效连接，Drop 旧句柄
                        guard.remove(&key);
                        if attempt == 0 {
                            tracing::warn!(
                                "[TaxonomyReadPool] 主库只读连接遇 DBMOVED/IO 错误，已驱逐并重连一次 (key={}, err={})",
                                key,
                                err
                            );
                            continue;
                        }
                        tracing::warn!(
                            "[TaxonomyReadPool] 主库只读连接重连后仍遇 DBMOVED/IO 错误，放弃重试 (key={}, err={})",
                            key,
                            err
                        );
                    }
                    return Err(err);
                }
            }
        }

        unreachable!("TaxonomyReadPool 重试循环必然在 attempt 0 或 1 返回")
    }
}

/// 在持锁状态下清理所有超过 `idle_ttl` 的连接并返回清理数量
fn evict_expired_locked(map: &mut HashMap<String, PooledReadConn>, idle_ttl: Duration) -> usize {
    let now = Instant::now();
    let before = map.len();
    map.retain(|_, entry| now.saturating_duration_since(entry.last_used) < idle_ttl);
    before - map.len()
}

/// 防 ABA 分类树服务端 LRU 缓存键（Spec §2.1）
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TaxonomyTreeCacheKey {
    pub norm_master_db_path: String,
    pub conn_epoch: u64,
    pub master_data_version: i64,
    pub policy_revision: u64,
    pub locale: String,
    pub root_filter: Option<String>,
    pub workspace_id: Option<i64>,
    pub norm_dir_prefix: Option<String>,
    pub include_files: bool,
    pub show_missing: bool,
}

struct BoundedLruInner {
    map: HashMap<TaxonomyTreeCacheKey, TaxonomyTreeResponse>,
    order: VecDeque<TaxonomyTreeCacheKey>,
}

/// 轻量有界 LRU 分类树响应缓存（零新增 crate 依赖，上限默认 64 条）
pub struct TaxonomyTreeCache {
    inner: Mutex<BoundedLruInner>,
    capacity: usize,
}

impl Default for TaxonomyTreeCache {
    fn default() -> Self {
        Self::new(TAXONOMY_TREE_CACHE_CAPACITY)
    }
}

impl TaxonomyTreeCache {
    /// 创建指定容量上限的有界 LRU 缓存
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            inner: Mutex::new(BoundedLruInner {
                map: HashMap::with_capacity(cap),
                order: VecDeque::with_capacity(cap),
            }),
            capacity: cap,
        }
    }

    /// 命中时将键提升至队尾（最近使用）并返回克隆响应
    pub fn get(&self, key: &TaxonomyTreeCacheKey) -> Option<TaxonomyTreeResponse> {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                tracing::warn!("[TaxonomyTreeCache] 读取缓存时锁已 poisoned，执行恢复");
                poisoned.into_inner()
            }
        };
        let value = guard.map.get(key)?.clone();
        if let Some(pos) = guard.order.iter().position(|k| k == key) {
            if let Some(k) = guard.order.remove(pos) {
                guard.order.push_back(k);
            }
        }
        Some(value)
    }

    /// 插入或更新条目；超过容量上限时淘汰最久未使用条目
    pub fn insert(&self, key: TaxonomyTreeCacheKey, value: TaxonomyTreeResponse) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                tracing::warn!("[TaxonomyTreeCache] 写入缓存时锁已 poisoned，执行恢复");
                poisoned.into_inner()
            }
        };
        if guard.map.contains_key(&key) {
            guard.map.insert(key.clone(), value);
            if let Some(pos) = guard.order.iter().position(|k| k == &key) {
                if let Some(k) = guard.order.remove(pos) {
                    guard.order.push_back(k);
                }
            }
            return;
        }
        while guard.map.len() >= self.capacity {
            if let Some(oldest) = guard.order.pop_front() {
                guard.map.remove(&oldest);
            } else {
                break;
            }
        }
        guard.order.push_back(key.clone());
        guard.map.insert(key, value);
    }

    /// 当前缓存条目数（供单测校验有界上限）
    pub fn len(&self) -> usize {
        match self.inner.lock() {
            Ok(g) => g.map.len(),
            Err(poisoned) => {
                tracing::warn!("[TaxonomyTreeCache] 读取缓存长度时锁已 poisoned");
                poisoned.into_inner().map.len()
            }
        }
    }

    /// 是否为空
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 语义包 `file_tags` 表的列能力探测缓存（避免每次请求重复执行 `PRAGMA table_info(file_tags)`）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileTagsColumns {
    pub has_table: bool,
    pub has_sort_order: bool,
    pub has_pos: bool,
    pub has_lexfile: bool,
    pub has_sememe_category: bool,
}

/// 语义包查表缓存隔离身份键（防多包路径、热重载、同路径替换文件与不同版本混读）
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PackCacheIdentity {
    pub pack_epoch: u64,
    pub db_path: String,
    pub file_mtime_secs: u64,
    pub file_size: u64,
    pub data_version: i64,
    pub schema_version: i64,
}

impl PackCacheIdentity {
    /// 用于全局缓存的安全身份提取：仅对具名文件库生效（匿名 `:memory:` 返回 `None` 零碰撞），
    /// 并统一绑定 `current_pack_epoch()` 与文件 `(mtime, size)` 防同路径热替换脏读。
    pub fn from_conn_global(conn: &Connection) -> Option<Self> {
        let raw_path = conn.path().unwrap_or("");
        if raw_path.trim().is_empty() {
            return None;
        }
        Some(Self::build(conn, current_pack_epoch(), raw_path))
    }

    /// 显式指定 `pack_epoch` 构建缓存身份键（供 `handlers.rs` 单例 `state.omw` 与隔离单测使用）。
    /// 当 `db_path` 为空且 `pack_epoch == 0` 时返回 `None`。
    pub fn from_conn(conn: &Connection, pack_epoch: u64) -> Option<Self> {
        let raw_path = conn.path().unwrap_or("");
        if raw_path.trim().is_empty() && pack_epoch == 0 {
            return None;
        }
        Some(Self::build(conn, pack_epoch, raw_path))
    }

    fn build(conn: &Connection, pack_epoch: u64, raw_path: &str) -> Self {
        let db_path = if raw_path.trim().is_empty() {
            String::new()
        } else {
            normalize_db_path_key(raw_path)
        };
        let (file_mtime_secs, file_size) = if !raw_path.trim().is_empty() {
            std::fs::metadata(raw_path)
                .ok()
                .map(|m| {
                    let secs = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    (secs, m.len())
                })
                .unwrap_or((0, 0))
        } else {
            (0, 0)
        };
        let data_version: i64 = conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .unwrap_or(0);
        let schema_version: i64 = conn
            .query_row("PRAGMA schema_version", [], |row| row.get(0))
            .unwrap_or(0);
        Self {
            pack_epoch,
            db_path,
            file_mtime_secs,
            file_size,
            data_version,
            schema_version,
        }
    }
}

#[derive(Default)]
struct PackCacheEntry {
    file_tags_cols: Option<FileTagsColumns>,
    /// 受控码语义元数据缓存：`Some(meta)` 表示命中，`None` 表示负缓存（语义包中不存在）
    meta_by_code: HashMap<String, Option<NodeSemanticMeta>>,
    /// 按目标分表名（如 `tag_aliases_zh_CN`）隔离的展示名级联缓存（含负缓存）
    alias_by_table: HashMap<String, HashMap<String, Option<String>>>,
}

/// Omni 进程内只读语义包查表缓存（按 `PackCacheIdentity` 隔离，支持热切换自动失效）
pub struct SemanticPackLookupCache {
    inner: RwLock<HashMap<PackCacheIdentity, PackCacheEntry>>,
}

impl Default for SemanticPackLookupCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SemanticPackLookupCache {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(HashMap::new()),
        }
    }

    pub fn clear(&self) {
        let mut guard = match self.inner.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clear();
    }

    pub fn get_file_tags_columns(&self, id: &PackCacheIdentity) -> Option<FileTagsColumns> {
        let guard = match self.inner.read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.get(id).and_then(|e| e.file_tags_cols)
    }

    pub fn set_file_tags_columns(&self, id: &PackCacheIdentity, cols: FileTagsColumns) {
        let mut guard = match self.inner.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !guard.contains_key(id) && guard.len() >= SEMANTIC_PACK_CACHE_MAX_IDENTITIES {
            guard.clear();
        }
        guard.entry(id.clone()).or_default().file_tags_cols = Some(cols);
    }

    /// 批量读取语义元数据缓存，返回 `(已命中映射, 未命中编码列表)`
    pub fn get_meta_batch(
        &self,
        id: &PackCacheIdentity,
        codes: &[String],
    ) -> (HashMap<String, NodeSemanticMeta>, Vec<String>) {
        let guard = match self.inner.read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut hits = HashMap::new();
        let mut misses = Vec::new();
        if let Some(entry) = guard.get(id) {
            for code in codes {
                match entry.meta_by_code.get(code) {
                    Some(Some(meta)) => {
                        hits.insert(code.clone(), meta.clone());
                    }
                    Some(None) => {
                        // 负缓存命中：明确不存在于语义包中，跳过查库
                    }
                    None => misses.push(code.clone()),
                }
            }
        } else {
            misses.extend_from_slice(codes);
        }
        (hits, misses)
    }

    /// 批量回写语义元数据缓存（对 `queried_codes` 中未出现在 `found` 的编码写入负缓存 `None`）
    pub fn put_meta_batch(
        &self,
        id: &PackCacheIdentity,
        queried_codes: &[String],
        found: &HashMap<String, NodeSemanticMeta>,
    ) {
        if queried_codes.is_empty() {
            return;
        }
        let mut guard = match self.inner.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !guard.contains_key(id) && guard.len() >= SEMANTIC_PACK_CACHE_MAX_IDENTITIES {
            guard.clear();
        }
        let entry = guard.entry(id.clone()).or_default();
        for code in queried_codes {
            if entry.meta_by_code.len() >= SEMANTIC_PACK_CACHE_MAX_ENTRIES_PER_MAP
                && !entry.meta_by_code.contains_key(code)
            {
                break;
            }
            entry
                .meta_by_code
                .insert(code.clone(), found.get(code).cloned());
        }
    }

    /// 批量读取展示名级联缓存，返回 `(已命中展示名, 负缓存未命中需回退主库列表, 缓存未命中需查语义包列表)`
    pub fn get_alias_batch(
        &self,
        id: &PackCacheIdentity,
        target_table: &str,
        codes: &[String],
    ) -> (HashMap<String, String>, Vec<String>, Vec<String>) {
        let guard = match self.inner.read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut hits = HashMap::new();
        let mut negative_hits = Vec::new();
        let mut misses = Vec::new();
        if let Some(table_map) = guard.get(id).and_then(|e| e.alias_by_table.get(target_table)) {
            for code in codes {
                match table_map.get(code) {
                    Some(Some(name)) => {
                        hits.insert(code.clone(), name.clone());
                    }
                    Some(None) => negative_hits.push(code.clone()),
                    None => misses.push(code.clone()),
                }
            }
        } else {
            misses.extend_from_slice(codes);
        }
        (hits, negative_hits, misses)
    }

    /// 批量回写展示名级联缓存（未命中语义包目标语言与 en-US 兜底的受控码记录负缓存 `None`）
    pub fn put_alias_batch(
        &self,
        id: &PackCacheIdentity,
        target_table: &str,
        queried_codes: &[String],
        found: &HashMap<String, String>,
    ) {
        if queried_codes.is_empty() {
            return;
        }
        let mut guard = match self.inner.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !guard.contains_key(id) && guard.len() >= SEMANTIC_PACK_CACHE_MAX_IDENTITIES {
            guard.clear();
        }
        let table_map = guard
            .entry(id.clone())
            .or_default()
            .alias_by_table
            .entry(target_table.to_string())
            .or_default();
        for code in queried_codes {
            if table_map.len() >= SEMANTIC_PACK_CACHE_MAX_ENTRIES_PER_MAP
                && !table_map.contains_key(code)
            {
                break;
            }
            table_map.insert(code.clone(), found.get(code).cloned());
        }
    }
}

static GLOBAL_PACK_EPOCH: AtomicU64 = AtomicU64::new(1);
static GLOBAL_PACK_LOOKUP_CACHE: OnceLock<SemanticPackLookupCache> = OnceLock::new();

/// 获取当前全局语义包缓存代际（从 1 开始，供生产 `handlers.rs` 启用进程内语义包缓存）
pub fn current_pack_epoch() -> u64 {
    GLOBAL_PACK_EPOCH.load(Ordering::SeqCst)
}

/// 获取全局进程内只读语义包查表缓存实例
pub fn global_pack_lookup_cache() -> &'static SemanticPackLookupCache {
    GLOBAL_PACK_LOOKUP_CACHE.get_or_init(SemanticPackLookupCache::new)
}

/// 原子递增语义包代际并清空全局语义包查表缓存（语义包重载或释放时调用）
pub fn invalidate_semantic_pack_cache() -> u64 {
    let next = GLOBAL_PACK_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    global_pack_lookup_cache().clear();
    next
}
