//! Local anti-CSRF `Origin`/`Host` middleware & `X-Deadline-Remaining-Ms` clamping (Spec v1.8.4 §3.2).

use axum::{
    body::Body,
    http::{header, HeaderMap, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use omni_core::LayerError;
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct ApiErrorBody {
    pub code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer_errors: Option<Vec<LayerError>>,
}

pub fn api_error_response(status: StatusCode, code: &'static str) -> Response {
    (
        status,
        Json(ApiErrorBody {
            code,
            retry_after_ms: None,
            layer_errors: None,
        }),
    )
        .into_response()
}

pub fn api_error_with_retry(
    status: StatusCode,
    code: &'static str,
    retry_after_secs: u64,
) -> Response {
    let mut resp = (
        status,
        Json(ApiErrorBody {
            code,
            retry_after_ms: Some(retry_after_secs.saturating_mul(1000)),
            layer_errors: None,
        }),
    )
        .into_response();
    if let Ok(val) = axum::http::HeaderValue::from_str(&retry_after_secs.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, val);
    }
    resp
}

/// Validates whether a `Host` header value is a strict loopback host (`127.0.0.1[:port]`, `localhost[:port]`, `[::1][:port]`).
pub fn is_valid_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return false;
    }

    // IPv6 loopback: [::1] or [::1]:port
    if let Some(rest) = trimmed.strip_prefix("[::1]") {
        if rest.is_empty() {
            return true;
        }
        return rest
            .strip_prefix(':')
            .map(|p| !p.is_empty() && p.parse::<u16>().is_ok())
            .unwrap_or(false);
    }

    // IPv4 loopback or localhost, with optional :port
    let (name, port_opt) = match trimmed.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (trimmed, None),
    };
    if let Some(p) = port_opt {
        if p.is_empty() || p.parse::<u16>().is_err() {
            return false;
        }
    }
    name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost")
}

/// Validates `Origin` and `Host` headers per Spec §3.2:
/// - Rejects ANY request carrying an `Origin` header (including `Origin: null` and any external origin).
/// - If `Host` header is present, requires strict loopback (`127.0.0.1[:port]`, `localhost[:port]`, `[::1][:port]`).
pub fn validate_local_origin_host(headers: &HeaderMap) -> Result<(), &'static str> {
    if headers.contains_key(header::ORIGIN) {
        return Err("FORBIDDEN_ORIGIN");
    }
    if let Some(host_val) = headers.get(header::HOST) {
        let host_str = host_val.to_str().map_err(|_| "FORBIDDEN_ORIGIN")?;
        if !is_valid_loopback_host(host_str) {
            return Err("FORBIDDEN_ORIGIN");
        }
    }
    Ok(())
}

/// Axum middleware enforcing local anti-CSRF `Origin`/`Host` rules on `/api/perceive`, `/api/cover`, `/api/vision`.
pub async fn enforce_local_origin_host(req: Request<Body>, next: Next) -> Response {
    if let Err(code) = validate_local_origin_host(req.headers()) {
        tracing::warn!(
            path = %req.uri().path(),
            origin = ?req.headers().get(header::ORIGIN),
            host = ?req.headers().get(header::HOST),
            "Rejected request by local Origin/Host anti-CSRF middleware"
        );
        return api_error_response(StatusCode::FORBIDDEN, code);
    }
    next.run(req).await
}

/// One-way clamping of stage deadline by `X-Deadline-Remaining-Ms` header (Spec §2.2 & Ticket 03).
/// - Can ONLY shorten `stage_cap_ms`, NEVER extend it.
/// - Returns `Err(())` if header value is `<= 0` (caller MUST reject immediately).
pub fn clamp_deadline_ms(headers: &HeaderMap, stage_cap_ms: u64) -> Result<u64, ()> {
    let Some(raw) = headers.get("x-deadline-remaining-ms") else {
        return Ok(stage_cap_ms);
    };
    let Ok(s) = raw.to_str() else {
        return Ok(stage_cap_ms);
    };
    let Ok(parsed) = s.trim().parse::<i64>() else {
        return Ok(stage_cap_ms);
    };
    if parsed <= 0 {
        return Err(());
    }
    Ok(stage_cap_ms.min(parsed as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn origin_null_and_external_origin_are_rejected() {
        let mut h = HeaderMap::new();
        h.insert(header::ORIGIN, HeaderValue::from_static("null"));
        assert_eq!(validate_local_origin_host(&h), Err("FORBIDDEN_ORIGIN"));

        let mut h2 = HeaderMap::new();
        h2.insert(header::ORIGIN, HeaderValue::from_static("https://evil.example"));
        assert_eq!(validate_local_origin_host(&h2), Err("FORBIDDEN_ORIGIN"));

        let mut h3 = HeaderMap::new();
        h3.insert(header::ORIGIN, HeaderValue::from_static("http://127.0.0.1:38200"));
        assert_eq!(validate_local_origin_host(&h3), Err("FORBIDDEN_ORIGIN"));
    }

    #[test]
    fn host_validation_allows_loopback_and_rejects_dns_rebinding() {
        assert!(is_valid_loopback_host("127.0.0.1:38200"));
        assert!(is_valid_loopback_host("127.0.0.1"));
        assert!(is_valid_loopback_host("localhost:38200"));
        assert!(is_valid_loopback_host("LOCALHOST"));
        assert!(is_valid_loopback_host("[::1]:38200"));

        assert!(!is_valid_loopback_host("evil.com:38200"));
        assert!(!is_valid_loopback_host("127.0.0.1.evil.com:38200"));
        assert!(!is_valid_loopback_host("0.0.0.0:38200"));
        assert!(!is_valid_loopback_host("192.168.1.5:38200"));
        assert!(!is_valid_loopback_host("127.0.0.1:99999"));
    }

    #[test]
    fn deadline_header_clamps_down_only_and_rejects_non_positive() {
        let mut h = HeaderMap::new();
        // No header -> full cap
        assert_eq!(clamp_deadline_ms(&h, 10_000), Ok(10_000));

        // Larger header -> CANNOT extend cap
        h.insert("x-deadline-remaining-ms", HeaderValue::from_static("99999"));
        assert_eq!(clamp_deadline_ms(&h, 10_000), Ok(10_000));

        // Smaller header -> shortens cap
        h.insert("x-deadline-remaining-ms", HeaderValue::from_static("3500"));
        assert_eq!(clamp_deadline_ms(&h, 10_000), Ok(3_500));

        // Zero or negative -> immediate rejection
        h.insert("x-deadline-remaining-ms", HeaderValue::from_static("0"));
        assert_eq!(clamp_deadline_ms(&h, 10_000), Err(()));
        h.insert("x-deadline-remaining-ms", HeaderValue::from_static("-50"));
        assert_eq!(clamp_deadline_ms(&h, 10_000), Err(()));
    }
}
