//! Ticket 03 / Spec §3.1.1: Omni Server 视频时间轴覆盖率聚合与命名池消费隔离集成测试
//!
//! 覆盖 AC-1、AC-10（Rust 侧）、AC-13（Rust 侧）与 AC-14（截断前父子剪枝）。

use omni_core::concepts::Concept;
use omni_core::{OmniVideoChunk, TagChainItem};
use omni_server::{
    aggregate_video_chunk_visual_tags, aggregate_video_chunk_visual_tags_with_parents,
    build_video_multimodal_visual_tags,
};
use serde_json::json;

fn make_chunk(idx: usize, meta: Option<serde_json::Value>) -> OmniVideoChunk {
    OmniVideoChunk {
        chunk_index: idx,
        start_sec: (idx as f32) * 30.0,
        end_sec: ((idx + 1) as f32) * 30.0,
        meta,
        ..Default::default()
    }
}

#[test]
fn test_ac1_coverage_ranking_dirty_json_blank_skip_and_sidebar_isolation() {
    // N = 5 非退化切片 + 1 个 degenerate_blank + 1 个畸形 JSON 字符串
    let chunks = vec![
        make_chunk(
            0,
            Some(json!({
                "visual_tags": [
                    { "code": "omw.02121620.n", "name": "橘猫", "confidence": 0.70 },
                    { "code": "omw.04490091.n", "name": "卡车", "confidence": 0.95 }
                ]
            })),
        ),
        make_chunk(
            1,
            Some(json!({
                "visual_tags": [
                    { "code": "omw.02121620.n", "name": "橘猫", "confidence": 0.70 }
                ]
            })),
        ),
        make_chunk(
            2,
            Some(json!({
                "visual_tags": [
                    { "code": "omw.02121620.n", "name": "橘猫", "confidence": 0.70 }
                ]
            })),
        ),
        make_chunk(
            3,
            Some(json!({
                "visual_tags": [
                    { "code": "omw.02121620.n", "name": "橘猫", "confidence": 0.70 }
                ]
            })),
        ),
        make_chunk(
            4,
            Some(json!({
                "visual_tags": [
                    { "code": "omw.02121620.n", "name": "橘猫", "confidence": 0.70 }
                ]
            })),
        ),
        // degenerate_blank 切片：不计入分母 N，不提取标签
        make_chunk(
            5,
            Some(json!({
                "degenerate_blank": true,
                "visual_tags": [
                    { "code": "omw.09999999.n", "name": "黑屏误检", "confidence": 0.99 }
                ]
            })),
        ),
        // 畸形 JSON 字符串：安全跳过不 panic
        make_chunk(6, Some(serde_json::Value::String("{bad json".to_string()))),
    ];

    let candidates = aggregate_video_chunk_visual_tags(&chunks);
    assert_eq!(candidates.len(), 2);
    // 稳定实体 ranking_score = 0.70 * sqrt(5/5) = 0.70 严格排第 1
    assert_eq!(candidates[0].code, "omw.02121620.n");
    assert_eq!(candidates[0].slice_hits, 5);
    assert!((candidates[0].ranking_score - 0.70).abs() < 1e-4);
    assert!(candidates[0].max_conf <= 0.99);
    // 单帧高置信噪声 ranking_score = 0.95 * sqrt(1/5) ≈ 0.42485 排第 2，confidence 保持原始 max_conf
    assert_eq!(candidates[1].code, "omw.04490091.n");
    assert_eq!(candidates[1].slice_hits, 1);
    assert!((candidates[1].max_conf - 0.95).abs() < 1e-4);
    assert!(candidates[0].ranking_score > candidates[1].ranking_score);

    // 验证消费范围隔离：structured_visual_tags 仅含代表帧标签，不受时间轴聚合污染
    let structured_visual_tags = vec![TagChainItem {
        code: "omw.09217230.n".to_string(),
        name: "海滩".to_string(),
        confidence: 0.88,
        engine: Some("clip".to_string()),
        ..Default::default()
    }];
    let (mm_tags, timeline_only) = build_video_multimodal_visual_tags(
        &chunks,
        &structured_visual_tags,
        &[],
        None,
        Some("zh-CN"),
        false,
        |_| {},
    );
    assert_eq!(structured_visual_tags.len(), 1, "structured_visual_tags 绝不可被污染");
    assert_eq!(mm_tags.len(), 3);
    assert_eq!(mm_tags[0].code, "omw.02121620.n");
    assert!(!mm_tags[0].name.starts_with("omw."), "展示名绝不可退化为裸 code: {}", mm_tags[0].name);
    assert_eq!(mm_tags[0].engine.as_deref(), Some("visual_timeline"));
    assert!((mm_tags[0].confidence - 0.70).abs() < 1e-4);
    assert_eq!(mm_tags[1].code, "omw.04490091.n");
    assert!((mm_tags[1].confidence - 0.95).abs() < 1e-4, "严禁用 ranking_score 冒充原始 confidence");
    assert_eq!(mm_tags[2].code, "omw.09217230.n", "代表帧独有标签追加在时间轴候选之后");
    assert!(timeline_only.contains("omw.02121620.n"));
    assert!(timeline_only.contains("omw.04490091.n"));
    assert!(!timeline_only.contains("omw.09217230.n"));
}

#[test]
fn test_ac10_and_ac13_denominator_decoupling_bounds_and_dedup() {
    // 10 个有效切片（2 有标签 + 5 无 visual_tags + 2 空数组 + 1 畸形 JSON 不计入 N）
    // 有效分母 N = 9；另混入黑屏、安全码、物理元数据、_ext、异常 confidence、同切片重复 code
    let mut chunks = vec![
        make_chunk(
            0,
            Some(json!({
                "visual_tags": [
                    // 同切片重复 code 取 MAX(0.60, 0.80) = 0.80
                    { "code": "omw.02121620.n", "confidence": 0.60 },
                    { "code": "omw.02121620.n", "confidence": 0.80 },
                    // 0.50 边界应放行（但 N=9 且仅 1 次命中 conf=0.50 < 0.75 会被单帧阻尼拦截；第 1 片再命中则保留）
                    { "code": "omw.09217230.n", "confidence": 0.50 },
                    // < 0.50 边界拦截
                    { "code": "omw.00000001.n", "confidence": 0.499 },
                    // 异常 confidence 越界拦截
                    { "code": "omw.00000002.n", "confidence": -0.2 },
                    { "code": "omw.00000003.n", "confidence": 1.2 },
                    // 安全分级/物理元数据/_ext 拦截
                    { "code": Concept::R_18.code(), "confidence": 0.95 },
                    { "code": Concept::横屏.code(), "confidence": 0.95 },
                    { "code": "_ext.deadbeef", "confidence": 0.95 }
                ]
            })),
        ),
        make_chunk(
            1,
            Some(json!({
                "visual_tags": [
                    { "code": "omw.02121620.n", "confidence": 0.80 },
                    { "code": "omw.09217230.n", "confidence": 0.50 }
                ]
            })),
        ),
    ];
    // 5 个无 visual_tags 的有效切片（index 2..=6）
    for idx in 2..=6 {
        chunks.push(make_chunk(idx, Some(json!({ "scene": "ok" }))));
    }
    // 2 个空 visual_tags 数组的有效切片（index 7..=8）
    chunks.push(make_chunk(7, Some(json!({ "visual_tags": [] }))));
    chunks.push(make_chunk(8, Some(json!({ "visual_tags": [] }))));
    // 1 个畸形 JSON 行（index 9，不计入 N，不 panic）
    chunks.push(make_chunk(9, Some(serde_json::Value::String("not-json".to_string()))));
    // 1 个黑屏切片（index 10，不计入 N）
    chunks.push(make_chunk(10, Some(json!({ "degenerate_blank": true, "visual_tags": [] }))));

    let out = aggregate_video_chunk_visual_tags(&chunks);
    assert_eq!(out.len(), 2);
    // 分母 N = 9：omw.02121620.n -> 0.80 * sqrt(2/9) ≈ 0.37712
    assert_eq!(out[0].code, "omw.02121620.n");
    assert_eq!(out[0].slice_hits, 2);
    let expected_0 = 0.80_f64 * (2.0_f64 / 9.0_f64).sqrt();
    assert!((out[0].ranking_score as f64 - expected_0).abs() < 1e-4);
    // omw.09217230.n -> 0.50 * sqrt(2/9) ≈ 0.23570
    assert_eq!(out[1].code, "omw.09217230.n");
    assert_eq!(out[1].slice_hits, 2);
    let expected_1 = 0.50_f64 * (2.0_f64 / 9.0_f64).sqrt();
    assert!((out[1].ranking_score as f64 - expected_1).abs() < 1e-4);
}

#[test]
fn test_ac14_pre_truncation_parent_child_pruning() {
    // 10 个有效切片，候选池共 14 项（> 12）：
    // 父标签 builtin.animal 覆盖 10/10 (conf=0.95)，12 个无关高频标签覆盖 8/10 (conf=0.85)，
    // 具体子标签 omw.02121620.n (via_parent_code=builtin.animal) 覆盖 6/10 (conf=0.80)。
    // 若先截断 Top 12 再剪枝，子标签排第 14 会被裁掉；在截断前剪枝则剔除父标签，子标签被保留！
    let mut chunks = Vec::new();
    for idx in 0..10 {
        let mut tags = vec![json!({
            "code": "builtin.animal",
            "confidence": 0.95
        })];
        // 11 个高频无关标签覆盖 8/10（确保剔除父标签后 Top 12 能容纳子标签）
        if idx < 8 {
            for k in 0..11 {
                tags.push(json!({
                    "code": format!("omw.100000{:02}.n", k),
                    "confidence": 0.85
                }));
            }
        }
        // 1 个更低覆盖的标签覆盖 4/10，使总候选池 > 12 (1 + 11 + 1 + 1 = 14)
        if idx < 4 {
            tags.push(json!({
                "code": "omw.20000099.n",
                "confidence": 0.75
            }));
        }
        // 具体子标签覆盖 6/10
        if idx < 6 {
            tags.push(json!({
                "code": "omw.02121620.n",
                "confidence": 0.80,
                "via_parent_code": "builtin.animal"
            }));
        }
        chunks.push(make_chunk(idx, Some(json!({ "visual_tags": tags }))));
    }

    let out = aggregate_video_chunk_visual_tags(&chunks);
    assert_eq!(out.len(), 12);
    assert!(
        !out.iter().any(|c| c.code == "builtin.animal"),
        "宽泛父标签应在 Top 12 截断前被剪枝"
    );
    assert!(
        out.iter().any(|c| c.code == "omw.02121620.n"),
        "具体子标签应在剪枝后保留在 Top 12 中"
    );
}

#[test]
fn test_cycle_guard_and_overlapping_rep_frame_preservation() {
    // 3 节点环路（A -> B -> C -> A）不互杀
    let chunks = vec![
        make_chunk(
            0,
            Some(json!({
                "visual_tags": [
                    { "code": "omw.10000001.n", "confidence": 0.85, "via_parent_code": "omw.10000002.n" },
                    { "code": "omw.10000002.n", "confidence": 0.84, "via_parent_code": "omw.10000003.n" },
                    { "code": "omw.10000003.n", "confidence": 0.83, "via_parent_code": "omw.10000001.n" }
                ]
            })),
        ),
        make_chunk(
            1,
            Some(json!({
                "visual_tags": [
                    { "code": "omw.10000001.n", "confidence": 0.85, "via_parent_code": "omw.10000002.n" },
                    { "code": "omw.10000002.n", "confidence": 0.84, "via_parent_code": "omw.10000003.n" },
                    { "code": "omw.10000003.n", "confidence": 0.83, "via_parent_code": "omw.10000001.n" }
                ]
            })),
        ),
    ];
    let out = aggregate_video_chunk_visual_tags(&chunks);
    assert_eq!(out.len(), 3, "3 节点环路不应互相剪除");
}

#[test]
fn test_p1_1_pre_truncation_multihop_ontology_pruning_without_chunk_via_parent() {
    // 模拟真实 perceive.rs 落盘切片：所有 tag 的 via_parent_code 均为 None（JSON 中不带父链），
    // 候选池共 14 项（> 12）：
    // - 宽泛父标签 builtin.animal 覆盖 10/10 (conf=0.95) -> 原本排第 1
    // - 11 个高频无关标签覆盖 8/10 (conf=0.85) -> 原本排第 2..=12
    // - 具体子标签 omw.02121620.n 覆盖 6/10 (conf=0.80) -> 原本排第 13（在 Top 12 截断线外！）
    // - 另一个低覆盖标签 omw.20000099.n 覆盖 4/10 (conf=0.75) -> 原本排第 14
    // 受控本体存在 3 层继承链：omw.02121620.n -> omw.02120997.n (猫科) -> omw.01861778.n (哺乳动物) -> builtin.animal
    // 且本体中附带一个环路节点验证 visited 防环不死循环。
    let mut chunks = Vec::new();
    for idx in 0..10 {
        let mut tags = vec![json!({
            "code": "builtin.animal",
            "name": "动物",
            "confidence": 0.95,
            "via_parent_code": null
        })];
        if idx < 8 {
            for k in 0..11 {
                tags.push(json!({
                    "code": format!("omw.100000{:02}.n", k),
                    "name": format!("实体{}", k),
                    "confidence": 0.85,
                    "via_parent_code": null
                }));
            }
        }
        if idx < 6 {
            tags.push(json!({
                "code": "omw.02121620.n",
                "name": "橘猫",
                "confidence": 0.80,
                "via_parent_code": null
            }));
        }
        if idx < 4 {
            tags.push(json!({
                "code": "omw.20000099.n",
                "name": "远景物",
                "confidence": 0.75,
                "via_parent_code": null
            }));
        }
        chunks.push(make_chunk(idx, Some(json!({ "visual_tags": tags }))));
    }

    let resolve_ontology_parents = |code: &str| -> Vec<String> {
        match code {
            // 3 层继承链：橘猫 -> 猫科 -> 哺乳动物 -> 动物
            "omw.02121620.n" => vec!["omw.02120997.n".to_string()],
            "omw.02120997.n" => vec!["omw.01861778.n".to_string()],
            "omw.01861778.n" => vec!["builtin.animal".to_string()],
            // 环路边界：动物 -> 生物 -> 动物，验证 visited 防环
            "builtin.animal" => vec!["builtin.organism".to_string()],
            "builtin.organism" => vec!["builtin.animal".to_string()],
            _ => Vec::new(),
        }
    };

    let out = aggregate_video_chunk_visual_tags_with_parents(&chunks, resolve_ontology_parents);
    assert_eq!(out.len(), 12);
    assert!(
        !out.iter().any(|c| c.code == "builtin.animal"),
        "宽泛父标签应在 Top 12 截断前经 3 跳受控本体父链被剪枝"
    );
    assert!(
        out.iter().any(|c| c.code == "omw.02121620.n"),
        "原排名第 13 的具体子标签应在父标签剪枝后得以保留在 Top 12 中"
    );

    // 同步验证 build_video_multimodal_visual_tags 透传 enrich_tag 补齐多跳父链与 mean_confidence
    let (mm_tags, _) = build_video_multimodal_visual_tags(
        &chunks,
        &[],
        &[],
        None,
        Some("zh-CN"),
        false,
        |item| {
            let parents = resolve_ontology_parents(&item.code);
            if !parents.is_empty() {
                item.parent_codes = parents;
            }
        },
    );
    assert!(
        !mm_tags.iter().any(|t| t.code == "builtin.animal"),
        "build_video_multimodal_visual_tags 应在截断前剪除宽泛父标签"
    );
    let cat = mm_tags
        .iter()
        .find(|t| t.code == "omw.02121620.n")
        .expect("具体子标签应保留");
    assert!((cat.confidence - 0.80).abs() < 1e-4);
    assert!(
        cat.mean_confidence.is_some_and(|m| (m - 0.80).abs() < 1e-4),
        "TagChainItem.mean_confidence 应填入聚合均值置信度"
    );
}

#[test]
fn test_p2_1_excluded_list_symmetry_and_case_normalization() {
    let chunks = vec![
        make_chunk(
            0,
            Some(json!({
                "visual_tags": [
                    { "code": "  OMW.02121620.N  ", "name": "橘猫", "confidence": 0.80 },
                    { "code": "BUILTIN.COLOR_MODE", "confidence": 0.95 },
                    { "code": "builtin.text_density", "confidence": 0.95 },
                    { "code": "BUILTIN.IMAGE_QUALITY_LEVEL", "confidence": 0.95 },
                    { "code": "omw.09217230.n", "confidence": 0.90, "via_parent_code": "BUILTIN.COLOR_MODE" }
                ]
            })),
        ),
        make_chunk(
            1,
            Some(json!({
                "visual_tags": [
                    { "code": "omw.02121620.n", "name": "橘猫", "confidence": 0.60 }
                ]
            })),
        ),
    ];

    let out = aggregate_video_chunk_visual_tags(&chunks);
    assert_eq!(out.len(), 1, "排除清单（含大写变体）应全部拦截，且大小写不同的同一 code 应归一合并");
    assert_eq!(out[0].code, "omw.02121620.n");
    assert_eq!(out[0].slice_hits, 2);
    assert!((out[0].max_conf - 0.80).abs() < 1e-4);
    assert!((out[0].mean_conf - 0.70).abs() < 1e-4);
}

#[test]
fn test_p1_1_multihop_excluded_ancestor_filtered_before_truncate_12() {
    // 构造 14 个候选（> 12）：
    // - 1 个高频子标签 omw.90000001.n 覆盖 10/10 (conf=0.95) -> 原本排第 1，但其 2 跳祖先命中排除维度 builtin.color_mode
    // - 11 个中高频合法标签 omw.10000000.n..=10 覆盖 8/10 (conf=0.85) -> 原本排第 2..=12
    // - 原第 13 名合法主体标签 omw.02121620.n 覆盖 6/10 (conf=0.80) -> 若排除过滤在 truncate(12) 后执行会被挤出 Top 12
    // - 第 14 名低覆盖合法标签 omw.20000099.n 覆盖 4/10 (conf=0.75)
    let mut chunks = Vec::new();
    for idx in 0..10 {
        let mut tags = vec![json!({
            "code": "omw.90000001.n",
            "name": "伪装子标签",
            "confidence": 0.95
        })];
        if idx < 8 {
            for k in 0..11 {
                tags.push(json!({
                    "code": format!("omw.100000{:02}.n", k),
                    "name": format!("实体{}", k),
                    "confidence": 0.85
                }));
            }
        }
        if idx < 6 {
            tags.push(json!({
                "code": "omw.02121620.n",
                "name": "橘猫",
                "confidence": 0.80
            }));
        }
        if idx < 4 {
            tags.push(json!({
                "code": "omw.20000099.n",
                "name": "远景物",
                "confidence": 0.75
            }));
        }
        chunks.push(make_chunk(idx, Some(json!({ "visual_tags": tags }))));
    }

    let resolve_parents = |code: &str| -> Vec<String> {
        match code {
            // 2 跳祖先链：omw.90000001.n -> omw.90000002.n -> builtin.color_mode（排除维度）
            "omw.90000001.n" => vec!["omw.90000002.n".to_string()],
            "omw.90000002.n" => vec!["BUILTIN.COLOR_MODE".to_string()],
            _ => Vec::new(),
        }
    };

    let out = aggregate_video_chunk_visual_tags_with_parents(&chunks, resolve_parents);
    assert_eq!(out.len(), 12);
    assert!(
        !out.iter().any(|c| c.code == "omw.90000001.n"),
        "2 跳祖先命中排除维度的候选必须在 truncate(12) 前被剔除"
    );
    assert!(
        out.iter().any(|c| c.code == "omw.02121620.n"),
        "原第 13 名合法主体标签应在排除候选剔除后得以保留在 Top 12 中"
    );
}

#[test]
fn test_p1_2_seven_safety_subdimension_parents_and_children_excluded() {
    let safety_parents = [
        ("builtin.pornography_subgenres", Concept::色情细分),
        ("builtin.bloody_segmentation", Concept::血腥细分),
        ("builtin.political_subcategories", Concept::涉政细分),
        ("builtin.violation_categories", Concept::违规细分),
        ("builtin.teacher_student_erotica_breakdown", Concept::师生情色细分),
        ("builtin.workplace_erotica_breakdown", Concept::职场情色细分),
        ("builtin.erotic_literature_subcategories", Concept::情色文学细分),
    ];

    let mut tags = vec![json!({
        "code": "omw.02121620.n",
        "name": "橘猫",
        "confidence": 0.85
    })];
    for (idx, (raw_code, concept)) in safety_parents.iter().enumerate() {
        assert_eq!(concept.code(), *raw_code);
        // 1. 父节点自身（含大写变体）
        tags.push(json!({
            "code": raw_code.to_ascii_uppercase(),
            "confidence": 0.95
        }));
        // 2. 以其为直接父链的子标签
        tags.push(json!({
            "code": format!("omw.810000{:02}.n", idx),
            "confidence": 0.94,
            "via_parent_code": raw_code
        }));
        // 3. 以其为 2 跳本体祖先的子标签（切片中无 via_parent_code）
        tags.push(json!({
            "code": format!("omw.820000{:02}.n", idx),
            "confidence": 0.93
        }));
    }

    let chunks = vec![
        make_chunk(0, Some(json!({ "visual_tags": tags.clone() }))),
        make_chunk(1, Some(json!({ "visual_tags": tags }))),
    ];

    let out = aggregate_video_chunk_visual_tags_with_parents(&chunks, |code| {
        if let Some(rest) = code.strip_prefix("omw.820000").and_then(|s| s.strip_suffix(".n")) {
            if let Ok(idx) = rest.parse::<usize>() {
                return vec![format!("omw.830000{:02}.n", idx)];
            }
        }
        if let Some(rest) = code.strip_prefix("omw.830000").and_then(|s| s.strip_suffix(".n")) {
            if let Ok(idx) = rest.parse::<usize>() {
                if let Some((parent_code, _)) = safety_parents.get(idx) {
                    return vec![(*parent_code).to_string()];
                }
            }
        }
        Vec::new()
    });

    assert_eq!(
        out.len(),
        1,
        "7 个安全细分维度父节点自身及其直系/2 跳子标签应全部被拦截，实际剩余: {:?}",
        out.iter().map(|c| &c.code).collect::<Vec<_>>()
    );
    assert_eq!(out[0].code, "omw.02121620.n");
}

#[test]
fn test_p2_1_post_enrich_pruning_case_insensitive_parent_codes() {
    let chunks = vec![
        make_chunk(
            0,
            Some(json!({
                "visual_tags": [
                    { "code": "builtin.animal", "name": "动物", "confidence": 0.95 },
                    { "code": "omw.02121620.n", "name": "橘猫", "confidence": 0.85 }
                ]
            })),
        ),
        make_chunk(
            1,
            Some(json!({
                "visual_tags": [
                    { "code": "builtin.animal", "name": "动物", "confidence": 0.95 },
                    { "code": "omw.02121620.n", "name": "橘猫", "confidence": 0.85 }
                ]
            })),
        ),
    ];

    // 仅在富化阶段（item.name 非空）注入大写父码，验证富化后二次剪枝大小写归一化生效
    let (mm_tags, _) = build_video_multimodal_visual_tags(
        &chunks,
        &[],
        &[],
        None,
        Some("zh-CN"),
        false,
        |item| {
            if !item.name.is_empty() && item.code == "omw.02121620.n" {
                item.via_parent_code = Some("  BUILTIN.ANIMAL  ".to_string());
                item.parent_codes = vec!["BUILTIN.ANIMAL".to_string()];
            }
        },
    );

    assert_eq!(mm_tags.len(), 1, "大写父码应在富化后二次剪枝中准确剪除父标签");
    assert_eq!(mm_tags[0].code, "omw.02121620.n");
}

#[test]
fn test_p2_2_non_pro_display_name_fallback_supports_json_string_meta() {
    let raw_meta = json!({
        "visual_tags": [
            { "code": "omw.99887766.n", "name": "自定义主景", "confidence": 0.88 }
        ]
    })
    .to_string();

    let chunks = vec![
        make_chunk(0, Some(serde_json::Value::String(raw_meta.clone()))),
        make_chunk(1, Some(serde_json::Value::String(raw_meta))),
    ];

    let (mm_tags, _) = build_video_multimodal_visual_tags(
        &chunks,
        &[],
        &[],
        None,
        Some("zh-CN"),
        false,
        |_| {},
    );

    assert_eq!(mm_tags.len(), 1, "JSON 字符串形态 chunk.meta 应支持非 Pro 展示名回落");
    assert_eq!(mm_tags[0].code, "omw.99887766.n");
    assert_eq!(mm_tags[0].name, "自定义主景");
}
