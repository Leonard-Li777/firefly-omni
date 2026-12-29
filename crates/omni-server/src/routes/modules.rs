//! routes/modules.rs — 统一模块休眠与状态对账端点 (spec §3.4.2)

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};

use crate::cpu_engine::types::SessionLifecycle;
use crate::AppState;

/// 严格受控可休眠模块白名单 (对齐 TS 端 HIBERNATABLE_TARGET_CATALOG)
pub const HIBERNATABLE_MODULE_IDS: &[&str] = &[
    "pocket-cpu-int8-onnx",
    "asr-sensevoice-onnx",
    "tts-m5-onnx",
    "tts-moss-onnx",
];

// 各模块预估内存释放字节数（对齐 TS 端 HIBERNATABLE_TARGET_CATALOG）
const POCKET_CPU_RELEASED_BYTES: u64 = 380 * 1024 * 1024;
const ASR_SENSEVOICE_RELEASED_BYTES: u64 = 250 * 1024 * 1024;
const TTS_M5_RELEASED_BYTES: u64 = 315 * 1024 * 1024;
const TTS_MOSS_RELEASED_BYTES: u64 = 450 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct ModuleDrainQuery {
    pub wait_drain_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleDrainResponse {
    pub success: bool,
    pub status: String,
    pub released_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleLoadResponse {
    pub success: bool,
    pub status: String,
    pub loaded: bool,
    pub resident_bytes: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleErrorResponse {
    pub success: bool,
    pub error: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleStatusResponse {
    pub loaded: bool,
    pub resident_bytes: u64,
    pub service_reachable: bool,
}

fn map_module_load_error(err: String) -> (StatusCode, Json<serde_json::Value>) {
    let status = if err == "MODULE_NOT_INSTALLED" {
        StatusCode::SERVICE_UNAVAILABLE
    } else if err == "LOAD_SUPERSEDED" {
        StatusCode::CONFLICT
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    (
        status,
        Json(
            serde_json::to_value(ModuleErrorResponse {
                success: false,
                error: err,
            })
            .unwrap(),
        ),
    )
}

/// POST /v1/modules/:module_id/session 与 POST /api/v1/modules/:module_id/session
pub async fn post_module_session_handler(
    State(state): State<AppState>,
    Path(module_id): Path<String>,
) -> impl IntoResponse {
    if !HIBERNATABLE_MODULE_IDS.contains(&module_id.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                serde_json::to_value(ModuleErrorResponse {
                    success: false,
                    error: "MODULE_NOT_HIBERNATABLE".to_string(),
                })
                .unwrap(),
            ),
        );
    }

    match module_id.as_str() {
        // pocket-cpu-int8-onnx 保持 handler .await，同步权重加载已在 CpuSlot 内部下沉 spawn_blocking
        "pocket-cpu-int8-onnx" => match state.cpu_slot.preheat(false).await {
            Ok(resp) => (
                StatusCode::OK,
                Json(
                    serde_json::to_value(ModuleLoadResponse {
                        success: true,
                        status: "loaded".to_string(),
                        loaded: true,
                        resident_bytes: resp.resident_bytes,
                    })
                    .unwrap(),
                ),
            ),
            Err((code, msg)) => (
                code,
                Json(
                    serde_json::to_value(ModuleErrorResponse {
                        success: false,
                        error: msg,
                    })
                    .unwrap(),
                ),
            ),
        },
        "asr-sensevoice-onnx" => {
            let sherpa = state.sherpa.clone();
            match tokio::task::spawn_blocking(move || {
                if sherpa.is_asr_ready() {
                    return Ok(sherpa.estimated_resident_bytes().max(ASR_SENSEVOICE_RELEASED_BYTES));
                }
                if !sherpa.is_asr_installed() {
                    return Err("MODULE_NOT_INSTALLED".to_string());
                }
                if sherpa.ensure_recognizer() {
                    Ok(sherpa.estimated_resident_bytes().max(ASR_SENSEVOICE_RELEASED_BYTES))
                } else {
                    Err("ASR_LOAD_FAILED".to_string())
                }
            })
            .await
            {
                Ok(Ok(bytes)) => (
                    StatusCode::OK,
                    Json(
                        serde_json::to_value(ModuleLoadResponse {
                            success: true,
                            status: "loaded".to_string(),
                            loaded: true,
                            resident_bytes: bytes,
                        })
                        .unwrap(),
                    ),
                ),
                Ok(Err(err)) => map_module_load_error(err),
                Err(e) => map_module_load_error(format!("TASK_PANICKED: {}", e)),
            }
        }
        "tts-m5-onnx" => {
            let m5 = state.m5.clone();
            match tokio::task::spawn_blocking(move || {
                if !m5.is_installed() {
                    return Err("MODULE_NOT_INSTALLED".to_string());
                }
                m5.reset_unload_guard();
                m5.ensure_ready().map(|_| TTS_M5_RELEASED_BYTES)
            })
            .await
            {
                Ok(Ok(bytes)) => (
                    StatusCode::OK,
                    Json(
                        serde_json::to_value(ModuleLoadResponse {
                            success: true,
                            status: "loaded".to_string(),
                            loaded: true,
                            resident_bytes: bytes,
                        })
                        .unwrap(),
                    ),
                ),
                Ok(Err(err)) => map_module_load_error(err),
                Err(e) => map_module_load_error(format!("TASK_PANICKED: {}", e)),
            }
        }
        "tts-moss-onnx" => {
            let moss = state.moss.clone();
            match tokio::task::spawn_blocking(move || {
                if !moss.is_installed() {
                    return Err("MODULE_NOT_INSTALLED".to_string());
                }
                moss.reset_unload_guard();
                moss.ensure_ready().map(|_| TTS_MOSS_RELEASED_BYTES)
            })
            .await
            {
                Ok(Ok(bytes)) => (
                    StatusCode::OK,
                    Json(
                        serde_json::to_value(ModuleLoadResponse {
                            success: true,
                            status: "loaded".to_string(),
                            loaded: true,
                            resident_bytes: bytes,
                        })
                        .unwrap(),
                    ),
                ),
                Ok(Err(err)) => map_module_load_error(err),
                Err(e) => map_module_load_error(format!("TASK_PANICKED: {}", e)),
            }
        }
        _ => unreachable!(),
    }
}

/// DELETE /v1/modules/:module_id/session
pub async fn delete_module_session_handler(
    State(state): State<AppState>,
    Path(module_id): Path<String>,
    Query(query): Query<ModuleDrainQuery>,
) -> impl IntoResponse {
    if !HIBERNATABLE_MODULE_IDS.contains(&module_id.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                serde_json::to_value(ModuleErrorResponse {
                    success: false,
                    error: "MODULE_NOT_HIBERNATABLE".to_string(),
                })
                .unwrap(),
            ),
        );
    }

    match module_id.as_str() {
        "pocket-cpu-int8-onnx" => {
            let snapshot = state.cpu_slot.get_snapshot();
            let is_already_unloaded = !matches!(snapshot.lifecycle, SessionLifecycle::Ready);
            if is_already_unloaded {
                return (
                    StatusCode::OK,
                    Json(
                        serde_json::to_value(ModuleDrainResponse {
                            success: true,
                            status: "unloaded".to_string(),
                            released_bytes: 0,
                            message: Some("module_already_unloaded".to_string()),
                        })
                        .unwrap(),
                    ),
                );
            }
            let wait_ms = query.wait_drain_ms.unwrap_or(3000);
            match state.cpu_slot.hibernate(wait_ms).await {
                Ok(drain_res) => (
                    StatusCode::OK,
                    Json(
                        serde_json::to_value(ModuleDrainResponse {
                            success: true,
                            status: "unloaded".to_string(),
                            released_bytes: drain_res.released_bytes,
                            message: None,
                        })
                        .unwrap(),
                    ),
                ),
                Err((code, msg)) => (
                    code,
                    Json(
                        serde_json::to_value(ModuleErrorResponse {
                            success: false,
                            error: msg,
                        })
                        .unwrap(),
                    ),
                ),
            }
        }
        // 显式按 SherpaManager 音频群组全量 4 槽排空（recognizer / vad_config / denoiser / tagger）
        "asr-sensevoice-onnx" => {
            let sherpa = state.sherpa.clone();
            match tokio::task::spawn_blocking(move || {
                if !sherpa.has_any_loaded_session() {
                    return (0u64, Some("module_already_unloaded".to_string()));
                }
                let released_bytes = sherpa.drop_session();
                if released_bytes == 0 {
                    (0u64, Some("module_already_unloaded".to_string()))
                } else {
                    (released_bytes, None)
                }
            })
            .await
            {
                Ok((released_bytes, message)) => (
                    StatusCode::OK,
                    Json(
                        serde_json::to_value(ModuleDrainResponse {
                            success: true,
                            status: "unloaded".to_string(),
                            released_bytes,
                            message,
                        })
                        .unwrap(),
                    ),
                ),
                Err(e) => map_module_load_error(format!("TASK_PANICKED: {}", e)),
            }
        }
        "tts-m5-onnx" => {
            let m5 = state.m5.clone();
            match tokio::task::spawn_blocking(move || {
                if !m5.is_ready() {
                    return (0u64, Some("module_already_unloaded".to_string()));
                }
                let before = omni_core::measure_process_memory_bytes();
                m5.drop_session();
                omni_core::reclaim_os_memory();
                let after = omni_core::measure_process_memory_bytes();
                // 真实 OS 进程内存差值（取代静态常数谎报，Slice 3）
                let released = before.rss_bytes.saturating_sub(after.rss_bytes);
                (released, None)
            })
            .await
            {
                Ok((released_bytes, message)) => (
                    StatusCode::OK,
                    Json(
                        serde_json::to_value(ModuleDrainResponse {
                            success: true,
                            status: "unloaded".to_string(),
                            released_bytes,
                            message,
                        })
                        .unwrap(),
                    ),
                ),
                Err(e) => map_module_load_error(format!("TASK_PANICKED: {}", e)),
            }
        }
        "tts-moss-onnx" => {
            let moss = state.moss.clone();
            match tokio::task::spawn_blocking(move || {
                if !moss.is_ready() {
                    return (0u64, Some("module_already_unloaded".to_string()));
                }
                let before = omni_core::measure_process_memory_bytes();
                moss.drop_session();
                omni_core::reclaim_os_memory();
                let after = omni_core::measure_process_memory_bytes();
                let released = before.rss_bytes.saturating_sub(after.rss_bytes);
                (released, None)
            })
            .await
            {
                Ok((released_bytes, message)) => (
                    StatusCode::OK,
                    Json(
                        serde_json::to_value(ModuleDrainResponse {
                            success: true,
                            status: "unloaded".to_string(),
                            released_bytes,
                            message,
                        })
                        .unwrap(),
                    ),
                ),
                Err(e) => map_module_load_error(format!("TASK_PANICKED: {}", e)),
            }
        }
        _ => unreachable!(),
    }
}

/// GET /v1/modules/:module_id/session/status
pub async fn get_module_session_status_handler(
    State(state): State<AppState>,
    Path(module_id): Path<String>,
) -> impl IntoResponse {
    if !HIBERNATABLE_MODULE_IDS.contains(&module_id.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                serde_json::to_value(ModuleErrorResponse {
                    success: false,
                    error: "MODULE_NOT_HIBERNATABLE".to_string(),
                })
                .unwrap(),
            ),
        );
    }

    let (loaded, resident_bytes) = match module_id.as_str() {
        "pocket-cpu-int8-onnx" => {
            let loaded = matches!(
                state.cpu_slot.get_snapshot().lifecycle,
                SessionLifecycle::Ready
            );
            (loaded, if loaded { POCKET_CPU_RELEASED_BYTES } else { 0 })
        }
        // 群组驻留/休眠对账覆盖全部 4 音频槽位，避免仅 denoiser/tagger 驻留时休眠协调器误判已清空
        "asr-sensevoice-onnx" => {
            let loaded = state.sherpa.has_any_loaded_session();
            let resident_bytes = if loaded {
                state.sherpa.estimated_resident_bytes()
            } else {
                0
            };
            (loaded, resident_bytes)
        }
        "tts-m5-onnx" => {
            let loaded = state.m5.is_ready();
            (loaded, if loaded { TTS_M5_RELEASED_BYTES } else { 0 })
        }
        "tts-moss-onnx" => {
            let loaded = state.moss.is_ready();
            (loaded, if loaded { TTS_MOSS_RELEASED_BYTES } else { 0 })
        }
        _ => (false, 0),
    };

    (
        StatusCode::OK,
        Json(
            serde_json::to_value(ModuleStatusResponse {
                loaded,
                resident_bytes,
                service_reachable: true,
            })
            .unwrap(),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hibernatable_module_whitelist() {
        assert_eq!(HIBERNATABLE_MODULE_IDS.len(), 4);
        assert!(HIBERNATABLE_MODULE_IDS.contains(&"pocket-cpu-int8-onnx"));
        assert!(HIBERNATABLE_MODULE_IDS.contains(&"asr-sensevoice-onnx"));
        assert!(HIBERNATABLE_MODULE_IDS.contains(&"tts-m5-onnx"));
        assert!(HIBERNATABLE_MODULE_IDS.contains(&"tts-moss-onnx"));

        // 核心基座或未纳管模块绝对不在休眠白名单中
        assert!(!HIBERNATABLE_MODULE_IDS.contains(&"bekko"));
        assert!(!HIBERNATABLE_MODULE_IDS.contains(&"fts5"));
        assert!(!HIBERNATABLE_MODULE_IDS.contains(&"unknown-module"));
    }

    #[tokio::test]
    async fn test_modules_asr_deferred_status_and_drain_returns_zero() {
        let sherpa = std::sync::Arc::new(omni_pro::SherpaManager::new_deferred_with_onnx_dir(None));
        assert!(!sherpa.has_any_loaded_session());
        assert_eq!(sherpa.estimated_resident_bytes(), 0);
        // 延迟初始化未加载任何槽位时，drop_session 在 spawn_blocking 中返回 0
        let sherpa_clone = sherpa.clone();
        let released = tokio::task::spawn_blocking(move || sherpa_clone.drop_session())
            .await
            .unwrap();
        assert_eq!(released, 0);
    }
}
