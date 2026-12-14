use axum::{
    extract::{Query, State},
    Json,
};
use std::sync::atomic::Ordering;
use crate::AppState;
use super::types::*;
use super::pool::{
    current_pack_epoch, global_pack_lookup_cache, invalidate_semantic_pack_cache,
    normalize_db_path_key, normalize_dir_prefix_key, PackCacheIdentity, TaxonomyTreeCacheKey,
};
use super::tree_fast::query_taxonomy_tree_fast_with_cache;
use super::tree_query::*;
use super::alias_query::*;
use super::inspect::*;

/// 获取分类树：GET /api/v1/taxonomy/tree?locale={locale}&root={root}&showMissing={bool}
pub async fn taxonomy_tree_handler(
    State(state): State<AppState>,
    Query(query): Query<TaxonomyTreeQuery>,
) -> Json<TaxonomyTreeResponse> {
    let locale = query.locale.unwrap_or_else(|| "zh-CN".to_string());
    let root_filter = query.root;
    let explicit_db_path = query.db_path.map(std::path::PathBuf::from);
    let include_files = query.include_files.unwrap_or(false);
    let workspace_id = query.workspace_id;
    let directory_prefix = query.directory_prefix;
    let show_missing = query.show_missing.unwrap_or(true);

    let locale_for_err = locale.clone();
    let res = tokio::task::spawn_blocking(move || {
        let master_db_path = explicit_db_path.or_else(|| {
            state.master_db_path.lock().ok().and_then(|opt| opt.clone())
        });

        // 优先走 Windows 安全只读连接池 + 防 ABA LRU 缓存（Spec §2.1 & §3.3）
        if let Some(ref path) = master_db_path {
            if path.exists() {
                let norm_master_db_path = normalize_db_path_key(path);
                let norm_dir_prefix = normalize_dir_prefix_key(directory_prefix.as_deref());
                let policy_revision = state.policy_revision.load(Ordering::SeqCst);

                return state.taxonomy_read_pool.with_readonly_conn(
                    path,
                    |master_conn, conn_epoch, master_data_version| {
                        let cache_key = TaxonomyTreeCacheKey {
                            norm_master_db_path: norm_master_db_path.clone(),
                            conn_epoch,
                            master_data_version,
                            policy_revision,
                            locale: locale.clone(),
                            root_filter: root_filter.clone(),
                            workspace_id,
                            norm_dir_prefix: norm_dir_prefix.clone(),
                            include_files,
                            show_missing,
                        };
                        if let Some(cached) = state.taxonomy_tree_cache.get(&cache_key) {
                            return Ok(cached);
                        }
                        let pack_epoch = current_pack_epoch();
                        let resp = state.omw.with_conn(|pack_conn| {
                            let pack_cache = PackCacheIdentity::from_conn(pack_conn, pack_epoch)
                                .map(|id| (global_pack_lookup_cache(), id));
                            query_taxonomy_tree_fast_with_cache(
                                pack_conn,
                                &locale,
                                root_filter.as_deref(),
                                master_conn,
                                include_files,
                                workspace_id,
                                directory_prefix.as_deref(),
                                show_missing,
                                pack_cache,
                            )
                        })?;
                        state.taxonomy_tree_cache.insert(cache_key, resp.clone());
                        Ok(resp)
                    },
                );
            }
        }

        state.omw.with_conn(|conn| {
            query_taxonomy_tree(
                conn,
                &locale,
                root_filter.as_deref(),
                master_db_path.as_deref(),
                include_files,
                workspace_id,
                directory_prefix.as_deref(),
                show_missing,
            )
        })
    })
    .await;

    match res {
        Ok(Ok(tree)) => Json(tree),
        Ok(Err(err)) => {
            tracing::warn!("[taxonomy_tree_handler] 查询分类树异常或未就绪: {err}");
            Json(TaxonomyTreeResponse {
                locale: locale_for_err,
                root_nodes: Vec::new(),
                total_nodes: 0,
            })
        }
        Err(join_err) => {
            tracing::warn!("[taxonomy_tree_handler] 后台任务异常终止: {join_err}");
            Json(TaxonomyTreeResponse {
                locale: locale_for_err,
                root_nodes: Vec::new(),
                total_nodes: 0,
            })
        }
    }
}

/// 主动释放并 Drop 主库只读连接：POST /api/v1/taxonomy/release-db
pub async fn taxonomy_release_db_handler(
    State(state): State<AppState>,
    payload: Option<Json<ReleaseDbRequest>>,
) -> Json<ReleaseDbResponse> {
    let target_path = payload
        .and_then(|Json(req)| req.db_path)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from);
    let released = state.taxonomy_read_pool.release(target_path.as_deref());
    invalidate_semantic_pack_cache();
    tracing::info!(
        "[taxonomy_release_db_handler] 已主动释放主库只读连接: target={:?}, released={}",
        target_path,
        released
    );
    Json(ReleaseDbResponse {
        success: true,
        released,
    })
}

/// 获取多语言别名字典：GET /api/v1/taxonomy/aliases?locale={locale}&source={source}&codes={codes}
pub async fn taxonomy_aliases_handler(
    State(state): State<AppState>,
    Query(query): Query<TaxonomyAliasesQuery>,
) -> Json<Vec<TagAliasRow>> {
    let locale = query
        .locale
        .or_else(|| state.config.lock().ok().and_then(|c| c.language.clone()))
        .unwrap_or_else(|| "zh-CN".to_string());
    let source = query.source.clone();
    let codes = query.codes.clone();
    let prefix = query.prefix.clone();

    let res = tokio::task::spawn_blocking(move || {
        state.omw.with_conn(|conn| {
            query_tag_alias_rows(
                conn,
                &locale,
                source.as_deref(),
                codes.as_deref(),
                prefix.as_deref(),
            )
        })
    })
    .await;

    match res {
        Ok(Ok(rows)) => Json(rows),
        Ok(Err(err)) => {
            tracing::warn!("[taxonomy_aliases_handler] 查询别名映射异常或未就绪: {err}");
            Json(Vec::new())
        }
        Err(join_err) => {
            tracing::warn!("[taxonomy_aliases_handler] 后台任务异常终止: {join_err}");
            Json(Vec::new())
        }
    }
}

/// 受控标签鉴别与祖先闭包判定端点: POST /api/v1/taxonomy/inspect-tag
pub async fn taxonomy_inspect_tag_handler(
    State(state): State<AppState>,
    Json(req): Json<InspectTagBatchRequest>,
) -> Json<InspectTagBatchResponse> {
    let locale = req
        .language
        .or_else(|| state.config.lock().ok().and_then(|c| c.language.clone()))
        .unwrap_or_else(|| "zh-CN".to_string());
    let items = req.items;

    let res = tokio::task::spawn_blocking(move || {
        state.omw.with_conn(move |conn| {
            inspect_tags_batch(conn, &items, &locale)
        })
    })
    .await;

    match res {
        Ok(Ok(results)) => Json(InspectTagBatchResponse {
            success: true,
            results,
        }),
        Ok(Err(err)) => {
            tracing::warn!("[taxonomy_inspect_tag_handler] 鉴别标签异常: {err}");
            Json(InspectTagBatchResponse {
                success: false,
                results: Vec::new(),
            })
        }
        Err(join_err) => {
            tracing::warn!("[taxonomy_inspect_tag_handler] 后台任务异常终止: {join_err}");
            Json(InspectTagBatchResponse {
                success: false,
                results: Vec::new(),
            })
        }
    }
}

pub async fn fast_recognize_handler(
    State(state): State<AppState>,
    Json(ctx): Json<omni_pro::text::FastRecognizeContext>,
) -> Json<omni_pro::text::FastRecognizeResponse> {
    let res = tokio::task::spawn_blocking(move || {
        let embedder = omni_pro::text::BekkoEmbedder::new();

        let vector_table_ref = crate::global_text_vector_table_arc();

        match state.omw.with_conn(|conn| {
            Ok(omni_pro::text::FastTagRecognizer::recognize(
                &ctx,
                Some(conn),
                vector_table_ref.as_deref(),
                &embedder,
            ))
        }) {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!("[fast_recognize_handler] 数据库离线或任务异常，执行降级纯文本识别: {err}");
                omni_pro::text::FastTagRecognizer::recognize(
                    &ctx,
                    None,
                    vector_table_ref.as_deref(),
                    &embedder,
                )
            }
        }
    })
    .await;

    match res {
        Ok(outcome) => Json(outcome),
        Err(join_err) => {
            tracing::warn!("[fast_recognize_handler] 后台任务异常终止: {join_err}");
            Json(omni_pro::text::FastRecognizeResponse {
                tags: Vec::new(),
                elapsed_ms: 0.0,
                total_candidates: 0,
            })
        }
    }
}
