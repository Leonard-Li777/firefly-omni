//! HTTP Golden 回归测试：验证 `GET /api/v1/search/fs` 委托 `omni-fs-search` 后的完整路由契约。

use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::get,
    Router,
};
use http_body_util::BodyExt;
use serde_json::Value;
use std::fs;
use tempfile::tempdir;
use tower::ServiceExt;

fn build_fs_router() -> Router {
    Router::new().route(
        "/api/v1/search/fs",
        get(omni_server::routes::fs_search::fs_search_handler),
    )
}

#[tokio::test]
async fn test_fs_search_http_golden_contract() {
    let tmp = tempdir().expect("create tempdir");
    fs::create_dir_all(tmp.path().join("nested")).unwrap();
    fs::write(tmp.path().join("quarterly_report.pdf"), b"pdf-bytes").unwrap();
    fs::write(tmp.path().join("nested").join("annual_report.md"), b"# md").unwrap();
    fs::write(tmp.path().join("ignore_me.log"), b"log").unwrap();

    let app = build_fs_router();
    let dir_encoded = urlencoding::encode(tmp.path().to_str().unwrap());

    // 1. 正常检索命中 2 条（camelCase 字段 + source 为 everything 或 fast_walk）
    let req = Request::builder()
        .uri(format!("/api/v1/search/fs?dir={dir_encoded}&q=report&limit=10"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["returned"].as_u64(), Some(2));
    assert_eq!(json["total"].as_u64(), Some(2));
    assert!(matches!(
        json["source"].as_str(),
        Some("fast_walk") | Some("everything")
    ));
    assert!(json["durationMs"].is_u64());
    assert!(json["error"].is_null());
    let items = json["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|it| it["isDirectory"] == false));

    // 2. limit=1 截断约束
    let req_lim = Request::builder()
        .uri(format!("/api/v1/search/fs?dir={dir_encoded}&q=report&limit=1"))
        .body(Body::empty())
        .unwrap();
    let resp_lim = app.clone().oneshot(req_lim).await.unwrap();
    assert_eq!(resp_lim.status(), StatusCode::OK);
    let body_lim = resp_lim.into_body().collect().await.unwrap().to_bytes();
    let json_lim: Value = serde_json::from_slice(&body_lim).unwrap();
    assert_eq!(json_lim["returned"].as_u64(), Some(1));

    // 3. 空 dir → 400 BAD_REQUEST
    let req_empty = Request::builder()
        .uri("/api/v1/search/fs?dir=&q=report")
        .body(Body::empty())
        .unwrap();
    let resp_empty = app.clone().oneshot(req_empty).await.unwrap();
    assert_eq!(resp_empty.status(), StatusCode::BAD_REQUEST);

    // 4. 不存在的目录 → 404 NOT_FOUND
    let missing = tmp.path().join("definitely_missing_dir");
    let missing_encoded = urlencoding::encode(missing.to_str().unwrap());
    let req_404 = Request::builder()
        .uri(format!("/api/v1/search/fs?dir={missing_encoded}&q=report"))
        .body(Body::empty())
        .unwrap();
    let resp_404 = app.clone().oneshot(req_404).await.unwrap();
    assert_eq!(resp_404.status(), StatusCode::NOT_FOUND);
}
