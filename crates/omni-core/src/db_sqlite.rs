use rusqlite::Connection;

/// 只读连接统一 PRAGMA 套装（工单09 · 跨 crate 单一收口）。
///
/// 这是连接级 PRAGMA 的**唯一权威实现**，被 omni-server（taxonomy/connection.rs）
/// 与 omni-hownet（db.rs）共用，落实 AGENTS 红线4「PRAGMA 套装禁止在各模块重复实现」。
///
/// 历史：原 omni-server/taxonomy/connection.rs 另有一套 PRAGMA（缺 synchronous/mmap_size、
/// cache_size=-65536），与本处 cache_size 冲突。现统一取值如下，各处一律委托本函数。
pub fn apply_readonly_pragmas(conn: &Connection) -> anyhow::Result<()> {
    // 强制只读，根治误写
    conn.pragma_update(None, "query_only", "ON")?;
    // 只读场景关同步，降低 IO 等待
    conn.pragma_update(None, "synchronous", "OFF")?;
    // mmap 256MB，加速大库只读映射
    conn.pragma_update(None, "mmap_size", 268435456)?;
    // cache_size 负值 = 按 KB 计的软上限；统一 -65536（64MB），
    // 收敛原两套实现 -32000 / -65536 的冲突
    conn.pragma_update(None, "cache_size", -65536)?;
    // 临时表强制存内存，避免只读库落盘临时文件
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(())
}

/// 内存反序列化只读库统一 PRAGMA 套装（`sqlite3_deserialize(READONLY)` 专用 · 跨 crate 唯一收口）。
///
/// 与磁盘只读库（`apply_readonly_pragmas`）不同，反序列化内存库字节已完整驻留 `Arc<Vec<u8>>`，
/// 无需 256MB `mmap_size` 或 64MB `cache_size` 重复页缓存；将 `cache_size` 收紧至 `-512`（512KB），
/// 严格保留 `PRAGMA query_only = ON` 连接级只读护栏与 `temp_store = MEMORY`。
pub fn apply_deserialized_memdb_pragmas(conn: &Connection) -> anyhow::Result<()> {
    conn.pragma_update(None, "query_only", "ON")?;
    conn.pragma_update(None, "synchronous", "OFF")?;
    conn.pragma_update(None, "cache_size", -512)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_apply_deserialized_memdb_pragmas_enforces_query_only_and_small_cache() {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, val TEXT); INSERT INTO t VALUES (1, 'ok');")
            .expect("seed table");
        apply_deserialized_memdb_pragmas(&conn).expect("apply memdb pragmas");

        let query_only: i64 = conn
            .pragma_query_value(None, "query_only", |row| row.get(0))
            .expect("read query_only");
        assert_eq!(query_only, 1, "query_only 必须保持 ON");

        let cache_size: i64 = conn
            .pragma_query_value(None, "cache_size", |row| row.get(0))
            .expect("read cache_size");
        assert_eq!(cache_size, -512, "memdb cache_size 必须收紧为 -512 (512KB)");

        let write_err = conn.execute("INSERT INTO t VALUES (2, 'forbidden')", []);
        assert!(write_err.is_err(), "query_only=ON 下写操作必须被 SQLite 拒绝");
    }
}
