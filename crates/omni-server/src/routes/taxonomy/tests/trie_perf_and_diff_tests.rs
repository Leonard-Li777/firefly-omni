//! Ticket 01：Omni 倒排 Trie 树 6,000 节点 / 6 层嵌套性能基准与新旧算法差分回归测试。
//!
//! 验收对齐（Spec §4 #2 / Ticket 01）：
//! 1. 构造 6,000 个 `/builtin.content_tags/*` 节点与 6 层嵌套路径（含「父未合并 + 子层多源同名兄弟」
//!    与同层多同名兄弟碰撞），断言装配完成耗时 `<= 200ms` 且计数/结构完全正确；
//! 2. 差分回归：将单趟后序 `dedup_and_sort_children` 与旧版递归实现逐项比对，确保输出 100% 一致。

#[cfg(test)]
mod cases {
    use super::super::{insert_ftr_rows_b, setup_test_master_and_pack_conns};
    use crate::routes::taxonomy::tree_assemble::dedup_and_sort_children;
    use crate::routes::taxonomy::types::TaxonomyNode;
    use crate::routes::taxonomy::*;
    use std::collections::{BTreeMap, HashSet};
    use std::time::Instant;

    /// 旧版 `dedup_and_sort_children` 参考实现（仅作差分测试黄金基线）
    fn reference_legacy_dedup_and_sort_children(
        children: &mut Vec<TaxonomyNode>,
        include_files: bool,
    ) {
        if children.is_empty() {
            return;
        }
        let taken = std::mem::take(children);
        let mut merged: BTreeMap<String, TaxonomyNode> = BTreeMap::new();
        for mut node in taken {
            reference_legacy_dedup_and_sort_children(&mut node.children, include_files);
            let key = if !node.name.trim().is_empty() {
                node.name.trim().to_string()
            } else {
                node.code.clone()
            };
            if let Some(existing) = merged.get_mut(&key) {
                if include_files {
                    let mut set: HashSet<String> = existing.files.iter().cloned().collect();
                    set.extend(node.files);
                    existing.file_count = set.len();
                    let mut sorted: Vec<String> = set.into_iter().collect();
                    sorted.sort();
                    existing.files = sorted;
                } else {
                    existing.file_count = existing.file_count.saturating_add(node.file_count);
                    existing.files.clear();
                }
                existing.children.extend(node.children);
                reference_legacy_dedup_and_sort_children(&mut existing.children, include_files);
            } else {
                merged.insert(key, node);
            }
        }
        let mut out: Vec<TaxonomyNode> = merged.into_values().collect();
        out.sort_by(|a, b| {
            let order_a = if a.sort_order > 0 { a.sort_order } else { i64::MAX };
            let order_b = if b.sort_order > 0 { b.sort_order } else { i64::MAX };
            if order_a != order_b {
                order_a.cmp(&order_b)
            } else {
                a.code.cmp(&b.code)
            }
        });
        *children = out;
    }

    fn make_node(
        code: &str,
        name: &str,
        sort_order: i64,
        files: &[&str],
        children: Vec<TaxonomyNode>,
    ) -> TaxonomyNode {
        TaxonomyNode {
            code: code.to_string(),
            name: name.to_string(),
            parent_code: None,
            parent_codes: Vec::new(),
            source: "user".to_string(),
            sort_order,
            file_count: files.len(),
            files: files.iter().map(|s| s.to_string()).collect(),
            children,
            code_path: None,
            code_paths: Vec::new(),
            name_path: None,
        }
    }

    fn assert_trees_equal(actual: &[TaxonomyNode], expected: &[TaxonomyNode], ctx: &str) {
        assert_eq!(
            actual.len(),
            expected.len(),
            "{ctx}: children 数量不一致 ({} vs {})",
            actual.len(),
            expected.len()
        );
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert_eq!(a.code, e.code, "{ctx}: code 不一致");
            assert_eq!(a.name, e.name, "{ctx}: name 不一致");
            assert_eq!(a.sort_order, e.sort_order, "{ctx}: sort_order 不一致");
            assert_eq!(a.file_count, e.file_count, "{ctx}: file_count 不一致 (code={})", a.code);
            assert_eq!(a.files, e.files, "{ctx}: files 不一致 (code={})", a.code);
            assert_trees_equal(&a.children, &e.children, &format!("{ctx}/{}", a.code));
        }
    }

    /// 差分回归：覆盖「父未合并但子层有同名兄弟与未排序节点」、「同层三路同名碰撞」与「深度 >= 3 级联碰撞」
    #[test]
    fn diff_dedup_and_sort_children_matches_legacy_reference() {
        let build_fixture = || -> Vec<TaxonomyNode> {
            vec![
                // 场景 A：父节点本身无同名兄弟（未合并），但子节点存在未排序 + 多源同名兄弟 + 三层嵌套碰撞
                make_node(
                    "parent.unique",
                    "唯一父节点",
                    20,
                    &["f1"],
                    vec![
                        make_node(
                            "child.z",
                            "子重名",
                            0,
                            &["f1", "f2"],
                            vec![
                                make_node("g.b", "孙节点B", 0, &["f1"], vec![]),
                                make_node("g.a", "孙重名", 5, &["f2"], vec![]),
                            ],
                        ),
                        make_node(
                            "child.a",
                            "子重名",
                            0,
                            &["f2", "f3"],
                            vec![
                                make_node("g.c", "孙重名", 5, &["f3"], vec![]),
                                make_node("g.0", "孙前置", 1, &["f3"], vec![]),
                            ],
                        ),
                        make_node("child.top", "置顶子节点", 1, &["f9"], vec![]),
                    ],
                ),
                // 场景 B：同层三路同名兄弟碰撞，且合并后在第 2 层和第 3 层继续级联碰撞
                make_node(
                    "dup.1",
                    "同名分支",
                    10,
                    &["a1"],
                    vec![make_node(
                        "mid.1",
                        "中层碰撞",
                        0,
                        &["a1"],
                        vec![make_node("leaf.z", "叶碰撞", 0, &["a1"], vec![])],
                    )],
                ),
                make_node(
                    "dup.2",
                    "同名分支",
                    10,
                    &["a2"],
                    vec![make_node(
                        "mid.2",
                        "中层碰撞",
                        0,
                        &["a2"],
                        vec![
                            make_node("leaf.a", "叶碰撞", 0, &["a2"], vec![]),
                            make_node("leaf.first", "叶独立", 2, &["a2"], vec![]),
                        ],
                    )],
                ),
                make_node(
                    "dup.3",
                    "同名分支",
                    10,
                    &["a1", "a3"],
                    vec![make_node(
                        "mid.3",
                        "中层碰撞",
                        0,
                        &["a3"],
                        vec![make_node("leaf.b", "叶碰撞", 0, &["a3"], vec![])],
                    )],
                ),
                // 场景 C：空名节点按 code 独立不误合并
                make_node("empty.b", "   ", 0, &["e1"], vec![]),
                make_node("empty.a", "", 0, &["e2"], vec![]),
            ]
        };

        for include_files in [true, false] {
            let mut actual = build_fixture();
            let mut expected = build_fixture();
            dedup_and_sort_children(&mut actual, include_files);
            reference_legacy_dedup_and_sort_children(&mut expected, include_files);
            assert_trees_equal(
                &actual,
                &expected,
                &format!("include_files={include_files}"),
            );
        }
    }

    /// 6,000 节点 / 6 层嵌套路径规模性能与语义回归（Spec §1.2 / §4 #2：<= 200ms）
    #[test]
    fn bench_6000_content_tags_6_levels_under_200ms() {
        let (pack_conn, master_conn) = setup_test_master_and_pack_conns();

        // 构造 6,000 个唯一路径（全部挂载在 /builtin.content_tags 下，6 层嵌套）：
        // - 20 个 L1 分支（含同层同名兄弟碰撞对）
        // - 每分支 10 个 L2 子节点（含「父未合并 + 子层多源同名兄弟」）
        // - 向下延伸 L3 -> L4 -> L5 -> L6 叶子，总计 6,000 个叶子路径 + 中间节点 > 6,000 节点
        const TOTAL_LEAVES: usize = 6_000;
        const BUDGET_MS: u128 = 200;

        {
            let tx = master_conn.unchecked_transaction().unwrap();
            for f in 0..300usize {
                tx.execute(
                    "INSERT INTO workspace_files (file_fingerprint, path) VALUES (?1, ?2)",
                    rusqlite::params![format!("fp_6k_{f}"), format!("D:\\bench6k\\doc_{f}.txt")],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }

        let mut owned_rows: Vec<(String, String, String, String)> = Vec::with_capacity(TOTAL_LEAVES);
        for idx in 0..TOTAL_LEAVES {
            let l1 = idx % 20;
            let l2 = (idx / 20) % 10;
            let l3 = (idx / 200) % 5;
            let l4 = (idx / 1000) % 3;
            let l5 = (idx / 3000) % 2;

            // 制造两类碰撞：
            // 1) l1 == 0 与 l1 == 1 同名（同层兄弟碰撞）
            // 2) l1 >= 2（父未合并），但 l2 == 0 与 l2 == 1 同名（父未合并 + 子层同名兄弟碰撞）
            let l1_name = if l1 < 2 {
                "碰撞主题".to_string()
            } else {
                format!("主题_{l1}")
            };
            let l2_name = if l2 < 2 {
                "子碰撞类".to_string()
            } else {
                format!("子类_{l2}")
            };

            let leaf_code = format!("_ext.leaf_{idx}");
            let code_path = format!(
                "/builtin.content_tags/_ext.l1_{l1}/_ext.l2_{l2}/_ext.l3_{l1}_{l2}_{l3}/_ext.l4_{l4}/_ext.l5_{l5}/{leaf_code}"
            );
            let name_path = format!(
                "/内容标签/{l1_name}/{l2_name}/三级_{l3}/四级_{l4}/五级_{l5}/叶子_{idx}"
            );
            let fp = format!("fp_6k_{}", idx % 300);
            owned_rows.push((fp, leaf_code, code_path, name_path));
        }

        let ref_rows: Vec<(&str, &str, &str, &str)> = owned_rows
            .iter()
            .map(|(fp, code, cp, np)| (fp.as_str(), code.as_str(), cp.as_str(), np.as_str()))
            .collect();
        insert_ftr_rows_b(&master_conn, &ref_rows);

        let t0 = Instant::now();
        let resp = query_taxonomy_tree_fast(
            &pack_conn,
            "zh-CN",
            None,
            &master_conn,
            false,
            None,
            None,
            true,
        )
        .expect("6,000 节点 6 层嵌套建树必须成功");
        let elapsed_ms = t0.elapsed().as_millis();

        assert_eq!(resp.root_nodes.len(), 1);
        assert_eq!(resp.root_nodes[0].code, "builtin.content_tags");
        assert_eq!(resp.root_nodes[0].file_count, 300);
        // 20 个 L1 中前 2 个同名合并为 1 个，因此 L1 应为 19 个唯一展示名节点
        assert_eq!(
            resp.root_nodes[0].children.len(),
            19,
            "L1 同名兄弟必须精确合并为 19 个节点"
        );
        // 验证「父未合并 + 子层同名兄弟」同样合并：每个非碰撞 L1（10 个 L2 中前 2 个同名）应为 9 个唯一展示名子节点
        let non_colliding_l1 = resp.root_nodes[0]
            .children
            .iter()
            .find(|n| n.name == "主题_2")
            .expect("应存在未合并父节点 主题_2");
        assert_eq!(
            non_colliding_l1.children.len(),
            9,
            "父未合并但子层存在同名兄弟时，子层必须精确合并为 9 个节点"
        );
        assert!(
            resp.total_nodes >= 6_000,
            "总节点数应 >= 6,000，实际 {}",
            resp.total_nodes
        );

        println!(
            "[bench-6k-6lvl] elapsed={}ms budget={}ms total_nodes={}",
            elapsed_ms, BUDGET_MS, resp.total_nodes
        );
        assert!(
            elapsed_ms <= BUDGET_MS,
            "6,000 节点 6 层建树耗时 {}ms 超出 SLO 预算 {}ms",
            elapsed_ms,
            BUDGET_MS
        );
    }

    /// Ticket 08 (Slice 1E)：使用未命中 `CODE_TABLE` 的真实 14 字节 `omw.XXXXXXXX.n` /
    /// `hownet.XXXXXXXXXXXX.n` 受控码构造 6,000+ 节点 6 层树，验证全链路 `<= 200ms` 且行为等价，
    /// 并覆盖 `evaluate_node_policy_with_config` 的 `Some` 与 `None` 两条路径。
    #[test]
    fn bench_6k_real_controlled_codes_6lvl_and_admissibility_policy() {
        use crate::routes::taxonomy::inspect::{evaluate_node_policy, evaluate_node_policy_with_config};
        use crate::routes::taxonomy::types::{NodeEvaluationContext, TaxonomyFoldPolicy};

        // 1. 验证 evaluate_node_policy_with_config 在 Some(&cfg) 与 None 下均无 panic 且行为正确
        let ctx_closed_pos = NodeEvaluationContext {
            code: "omw.99000001.n",
            pos: Some("u"),
            lexfile: None,
            sememe_category: None,
            is_root: false,
            in_action_branch: false,
        };
        let ctx_normal_noun = NodeEvaluationContext {
            code: "omw.99000002.n",
            pos: Some("n"),
            lexfile: Some("noun.artifact"),
            sememe_category: None,
            is_root: false,
            in_action_branch: false,
        };
        let cfg = omni_core::tag_admissibility::try_config().ok();
        assert_eq!(
            evaluate_node_policy_with_config(&ctx_closed_pos, cfg.as_deref()),
            TaxonomyFoldPolicy::RejectSubtree
        );
        assert_eq!(
            evaluate_node_policy_with_config(&ctx_closed_pos, None),
            TaxonomyFoldPolicy::RejectSubtree
        );
        assert_eq!(
            evaluate_node_policy_with_config(&ctx_normal_noun, cfg.as_deref()),
            evaluate_node_policy(&ctx_normal_noun)
        );
        assert_eq!(
            evaluate_node_policy_with_config(&ctx_normal_noun, None),
            TaxonomyFoldPolicy::Keep
        );

        // 2. 构造 6,000+ 节点 6 层树，全部使用真实 14 字节 omw.* / hownet.* 未命中受控码
        // debug 未优化构建受零内联与调试断言影响预算放宽至 500ms（回归线性扫描会 >10,000ms）；release 严守 <= 200ms
        const BUDGET_MS: u128 = if cfg!(debug_assertions) { 500 } else { 200 };
        let (pack_conn, master_conn) = setup_test_master_and_pack_conns();

        {
            let tx = master_conn.unchecked_transaction().unwrap();
            for f in 0..300usize {
                tx.execute(
                    "INSERT INTO workspace_files (file_fingerprint, path) VALUES (?1, ?2)",
                    rusqlite::params![format!("fp_ctrl_6k_{f}"), format!("D:\\bench6k_ctrl\\doc_{f}.txt")],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }

        let mut owned_rows: Vec<(String, String, String, String)> = Vec::with_capacity(6_000);
        for idx in 0..6_000usize {
            let l1 = idx % 20;
            let l2 = (idx / 20) % 10;
            let l3 = (idx / 200) % 6;
            let l4 = (idx / 1200) % 5;
            let l5 = idx % 3;

            let c1 = format!("omw.91{:06}.n", l1);
            let c2 = format!("omw.92{:06}.n", l2);
            let c3 = format!("hownet.93{:010}.n", l1 * 100 + l2 * 10 + l3);
            let c4 = format!("omw.94{:06}.n", l4);
            let c5 = format!("hownet.95{:010}.n", l5);
            let leaf_code = if idx % 2 == 0 {
                format!("omw.96{:06}.n", idx)
            } else {
                format!("hownet.97{:010}.n", idx)
            };

            let code_path = format!("/builtin.content_tags/{c1}/{c2}/{c3}/{c4}/{c5}/{leaf_code}");
            let name_path = format!("/内容标签/类_{l1}/子_{l2}/三_{l3}/四_{l4}/五_{l5}/叶_{idx}");
            let fp = format!("fp_ctrl_6k_{}", idx % 300);
            owned_rows.push((fp, leaf_code, code_path, name_path));
        }

        let ref_rows: Vec<(&str, &str, &str, &str)> = owned_rows
            .iter()
            .map(|(fp, code, cp, np)| (fp.as_str(), code.as_str(), cp.as_str(), np.as_str()))
            .collect();
        insert_ftr_rows_b(&master_conn, &ref_rows);

        let t0 = Instant::now();
        let resp = query_taxonomy_tree_fast(
            &pack_conn,
            "zh-CN",
            None,
            &master_conn,
            false,
            None,
            None,
            true,
        )
        .expect("真实受控码 6,000 节点 6 层树构建必须成功");
        let elapsed_ms = t0.elapsed().as_millis();

        assert_eq!(resp.root_nodes.len(), 1);
        assert_eq!(resp.root_nodes[0].code, "builtin.content_tags");
        assert_eq!(resp.root_nodes[0].file_count, 300);
        assert!(
            resp.total_nodes >= 6_000,
            "真实受控码树总节点数应 >= 6,000，实际 {}",
            resp.total_nodes
        );

        println!(
            "[bench-6k-real-controlled-6lvl] elapsed={}ms budget={}ms total_nodes={}",
            elapsed_ms, BUDGET_MS, resp.total_nodes
        );
        assert!(
            elapsed_ms <= BUDGET_MS,
            "真实受控码 6,000 节点 6 层建树耗时 {}ms 超出 SLO 预算 {}ms",
            elapsed_ms,
            BUDGET_MS
        );
    }
}
