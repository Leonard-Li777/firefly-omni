use super::inspect::{evaluate_node_policy_with_config, is_real_verb_or_modifier};
use super::types::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Trie 节点结构：唯一键为从根到该节点的物化完整路径 (current_code_path)，捍卫前缀树分支隔离性
pub(super) struct TrieNode {
    pub code: String,
    pub name: String,
    pub code_path: String,
    pub name_path: String,
    pub parent_path: Option<String>,
    pub source: String,
    pub sort_order: i64,
    pub direct_files: HashSet<String>,
    pub direct_bitmap: roaring::RoaringBitmap,
    /// 直接命中本节点的物理路径稠密编号位图（指向 `raw_paths_table`，零字符串克隆）
    pub direct_raw_ids: roaring::RoaringBitmap,
    pub children_paths: Vec<String>,
    /// O(1) 子路径查重集合，仅用于维护 `children_paths` 唯一性；有序遍历真相源仍为 `children_paths`
    pub children_set: HashSet<String>,
    pub pos: Option<String>,
    pub lexfile: Option<String>,
    pub sememe_category: Option<u8>,
}

/// 装配期中间节点：以 `RoaringBitmap` 零拷贝承载文件位图与物理路径位图，最终单趟物化为 `TaxonomyNode`
pub(super) struct AssembledNode {
    pub node: TaxonomyNode,
    pub file_bm: roaring::RoaringBitmap,
    pub raw_ids: roaring::RoaringBitmap,
    pub children: Vec<AssembledNode>,
}

/// 规范化物理/逻辑路径：确保以 `/` 开头、无尾斜杠、压缩连续斜杠
pub(super) fn normalize_code_path(raw: &str) -> String {
    let segs: Vec<&str> = raw.split('/').map(str::trim).filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        String::new()
    } else {
        format!("/{}", segs.join("/"))
    }
}

/// 受控根维度快路径判定：开放自由标签（`_ext.*` / `user.*`）恒非受控根维度，
/// 短路避免在 6,000+ 节点建树热路径上触发 `omni_core::is_root_dimension` 查表。
#[inline]
pub(super) fn is_root_dimension_fast(code: &str) -> bool {
    if code.starts_with("_ext.") || code.starts_with("user.") {
        return false;
    }
    omni_core::is_root_dimension(code)
}

/// 请求级共享 `concept_from_code` 记忆化查表（`tree_fast` 与 `tree_assemble` 共用）
#[inline]
pub(super) fn resolve_concept_cached(
    cache: &mut HashMap<String, Option<omni_core::concepts::Concept>>,
    code: &str,
) -> Option<omni_core::concepts::Concept> {
    if code.starts_with("_ext.") || code.starts_with("user.") {
        return None;
    }
    if let Some(cached) = cache.get(code) {
        return *cached;
    }
    let resolved = omni_core::tag_identity::concept_from_code(code);
    cache.insert(code.to_string(), resolved);
    resolved
}

/// 节点结构转换辅助函数
pub(super) fn convert_trie_node_to_taxonomy_node(
    node: &TrieNode,
    node_map: &HashMap<String, TrieNode>,
    resolved_names: &HashMap<String, String>,
    lang: &str,
    include_files: bool,
    file_count: usize,
    files_set: &HashSet<String>,
) -> TaxonomyNode {
    let files = if include_files {
        let mut list: Vec<String> = files_set.iter().cloned().collect();
        list.sort();
        list
    } else {
        Vec::new()
    };

    let display_name = if let Some(n) = resolved_names.get(&node.code) {
        n.clone()
    } else if is_root_dimension_fast(&node.code) || node.code.starts_with("builtin.") {
        let td = omni_core::tag_identity::tag_display(&node.code, lang);
        if lang.starts_with("zh")
            && td.is_ascii()
            && !node.name.is_empty()
            && !node.name.is_ascii()
            && node.name != node.code
        {
            node.name.clone()
        } else {
            td
        }
    } else if !node.name.is_empty() && node.name != node.code {
        node.name.clone()
    } else {
        omni_core::tag_identity::tag_display_with_fallback(&node.code, lang)
    };

    let parent_code = node
        .parent_path
        .as_ref()
        .and_then(|p| node_map.get(p).map(|pn| pn.code.clone()));
    let parent_codes = parent_code.as_ref().map(|p| vec![p.clone()]).unwrap_or_default();

    TaxonomyNode {
        code: node.code.clone(),
        name: display_name,
        parent_code,
        parent_codes,
        source: node.source.clone(),
        sort_order: node.sort_order,
        file_count,
        files,
        children: Vec::new(),
        code_path: Some(node.code_path.clone()),
        code_paths: Vec::new(),
        name_path: Some(node.name_path.clone()),
    }
}

/// 动词分支扁平化子孙收集器 (Spec §3.3)
pub(super) fn collect_action_flattened_children(
    node_path: &str,
    action_root_code: &str,
    node_map: &HashMap<String, TrieNode>,
    resolved_names: &HashMap<String, String>,
    lang: &str,
    include_files: bool,
    admissibility: Option<&omni_core::tag_admissibility::TagAdmissibility>,
    visited: &mut HashSet<String>,
) -> (
    Vec<AssembledNode>,
    roaring::RoaringBitmap,
    HashSet<String>,
    roaring::RoaringBitmap,
) {
    let mut result_nodes = Vec::new();
    let mut aggregate_bitmap = roaring::RoaringBitmap::new();
    let mut aggregate_files = HashSet::new();
    let mut aggregate_raw_ids = roaring::RoaringBitmap::new();

    if !visited.insert(node_path.to_string()) {
        return (result_nodes, aggregate_bitmap, aggregate_files, aggregate_raw_ids);
    }

    let node = match node_map.get(node_path) {
        Some(n) => n,
        None => return (result_nodes, aggregate_bitmap, aggregate_files, aggregate_raw_ids),
    };

    let ctx = NodeEvaluationContext {
        code: &node.code,
        pos: node.pos.as_deref(),
        lexfile: node.lexfile.as_deref(),
        sememe_category: node.sememe_category,
        is_root: false,
        in_action_branch: true,
    };
    if evaluate_node_policy_with_config(&ctx, admissibility) == TaxonomyFoldPolicy::RejectSubtree {
        return (result_nodes, aggregate_bitmap, aggregate_files, aggregate_raw_ids);
    }

    aggregate_bitmap |= &node.direct_bitmap;
    aggregate_raw_ids |= &node.direct_raw_ids;
    if include_files {
        aggregate_files.extend(node.direct_files.clone());
    }

    for child_path in &node.children_paths {
        let (sub_nodes, sub_bitmap, sub_files, sub_raw_ids) = collect_action_flattened_children(
            child_path,
            action_root_code,
            node_map,
            resolved_names,
            lang,
            include_files,
            admissibility,
            visited,
        );
        aggregate_bitmap |= &sub_bitmap;
        aggregate_raw_ids |= &sub_raw_ids;
        if include_files {
            aggregate_files.extend(sub_files);
        }
        result_nodes.extend(sub_nodes);
    }

    if !node.direct_bitmap.is_empty() {
        let mut cloned = convert_trie_node_to_taxonomy_node(
            node,
            node_map,
            resolved_names,
            lang,
            include_files,
            node.direct_bitmap.len() as usize,
            &node.direct_files,
        );
        cloned.children.clear();
        cloned.file_count = node.direct_bitmap.len() as usize;
        cloned.parent_code = Some(action_root_code.to_string());
        cloned.parent_codes = vec![action_root_code.to_string()];
        result_nodes.push(AssembledNode {
            node: cloned,
            file_bm: node.direct_bitmap.clone(),
            raw_ids: node.direct_raw_ids.clone(),
            children: Vec::new(),
        });
    }

    (result_nodes, aggregate_bitmap, aggregate_files, aggregate_raw_ids)
}

/// 动作分支平铺子节点按同 code 归并与稳定排序 (ISS-01 & ISS-03)
pub(super) fn merge_and_sort_flattened_nodes(
    nodes: Vec<AssembledNode>,
    action_root_code: &str,
    include_files: bool,
) -> Vec<AssembledNode> {
    let mut map: BTreeMap<String, AssembledNode> = BTreeMap::new();
    for mut item in nodes {
        item.node.parent_code = Some(action_root_code.to_string());
        item.node.parent_codes = vec![action_root_code.to_string()];
        if let Some(existing) = map.get_mut(&item.node.code) {
            existing.file_bm |= &item.file_bm;
            existing.raw_ids |= &item.raw_ids;
            existing.node.file_count = existing.file_bm.len() as usize;
            if include_files {
                let mut file_set: HashSet<String> = existing.node.files.iter().cloned().collect();
                file_set.extend(item.node.files);
                let mut sorted_files: Vec<String> = file_set.into_iter().collect();
                sorted_files.sort();
                existing.node.files = sorted_files;
            } else {
                existing.node.files.clear();
            }
        } else {
            map.insert(item.node.code.clone(), item);
        }
    }
    let mut result: Vec<AssembledNode> = map.into_values().collect();
    result.sort_by(|a, b| {
        let order_a = if a.node.sort_order > 0 { a.node.sort_order } else { i64::MAX };
        let order_b = if b.node.sort_order > 0 { b.node.sort_order } else { i64::MAX };
        if order_a != order_b {
            order_a.cmp(&order_b)
        } else {
            a.node.code.cmp(&b.node.code)
        }
    });
    result
}

/// 递归装配 Trie 子树 (四维策略分流)
pub(super) fn build_trie_subtree(
    path: &str,
    node_map: &HashMap<String, TrieNode>,
    resolved_names: &HashMap<String, String>,
    lang: &str,
    include_files: bool,
    in_action_branch: bool,
    is_root: bool,
    admissibility: Option<&omni_core::tag_admissibility::TagAdmissibility>,
    concept_cache: &mut HashMap<String, Option<omni_core::concepts::Concept>>,
    visited: &mut HashSet<String>,
) -> Option<(
    Vec<AssembledNode>,
    roaring::RoaringBitmap,
    HashSet<String>,
    roaring::RoaringBitmap,
)> {
    if !visited.insert(path.to_string()) {
        return None;
    }

    let node = match node_map.get(path) {
        Some(n) => n,
        None => {
            visited.remove(path);
            return None;
        }
    };

    let ctx = NodeEvaluationContext {
        code: &node.code,
        pos: node.pos.as_deref(),
        lexfile: node.lexfile.as_deref(),
        sememe_category: node.sememe_category,
        is_root,
        in_action_branch,
    };
    let mut policy = evaluate_node_policy_with_config(&ctx, admissibility);

    // 内容标签分支内单传空目录紧凑坍缩 (Zero-Entropy Node Collapse)
    if policy == TaxonomyFoldPolicy::Keep
        && !is_root
        && !is_root_dimension_fast(&node.code)
        && node.code != omni_core::concepts::Concept::内容标签.code()
        && path.starts_with("/builtin.content_tags/")
        && node.direct_bitmap.is_empty()
        && node.children_paths.len() == 1
    {
        policy = TaxonomyFoldPolicy::BypassAndHoist;
    }

    match policy {
        TaxonomyFoldPolicy::RejectSubtree => {
            visited.remove(path);
            None
        }
        TaxonomyFoldPolicy::FlattenToActionRoot => {
            let mut aggregate_bitmap = node.direct_bitmap.clone();
            let mut aggregate_files = if include_files { node.direct_files.clone() } else { HashSet::new() };
            let mut aggregate_raw_ids = node.direct_raw_ids.clone();
            let mut unmerged_children = Vec::new();
            let mut action_visited = HashSet::new();
            action_visited.insert(path.to_string());

            for child_path in &node.children_paths {
                let (child_nodes, child_bm, child_files, child_raw_ids) = collect_action_flattened_children(
                    child_path,
                    &node.code,
                    node_map,
                    resolved_names,
                    lang,
                    include_files,
                    admissibility,
                    &mut action_visited,
                );
                aggregate_bitmap |= &child_bm;
                aggregate_raw_ids |= &child_raw_ids;
                if include_files {
                    aggregate_files.extend(child_files);
                }
                unmerged_children.extend(child_nodes);
            }

            let flattened_children = merge_and_sort_flattened_nodes(unmerged_children, &node.code, include_files);
            let tax_node = convert_trie_node_to_taxonomy_node(
                node,
                node_map,
                resolved_names,
                lang,
                include_files,
                aggregate_bitmap.len() as usize,
                &aggregate_files,
            );
            visited.remove(path);
            Some((
                vec![AssembledNode {
                    node: tax_node,
                    file_bm: aggregate_bitmap.clone(),
                    raw_ids: aggregate_raw_ids.clone(),
                    children: flattened_children,
                }],
                aggregate_bitmap,
                aggregate_files,
                aggregate_raw_ids,
            ))
        }
        TaxonomyFoldPolicy::BypassAndHoist => {
            let mut aggregate_bitmap = node.direct_bitmap.clone();
            let mut aggregate_files = if include_files { node.direct_files.clone() } else { HashSet::new() };
            let mut aggregate_raw_ids = node.direct_raw_ids.clone();
            let mut hoisted_nodes = Vec::new();

            for child_path in &node.children_paths {
                if let Some((child_nodes, child_bm, child_files, child_raw_ids)) = build_trie_subtree(
                    child_path,
                    node_map,
                    resolved_names,
                    lang,
                    include_files,
                    in_action_branch,
                    false,
                    admissibility,
                    concept_cache,
                    visited,
                ) {
                    aggregate_bitmap |= &child_bm;
                    aggregate_raw_ids |= &child_raw_ids;
                    if include_files {
                        aggregate_files.extend(child_files);
                    }
                    hoisted_nodes.extend(child_nodes);
                }
            }
            visited.remove(path);
            Some((hoisted_nodes, aggregate_bitmap, aggregate_files, aggregate_raw_ids))
        }
        TaxonomyFoldPolicy::Keep => {
            let mut aggregate_bitmap = node.direct_bitmap.clone();
            let mut aggregate_files = if include_files { node.direct_files.clone() } else { HashSet::new() };
            let mut aggregate_raw_ids = node.direct_raw_ids.clone();
            let mut children_nodes: Vec<AssembledNode> = Vec::new();

            let next_in_action_branch = in_action_branch
                || node.code == "builtin.category.action"
                || is_real_verb_or_modifier(node.pos.as_deref(), node.lexfile.as_deref(), &node.code);

            for child_path in &node.children_paths {
                if let Some((child_nodes, child_bm, child_files, child_raw_ids)) = build_trie_subtree(
                    child_path,
                    node_map,
                    resolved_names,
                    lang,
                    include_files,
                    next_in_action_branch,
                    false,
                    admissibility,
                    concept_cache,
                    visited,
                ) {
                    aggregate_bitmap |= &child_bm;
                    aggregate_raw_ids |= &child_raw_ids;
                    if include_files {
                        aggregate_files.extend(child_files);
                    }
                    for mut cn in child_nodes {
                        cn.node.parent_code = Some(node.code.clone());
                        cn.node.parent_codes = vec![node.code.clone()];
                        children_nodes.push(cn);
                    }
                }
            }

            let mut tax_node = convert_trie_node_to_taxonomy_node(
                node,
                node_map,
                resolved_names,
                lang,
                include_files,
                aggregate_bitmap.len() as usize,
                &aggregate_files,
            );
            let mut tax_raw_ids = aggregate_raw_ids.clone();

            // 父子同名自愈折叠 (Deduplication Axiom & Child Hoisting)
            let mut current_children = children_nodes;
            if !tax_node.name.trim().is_empty() {
                loop {
                    let mut has_duplicate = false;
                    let mut next_children = Vec::new();
                    for child in current_children {
                        if child.node.name.trim() == tax_node.name.trim() {
                            has_duplicate = true;
                            tax_raw_ids |= &child.raw_ids;
                            if include_files {
                                let mut merged_files: HashSet<String> = tax_node.files.into_iter().collect();
                                merged_files.extend(child.node.files);
                                let mut sorted_files: Vec<String> = merged_files.into_iter().collect();
                                sorted_files.sort();
                                tax_node.files = sorted_files;
                            }
                            for mut grand_child in child.children {
                                grand_child.node.parent_code = Some(node.code.clone());
                                grand_child.node.parent_codes = vec![node.code.clone()];
                                next_children.push(grand_child);
                            }
                        } else {
                            next_children.push(child);
                        }
                    }
                    current_children = next_children;
                    if !has_duplicate {
                        break;
                    }
                }
            }

            // 同父同名兄弟节点自愈合并 (Sibling Deduplication Axiom / ISS-01)
            let mut sibling_map: BTreeMap<String, (AssembledNode, usize, bool)> = BTreeMap::new();
            for child in current_children {
                let key = if !child.node.name.trim().is_empty() {
                    child.node.name.trim().to_string()
                } else {
                    child.node.code.clone()
                };
                if let Some(existing) = sibling_map.get_mut(&key) {
                    existing.2 = true;
                    // 优先保留受控正统码作为合并后的主节点 code，防止副码节点吞并正统码节点后导致下游 codePath/viaParentCode 错位
                    let existing_is_canonical = resolve_concept_cached(concept_cache, &existing.0.node.code)
                        .map_or(false, |concept_item| concept_item.code() == existing.0.node.code);
                    let child_is_canonical = resolve_concept_cached(concept_cache, &child.node.code)
                        .map_or(false, |concept_item| concept_item.code() == child.node.code);
                    let old_existing_code = existing.0.node.code.clone();
                    let old_child_code = child.node.code.clone();
                    let realign_parent = |n: &mut TaxonomyNode, old_code: &str, new_code: &str| {
                        if n.parent_code.as_deref() == Some(old_code) || n.parent_code.is_none() {
                            n.parent_code = Some(new_code.to_string());
                        }
                        if n.parent_codes.is_empty() {
                            n.parent_codes.push(new_code.to_string());
                        } else {
                            let mut seen_p = HashSet::new();
                            let mut next_p = Vec::with_capacity(n.parent_codes.len());
                            for p in n.parent_codes.drain(..) {
                                let mapped = if p == old_code { new_code.to_string() } else { p };
                                if seen_p.insert(mapped.clone()) {
                                    next_p.push(mapped);
                                }
                            }
                            n.parent_codes = next_p;
                        }
                    };
                    if !existing_is_canonical && child_is_canonical {
                        existing.0.node.code = child.node.code.clone();
                        let canonical_parent_code = existing.0.node.code.clone();
                        for ec in &mut existing.0.children {
                            realign_parent(&mut ec.node, &old_existing_code, &canonical_parent_code);
                        }
                    }
                    let canonical_parent_code = existing.0.node.code.clone();
                    existing.0.raw_ids |= &child.raw_ids;
                    if include_files {
                        existing.0.file_bm |= &child.file_bm;
                        let mut merged_files: HashSet<String> = existing.0.node.files.iter().cloned().collect();
                        merged_files.extend(child.node.files);
                        existing.0.node.file_count = merged_files.len();
                        let mut sorted_files: Vec<String> = merged_files.into_iter().collect();
                        sorted_files.sort();
                        existing.0.node.files = sorted_files;
                    } else {
                        if child.file_bm.is_empty() {
                            existing.1 = existing.1.saturating_add(child.node.file_count);
                        } else {
                            existing.0.file_bm |= &child.file_bm;
                        }
                        existing.0.node.file_count = (existing.0.file_bm.len() as usize).saturating_add(existing.1);
                        existing.0.node.files.clear();
                    }
                    for mut gc in child.children {
                        realign_parent(&mut gc.node, &old_child_code, &canonical_parent_code);
                        existing.0.children.push(gc);
                    }
                } else {
                    let extra = if child.file_bm.is_empty() { child.node.file_count } else { 0 };
                    sibling_map.insert(key, (child, extra, false));
                }
            }
            let mut current_children_clean: Vec<AssembledNode> = sibling_map
                .into_values()
                .map(|(mut n, _, had_merge)| {
                    if had_merge {
                        dedup_and_sort_assembled_children(&mut n.children, include_files);
                    }
                    n
                })
                .collect();

            current_children_clean.sort_by(|a, b| {
                let order_a = if a.node.sort_order > 0 { a.node.sort_order } else { i64::MAX };
                let order_b = if b.node.sort_order > 0 { b.node.sort_order } else { i64::MAX };
                if order_a != order_b {
                    order_a.cmp(&order_b)
                } else {
                    a.node.code.cmp(&b.node.code)
                }
            });

            visited.remove(path);
            Some((
                vec![AssembledNode {
                    node: tax_node,
                    file_bm: aggregate_bitmap.clone(),
                    raw_ids: tax_raw_ids,
                    children: current_children_clean,
                }],
                aggregate_bitmap,
                aggregate_files,
                aggregate_raw_ids,
            ))
        }
    }
}

/// 装配期同父重挂后的同名兄弟归并与排序（同步合并 `file_bm` 与 `raw_ids` 位图）
fn dedup_and_sort_assembled_children(children: &mut Vec<AssembledNode>, include_files: bool) {
    if children.is_empty() {
        return;
    }
    let taken = std::mem::take(children);
    let mut merged: BTreeMap<String, (AssembledNode, usize)> = BTreeMap::new();
    for item in taken {
        let key = if !item.node.name.trim().is_empty() {
            item.node.name.trim().to_string()
        } else {
            item.node.code.clone()
        };
        if let Some(existing) = merged.get_mut(&key) {
            existing.0.raw_ids |= &item.raw_ids;
            if include_files {
                existing.0.file_bm |= &item.file_bm;
                let mut set: HashSet<String> = existing.0.node.files.iter().cloned().collect();
                set.extend(item.node.files);
                existing.0.node.file_count = set.len();
                let mut sorted: Vec<String> = set.into_iter().collect();
                sorted.sort();
                existing.0.node.files = sorted;
            } else {
                if item.file_bm.is_empty() {
                    existing.1 = existing.1.saturating_add(item.node.file_count);
                } else {
                    existing.0.file_bm |= &item.file_bm;
                }
                existing.0.node.file_count = (existing.0.file_bm.len() as usize).saturating_add(existing.1);
                existing.0.node.files.clear();
            }
            existing.0.children.extend(item.children);
        } else {
            let extra = if item.file_bm.is_empty() { item.node.file_count } else { 0 };
            merged.insert(key, (item, extra));
        }
    }
    let mut out: Vec<AssembledNode> = merged
        .into_values()
        .map(|(mut item, _)| {
            dedup_and_sort_assembled_children(&mut item.children, include_files);
            item
        })
        .collect();
    out.sort_by(|a, b| {
        let order_a = if a.node.sort_order > 0 { a.node.sort_order } else { i64::MAX };
        let order_b = if b.node.sort_order > 0 { b.node.sort_order } else { i64::MAX };
        if order_a != order_b {
            order_a.cmp(&order_b)
        } else {
            a.node.code.cmp(&b.node.code)
        }
    });
    *children = out;
}

/// 同父重挂后单趟后序归并同名兄弟节点并保持 `sort_order -> code` 确定性排序（供单元测试与外部调用）
#[cfg(test)]
pub(super) fn dedup_and_sort_children(children: &mut Vec<TaxonomyNode>, include_files: bool) {
    if children.is_empty() {
        return;
    }
    let taken = std::mem::take(children);
    let mut merged: BTreeMap<String, TaxonomyNode> = BTreeMap::new();
    for node in taken {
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
        } else {
            merged.insert(key, node);
        }
    }
    let mut out: Vec<TaxonomyNode> = merged
        .into_values()
        .map(|mut node| {
            dedup_and_sort_children(&mut node.children, include_files);
            node
        })
        .collect();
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

/// 单趟将 `AssembledNode` 森林物化为 `TaxonomyNode`，并按需生成最小前缀覆盖 `code_paths`：
/// 1. 99%+ 未变异节点经 `RoaringBitmap ==` 快路径 O(1) 判定与逻辑 `code_path` 完全等价，零字符串分配、不输出 `code_paths`；
/// 2. 经副码归一、提权、兄弟合并或子树拒绝裁剪的节点，使用 `RoaringBitmap::is_subset` 寻找最短安全前缀（非根节点禁止压缩至深度 1 根维度），
///    输出去重有序的物理 `code_paths`，确保 Desktop 点击筛选 100% 命中 `file_count` 对应的文件。
pub(super) fn finalize_assembled_nodes(
    nodes: Vec<AssembledNode>,
    raw_paths_table: &[String],
    active_prefix_index: &HashMap<String, roaring::RoaringBitmap>,
    is_root_level: bool,
) -> Vec<TaxonomyNode> {
    let min_prefix_depth = if is_root_level { 1 } else { 2 };
    let mut out = Vec::with_capacity(nodes.len());

    for mut item in nodes {
        item.node.children = finalize_assembled_nodes(
            item.children,
            raw_paths_table,
            active_prefix_index,
            false,
        );

        if !item.raw_ids.is_empty() {
            // 快路径：逻辑 code_path 与物理前缀位图完全等价 -> 零字符串分配、零载荷膨胀
            let matches_logical = item
                .node
                .code_path
                .as_deref()
                .and_then(|cp| active_prefix_index.get(cp))
                .map_or(false, |matched| matched == &item.raw_ids);

            if !matches_logical {
                let mut compressed: BTreeSet<String> = BTreeSet::new();
                for raw_id in item.raw_ids.iter() {
                    let Some(raw_path) = raw_paths_table.get(raw_id as usize) else {
                        continue;
                    };
                    let mut chosen: Option<String> = None;
                    let mut prefix = String::with_capacity(raw_path.len());
                    let mut depth = 0usize;
                    for seg in raw_path.split('/').filter(|s| !s.is_empty()) {
                        depth += 1;
                        prefix.push('/');
                        prefix.push_str(seg);
                        if depth < min_prefix_depth {
                            continue;
                        }
                        if let Some(sub_bm) = active_prefix_index.get(&prefix) {
                            if sub_bm.is_subset(&item.raw_ids) {
                                chosen = Some(prefix.clone());
                                break;
                            }
                        }
                    }
                    compressed.insert(chosen.unwrap_or_else(|| raw_path.clone()));
                }

                // 若压缩结果恰好等价于单个逻辑 code_path，仍保持为空避免冗余
                let is_redundant = compressed.len() == 1
                    && item
                        .node
                        .code_path
                        .as_deref()
                        .map_or(false, |cp| compressed.contains(cp));
                if !is_redundant {
                    item.node.code_paths = compressed.into_iter().collect();
                }
            }
        }

        out.push(item.node);
    }

    out
}

/// 递归统计树节点总数
pub(super) fn count_nodes(nodes: &[TaxonomyNode]) -> usize {
    let mut count = nodes.len();
    for node in nodes {
        count += count_nodes(&node.children);
    }
    count
}
