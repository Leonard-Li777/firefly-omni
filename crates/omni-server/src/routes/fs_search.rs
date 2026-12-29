//! fs_search.rs — 未分析文件双轨高速搜索引擎端点 (Everything IPC + Rust Fast-Walk 降轨)
//!
//! 依据 ADR-0039、PRD 0039 与 Ticket 01 架构契约：
//! - GET /api/v1/search/fs?dir=...&q=...&limit=100
//! - 所有核心搜索实现（Everything IPC WM_COPYDATA QUERY2W + Rust Fast-Walk 降轨 + path_is_under_dir）
//!   均薄委托至独立零-ML crate `omni_fs_search`，保持单一事实来源。

use axum::{extract::Query, http::StatusCode, Json};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

pub use omni_fs_search::{
    build_everything_search, is_everything_available, path_is_under_dir, FsProfileCandidateFile,
    FsProfileOptions, FsProfileResponse, FsSearchItem, FsSearchResponse,
};

/// 文件搜索查询参数: GET /api/v1/search/fs
#[derive(Debug, Clone, Deserialize)]
pub struct FsSearchQuery {
    /// 目标物理搜索目录绝对路径
    pub dir: String,
    /// 文件名匹配关键词 (支持 alias = "query")
    #[serde(alias = "query")]
    pub q: String,
    /// 返回最大数量约束 (默认 100)
    #[serde(default = "default_fs_limit")]
    pub limit: Option<usize>,
}

fn default_fs_limit() -> Option<usize> {
    Some(100)
}

/// 兼容历史调用方的快速遍历辅助封装：委托至 `omni_fs_search::search_fast_walk`
pub fn fast_walk_search(search_dir: &str, keyword: &str, limit: usize) -> Vec<FsSearchItem> {
    omni_fs_search::search_fast_walk(search_dir, keyword, limit).items
}

/// 未分析文件高速搜索处理器: GET /api/v1/search/fs
pub async fn fs_search_handler(
    Query(query): Query<FsSearchQuery>,
) -> Result<Json<FsSearchResponse>, (StatusCode, Json<FsSearchResponse>)> {
    let start = Instant::now();
    let dir = query.dir.trim().to_string();
    let q = query.q.trim().to_string();
    let limit = query.limit.unwrap_or(100).clamp(1, 2000);

    if dir.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(FsSearchResponse {
                items: Vec::new(),
                total: 0,
                returned: 0,
                duration_ms: start.elapsed().as_millis() as u64,
                source: "none".to_string(),
                error: Some("缺少必要参数 'dir' 或路径为空".to_string()),
            }),
        ));
    }

    if !Path::new(&dir).exists() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(FsSearchResponse {
                items: Vec::new(),
                total: 0,
                returned: 0,
                duration_ms: start.elapsed().as_millis() as u64,
                source: "none".to_string(),
                error: Some(format!("搜索目录不存在: {dir}")),
            }),
        ));
    }

    if q.is_empty() {
        return Ok(Json(FsSearchResponse {
            items: Vec::new(),
            total: 0,
            returned: 0,
            duration_ms: start.elapsed().as_millis() as u64,
            source: "fast_walk".to_string(),
            error: None,
        }));
    }

    let search_outcome =
        tokio::task::spawn_blocking(move || omni_fs_search::search_fs(&dir, &q, limit)).await;

    match search_outcome {
        Ok(resp) => Ok(Json(resp)),
        Err(join_err) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(FsSearchResponse {
                items: Vec::new(),
                total: 0,
                returned: 0,
                duration_ms: start.elapsed().as_millis() as u64,
                source: "fast_walk".to_string(),
                error: Some(format!("文件系统扫描任务 panic: {join_err}")),
            }),
        )),
    }
}

/// 目录画像高速采样请求体: POST /api/v1/fs/profile
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsProfileRequest {
    /// 目标物理目录绝对路径
    pub dir: String,
    /// 初始扫描深度（默认 2）
    pub max_depth: Option<usize>,
    /// 自适应下钻最大深度（默认 5；与 maxDepth 相等时严格截断）
    pub adaptive_max_depth: Option<usize>,
    /// 触发逐层下钻的最低样本数阈值（默认 3000）
    pub adaptive_min_samples: Option<usize>,
    /// 最大采样文件数上限（默认 3000）
    pub max_files: Option<usize>,
    /// 总时间预算（毫秒，默认 1500，钳制在 100..=15000）
    pub time_budget_ms: Option<u64>,
    /// 是否优先尝试 Everything IPC（默认 true）
    pub enable_everything: Option<bool>,
}

fn empty_profile_error(
    start: Instant,
    effective_depth: usize,
    hit_time_budget: bool,
    source: &str,
    message: String,
) -> FsProfileResponse {
    FsProfileResponse {
        total_sampled: 0,
        counts_by_ext: HashMap::new(),
        observed_entry_names: Vec::new(),
        top_level_sub_dir_names: Vec::new(),
        sampled_file_names: Vec::new(),
        media_candidates: Vec::new(),
        effective_depth,
        duration_ms: start.elapsed().as_millis() as u64,
        hit_time_budget,
        source: source.to_string(),
        error: Some(message),
    }
}

/// 目录画像高速采样处理器: POST /api/v1/fs/profile
///
/// 采用双轨机制（Everything IPC 优先 + Rust 多线程分层 BFS 降轨），并施加外层硬超时守卫
/// (`time_budget_ms + 300ms`)，避免网络盘/休眠盘拖死 HTTP 响应。
pub async fn fs_profile_handler(
    Json(req): Json<FsProfileRequest>,
) -> Result<Json<FsProfileResponse>, (StatusCode, Json<FsProfileResponse>)> {
    let start = Instant::now();
    let dir = req.dir.trim().to_string();
    let defaults = FsProfileOptions::default();
    let opts = FsProfileOptions {
        max_depth: req.max_depth.unwrap_or(defaults.max_depth),
        adaptive_max_depth: req
            .adaptive_max_depth
            .unwrap_or_else(|| req.max_depth.unwrap_or(defaults.max_depth).max(defaults.adaptive_max_depth)),
        adaptive_min_samples: req
            .adaptive_min_samples
            .unwrap_or(defaults.adaptive_min_samples),
        max_files: req.max_files.unwrap_or(defaults.max_files),
        time_budget_ms: req.time_budget_ms.unwrap_or(defaults.time_budget_ms),
        enable_everything: req.enable_everything.unwrap_or(defaults.enable_everything),
    }
    .sanitized();

    if dir.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(empty_profile_error(
                start,
                opts.max_depth,
                false,
                "none",
                "缺少必要参数 'dir' 或路径为空".to_string(),
            )),
        ));
    }

    let target_path = Path::new(&dir);
    if !target_path.exists() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(empty_profile_error(
                start,
                opts.max_depth,
                false,
                "none",
                format!("目标目录不存在: {dir}"),
            )),
        ));
    }

    if !target_path.is_dir() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(empty_profile_error(
                start,
                opts.max_depth,
                false,
                "none",
                format!("目标路径不是目录: {dir}"),
            )),
        ));
    }

    let outer_timeout = Duration::from_millis(opts.time_budget_ms.saturating_add(300));
    let effective_depth_fallback = opts.max_depth;
    let handle = tokio::task::spawn_blocking(move || omni_fs_search::profile_directory(&dir, opts));

    match tokio::time::timeout(outer_timeout, handle).await {
        Ok(Ok(resp)) => Ok(Json(resp)),
        Ok(Err(join_err)) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(empty_profile_error(
                start,
                effective_depth_fallback,
                false,
                "fast_walk",
                format!("目录画像扫描任务 panic: {join_err}"),
            )),
        )),
        Err(_) => Err((
            StatusCode::GATEWAY_TIMEOUT,
            Json(empty_profile_error(
                start,
                effective_depth_fallback,
                true,
                "fast_walk",
                "目录画像扫描超出外层硬超时上限".to_string(),
            )),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_everything_search_quotes_dir() {
        let s = build_everything_search("D:\\data\\work\\", "report");
        assert_eq!(s, "path:\"D:\\data\\work\" report");
    }

    #[test]
    fn test_path_is_under_dir_windows_case_insensitive() {
        assert!(path_is_under_dir(
            "D:\\Data\\Work\\a.txt",
            "d:\\data\\work"
        ));
        assert!(!path_is_under_dir(
            "D:\\Data\\Other\\a.txt",
            "d:\\data\\work"
        ));
        // Ticket 01 契约：result_path == dir 返回 true
        assert!(path_is_under_dir("D:\\data\\work", "d:\\data\\work"));
    }
}
