//! HTTP Axum handlers for `ClusterPrewarmSession`.
//!
//! The proprietary bounded state machine, i8 quantization, TTL sweeping, and
//! `derive_jit_text` logic live in `omni_pro::cluster_prewarm`.

use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;

pub use omni_pro::cluster_prewarm::{
    dequantize_i8_to_f32, derive_jit_text, estimate_entry_bytes, global_session_manager,
    hash_jit_text, quantize_f32_to_i8, ClusterPrewarmSessionManager, InFlightGuard,
    SessionEntry, SessionError, SessionStatus, MAX_SESSION_BYTES, MAX_SESSION_ITEMS,
    MAX_SESSION_LIFETIME_SECS, SESSION_IDLE_TTL_SECS, SESSION_JIT_CHUNK_SIZE,
};

use crate::{
    fit_embedding_to_dim, normalize_embedding_dim, AppState, SearchClusterResponse,
};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCreateRequest {
    #[serde(default)]
    pub embedding_profile: Option<String>,
    #[serde(default)]
    pub embedding_dim: Option<usize>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCreateResponse {
    pub success: bool,
    pub session_id: String,
    pub epoch: u64,
    pub embedding_profile: String,
    pub embedding_dim: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterSessionAppendItem {
    pub file_id: i64,
    #[serde(flatten)]
    pub document: omni_pro::search::ClusterDocument,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionAppendRequest {
    pub session_id: String,
    #[serde(default)]
    pub epoch: Option<u64>,
    pub items: Vec<ClusterSessionAppendItem>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionAppendResponse {
    pub success: bool,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub epoch: Option<u64>,
    pub appended_count: usize,
    pub total_count: usize,
    pub approx_bytes: usize,
    pub unprocessed_file_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRunRequest {
    pub session_id: String,
    #[serde(default)]
    pub epoch: Option<u64>,
    #[serde(default)]
    pub expected_count: Option<usize>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub prompt_embedding: Option<Vec<f32>>,
    #[serde(default)]
    pub max_depth: Option<usize>,
    #[serde(default)]
    pub max_root_directories: Option<usize>,
    #[serde(default)]
    pub max_subdirectories: Option<usize>,
    #[serde(default)]
    pub distance_threshold: Option<f32>,
    #[serde(default)]
    pub coarse_distance_threshold: Option<f32>,
    #[serde(default)]
    pub max_leaf_size: Option<usize>,
    #[serde(default)]
    pub similarity_floor: Option<f32>,
    #[serde(default)]
    pub similarity_step: Option<f32>,
    #[serde(default)]
    pub clustering_mode: Option<omni_pro::search::ClusteringMode>,
    #[serde(default)]
    pub include_attribute_keywords: bool,
    #[serde(default)]
    pub banned_naming_lemmas: Vec<String>,
    #[serde(default)]
    pub min_cluster_size: Option<usize>,
    #[serde(default)]
    pub disable_keyword_jaccard: bool,
    #[serde(default)]
    pub allow_single_fallback_cluster: bool,
    #[serde(default)]
    pub enable_mean_centering: bool,
    #[serde(default)]
    pub naming_strategy: Option<String>,
    #[serde(default)]
    pub constraints: Option<omni_pro::search::ClusterConstraints>,
    #[serde(default)]
    pub enable_guarded_absorption: bool,
    #[serde(default)]
    pub guarded_absorption_min_similarity: Option<f32>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDeleteResponse {
    pub success: bool,
    pub deleted: bool,
}

/// POST /api/search/cluster/session/create
pub async fn cluster_session_create_handler(
    State(state): State<AppState>,
    Json(req): Json<SessionCreateRequest>,
) -> (StatusCode, Json<SessionCreateResponse>) {
    let (configured_profile, configured_mrl) = {
        let cfg = state.config.lock().unwrap();
        (cfg.embedding_profile.clone(), cfg.mrl_dimension)
    };
    let active_profile = req
        .embedding_profile
        .filter(|p| !p.trim().is_empty())
        .unwrap_or(configured_profile);
    let target_dim = normalize_embedding_dim(&active_profile, req.embedding_dim, configured_mrl);

    if !omni_pro::cluster_prewarm::is_supported() {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(SessionCreateResponse {
                success: false,
                session_id: String::new(),
                epoch: 0,
                embedding_profile: active_profile,
                embedding_dim: target_dim,
            }),
        );
    }

    let (session_id, epoch) =
        global_session_manager().create_session(active_profile.clone(), target_dim);

    (
        StatusCode::OK,
        Json(SessionCreateResponse {
            success: true,
            session_id,
            epoch,
            embedding_profile: active_profile,
            embedding_dim: target_dim,
        }),
    )
}

/// POST /api/search/cluster/session/append
pub async fn cluster_session_append_handler(
    State(state): State<AppState>,
    Json(req): Json<SessionAppendRequest>,
) -> (StatusCode, Json<SessionAppendResponse>) {
    let mgr = global_session_manager();
    let session_id = req.session_id.clone();

    let (profile, target_dim, epoch, in_flight_guard, cancel_flag, existing_hashes) =
        match mgr.begin_append(&session_id, req.epoch) {
            Ok(ctx) => ctx,
            Err(SessionError::Unsupported) => {
                return (
                    StatusCode::NOT_IMPLEMENTED,
                    Json(SessionAppendResponse {
                        success: false,
                        session_id,
                        epoch: req.epoch,
                        appended_count: 0,
                        total_count: 0,
                        approx_bytes: 0,
                        unprocessed_file_ids: req.items.iter().map(|i| i.file_id).collect(),
                        error_code: Some("CLUSTER_SESSION_UNSUPPORTED".to_string()),
                        error: Some("Open-core mode: cluster prewarm session requires omni-pro".to_string()),
                    }),
                );
            }
            Err(SessionError::Expired) => {
                return (
                    StatusCode::GONE,
                    Json(SessionAppendResponse {
                        success: false,
                        session_id,
                        epoch: req.epoch,
                        appended_count: 0,
                        total_count: 0,
                        approx_bytes: 0,
                        unprocessed_file_ids: req.items.iter().map(|i| i.file_id).collect(),
                        error_code: Some("SESSION_EXPIRED".to_string()),
                        error: Some("聚类会话已过期或不存在".to_string()),
                    }),
                );
            }
            Err(_) => {
                return (
                    StatusCode::CONFLICT,
                    Json(SessionAppendResponse {
                        success: false,
                        session_id,
                        epoch: req.epoch,
                        appended_count: 0,
                        total_count: 0,
                        approx_bytes: 0,
                        unprocessed_file_ids: req.items.iter().map(|i| i.file_id).collect(),
                        error_code: Some("SESSION_MISMATCH".to_string()),
                        error: Some("聚类会话世代或状态不匹配".to_string()),
                    }),
                );
            }
        };

    let vector = state.vector.clone();
    let items = req.items;
    let is_gemma = profile.contains("gemma");
    let allowed_encoders: &[u8] = if is_gemma {
        omni_pro::vector_engine::encoder_id::GEMMA_ALLOWED
    } else {
        omni_pro::vector_engine::encoder_id::CLASSIC_384_ALLOWED
    };

    let work_res = tokio::task::spawn_blocking(move || {
        let _guard = in_flight_guard;
        let mut ready_entries: Vec<SessionEntry> = Vec::with_capacity(items.len());
        let mut jit_pending: Vec<(i64, omni_pro::search::ClusterDocument, String, u64)> = Vec::new();
        let mut unprocessed_file_ids: Vec<i64> = Vec::new();

        for item in items {
            if cancel_flag.load(Ordering::SeqCst) {
                unprocessed_file_ids.push(item.file_id);
                continue;
            }
            let mut doc = item.document;
            let text_to_embed = derive_jit_text(&doc);
            let text_hash = hash_jit_text(&profile, target_dim, &text_to_embed);

            if existing_hashes.get(&item.file_id).copied() == Some(text_hash) {
                continue;
            }

            let embedding_text = doc
                .embedding_text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let prefer_text = doc.prefer_embedding_text && embedding_text.is_some();

            let mut resolved_vec: Option<Vec<f32>> = None;
            if !prefer_text {
                if doc.embedding.len() == target_dim {
                    resolved_vec = Some(std::mem::take(&mut doc.embedding));
                } else if let Some(vec) =
                    vector.get_vector(&doc.fingerprint, target_dim, Some(allowed_encoders))
                {
                    resolved_vec = Some(vec);
                }
            }

            if let Some(vec) = resolved_vec {
                doc.embedding = Vec::new();
                let (qvec, scale) = quantize_f32_to_i8(&vec);
                let approx_bytes = estimate_entry_bytes(&doc, qvec.len());
                ready_entries.push(SessionEntry {
                    file_id: item.file_id,
                    doc_meta: doc,
                    text_hash,
                    quantized_vec: qvec,
                    scale,
                    approx_bytes,
                });
            } else {
                doc.embedding = Vec::new();
                jit_pending.push((item.file_id, doc, text_to_embed, text_hash));
            }
        }

        let bekko = if !is_gemma && !jit_pending.is_empty() {
            Some(omni_pro::text::BekkoEmbedder::new())
        } else {
            None
        };

        for chunk in jit_pending.chunks(SESSION_JIT_CHUNK_SIZE) {
            if cancel_flag.load(Ordering::SeqCst) {
                for (fid, _, _, _) in chunk {
                    unprocessed_file_ids.push(*fid);
                }
                continue;
            }
            if is_gemma {
                let text_refs: Vec<&str> = chunk.iter().map(|(_, _, t, _)| t.as_str()).collect();
                match omni_pro::OmniVisionEngine::encode_gemma_sentences_cancellable(
                    &text_refs,
                    target_dim,
                    Some(cancel_flag.as_ref()),
                    None,
                ) {
                    Ok(vecs) if vecs.len() == chunk.len() => {
                        for ((fid, doc, _, text_hash), vec_opt) in chunk.iter().zip(vecs.into_iter()) {
                            if let Some(vec) = vec_opt {
                                let (qvec, scale) = quantize_f32_to_i8(&vec);
                                let approx_bytes = estimate_entry_bytes(doc, qvec.len());
                                ready_entries.push(SessionEntry {
                                    file_id: *fid,
                                    doc_meta: doc.clone(),
                                    text_hash: *text_hash,
                                    quantized_vec: qvec,
                                    scale,
                                    approx_bytes,
                                });
                            } else {
                                unprocessed_file_ids.push(*fid);
                            }
                        }
                    }
                    _ => {
                        for (fid, _, _, _) in chunk {
                            unprocessed_file_ids.push(*fid);
                        }
                    }
                }
            } else {
                for (fid, doc, text, text_hash) in chunk {
                    if cancel_flag.load(Ordering::SeqCst) {
                        unprocessed_file_ids.push(*fid);
                        continue;
                    }
                    match bekko.as_ref().and_then(|b| b.embed(text).ok()) {
                        Some(vec) => {
                            let (qvec, scale) = quantize_f32_to_i8(&vec);
                            let approx_bytes = estimate_entry_bytes(doc, qvec.len());
                            ready_entries.push(SessionEntry {
                                file_id: *fid,
                                doc_meta: doc.clone(),
                                text_hash: *text_hash,
                                quantized_vec: qvec,
                                scale,
                                approx_bytes,
                            });
                        }
                        None => {
                            unprocessed_file_ids.push(*fid);
                        }
                    }
                }
            }
        }

        (ready_entries, unprocessed_file_ids)
    })
    .await;

    let (ready_entries, unprocessed_file_ids) = match work_res {
        Ok(pair) => pair,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(SessionAppendResponse {
                    success: false,
                    session_id,
                    epoch: Some(epoch),
                    appended_count: 0,
                    total_count: 0,
                    approx_bytes: 0,
                    unprocessed_file_ids: Vec::new(),
                    error_code: Some("APPEND_INTERNAL_ERROR".to_string()),
                    error: Some(err.to_string()),
                }),
            );
        }
    };

    match mgr.commit_append_entries(&session_id, epoch, ready_entries) {
        Ok((appended_count, total_count, approx_bytes)) => (
            StatusCode::OK,
            Json(SessionAppendResponse {
                success: true,
                session_id,
                epoch: Some(epoch),
                appended_count,
                total_count,
                approx_bytes,
                unprocessed_file_ids,
                error_code: None,
                error: None,
            }),
        ),
        Err(SessionError::CapacityExceeded {
            current_items,
            current_bytes,
        }) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(SessionAppendResponse {
                success: false,
                session_id,
                epoch: Some(epoch),
                appended_count: 0,
                total_count: current_items,
                approx_bytes: current_bytes,
                unprocessed_file_ids,
                error_code: Some("SESSION_CAPACITY_EXCEEDED".to_string()),
                error: Some("超出单次聚类会话容量上限".to_string()),
            }),
        ),
        Err(SessionError::Expired) => (
            StatusCode::GONE,
            Json(SessionAppendResponse {
                success: false,
                session_id,
                epoch: Some(epoch),
                appended_count: 0,
                total_count: 0,
                approx_bytes: 0,
                unprocessed_file_ids,
                error_code: Some("SESSION_EXPIRED".to_string()),
                error: Some("聚类会话已过期".to_string()),
            }),
        ),
        Err(_) => (
            StatusCode::CONFLICT,
            Json(SessionAppendResponse {
                success: false,
                session_id,
                epoch: Some(epoch),
                appended_count: 0,
                total_count: 0,
                approx_bytes: 0,
                unprocessed_file_ids,
                error_code: Some("SESSION_MISMATCH".to_string()),
                error: Some("聚类会话世代或状态不匹配".to_string()),
            }),
        ),
    }
}

/// POST /api/search/cluster/session/run
pub async fn cluster_session_run_handler(
    State(state): State<AppState>,
    Json(req): Json<SessionRunRequest>,
) -> Response {
    let mgr = global_session_manager();
    let session_id = req.session_id.clone();

    if let Some(cached_val) = mgr.get_completed_result(&session_id) {
        return (StatusCode::OK, Json(cached_val)).into_response();
    }

    let run_lock_arc = mgr.run_lock();
    if run_lock_arc.try_lock().is_err() {
        if let Err(SessionError::RunInProgress) =
            mgr.begin_run(&session_id, req.epoch, req.expected_count)
        {
            return (
                StatusCode::ACCEPTED,
                Json(SearchClusterResponse {
                    success: false,
                    result: None,
                    cache_key: None,
                    cache_hit: None,
                    cache_miss: None,
                    skipped: None,
                    reason: Some("RUN_IN_PROGRESS".to_string()),
                    gemma_text_state: None,
                    partial_timeout: None,
                    jit_progress: None,
                    error: Some("RUN_IN_PROGRESS".to_string()),
                }),
            )
                .into_response();
        }
        return (
            StatusCode::CONFLICT,
            Json(SearchClusterResponse {
                success: false,
                result: None,
                cache_key: None,
                cache_hit: None,
                cache_miss: None,
                skipped: None,
                reason: Some("RUN_BUSY".to_string()),
                gemma_text_state: None,
                partial_timeout: None,
                jit_progress: None,
                error: Some("RUN_BUSY".to_string()),
            }),
        )
            .into_response();
    }

    let (epoch, profile, target_dim, entries, in_flight_guard, cancel_flag) =
        match mgr.begin_run(&session_id, req.epoch, req.expected_count) {
            Ok(ctx) => ctx,
            Err(SessionError::Unsupported) => {
                return (
                    StatusCode::NOT_IMPLEMENTED,
                    Json(SearchClusterResponse {
                        success: false,
                        result: None,
                        cache_key: None,
                        cache_hit: None,
                        cache_miss: None,
                        skipped: None,
                        reason: Some("CLUSTER_SESSION_UNSUPPORTED".to_string()),
                        gemma_text_state: None,
                        partial_timeout: None,
                        jit_progress: None,
                        error: Some("Open-core mode: cluster prewarm session requires omni-pro".to_string()),
                    }),
                )
                    .into_response();
            }
            Err(SessionError::Expired) => {
                return (
                    StatusCode::GONE,
                    Json(SearchClusterResponse {
                        success: false,
                        result: None,
                        cache_key: None,
                        cache_hit: None,
                        cache_miss: None,
                        skipped: None,
                        reason: Some("SESSION_EXPIRED".to_string()),
                        gemma_text_state: None,
                        partial_timeout: None,
                        jit_progress: None,
                        error: Some("SESSION_EXPIRED".to_string()),
                    }),
                )
                    .into_response();
            }
            Err(SessionError::RunInProgress) => {
                return (
                    StatusCode::ACCEPTED,
                    Json(SearchClusterResponse {
                        success: false,
                        result: None,
                        cache_key: None,
                        cache_hit: None,
                        cache_miss: None,
                        skipped: None,
                        reason: Some("RUN_IN_PROGRESS".to_string()),
                        gemma_text_state: None,
                        partial_timeout: None,
                        jit_progress: None,
                        error: Some("RUN_IN_PROGRESS".to_string()),
                    }),
                )
                    .into_response();
            }
            Err(err) => {
                return (
                    StatusCode::CONFLICT,
                    Json(SearchClusterResponse {
                        success: false,
                        result: None,
                        cache_key: None,
                        cache_hit: None,
                        cache_miss: None,
                        skipped: None,
                        reason: Some(format!("{:?}", err)),
                        gemma_text_state: None,
                        partial_timeout: None,
                        jit_progress: None,
                        error: Some("SESSION_MISMATCH".to_string()),
                    }),
                )
                    .into_response();
            }
        };

    let search = state.search.clone();
    let is_gemma = profile.contains("gemma");
    let session_id_for_task = session_id.clone();

    let run_res = crate::compute_pools::cluster_compute_pool()
        .spawn(move || -> anyhow::Result<SearchClusterResponse> {
        let _in_flight = in_flight_guard;
        if cancel_flag.load(Ordering::SeqCst) {
            anyhow::bail!("SESSION_CANCELLED");
        }
        let _run_guard = run_lock_arc.lock().unwrap();
        if cancel_flag.load(Ordering::SeqCst) {
            anyhow::bail!("SESSION_CANCELLED");
        }

        let mut docs: Vec<omni_pro::search::ClusterDocument> = Vec::with_capacity(entries.len());
        for entry in entries {
            let mut doc = entry.doc_meta;
            doc.embedding = dequantize_i8_to_f32(&entry.quantized_vec, entry.scale);
            docs.push(doc);
        }

        if docs.len() < 2 {
            anyhow::bail!("有效向量文档不足 2 份，无法执行聚类");
        }

        let prompt_emb = match (req.prompt_embedding, req.prompt.as_deref()) {
            (Some(emb), _) => fit_embedding_to_dim(emb, target_dim),
            (None, Some(p)) if !p.trim().is_empty() => {
                let encoded = if is_gemma {
                    omni_pro::OmniVisionEngine::encode_gemma_text(p)
                } else {
                    omni_pro::text::BekkoEmbedder::new().embed(p)
                };
                encoded.ok().and_then(|v| fit_embedding_to_dim(v, target_dim))
            }
            _ => None,
        };

        let defaults = omni_pro::search::ClusterTreeOptions::default();
        let cluster_options = omni_pro::search::ClusterTreeOptions {
            max_depth: req.max_depth.unwrap_or(defaults.max_depth),
            max_root_directories: req
                .max_root_directories
                .unwrap_or(defaults.max_root_directories),
            max_subdirectories: req
                .max_subdirectories
                .unwrap_or(defaults.max_subdirectories),
            distance_threshold: req
                .distance_threshold
                .unwrap_or(defaults.distance_threshold),
            coarse_distance_threshold: req.coarse_distance_threshold,
            max_leaf_size: req.max_leaf_size.unwrap_or(defaults.max_leaf_size),
            similarity_floor: req.similarity_floor.unwrap_or(defaults.similarity_floor),
            similarity_step: req.similarity_step.unwrap_or(defaults.similarity_step),
            clustering_mode: req.clustering_mode.unwrap_or_default(),
            include_attribute_keywords: req.include_attribute_keywords,
            banned_naming_lemmas: req.banned_naming_lemmas,
            min_cluster_size: req.min_cluster_size,
            disable_keyword_jaccard: req.disable_keyword_jaccard,
            allow_single_fallback_cluster: req.allow_single_fallback_cluster,
            enable_mean_centering: req.enable_mean_centering,
            naming_strategy: req.naming_strategy,
            constraints: req.constraints,
            enable_guarded_absorption: req.enable_guarded_absorption,
            guarded_absorption_min_similarity: req.guarded_absorption_min_similarity,
        };

        let result = search.cluster_with_options_cancellable(
            &docs,
            prompt_emb.as_deref(),
            cluster_options,
            Some(cancel_flag.as_ref()),
        )?;
        drop(docs);

        let resp = SearchClusterResponse {
            success: true,
            result: Some(result),
            cache_key: None,
            cache_hit: Some(false),
            cache_miss: Some(false),
            skipped: None,
            reason: None,
            gemma_text_state: None,
            partial_timeout: None,
            jit_progress: None,
            error: None,
        };

        if let Ok(val) = serde_json::to_value(&resp) {
            global_session_manager().finish_run_completed(&session_id_for_task, epoch, val);
        }
        Ok(resp)
    })
    .await;

    match run_res {
        Ok(Ok(resp)) => (StatusCode::OK, Json(resp)).into_response(),
        Ok(Err(err)) => {
            let err_str = err.to_string();
            let cancelled =
                err_str.contains("SESSION_CANCELLED") || err_str.contains("CLUSTER_CANCELLED");
            mgr.finish_run_failed(&session_id, epoch, cancelled);
            (
                if cancelled {
                    StatusCode::GONE
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                },
                Json(SearchClusterResponse {
                    success: false,
                    result: None,
                    cache_key: None,
                    cache_hit: None,
                    cache_miss: None,
                    skipped: None,
                    reason: Some(if cancelled {
                        "SESSION_CANCELLED".to_string()
                    } else {
                        "CLUSTER_RUN_ERROR".to_string()
                    }),
                    gemma_text_state: None,
                    partial_timeout: None,
                    jit_progress: None,
                    error: Some(err.to_string()),
                }),
            )
                .into_response()
        }
        Err(join_err) => {
            mgr.finish_run_failed(&session_id, epoch, false);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(SearchClusterResponse {
                    success: false,
                    result: None,
                    cache_key: None,
                    cache_hit: None,
                    cache_miss: None,
                    skipped: None,
                    reason: Some("CLUSTER_RUN_PANIC".to_string()),
                    gemma_text_state: None,
                    partial_timeout: None,
                    jit_progress: None,
                    error: Some(join_err.to_string()),
                }),
            )
                .into_response()
        }
    }
}

/// DELETE /api/search/cluster/session/:id
pub async fn cluster_session_delete_handler(
    AxumPath(session_id): AxumPath<String>,
) -> (StatusCode, Json<SessionDeleteResponse>) {
    let deleted = global_session_manager().delete_session(&session_id);
    (
        StatusCode::OK,
        Json(SessionDeleteResponse {
            success: true,
            deleted,
        }),
    )
}
