//! Ticket 02 专项单测：
//! - 双轨过滤口径（`show_missing` / `is_analyzed` / `is_ignored`）
//! - Windows 路径大小写不敏感精确匹配（`COLLATE NOCASE`）
//! - `include_files = false` 零指纹分配与 `has_wf` / `!has_wf` 空指纹过滤等价性
//! - WAL `PRAGMA wal_checkpoint(TRUNCATE)` 零残留 read-mark（`busy == 0`）
//! - Windows 安全只读连接池 TTL 回收、防 ABA `conn_epoch` 递增、64 条有界 LRU 与 `POST /api/v1/taxonomy/release-db` 主动释放

use rusqlite::Connection;
use std::time::Duration;

use super::{insert_ftr_rows_b, setup_model_b_master_conn, setup_test_master_and_pack_conns};
use crate::routes::taxonomy::*;

/// 初始化带 WAL 模式的磁盘模型 B 测试主库
fn create_wal_master_db(db_path: &std::path::Path) -> Connection {
    let conn = Connection::open(db_path).expect("打开临时 WAL 主库失败");
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE workspace_files (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             file_fingerprint TEXT NOT NULL UNIQUE,
             path TEXT NOT NULL,
             workspace_id INTEGER NOT NULL DEFAULT 1,
             status INTEGER NOT NULL DEFAULT 1,
             is_analyzed INTEGER NOT NULL DEFAULT 1,
             is_ignored INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE files (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             file_fingerprint TEXT NOT NULL UNIQUE
         );
         CREATE TABLE tag_paths (
             path_id INTEGER PRIMARY KEY AUTOINCREMENT,
             leaf_code TEXT NOT NULL,
             via_parent_code TEXT NOT NULL DEFAULT '',
             code_path TEXT NOT NULL UNIQUE,
             depth INTEGER NOT NULL DEFAULT 1
         );
         CREATE TABLE file_tag_relations (
             file_fingerprint TEXT NOT NULL,
             tag_code TEXT NOT NULL,
             via_parent_code TEXT NOT NULL DEFAULT '',
             path_id INTEGER NOT NULL,
             tag_group TEXT NOT NULL DEFAULT '',
             confidence REAL NOT NULL DEFAULT 1.0,
             source TEXT NOT NULL DEFAULT 'ai',
             sync_status INTEGER NOT NULL DEFAULT 0,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL,
             meta TEXT NOT NULL DEFAULT '{}',
             PRIMARY KEY (file_fingerprint, tag_code, via_parent_code)
         ) WITHOUT ROWID;
         CREATE TABLE file_tags_private (
             code TEXT PRIMARY KEY,
             name TEXT NOT NULL
         );",
    )
    .expect("初始化 WAL 模型 B 表失败");
    conn
}

/// 1. 验证 show_missing=true/false 与 is_analyzed=0 / is_ignored=1 过滤口径（Spec §2.1）
#[test]
fn test_show_missing_and_analyzed_ignored_filtering() {
    let (pack_conn, master_conn) = setup_test_master_and_pack_conns();
    master_conn
        .execute_batch(
            "INSERT INTO workspace_files (file_fingerprint, path, workspace_id, status, is_analyzed, is_ignored) VALUES
                ('fp_ok',         'D:\\ws\\ok.jpg',         1, 1, 1, 0),
                ('fp_missing',    'D:\\ws\\missing.jpg',    1, 0, 1, 0),
                ('fp_unanalyzed', 'D:\\ws\\unanalyzed.jpg', 1, 1, 0, 0),
                ('fp_ignored',    'D:\\ws\\ignored.jpg',    1, 1, 1, 1);",
        )
        .unwrap();
    insert_ftr_rows_b(
        &master_conn,
        &[
            ("fp_ok", "builtin.image", "/builtin.file_type/builtin.image", "/文件类型/图片"),
            ("fp_missing", "builtin.image", "/builtin.file_type/builtin.image", "/文件类型/图片"),
            ("fp_unanalyzed", "builtin.image", "/builtin.file_type/builtin.image", "/文件类型/图片"),
            ("fp_ignored", "builtin.image", "/builtin.file_type/builtin.image", "/文件类型/图片"),
        ],
    );

    // show_missing = true：包含缺失文件，但恒定剔除 is_analyzed=0 与 is_ignored=1
    let resp_with_missing =
        query_taxonomy_tree_fast(&pack_conn, "zh-CN", None, &master_conn, true, Some(1), None, true)
            .unwrap();
    let ft_with = resp_with_missing
        .root_nodes
        .iter()
        .find(|n| n.code == "builtin.file_type")
        .expect("应包含文件类型根节点");
    assert_eq!(ft_with.file_count, 2);
    assert!(ft_with.files.contains(&"fp_ok".to_string()));
    assert!(ft_with.files.contains(&"fp_missing".to_string()));
    assert!(!ft_with.files.contains(&"fp_unanalyzed".to_string()));
    assert!(!ft_with.files.contains(&"fp_ignored".to_string()));

    // show_missing = false：追加 wf.status = 1，仅剩 fp_ok
    let resp_no_missing = query_taxonomy_tree_fast(
        &pack_conn,
        "zh-CN",
        None,
        &master_conn,
        true,
        Some(1),
        None,
        false,
    )
    .unwrap();
    let ft_without = resp_no_missing
        .root_nodes
        .iter()
        .find(|n| n.code == "builtin.file_type")
        .expect("应包含文件类型根节点");
    assert_eq!(ft_without.file_count, 1);
    assert_eq!(ft_without.files, vec!["fp_ok".to_string()]);
}

/// 2. 验证目录精确匹配 `wf.path = ? COLLATE NOCASE` 在大小写差异下不漏行
#[test]
fn test_directory_prefix_exact_match_collate_nocase() {
    let (pack_conn, master_conn) = setup_test_master_and_pack_conns();
    master_conn
        .execute_batch(
            "INSERT INTO workspace_files (file_fingerprint, path, workspace_id, status, is_analyzed, is_ignored) VALUES
                ('fp_exact', 'D:\\WorkSpace\\Alpha',             1, 1, 1, 0),
                ('fp_child', 'D:\\WorkSpace\\Alpha\\report.pdf', 1, 1, 1, 0),
                ('fp_other', 'D:\\WorkSpace\\Beta\\other.pdf',   1, 1, 1, 0);",
        )
        .unwrap();
    insert_ftr_rows_b(
        &master_conn,
        &[
            ("fp_exact", "builtin.document", "/builtin.file_type/builtin.document", "/文件类型/文档"),
            ("fp_child", "builtin.document", "/builtin.file_type/builtin.document", "/文件类型/文档"),
            ("fp_other", "builtin.document", "/builtin.file_type/builtin.document", "/文件类型/文档"),
        ],
    );

    // 刻意传入全小写路径前缀，校验精确匹配与前缀匹配均不漏行
    let resp = query_taxonomy_tree_fast(
        &pack_conn,
        "zh-CN",
        None,
        &master_conn,
        true,
        Some(1),
        Some("d:\\workspace\\alpha"),
        true,
    )
    .unwrap();
    let ft = resp
        .root_nodes
        .iter()
        .find(|n| n.code == "builtin.file_type")
        .expect("应命中文件类型根节点");
    assert_eq!(ft.file_count, 2);
    assert!(ft.files.contains(&"fp_exact".to_string()));
    assert!(ft.files.contains(&"fp_child".to_string()));
    assert!(!ft.files.contains(&"fp_other".to_string()));
}

/// 3. 验证 include_files=false 在 has_wf 与 !has_wf 双分支下均跳过 files 且过滤空指纹
#[test]
fn test_include_files_false_skips_files_and_filters_empty_fp() {
    // 3a. has_wf = true 分支
    let (pack_conn, master_conn) = setup_test_master_and_pack_conns();
    master_conn
        .execute_batch(
            "INSERT INTO workspace_files (file_fingerprint, path, workspace_id, status, is_analyzed, is_ignored) VALUES
                ('fp_valid', 'D:\\ws\\a.jpg', 1, 1, 1, 0),
                ('',         'D:\\ws\\empty.jpg', 1, 1, 1, 0);",
        )
        .unwrap();
    insert_ftr_rows_b(
        &master_conn,
        &[
            ("fp_valid", "builtin.image", "/builtin.file_type/builtin.image", "/文件类型/图片"),
            ("", "builtin.image", "/builtin.file_type/builtin.image", "/文件类型/图片"),
        ],
    );

    let resp_wf = query_taxonomy_tree_fast(
        &pack_conn,
        "zh-CN",
        None,
        &master_conn,
        false,
        Some(1),
        None,
        true,
    )
    .unwrap();
    let ft_wf = resp_wf
        .root_nodes
        .iter()
        .find(|n| n.code == "builtin.file_type")
        .expect("has_wf 分支应返回根节点");
    assert_eq!(ft_wf.file_count, 1, "空指纹必须被 WHERE ftr.file_fingerprint != '' 过滤");
    assert!(ft_wf.files.is_empty(), "include_files=false 时 files 必须为空");

    // 3b. !has_wf 分支（移除 workspace_files，退化至 JOIN files）
    let master_no_wf = setup_model_b_master_conn();
    master_no_wf
        .execute_batch("DROP TABLE workspace_files;")
        .unwrap();
    insert_ftr_rows_b(
        &master_no_wf,
        &[
            ("fp_valid", "builtin.image", "/builtin.file_type/builtin.image", "/文件类型/图片"),
            ("", "builtin.image", "/builtin.file_type/builtin.image", "/文件类型/图片"),
        ],
    );

    let resp_no_wf = query_taxonomy_tree_fast(
        &pack_conn,
        "zh-CN",
        None,
        &master_no_wf,
        false,
        None,
        None,
        true,
    )
    .unwrap();
    let ft_no_wf = resp_no_wf
        .root_nodes
        .iter()
        .find(|n| n.code == "builtin.file_type")
        .expect("!has_wf 分支应返回根节点");
    assert_eq!(ft_no_wf.file_count, 1, "!has_wf 分支空指纹同样必须被过滤");
    assert!(ft_no_wf.files.is_empty());
}

/// 4. 验证池化只读查询完毕后无残留 Statement read-mark，WAL checkpoint(TRUNCATE) 返回 busy == 0
#[test]
fn test_wal_checkpoint_truncate_busy_zero_after_pooled_query() {
    let dir = tempfile::tempdir().expect("创建临时目录失败");
    let db_path = dir.path().join("wal_master.db");
    let writer = create_wal_master_db(&db_path);
    let (pack_conn, _) = setup_test_master_and_pack_conns();

    writer
        .execute_batch(
            "INSERT INTO workspace_files (file_fingerprint, path, workspace_id, status, is_analyzed, is_ignored) VALUES
                ('fp_wal_1', 'D:\\wal\\a.jpg', 1, 1, 1, 0);",
        )
        .unwrap();
    insert_ftr_rows_b(
        &writer,
        &[("fp_wal_1", "builtin.image", "/builtin.file_type/builtin.image", "/文件类型/图片")],
    );

    let pool = TaxonomyReadPool::new();
    let resp = pool
        .with_readonly_conn(&db_path, |master_conn, _epoch, _ver| {
            query_taxonomy_tree_fast(&pack_conn, "zh-CN", None, master_conn, false, Some(1), None, true)
        })
        .expect("池化只读查询应成功");
    assert_eq!(resp.root_nodes[0].file_count, 1);

    // 即使连接仍在池中缓存，只要无残留未释放 Statement，WAL checkpoint(TRUNCATE) 的 busy 必须为 0
    let (busy, _log, _checkpointed): (i64, i64, i64) = writer
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .expect("执行 wal_checkpoint(TRUNCATE) 失败");
    assert_eq!(busy, 0, "池化只读连接查询后严禁残留 WAL read-mark（busy 必须为 0）");

    // 释放连接后可立即清理
    assert_eq!(pool.release(Some(&db_path)), 1);
    assert_eq!(pool.active_count(), 0);
}

/// 5. 验证 TTL 回收 / release-db 重连后 conn_epoch 单调递增，杜绝 data_version=1 ABA 脏缓存碰撞
#[test]
fn test_pool_anti_aba_conn_epoch_and_ttl_and_release_db() {
    let dir = tempfile::tempdir().expect("创建临时目录失败");
    let db_path = dir.path().join("aba_master.db");
    let writer = create_wal_master_db(&db_path);
    let (pack_conn, _) = setup_test_master_and_pack_conns();

    writer
        .execute_batch(
            "INSERT INTO workspace_files (file_fingerprint, path, workspace_id, status, is_analyzed, is_ignored) VALUES
                ('fp_1', 'D:\\aba\\1.jpg', 1, 1, 1, 0);",
        )
        .unwrap();
    insert_ftr_rows_b(
        &writer,
        &[("fp_1", "builtin.image", "/builtin.file_type/builtin.image", "/文件类型/图片")],
    );

    let pool = TaxonomyReadPool::with_ttl(Duration::from_millis(60));
    let cache = TaxonomyTreeCache::new(64);
    let norm_path = normalize_db_path_key(&db_path);

    // 首次查询：epoch=1, data_version=1，写入缓存
    let (epoch1, ver1, count1) = pool
        .with_readonly_conn(&db_path, |master_conn, epoch, data_version| {
            let key = TaxonomyTreeCacheKey {
                norm_master_db_path: norm_path.clone(),
                conn_epoch: epoch,
                master_data_version: data_version,
                policy_revision: 1,
                locale: "zh-CN".to_string(),
                root_filter: None,
                workspace_id: Some(1),
                norm_dir_prefix: None,
                include_files: false,
                show_missing: true,
            };
            assert!(cache.get(&key).is_none());
            let resp = query_taxonomy_tree_fast(
                &pack_conn,
                "zh-CN",
                None,
                master_conn,
                false,
                Some(1),
                None,
                true,
            )?;
            let cnt = resp.root_nodes[0].file_count;
            cache.insert(key, resp);
            Ok((epoch, data_version, cnt))
        })
        .unwrap();
    assert_eq!(epoch1, 1);
    assert_eq!(count1, 1);

    // 等待超过 TTL 令连接自动 Drop，随后外部写入第二条文件
    std::thread::sleep(Duration::from_millis(90));
    writer
        .execute_batch(
            "INSERT INTO workspace_files (file_fingerprint, path, workspace_id, status, is_analyzed, is_ignored) VALUES
                ('fp_2', 'D:\\aba\\2.jpg', 1, 1, 1, 0);",
        )
        .unwrap();
    insert_ftr_rows_b(
        &writer,
        &[("fp_2", "builtin.image", "/builtin.file_type/builtin.image", "/文件类型/图片")],
    );

    // 再次查询：重连后 PRAGMA data_version 重置为 1，但 conn_epoch 递增为 2，绝不误命中旧缓存（防 ABA）
    let (epoch2, ver2, hit_stale, count2) = pool
        .with_readonly_conn(&db_path, |master_conn, epoch, data_version| {
            let key = TaxonomyTreeCacheKey {
                norm_master_db_path: norm_path.clone(),
                conn_epoch: epoch,
                master_data_version: data_version,
                policy_revision: 1,
                locale: "zh-CN".to_string(),
                root_filter: None,
                workspace_id: Some(1),
                norm_dir_prefix: None,
                include_files: false,
                show_missing: true,
            };
            let hit = cache.get(&key).is_some();
            let resp = query_taxonomy_tree_fast(
                &pack_conn,
                "zh-CN",
                None,
                master_conn,
                false,
                Some(1),
                None,
                true,
            )?;
            Ok((epoch, data_version, hit, resp.root_nodes[0].file_count))
        })
        .unwrap();
    assert_eq!(ver2, ver1, "重连后新连接 data_version 复位为同值（经典 ABA 触发条件）");
    assert_eq!(epoch2, epoch1 + 1, "TTL 回收重连后 conn_epoch 必须单调递增");
    assert!(!hit_stale, "不同 conn_epoch 严禁命中旧缓存");
    assert_eq!(count2, 2, "必须读到写入后的最新 2 条记录");

    // 主动 release + 关闭写连接后，Windows 上可直接删除主库文件无 EBUSY
    drop(writer);
    assert_eq!(pool.release(Some(&db_path)), 1);
    std::fs::remove_file(&db_path).expect("release 后 Windows 上必须可立即删除主库文件无 EBUSY");
}

/// 6. 验证服务端分类树缓存严格遵守 64 条有界 LRU 上限
#[test]
fn test_taxonomy_tree_cache_bounded_lru_64() {
    let cache = TaxonomyTreeCache::default();
    let make_key = |i: i64| TaxonomyTreeCacheKey {
        norm_master_db_path: "d:\\test\\master.db".to_string(),
        conn_epoch: 1,
        master_data_version: 1,
        policy_revision: 1,
        locale: "zh-CN".to_string(),
        root_filter: None,
        workspace_id: Some(i),
        norm_dir_prefix: None,
        include_files: false,
        show_missing: true,
    };
    let dummy_resp = TaxonomyTreeResponse {
        locale: "zh-CN".to_string(),
        root_nodes: Vec::new(),
        total_nodes: 0,
    };

    for i in 0..70 {
        cache.insert(make_key(i), dummy_resp.clone());
    }
    assert_eq!(cache.len(), TAXONOMY_TREE_CACHE_CAPACITY);
    assert!(cache.get(&make_key(0)).is_none(), "最旧条目应已被 LRU 淘汰");
    assert!(cache.get(&make_key(69)).is_some(), "最新条目应保留在缓存中");
}

/// 7. 验证 POST /api/v1/taxonomy/release-db HTTP 路由可主动释放指定与全部只读连接
#[tokio::test]
async fn test_release_db_http_endpoint_releases_cached_conn() {
    if !omni_pro::is_pro_enabled() {
        return;
    }
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    let dir = tempfile::tempdir().expect("创建临时目录失败");
    let db_path = dir.path().join("release_http.db");
    let writer = create_wal_master_db(&db_path);
    drop(writer);

    let state = crate::AppState {
        config: Arc::new(Mutex::new(omni_core::OmniConfig::default())),
        geo: Arc::new(omni_pro::geo::GeoService::unavailable()),
        hownet: Arc::new(omni_pro::hownet::OmniHowNetService::unavailable()),
        search: Arc::new(omni_pro::search::OmniSearchService::default()),
        omw: crate::OmwDb::unavailable(),
        vector: Arc::new(crate::VectorEngine::in_memory()),
        master_db_path: Arc::new(Mutex::new(Some(db_path.clone()))),
        target_vectors_dir: None,
        dimension_policies: Arc::new(std::sync::RwLock::new(
            omni_core::get_default_dimension_policies(),
        )),
        policy_revision: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        taxonomy_read_pool: Arc::new(TaxonomyReadPool::new()),
        taxonomy_tree_cache: Arc::new(TaxonomyTreeCache::default()),
        sherpa: Arc::new(crate::SherpaManager::new()),
        asr_gate: Arc::new(crate::routes::asr_cues::AsrPriorityGate::new()),
        moss: Arc::new(crate::MossTtsManager::new_deferred()),
        m5: Arc::new(crate::M5TtsManager::new_deferred()),
        anchor_cache: Arc::new(omni_core::anchor_cache::AnchorCache::default()),
        cpu_slot: Arc::new(crate::cpu_engine::CpuSlot::new(None, None)),
        instance_id: crate::service_discovery::generate_uuid_v4(),
        revision: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        actual_port: crate::OMNI_DEFAULT_PORT_START,
        user_data_dir: None,
        status_broadcast: tokio::sync::broadcast::channel(32).0,
        shutdown_tx: tokio::sync::watch::channel(false).0,
    };

    // 预热一条只读连接到连接池
    state
        .taxonomy_read_pool
        .with_readonly_conn(&db_path, |_conn, epoch, _ver| {
            assert_eq!(epoch, 1);
            Ok(())
        })
        .expect("预热池化连接失败");
    assert_eq!(state.taxonomy_read_pool.active_count(), 1);

    let app = crate::create_app_router(state.clone());
    let req_body = serde_json::json!({
        "dbPath": db_path.to_string_lossy().to_string()
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/taxonomy/release-db")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&req_body).unwrap()))
                .unwrap(),
        )
        .await
        .expect("请求 /api/v1/taxonomy/release-db 失败");
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let parsed: ReleaseDbResponse = serde_json::from_slice(&bytes).unwrap();
    assert!(parsed.success);
    assert_eq!(parsed.released, 1);
    assert_eq!(state.taxonomy_read_pool.active_count(), 0);

    // 释放后应可立即删除磁盘主库文件
    std::fs::remove_file(&db_path).expect("HTTP release-db 后应可立即删除主库文件");
}
