//! fs_search.rs — 未分析文件双轨高速搜索引擎端点 (Everything IPC + Rust Fast-Walk 降轨)
//!
//! 依据 ADR-0039、PRD 0039 与 Ticket 01 架构契约：
//! - GET /api/v1/search/fs?dir=...&q=...&limit=100
//! - 所有核心搜索实现（Everything IPC WM_COPYDATA QUERY2W + Rust Fast-Walk 降轨 + path_is_under_dir）
//!   均薄委托至独立零-ML crate `omni_fs_search`，保持单一事实来源。

use axum::{extract::Query, http::StatusCode, Json};
use serde::Deserialize;
use std::path::Path;
use std::time::Instant;

pub use omni_fs_search::{
    build_everything_search, is_everything_available, path_is_under_dir, FsSearchItem,
    FsSearchResponse,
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
