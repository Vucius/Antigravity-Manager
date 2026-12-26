// CORS 中间件
use axum::http::{header, request::Parts, HeaderValue, Method};
use tower_http::cors::{AllowOrigin, Any, CorsLayer};

/// 环境变量：允许跨域访问 Admin `/api/*` 接口的额外 Origin 列表（逗号分隔）
pub const ADMIN_CORS_ORIGINS_ENV: &str = "ABV_ADMIN_CORS_ORIGINS";

/// 创建 AI 协议路由 CORS layer（保持宽松策略以兼容各类本地/浏览器 AI 客户端）
pub fn cors_layer() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::HEAD,
            Method::OPTIONS,
            Method::PATCH,
        ])
        .allow_headers(Any)
        .allow_credentials(false)
        .max_age(std::time::Duration::from_secs(3600))
}

/// 创建 Admin `/api/*` 路由 CORS layer：
/// 仅放行同源（匹配请求 `Host`）、Tauri WebView、本机回环开发源以及 `ABV_ADMIN_CORS_ORIGINS` 显式白名单，
/// 防止任意公网网页借助浏览器跨域探测或操作本机管理接口。
pub fn admin_cors_layer() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(
            |origin: &HeaderValue, parts: &Parts| {
                let extra = std::env::var(ADMIN_CORS_ORIGINS_ENV).ok();
                is_allowed_admin_origin(origin, parts, extra.as_deref())
            },
        ))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::HEAD,
            Method::OPTIONS,
            Method::PATCH,
        ])
        .allow_headers(Any)
        .allow_credentials(false)
        .max_age(std::time::Duration::from_secs(3600))
}

fn origin_authority_lower(parsed: &url::Url) -> Option<String> {
    let host = parsed.host_str()?.to_ascii_lowercase();
    match parsed.port() {
        Some(port) => Some(format!("{}:{}", host, port)),
        None => Some(host),
    }
}

pub(crate) fn is_allowed_admin_origin(
    origin: &HeaderValue,
    parts: &Parts,
    extra_origins_env: Option<&str>,
) -> bool {
    let Ok(origin_str) = origin.to_str() else {
        return false;
    };
    let trimmed = origin_str.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return false;
    }

    // 1. 显式白名单（ABV_ADMIN_CORS_ORIGINS，逗号分隔）
    if let Some(raw_list) = extra_origins_env {
        for allowed in raw_list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if allowed == "*" || allowed.eq_ignore_ascii_case(trimmed) {
                return true;
            }
        }
    }

    // 2. Tauri WebView 固定源
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "tauri://localhost" | "http://tauri.localhost" | "https://tauri.localhost"
    ) {
        return true;
    }

    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }

    // 3. 本机回环源（localhost / 127.0.0.1 / [::1]，任意端口）
    if let Some(host) = parsed.host_str() {
        if host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]" {
            return true;
        }
    }

    // 4. 同源匹配（Origin authority == 请求 Host 头，适配局域网/反代同源 Web 控制台）
    if let Some(req_host) = parts
        .headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(origin_auth) = origin_authority_lower(&parsed) {
            if origin_auth == req_host.to_ascii_lowercase() {
                return true;
            }
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;

    fn parts_with_host(host: Option<&str>) -> Parts {
        let mut builder = Request::builder().uri("/api/config");
        if let Some(h) = host {
            builder = builder.header(header::HOST, h);
        }
        builder.body(()).unwrap().into_parts().0
    }

    #[test]
    fn test_cors_layer_creation() {
        let _layer = cors_layer();
        let _admin_layer = admin_cors_layer();
    }

    #[test]
    fn test_admin_cors_origin_policy() {
        let local_parts = parts_with_host(Some("127.0.0.1:8045"));
        let lan_parts = parts_with_host(Some("192.168.1.50:8045"));

        // 允许：Tauri WebView、本机回环、同源 LAN、显式白名单
        for allowed in [
            "tauri://localhost",
            "https://tauri.localhost",
            "http://tauri.localhost",
            "http://localhost:1420",
            "http://127.0.0.1:8045",
            "http://[::1]:8045",
        ] {
            let hv = HeaderValue::from_str(allowed).unwrap();
            assert!(
                is_allowed_admin_origin(&hv, &local_parts, None),
                "expected allowed origin: {allowed}"
            );
        }

        assert!(is_allowed_admin_origin(
            &HeaderValue::from_static("http://192.168.1.50:8045"),
            &lan_parts,
            None
        ));
        assert!(is_allowed_admin_origin(
            &HeaderValue::from_static("https://panel.example.com"),
            &local_parts,
            Some("https://other.example.com, https://panel.example.com")
        ));

        // 拒绝：公网任意域、null 源、伪造子域、未授权 LAN 域
        for denied in [
            "https://evil.example",
            "http://evil.localhost.attacker.com",
            "null",
            "http://192.168.1.99:8045",
        ] {
            let hv = HeaderValue::from_str(denied).unwrap();
            assert!(
                !is_allowed_admin_origin(&hv, &lan_parts, None),
                "expected denied origin: {denied}"
            );
        }
    }
}
