use axum::http::{HeaderMap, Method};
use std::net::IpAddr;

pub(crate) const LISTING_PATHS: [&str; 3] = ["/v1/models", "/models", "/codex/models"];

pub(crate) fn is_loopback_address(value: &str) -> bool {
    let text = value.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    if text.is_empty() {
        return false;
    }
    text == "localhost" || text.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub(crate) fn local_listing_path(path: &str) -> bool {
    let path = path.trim_end_matches('/');
    let path = if path.is_empty() { "/" } else { path };
    LISTING_PATHS.contains(&path)
}

fn host_is_local(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    let mut name = if host.starts_with('[') {
        let end = host.find(']').map_or(host.len(), |index| index + 1);
        &host[..end]
    } else if let Some(index) = host.rfind(':') {
        if index == 0 { host } else { &host[..index] }
    } else {
        host
    };
    if name == host && host.contains(':') {
        name = host.split(':').next().unwrap_or("");
    }
    let name = name.trim().to_ascii_lowercase();
    name == "localhost" || is_loopback_address(&name)
}

pub(crate) fn allows_keyless_listing(
    method: &Method,
    path: &str,
    peer: IpAddr,
    headers: &HeaderMap,
) -> bool {
    if method != Method::GET && method != Method::HEAD
        || !local_listing_path(path)
        || !peer.is_loopback()
        || headers.contains_key("authorization")
        || headers.contains_key("x-api-key")
    {
        return false;
    }
    headers
        .get("host")
        .and_then(|value| value.to_str().ok())
        .is_some_and(host_is_local)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(path: &str, method: Method, peer: &str, host: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(host) = host {
            headers.insert("host", HeaderValue::from_str(host).unwrap());
        }
        let _ = (path, method, peer);
        headers
    }

    #[test]
    fn loopback_names_match_the_original() {
        for value in [
            "127.0.0.1",
            "127.1.2.3",
            "::1",
            "[::1]",
            "localhost",
            "LOCALHOST",
        ] {
            assert!(is_loopback_address(value), "{value}");
        }
        for value in ["", "0.0.0.0", "10.0.0.5", "example.com"] {
            assert!(!is_loopback_address(value), "{value}");
        }
    }

    #[test]
    fn listing_paths_match_the_original() {
        for path in ["/v1/models", "/codex/models", "/models", "/v1/models/"] {
            assert!(local_listing_path(path), "{path}");
        }
        for path in ["/v1/models/abc", "/v1/chat/completions", "/health"] {
            assert!(!local_listing_path(path), "{path}");
        }
    }

    #[test]
    fn local_reads_add_the_key_and_nonlocal_or_stated_credentials_do_not() {
        let local = "127.0.0.1".parse::<IpAddr>().unwrap();
        for host in [
            "127.0.0.1:12390",
            "localhost:12390",
            "[::1]:12390",
            "127.1.2.3",
        ] {
            let h = headers("/v1/models", Method::GET, "127.0.0.1", Some(host));
            assert!(
                allows_keyless_listing(&Method::GET, "/v1/models", local, &h),
                "{host}"
            );
            assert!(
                allows_keyless_listing(&Method::HEAD, "/v1/models", local, &h),
                "{host}"
            );
        }
        for host in ["attacker.example", "evil.test:12390", "127.0.0.1.nip.io"] {
            let h = headers("/v1/models", Method::GET, "127.0.0.1", Some(host));
            assert!(
                !allows_keyless_listing(&Method::GET, "/v1/models", local, &h),
                "{host}"
            );
        }
        let missing = headers("/v1/models", Method::GET, "127.0.0.1", None);
        assert!(!allows_keyless_listing(
            &Method::GET,
            "/v1/models",
            local,
            &missing
        ));
        let remote = "10.0.0.5".parse::<IpAddr>().unwrap();
        let h = headers("/v1/models", Method::GET, "127.0.0.1", Some("127.0.0.1"));
        assert!(!allows_keyless_listing(
            &Method::GET,
            "/v1/models",
            remote,
            &h
        ));
    }

    #[test]
    fn only_a_credentialless_listing_read_qualifies() {
        let local = "127.0.0.1".parse::<IpAddr>().unwrap();
        let mut h = headers("/v1/models", Method::GET, "127.0.0.1", Some("127.0.0.1"));
        h.insert("authorization", HeaderValue::from_static("Bearer wrong"));
        assert!(!allows_keyless_listing(
            &Method::GET,
            "/v1/models",
            local,
            &h
        ));
        let mut h = headers("/v1/models", Method::GET, "127.0.0.1", Some("127.0.0.1"));
        h.insert("x-api-key", HeaderValue::from_static("wrong"));
        assert!(!allows_keyless_listing(
            &Method::GET,
            "/v1/models",
            local,
            &h
        ));
        let h = headers("/v1/models", Method::GET, "127.0.0.1", Some("127.0.0.1"));
        for path in [
            "/v1/chat/completions",
            "/v1/messages",
            "/ipc",
            "/v1/models/1",
            "/health",
        ] {
            assert!(
                !allows_keyless_listing(&Method::GET, path, local, &h),
                "{path}"
            );
        }
        for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
            assert!(!allows_keyless_listing(&method, "/v1/models", local, &h));
        }
    }
}
