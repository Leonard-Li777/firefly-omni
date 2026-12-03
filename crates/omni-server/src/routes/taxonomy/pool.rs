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
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::connection::open_omni_readonly_connection;
use super::types::TaxonomyTreeResponse;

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
        if ffi_err.extended_code == rusqlite::ffi::SQLITE_READONLY_DBMOVED {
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
