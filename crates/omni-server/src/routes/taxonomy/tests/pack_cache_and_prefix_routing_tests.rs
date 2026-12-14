#[cfg(test)]
mod cases {
    use rusqlite::Connection;
    use std::collections::HashMap;

    use crate::routes::taxonomy::inspect::load_pack_semantic_meta_for_codes_cached;
    use crate::routes::taxonomy::pool::{
        is_private_free_tag, PackCacheIdentity, SemanticPackLookupCache, PACK_SQL_IN_CHUNK_SIZE,
    };
    use crate::routes::taxonomy::tree_fast::query_taxonomy_tree_fast_with_cache;
    use crate::routes::taxonomy::types::TaxonomyNode;
    use super::super::setup_model_b_master_conn;

fn setup_pack_conn() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE tag_aliases_zh_CN (
            tag_code TEXT NOT NULL,
            lemma TEXT NOT NULL,
            is_canonical INTEGER NOT NULL DEFAULT 1,
            count INTEGER NOT NULL DEFAULT 1
        );
        CREATE TABLE tag_aliases_en_US (
            tag_code TEXT NOT NULL,
            lemma TEXT NOT NULL,
            is_canonical INTEGER NOT NULL DEFAULT 1,
            count INTEGER NOT NULL DEFAULT 1
        );
        CREATE TABLE file_tags (
            code TEXT PRIMARY KEY,
            sort_order INTEGER NOT NULL DEFAULT 0,
            pos TEXT,
            lexfile TEXT,
            sememe_category INTEGER
        );",
    )
    .unwrap();
    conn
}

fn collect_nodes_by_code<'a>(nodes: &'a [TaxonomyNode], out: &mut HashMap<String, &'a TaxonomyNode>) {
    for node in nodes {
        out.insert(node.code.clone(), node);
        collect_nodes_by_code(&node.children, out);
    }
}

fn insert_file_and_path(
    master_conn: &Connection,
    file_id: i64,
    fp: &str,
    path_id: i64,
    leaf_code: &str,
    code_path: &str,
) {
    master_conn
        .execute(
            "INSERT OR IGNORE INTO files (id, file_fingerprint) VALUES (?1, ?2)",
            rusqlite::params![file_id, fp],
        )
        .unwrap();
    master_conn
        .execute(
            "INSERT OR IGNORE INTO workspace_files (file_fingerprint, path, workspace_id, status, is_analyzed, is_ignored)
             VALUES (?1, ?2, 1, 1, 1, 0)",
            rusqlite::params![fp, format!("C:\\docs\\{}.txt", fp)],
        )
        .unwrap();
    master_conn
        .execute(
            "INSERT INTO tag_paths (path_id, leaf_code, via_parent_code, code_path, depth)
             VALUES (?1, ?2, '', ?3, 2)",
            rusqlite::params![path_id, leaf_code, code_path],
        )
        .unwrap();
    master_conn
        .execute(
            "INSERT INTO file_tag_relations (file_fingerprint, tag_code, via_parent_code, path_id, created_at, updated_at)
             VALUES (?1, ?2, '', ?3, 0, 0)",
            rusqlite::params![fp, leaf_code, path_id],
        )
        .unwrap();
}

#[test]
fn test_prefix_routing_skips_semantic_pack_for_private_free_tags() {
    assert!(is_private_free_tag("_ext.foo"));
    assert!(is_private_free_tag("user.bar"));
    assert!(!is_private_free_tag("omw.00001740.n"));
    assert!(!is_private_free_tag("hownet.12345.n"));
    assert!(!is_private_free_tag("builtin.content_tags"));

    let pack_conn = setup_pack_conn();
    let master_conn = setup_model_b_master_conn();

    // 在语义包中故意为 _ext.* / user.* 植入诱饵行：若前缀分流生效，绝不会被读取
    pack_conn
        .execute_batch(
            "INSERT INTO tag_aliases_zh_CN (tag_code, lemma, is_canonical, count) VALUES
                ('_ext.custom_alpha', 'DECOY_PACK_EXT', 1, 99),
                ('user.custom_beta', 'DECOY_PACK_USER', 1, 99),
                ('omw.11111111.n', '受控中文名', 1, 10);
             INSERT INTO tag_aliases_en_US (tag_code, lemma, is_canonical, count) VALUES
                ('omw.22222222.n', 'Controlled English Fallback', 1, 10);
             INSERT INTO file_tags (code, sort_order, pos, lexfile, sememe_category) VALUES
                ('_ext.custom_alpha', 777, 'decoy', 'decoy.lex', 9),
                ('user.custom_beta', 888, 'decoy', 'decoy.lex', 9),
                ('omw.11111111.n', 15, 'n', 'noun.artifact', 2);",
        )
        .unwrap();

    master_conn
        .execute_batch(
            "INSERT INTO file_tags_private (code, name) VALUES
                ('_ext.custom_alpha', '自由扩展真名'),
                ('user.custom_beta', '用户自定义真名');",
        )
        .unwrap();

    insert_file_and_path(
        &master_conn,
        1,
        "fp_1",
        1,
        "_ext.custom_alpha",
        "/builtin.content_tags/_ext.custom_alpha",
    );
    insert_file_and_path(
        &master_conn,
        2,
        "fp_2",
        2,
        "user.custom_beta",
        "/builtin.content_tags/user.custom_beta",
    );
    insert_file_and_path(
        &master_conn,
        3,
        "fp_3",
        3,
        "omw.11111111.n",
        "/builtin.content_tags/omw.11111111.n",
    );
    insert_file_and_path(
        &master_conn,
        4,
        "fp_4",
        4,
        "omw.22222222.n",
        "/builtin.content_tags/omw.22222222.n",
    );

    let cache = SemanticPackLookupCache::new();
    let id = PackCacheIdentity::from_conn(&pack_conn, 101).unwrap();

    // 1. 直接核验 load_pack_semantic_meta_for_codes_cached 跳过自由标签
    let meta = load_pack_semantic_meta_for_codes_cached(
        &pack_conn,
        &[
            "_ext.custom_alpha".to_string(),
            "user.custom_beta".to_string(),
            "omw.11111111.n".to_string(),
        ],
        Some((&cache, &id)),
    );
    assert!(!meta.contains_key("_ext.custom_alpha"));
    assert!(!meta.contains_key("user.custom_beta"));
    let ctrl_meta = meta.get("omw.11111111.n").expect("controlled meta present");
    assert_eq!(ctrl_meta.sort_order, 15);
    assert_eq!(ctrl_meta.pos.as_deref(), Some("n"));

    // 2. 全链路核验 tree_fast 自由标签走主库、受控码走语义包 zh->en 级联
    let resp = query_taxonomy_tree_fast_with_cache(
        &pack_conn,
        "zh-CN",
        None,
        &master_conn,
        false,
        Some(1),
        None,
        true,
        Some((&cache, id)),
    )
    .unwrap();

    let mut by_code = HashMap::new();
    collect_nodes_by_code(&resp.root_nodes, &mut by_code);

    let ext_node = by_code.get("_ext.custom_alpha").expect("_ext node");
    assert_eq!(ext_node.name, "自由扩展真名");
    assert_ne!(ext_node.sort_order, 777);

    let user_node = by_code.get("user.custom_beta").expect("user node");
    assert_eq!(user_node.name, "用户自定义真名");
    assert_ne!(user_node.sort_order, 888);

    let zh_node = by_code.get("omw.11111111.n").expect("zh controlled node");
    assert_eq!(zh_node.name, "受控中文名");
    assert_eq!(zh_node.sort_order, 15);

    let en_node = by_code.get("omw.22222222.n").expect("en fallback node");
    assert_eq!(en_node.name, "Controlled English Fallback");

    // 显式校验 inspect 语义元数据直查同样跳过自由标签并命中受控码的 pos/lexfile
    let meta = load_pack_semantic_meta_for_codes_cached(
        &pack_conn,
        &[
            "_ext.custom_alpha".to_string(),
            "user.custom_beta".to_string(),
            "omw.11111111.n".to_string(),
        ],
        Some((&cache, &PackCacheIdentity::from_conn(&pack_conn, 1).unwrap())),
    );
    assert!(!meta.contains_key("_ext.custom_alpha"));
    assert!(!meta.contains_key("user.custom_beta"));
    assert_eq!(meta["omw.11111111.n"].pos.as_deref(), Some("n"));
    assert_eq!(meta["omw.11111111.n"].lexfile.as_deref(), Some("noun.artifact"));
}

#[test]
fn test_pack_cache_cold_warm_negative_and_chunk800_differential_consistency() {
    let pack_conn = setup_pack_conn();
    let master_conn = setup_model_b_master_conn();

    // 构造超过 PACK_SQL_IN_CHUNK_SIZE (800) 的受控码以覆盖多分片边界 + 20 个缺失受控码覆盖负缓存
    let total_present = PACK_SQL_IN_CHUNK_SIZE + 35;
    let total_missing = 20;
    {
        let mut alias_stmt = pack_conn
            .prepare("INSERT INTO tag_aliases_zh_CN (tag_code, lemma, is_canonical, count) VALUES (?1, ?2, 1, 5)")
            .unwrap();
        let mut meta_stmt = pack_conn
            .prepare("INSERT INTO file_tags (code, sort_order, pos, lexfile, sememe_category) VALUES (?1, ?2, 'n', 'noun.object', 3)")
            .unwrap();

        for i in 1..=total_present {
            let code = format!("omw.{:08}.n", i);
            let name = format!("概念_{:04}", i);
            alias_stmt.execute(rusqlite::params![&code, &name]).unwrap();
            meta_stmt.execute(rusqlite::params![&code, (i as i64) + 10]).unwrap();
            insert_file_and_path(
                &master_conn,
                i as i64,
                &format!("fp_{}", i),
                i as i64,
                &code,
                &format!("/builtin.content_tags/{}", code),
            );
        }
    }

    for j in 1..=total_missing {
        let code = format!("omw.9999{:04}.n", j);
        let idx = (total_present + j) as i64;
        master_conn
            .execute(
                "INSERT INTO file_tags_private (code, name) VALUES (?1, ?2)",
                rusqlite::params![&code, format!("缺失回退名_{}", j)],
            )
            .unwrap();
        insert_file_and_path(
            &master_conn,
            idx,
            &format!("fp_m_{}", j),
            idx,
            &code,
            &format!("/builtin.content_tags/{}", code),
        );
    }

    // 1. 无缓存基线
    let baseline = query_taxonomy_tree_fast_with_cache(
        &pack_conn,
        "zh-CN",
        None,
        &master_conn,
        false,
        Some(1),
        None,
        true,
        None,
    )
    .unwrap();

    // 2. 冷缓存首次查询：应与基线逐项一致
    let cache = SemanticPackLookupCache::new();
    let id = PackCacheIdentity::from_conn(&pack_conn, 201).unwrap();
    let cold = query_taxonomy_tree_fast_with_cache(
        &pack_conn,
        "zh-CN",
        None,
        &master_conn,
        false,
        Some(1),
        None,
        true,
        Some((&cache, id.clone())),
    )
    .unwrap();

    assert_eq!(cold.total_nodes, baseline.total_nodes);
    assert!(
        cold.total_nodes >= total_present + total_missing,
        "expected >= {} nodes, got {}",
        total_present + total_missing,
        cold.total_nodes
    );
    assert_eq!(
        serde_json::to_value(&cold).unwrap(),
        serde_json::to_value(&baseline).unwrap()
    );

    // 3. 清空语义包表模拟零访问 SQLite，热缓存应完整命中（含负缓存回退主库）
    pack_conn
        .execute_batch("DELETE FROM tag_aliases_zh_CN; DELETE FROM file_tags;")
        .unwrap();
    let warm = query_taxonomy_tree_fast_with_cache(
        &pack_conn,
        "zh-CN",
        None,
        &master_conn,
        false,
        Some(1),
        None,
        true,
        Some((&cache, id)),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&warm).unwrap(),
        serde_json::to_value(&baseline).unwrap()
    );
}

#[test]
fn test_pack_cache_invalidates_on_epoch_change() {
    let pack_conn = setup_pack_conn();
    let master_conn = setup_model_b_master_conn();

    pack_conn
        .execute_batch(
            "INSERT INTO tag_aliases_zh_CN (tag_code, lemma, is_canonical, count) VALUES
                ('omw.33333333.n', '旧版展示名', 1, 10);
             INSERT INTO file_tags (code, sort_order, pos, lexfile, sememe_category) VALUES
                ('omw.33333333.n', 12, 'n', 'noun.old', 1);",
        )
        .unwrap();
    insert_file_and_path(
        &master_conn,
        1,
        "fp_epoch",
        1,
        "omw.33333333.n",
        "/builtin.content_tags/omw.33333333.n",
    );

    let cache = SemanticPackLookupCache::new();
    let id_v1 = PackCacheIdentity::from_conn(&pack_conn, 10).unwrap();

    let r1 = query_taxonomy_tree_fast_with_cache(
        &pack_conn,
        "zh-CN",
        None,
        &master_conn,
        false,
        Some(1),
        None,
        true,
        Some((&cache, id_v1.clone())),
    )
    .unwrap();
    let mut m1 = HashMap::new();
    collect_nodes_by_code(&r1.root_nodes, &mut m1);
    assert_eq!(m1["omw.33333333.n"].name, "旧版展示名");
    assert_eq!(m1["omw.33333333.n"].sort_order, 12);

    // 底层语义包更新，旧 epoch 仍命中缓存，新 epoch 自动失效并读到新值
    pack_conn
        .execute_batch(
            "UPDATE tag_aliases_zh_CN SET lemma = '新版展示名' WHERE tag_code = 'omw.33333333.n';
             UPDATE file_tags SET sort_order = 34, lexfile = 'noun.new' WHERE code = 'omw.33333333.n';",
        )
        .unwrap();

    let r_stale = query_taxonomy_tree_fast_with_cache(
        &pack_conn,
        "zh-CN",
        None,
        &master_conn,
        false,
        Some(1),
        None,
        true,
        Some((&cache, id_v1)),
    )
    .unwrap();
    let mut m_stale = HashMap::new();
    collect_nodes_by_code(&r_stale.root_nodes, &mut m_stale);
    assert_eq!(m_stale["omw.33333333.n"].name, "旧版展示名");

    let id_v2 = PackCacheIdentity::from_conn(&pack_conn, 11).unwrap();
    let r2 = query_taxonomy_tree_fast_with_cache(
        &pack_conn,
        "zh-CN",
        None,
        &master_conn,
        false,
        Some(1),
        None,
        true,
        Some((&cache, id_v2)),
    )
    .unwrap();
    let mut m2 = HashMap::new();
    collect_nodes_by_code(&r2.root_nodes, &mut m2);
    assert_eq!(m2["omw.33333333.n"].name, "新版展示名");
    assert_eq!(m2["omw.33333333.n"].sort_order, 34);
    let meta_v2 = load_pack_semantic_meta_for_codes_cached(
        &pack_conn,
        &["omw.33333333.n".to_string()],
        Some((&cache, &PackCacheIdentity::from_conn(&pack_conn, 11).unwrap())),
    );
    assert_eq!(meta_v2["omw.33333333.n"].lexfile.as_deref(), Some("noun.new"));
}
}
