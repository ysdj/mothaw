use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};

fn endpoint(server: &Server) -> Value {
    serde_json::from_slice(&fs::read(server.dir.path().join("endpoint.json")).unwrap()).unwrap()
}

async fn call_with_id(
    server: &Server,
    cookie: &str,
    request_id: &str,
    method: &str,
    params: Value,
) -> (u16, Value) {
    let response = server
        .http
        .post(format!("{}/ipc", server.base))
        .header("cookie", cookie)
        .json(&json!({
            "protocol_version": 1,
            "request_id": request_id,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap())
}

fn method_not_implemented_body(method: &str) -> String {
    format!(
        "<!DOCTYPE HTML>\n<html lang=\"en\">\n    <head>\n        <meta charset=\"utf-8\">\n        <title>Error response</title>\n    </head>\n    <body>\n        <h1>Error response</h1>\n        <p>Error code: 501</p>\n        <p>Message: Unsupported method ('{method}').</p>\n        <p>Error code explanation: 501 - Server does not support this operation.</p>\n    </body>\n</html>\n"
    )
}

const CORE_NOT_FOUND: &str = "{\"protocol_version\":1,\"request_id\":\"invalid\",\"ok\":false,\"error\":{\"code\":\"not_found\",\"message\":\"Core IPC route is unavailable\",\"retryable\":false}}";

#[tokio::test]
async fn core_http_methods_and_unsupported_responses_match_original() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let paths = [
        "/ipc",
        "/ipc/web/login",
        "/ipc/web/launch",
        "/ipc/web/logout",
        "/ipc/hello",
        "/ipc/events",
        "/ipc/host/shutdown",
        "/ipc/host/autostart",
        "/ipc/host/file-capability",
        "/ipc/host/file-download",
        "/ipc/host/file-upload",
        "/ipc/host/secret/capability",
        "/ipc/host/desktop/status",
        "/ipc/host/relay/resources",
        "/ipc/host/relay/import",
        "/ipc/host/relay/browser/start",
        "/ipc/host/relay/login",
    ];
    for path in paths {
        for method in ["PUT", "PATCH", "DELETE", "OPTIONS"] {
            let response = server
                .http
                .request(method.parse().unwrap(), format!("{}{path}", server.base))
                .send()
                .await
                .unwrap();
            let status = response.status();
            let headers = response.headers().clone();
            let body = response.text().await.unwrap();
            assert_eq!(status, 501, "{method} {path}");
            assert!(!headers.contains_key("server"));
            assert_eq!(
                headers["content-type"], "text/html;charset=utf-8",
                "{method} {path}"
            );
            assert_eq!(headers["connection"], "close", "{method} {path}");
            assert!(!headers.contains_key("cache-control"), "{method} {path}");
            assert!(!headers.contains_key("x-frame-options"), "{method} {path}");
            assert!(!headers.contains_key("allow"), "{method} {path}");
            assert_eq!(body, method_not_implemented_body(method), "{method} {path}");
        }

        let head = server
            .http
            .head(format!("{}{path}", server.base))
            .send()
            .await
            .unwrap();
        assert_eq!(head.status(), 501, "HEAD {path}");
        assert!(!head.headers().contains_key("server"));
        assert!(!head.headers().contains_key("allow"), "HEAD {path}");
        assert_eq!(
            head.headers()["content-length"],
            method_not_implemented_body("HEAD").len().to_string(),
            "HEAD {path}"
        );
        assert!(head.bytes().await.unwrap().is_empty(), "HEAD {path}");
    }

    for path in paths.into_iter().filter(|path| *path != "/ipc/events") {
        let response = server
            .http
            .get(format!("{}{path}", server.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "GET {path}");
        assert!(!response.headers().contains_key("server"));
        assert!(!response.headers().contains_key("allow"), "GET {path}");
        assert_eq!(
            response.headers()["content-type"],
            "application/json; charset=utf-8",
            "GET {path}"
        );
        assert_eq!(
            response.headers()["cache-control"],
            "no-store",
            "GET {path}"
        );
        assert_eq!(response.text().await.unwrap(), CORE_NOT_FOUND, "GET {path}");
    }

    let post_events = server
        .http
        .post(format!("{}/ipc/events", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(post_events.status(), 404);
    assert!(!post_events.headers().contains_key("allow"));
    assert_eq!(post_events.text().await.unwrap(), CORE_NOT_FOUND);
}

#[tokio::test]
async fn web_ui_requires_a_live_session_for_product_details_and_assets() {
    let assets = tempfile::tempdir().unwrap();
    let files = [
        "young_router_ui.js",
        "young_router_ui_bg.wasm",
        "NotoSansSC.ttf",
    ];
    for file in files {
        fs::write(assets.path().join(file), "private").unwrap();
    }
    let server = Server::start_with_env(
        include_str!("../../config.example.yaml"),
        &[(
            "YOUNG_ROUTER_WEB_ASSETS".into(),
            assets.path().display().to_string(),
        )],
    );
    let mut cookie = String::new();
    for stage in ["anonymous", "authenticated", "logged out"] {
        if stage == "authenticated" {
            cookie = server.login_cookie().await;
        } else if stage == "logged out" {
            let logout = server
                .http
                .post(format!("{}/ipc/web/logout", server.base))
                .header("cookie", &cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(logout.status(), 200);
            assert!(
                logout.headers()["set-cookie"]
                    .to_str()
                    .unwrap()
                    .starts_with("web-session=;")
            );
        }
        for file in std::iter::once("").chain(files) {
            let mut request = server.http.get(format!("{}/ui/{file}", server.base));
            if !cookie.is_empty() {
                request = request.header("cookie", &cookie);
            }
            let response = request.send().await.unwrap();
            assert!(!response.headers().contains_key("server"));
            assert_eq!(response.headers()["cache-control"], "no-store");
            let status = response.status();
            if stage == "authenticated" && file == "NotoSansSC.ttf" {
                assert_eq!(response.headers()["content-type"], "font/ttf");
            }
            let body = response.text().await.unwrap();
            if stage == "authenticated" {
                assert_eq!(status, 200);
                if file.is_empty() {
                    assert!(body.contains("document.title = en ? 'Mothaw' : '模畅 · Mothaw'"));
                    assert!(body.contains("import('./young_router_ui.js')"));
                    assert!(body.contains("readFont('./NotoSansSC.ttf')"));
                    assert!(body.contains("/ui/assets/NotoSansSC.ttf'"));
                    assert!(body.contains("fetch(cdnBase + 'young_router_ui_bg.wasm.gz'"));
                } else {
                    assert_eq!(body, "private");
                }
            } else if file.is_empty() {
                assert_eq!(status, 200);
                for marker in [
                    "mothaw",
                    "模畅",
                    "young",
                    "漾",
                    "yr-",
                    "yr_",
                    "ysdj",
                    "cdncommit",
                    ".wasm",
                ] {
                    assert!(!body.to_lowercase().contains(marker), "{stage}: {marker}");
                }
            } else {
                assert_eq!(status, 404);
                assert_eq!(body, CORE_NOT_FOUND);
            }
        }
    }
}

#[tokio::test]
async fn packed_ui_assets_negotiate_encoding_only_for_live_sessions() {
    use std::io::Write;

    let assets = tempfile::tempdir().unwrap();
    let raw = (0..=255u8)
        .cycle()
        .take(256 * 1024 + 23)
        .collect::<Vec<_>>();
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(&raw).unwrap();
    let packed = encoder.finish().unwrap();
    for name in ["young_router_ui_bg.wasm.gz", "NotoSansSC.ttf.gz"] {
        fs::write(assets.path().join(name), &packed).unwrap();
    }
    let server = Server::start_with_env(
        include_str!("../../config.example.yaml"),
        &[(
            "YOUNG_ROUTER_WEB_ASSETS".into(),
            assets.path().display().to_string(),
        )],
    );
    let url = format!("{}/ui/young_router_ui_bg.wasm", server.base);
    let cookie = server.login_cookie().await;
    let get = |url: &str| server.http.get(url).header("cookie", &cookie);
    for (name, mime) in [
        ("young_router_ui_bg.wasm", "application/wasm"),
        ("NotoSansSC.ttf", "font/ttf"),
    ] {
        let asset = format!("{}/ui/{name}", server.base);
        let anonymous = server
            .http
            .get(&asset)
            .header("accept-encoding", "gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(anonymous.status(), 404);
        assert_eq!(anonymous.text().await.unwrap(), CORE_NOT_FOUND);
        for (encoding, compressed) in [
            ("gzip", true),
            ("br, *;q=1", true),
            ("identity", false),
            ("gzip;q=0, *;q=1", false),
        ] {
            let response = get(&asset)
                .header("accept-encoding", encoding)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let headers = response.headers();
            assert_eq!(headers["content-type"], mime);
            assert_eq!(headers["x-content-type-options"], "nosniff");
            assert_eq!(headers["cache-control"], "no-store");
            assert_eq!(headers["vary"], "Accept-Encoding");
            assert_eq!(headers["x-uncompressed-length"], raw.len().to_string());
            if compressed {
                assert_eq!(headers["content-encoding"], "gzip");
                assert_eq!(response.content_length(), Some(packed.len() as u64));
                assert!(response.bytes().await.unwrap().as_ref() == packed.as_slice());
            } else {
                assert!(!headers.contains_key("content-encoding"));
                assert!(response.bytes().await.unwrap().as_ref() == raw.as_slice());
            }
        }
        assert_eq!(
            get(&format!("{asset}.gz")).send().await.unwrap().status(),
            404
        );
    }
    let raw_path = assets.path().join("young_router_ui_bg.wasm");
    fs::write(&raw_path, b"newer").unwrap();
    let response = get(&url)
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(response.content_length(), Some(5));
    assert!(!response.headers().contains_key("content-encoding"));
    assert_eq!(response.bytes().await.unwrap(), "newer");
    fs::remove_file(raw_path).unwrap();
    let missing = get(&format!("{}/ui/young_router_ui.js", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    let logout = server
        .http
        .post(format!("{}/ipc/web/logout", server.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), 200);
    let expired = get(&url)
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(expired.status(), 404);
    assert_eq!(expired.text().await.unwrap(), CORE_NOT_FOUND);
}

#[tokio::test]
async fn inline_ui_only_accepts_hex_cdn_revisions() {
    let valid = "0123456789abcdef0123456789abcdef01234567";
    for (value, expected) in [(valid, valid), ("</script>", ""), ("abcd", "")] {
        let server = Server::start_with_env(
            include_str!("../../config.example.yaml"),
            &[("YOUNG_ROUTER_WEB_CDN_COMMIT".into(), value.into())],
        );
        let public = server
            .http
            .get(format!("{}/ui/", server.base))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!public.contains(valid));
        assert!(!public.contains("jsdelivr.net"));
        assert!(!public.contains("NotoSansSC"));
        let page = server
            .http
            .get(format!("{}/ui/", server.base))
            .header("cookie", server.login_cookie().await)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(page.contains(&format!("const cdnCommit = '{expected}';")));
    }
}

#[tokio::test]
async fn core_routes_accept_trailing_slashes_and_ui_fallbacks_match_original() {
    let server = Server::start(include_str!("../../config.example.yaml"));

    let ui_page = server
        .http
        .get(format!("{}/ui/", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(ui_page.status(), 200);
    assert!(!ui_page.headers().contains_key("server"));
    assert_eq!(
        ui_page.headers()["content-type"],
        "text/html; charset=utf-8"
    );
    assert_eq!(ui_page.headers()["cache-control"], "no-store");
    assert_eq!(ui_page.headers()["x-content-type-options"], "nosniff");
    assert_eq!(ui_page.headers()["x-frame-options"], "DENY");
    assert_eq!(ui_page.headers()["referrer-policy"], "no-referrer");
    assert!(!ui_page.headers().contains_key("content-security-policy"));
    assert!(!ui_page.headers().contains_key("allow"));
    let html = ui_page.text().await.unwrap();
    assert!(html.contains("<script type=\"module\">"));
    assert!(html.contains("<title></title>"));
    assert!(!html.contains("<h1>"));
    assert!(!html.contains("网页管理密钥"));
    assert!(!html.contains("登录"));
    assert!(html.contains("<svg viewBox="));
    assert!(!html.contains("__YR_CDN_COMMIT__"));
    assert!(!html.contains("bootstrap.js"));
    let retired = server
        .http
        .get(format!("{}/ui/bootstrap.js", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(retired.status(), 404);

    let slash_ipc = server
        .http
        .post(format!("{}/ipc/", server.base))
        .json(&json!({"protocol_version":1,"request_id":"x","method":"snapshot","params":{}}))
        .send()
        .await
        .unwrap();
    assert_eq!(slash_ipc.status(), 401, "POST /ipc/");

    for path in [
        "/ipc/hello/",
        "/ipc/host/shutdown/",
        "/ipc/host/autostart/",
        "/ipc/host/file-capability/",
        "/ipc/host/secret/capability/",
        "/ipc/host/desktop/restart/",
        "/ipc/host/relay/resources/",
        "/ipc/host/relay/browser/start/",
        "/ipc/host/relay/login/",
    ] {
        let response = server
            .http
            .post(format!("{}{path}", server.base))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401, "POST {path}");
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            "unauthorized",
            "POST {path}"
        );
    }

    let events_slash = server
        .http
        .get(format!("{}/ipc/events/?timeout=0", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(events_slash.status(), 401, "GET /ipc/events/");

    let login_slash = server
        .http
        .post(format!("{}/ipc/web/login/", server.base))
        .json(&json!({"password":"wrong"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login_slash.status(), 401);
    assert_eq!(
        login_slash.json::<Value>().await.unwrap()["error"]["code"],
        "invalid_password"
    );
    let launch_slash = server
        .http
        .post(format!("{}/ipc/web/launch/", server.base))
        .json(&json!({"launch":"wrong"}))
        .send()
        .await
        .unwrap();
    assert_eq!(launch_slash.status(), 401);
    assert_eq!(
        launch_slash.json::<Value>().await.unwrap()["error"]["code"],
        "invalid_launch"
    );
    let logout_slash = server
        .http
        .post(format!("{}/ipc/web/logout/", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(logout_slash.status(), 200);
    assert_eq!(
        logout_slash.json::<Value>().await.unwrap(),
        json!({"ok":true})
    );

    let no_redirect = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let redirect = no_redirect
        .get(format!("{}/ui", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(redirect.status(), 308);
    assert_eq!(redirect.headers()["location"], "/ui/");
    assert!(!redirect.headers().contains_key("server"));
    assert_eq!(redirect.headers()["cache-control"], "no-store");
    assert!(redirect.bytes().await.unwrap().is_empty());

    for (method, expected) in [
        (reqwest::Method::GET, 404),
        (reqwest::Method::POST, 404),
        (reqwest::Method::PUT, 501),
    ] {
        let response = server
            .http
            .request(method.clone(), format!("{}/ui/unknown", server.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{method} /ui/unknown");
        assert!(!response.headers().contains_key("server"));
        if expected == 404 {
            assert_eq!(
                response.headers()["content-type"],
                "application/json; charset=utf-8"
            );
            assert_eq!(response.text().await.unwrap(), CORE_NOT_FOUND);
        } else {
            assert_eq!(
                response.text().await.unwrap(),
                method_not_implemented_body(method.as_str())
            );
        }
    }
}

#[tokio::test]
async fn web_session_and_host_control_routes_match_original_contract() {
    let server = Server::start(include_str!("../../config.example.yaml"));

    let invalid = server
        .http
        .post(format!("{}/ipc/web/login", server.base))
        .json(&json!({"password":"wrong"}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 401);
    assert_eq!(
        invalid.json::<Value>().await.unwrap(),
        json!({
            "ok": false,
            "error": {"code":"invalid_password","message":"Web password is incorrect"}
        })
    );

    let cookie = server.login_cookie().await;
    let token = cookie.split_once('=').unwrap().1;
    let hello = server
        .http
        .post(format!("{}/ipc/hello", server.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(hello.status(), 200);
    assert!(!hello.headers().contains_key("server"));
    assert!(hello.headers().contains_key("set-cookie"));
    assert!(!hello.headers().contains_key("x-litellm-core-session"));
    assert_eq!(
        hello.json::<Value>().await.unwrap(),
        json!({"protocol_version":1,"ok":true,"session":{"expires_in":2592000}})
    );

    let mismatched = server
        .http
        .post(format!("{}/ipc/hello", server.base))
        .bearer_auth("another-session")
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(mismatched.status(), 401);

    let bootstrap = endpoint(&server)["bootstrap_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let native = server
        .http
        .post(format!("{}/ipc/hello", server.base))
        .bearer_auth(&bootstrap)
        .send()
        .await
        .unwrap();
    assert_eq!(native.status(), 200);
    let session = native.headers()["x-litellm-core-session"]
        .to_str()
        .unwrap()
        .to_owned();
    let renewed = server
        .http
        .post(format!("{}/ipc/hello", server.base))
        .bearer_auth(&session)
        .send()
        .await
        .unwrap();
    assert_eq!(renewed.status(), 200);
    assert_eq!(
        renewed.headers()["x-litellm-core-session"]
            .to_str()
            .unwrap(),
        session
    );

    let unauthorized = server
        .http
        .post(format!("{}/ipc/host/autostart", server.base))
        .json(&json!({"enabled":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401);
    let invalid_autostart = server
        .http
        .post(format!("{}/ipc/host/autostart", server.base))
        .header("cookie", &cookie)
        .json(&json!({"enabled":"yes"}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid_autostart.status(), 400);
    assert_eq!(
        invalid_autostart.json::<Value>().await.unwrap()["error"]["code"],
        "invalid_login_item"
    );
    let autostart = server
        .http
        .post(format!("{}/ipc/host/autostart", server.base))
        .header("cookie", &cookie)
        .json(&json!({"enabled":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(autostart.status(), 200);
    assert_eq!(
        autostart.json::<Value>().await.unwrap(),
        json!({"protocol_version":1,"registered":false,"available":false})
    );

    let source = server.dir.path().join("native-import.json");
    fs::write(
        &source,
        json!({
            "format":"young-router-core-package",
            "version":1,
            "sections":{"language":{"domain":"language","choice":"en"}}
        })
        .to_string(),
    )
    .unwrap();
    let import_cap = server
        .http
        .post(format!("{}/ipc/host/file-capability", server.base))
        .header("cookie", &cookie)
        .json(&json!({"purpose":"import","path":source}))
        .send()
        .await
        .unwrap();
    assert_eq!(import_cap.status(), 200);
    let import_cap = import_cap.json::<Value>().await.unwrap();
    let preview = server
        .ipc(
            &cookie,
            "import_preview",
            json!({"source_token":import_cap["token"],"revision":0}),
        )
        .await;
    assert_eq!(preview["ok"], true, "{preview}");
    assert_eq!(preview["result"]["detected_sections"], json!(["language"]));
    let spent = server
        .ipc(
            &cookie,
            "import_preview",
            json!({"source_token":import_cap["token"],"revision":0}),
        )
        .await;
    assert_eq!(
        spent["error"],
        json!({
            "code":"invalid_file_capability",
            "message":"The selected file is unavailable",
            "retryable":false
        })
    );

    let destination = server.dir.path().join("native-export.json");
    let export_cap = server
        .http
        .post(format!("{}/ipc/host/file-capability", server.base))
        .header("cookie", &cookie)
        .json(&json!({"purpose":"export","path":destination}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let exported = server
        .ipc(
            &cookie,
            "export",
            json!({
                "destination_token":export_cap["token"],
                "sections":["providers_models"]
            }),
        )
        .await;
    assert_eq!(exported["ok"], true, "{exported}");
    let written: Value = serde_json::from_slice(&fs::read(&destination).unwrap()).unwrap();
    assert_eq!(written["format"], "young-router-domain-settings");
    assert_eq!(written["domain"], "providers_models");

    #[cfg(unix)]
    {
        let link = server.dir.path().join("native-link.json");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        let linked = server
            .http
            .post(format!("{}/ipc/host/file-capability", server.base))
            .header("cookie", &cookie)
            .json(&json!({"purpose":"import","path":link}))
            .send()
            .await
            .unwrap();
        assert_eq!(linked.status(), 400);
        assert_eq!(
            linked.json::<Value>().await.unwrap()["error"]["message"],
            "The selected file is unavailable"
        );
    }
    assert_eq!(token.len() > 20, true);
}

#[tokio::test]
async fn authenticated_host_shutdown_stops_the_running_service() {
    let mut server = Server::start(include_str!("../../config.example.yaml"));
    let unauthorized = server
        .http
        .post(format!("{}/ipc/host/shutdown", server.base))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401);

    let cookie = server.login_cookie().await;
    let invalid = server
        .http
        .post(format!("{}/ipc/host/shutdown", server.base))
        .header("cookie", &cookie)
        .body("[]")
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);
    assert_eq!(
        invalid.json::<Value>().await.unwrap()["error"]["code"],
        "invalid_request"
    );
    assert!(server.child.try_wait().unwrap().is_none());

    let stopped = server
        .http
        .post(format!("{}/ipc/host/shutdown", server.base))
        .header("cookie", &cookie)
        .body(" {} ")
        .send()
        .await
        .unwrap();
    assert_eq!(stopped.status(), 200);
    assert_eq!(
        stopped.json::<Value>().await.unwrap(),
        json!({"protocol_version":1,"stopped":true})
    );
    let mut exited = None;
    for _ in 0..50 {
        exited = server.child.try_wait().unwrap();
        if exited.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        exited.is_some(),
        "authenticated host shutdown did not stop Core"
    );
}

#[tokio::test]
async fn subscriptions_filter_topics_and_report_gone_ids() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let owner = server.login_cookie().await;
    let other = server.login_cookie().await;
    let gone = server
        .http
        .get(format!(
            "{}/ipc/events?subscription_id=missing&timeout=0",
            server.base
        ))
        .header("cookie", &owner)
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status(), 410);
    assert_eq!(
        gone.json::<Value>().await.unwrap()["error"]["code"],
        "subscription_gone"
    );

    let resync_only = server
        .ipc(&owner, "subscribe", json!({"topics":["resync"]}))
        .await;
    let resync_id = resync_only["result"]["subscription_id"].as_str().unwrap();
    let first = server
        .ipc(
            &owner,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"runtime",
                    "type":"patch",
                    "payload":{"values":{"YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS":"17"}}
                }
            }),
        )
        .await;
    assert_eq!(first["ok"], true, "{first}");
    let quiet = server
        .http
        .get(format!(
            "{}/ipc/events?subscription_id={resync_id}&timeout=0",
            server.base
        ))
        .header("cookie", &owner)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(quiet, json!({"protocol_version":1,"event":null}));

    let crossed = server
        .http
        .get(format!(
            "{}/ipc/events?subscription_id={resync_id}&timeout=0",
            server.base
        ))
        .header("cookie", &other)
        .send()
        .await
        .unwrap();
    assert_eq!(crossed.status(), 410);

    let second = server
        .ipc(
            &owner,
            "dispatch",
            json!({
                "revision":1,
                "action":{
                    "domain":"runtime",
                    "type":"patch",
                    "payload":{"values":{"YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS":"18"}}
                }
            }),
        )
        .await;
    assert_eq!(second["ok"], true, "{second}");
    let resync = server
        .http
        .get(format!(
            "{}/ipc/events?subscription_id={resync_id}&timeout=1",
            server.base
        ))
        .header("cookie", &owner)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        resync,
        json!({
            "protocol_version":1,
            "event":{"event":"resync","revision":2,"protocol_version":1}
        })
    );
}

#[tokio::test]
async fn ipc_json_bodies_use_one_gzip_member_only_when_requested_and_large() {
    use flate2::read::GzDecoder;
    use std::io::Read as _;

    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let request = json!({
        "protocol_version":1,
        "request_id":"gzip-snapshot",
        "method":"snapshot",
        "params":{}
    });
    let plain = server
        .http
        .post(format!("{}/ipc", server.base))
        .header("cookie", &cookie)
        .json(&request)
        .send()
        .await
        .unwrap();
    assert!(plain.headers().get("content-encoding").is_none());
    assert!(plain.headers().get("vary").is_none());
    let plain = plain.bytes().await.unwrap();
    assert!(plain.len() >= 1024);

    let compressed = server
        .http
        .post(format!("{}/ipc", server.base))
        .header("cookie", &cookie)
        .header("accept-encoding", "br;q=1, gzip;q=0.5")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(compressed.headers()["content-encoding"], "gzip");
    assert_eq!(compressed.headers()["vary"], "Accept-Encoding");
    let compressed = compressed.bytes().await.unwrap();
    assert!(compressed.len() < plain.len());
    let mut decoder = GzDecoder::new(&compressed[..]);
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    let answer: Value = serde_json::from_slice(&decoded).unwrap();
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["request_id"], "gzip-snapshot");
    assert!(answer["result"]["snapshot"].is_object());

    let refused = server
        .http
        .post(format!("{}/ipc", server.base))
        .header("cookie", &cookie)
        .header("accept-encoding", "gzip;q=0")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert!(refused.headers().get("content-encoding").is_none());

    let small = server
        .http
        .post(format!("{}/ipc", server.base))
        .header("cookie", &cookie)
        .header("accept-encoding", "gzip")
        .json(&json!({
            "protocol_version":1,
            "request_id":"gzip-staged",
            "method":"staged",
            "params":{}
        }))
        .send()
        .await
        .unwrap();
    assert!(small.headers().get("content-encoding").is_none());
}

#[tokio::test]
async fn immediate_runtime_setting_persists_without_applying_an_existing_draft() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let key = "YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS";
    let setting = |revision, value, immediate| {
        let mut params = json!({"revision":revision,"action":{
            "domain":"runtime","type":"set_setting","payload":{"key":key,"value":value}
        }});
        if immediate {
            params["apply"] = true.into();
        }
        params
    };
    let saved = server
        .ipc(&cookie, "dispatch", setting(0, "21", true))
        .await;
    assert_eq!(
        saved["result"]["action_summary"]["applied"], true,
        "{saved}"
    );
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let view = &snapshot["result"]["snapshot"];
    assert_eq!(view["domains"]["runtime"]["values"][key], "21");
    assert_eq!(view["drafts"]["runtime"]["dirty"], false);

    let staged = server
        .ipc(&cookie, "dispatch", setting(1, "22", false))
        .await;
    assert_eq!(staged["result"]["revision"], 2, "{staged}");
    let rejected = server
        .ipc(&cookie, "dispatch", setting(2, "23", true))
        .await;
    assert_eq!(rejected["error"]["code"], "unapplied_changes", "{rejected}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let view = &snapshot["result"]["snapshot"];
    assert_eq!(view["domains"]["runtime"]["values"][key], "22");
    assert_eq!(view["drafts"]["runtime"]["dirty"], true);
    let reloaded = server
        .ipc(&cookie, "reload", json!({"domain":"runtime","revision":2}))
        .await;
    assert_eq!(reloaded["ok"], true, "{reloaded}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["runtime"]["values"][key],
        "21"
    );
}

#[tokio::test]
async fn write_request_journal_replays_answers_without_executing_twice() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let params = json!({
        "revision":0,
        "action":{
            "domain":"runtime",
            "type":"patch",
            "payload":{"values":{"YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS":"21"}}
        }
    });
    let (status, first) = call_with_id(
        &server,
        &cookie,
        "retry-dispatch",
        "dispatch",
        params.clone(),
    )
    .await;
    assert_eq!(status, 200, "{first}");
    let (status, replay) = call_with_id(
        &server,
        &cookie,
        "retry-dispatch",
        "dispatch",
        params.clone(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(replay, first, "replayed answer changed");

    let (_, stale) =
        call_with_id(&server, &cookie, "fresh-stale", "dispatch", params.clone()).await;
    assert_eq!(stale["error"]["code"], "revision_conflict");
    let second_params = json!({
        "revision":1,
        "action":{
            "domain":"runtime",
            "type":"patch",
            "payload":{"values":{"YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS":"22"}}
        }
    });
    let (_, advanced) = call_with_id(
        &server,
        &cookie,
        "advance-revision",
        "dispatch",
        second_params,
    )
    .await;
    assert_eq!(advanced["result"]["revision"], 2, "{advanced}");
    let (_, stale_replay) = call_with_id(&server, &cookie, "fresh-stale", "dispatch", params).await;
    assert_eq!(stale_replay, stale, "failed write was not replayed");

    let read = json!({"domain":"claude","document":"settings"});
    let (_, first_read) = call_with_id(
        &server,
        &cookie,
        "retry-editor-read",
        "editor",
        read.clone(),
    )
    .await;
    assert_eq!(first_read["ok"], true, "{first_read}");
    let (_, replay_read) =
        call_with_id(&server, &cookie, "retry-editor-read", "editor", read).await;
    assert_eq!(replay_read, first_read);
}

#[tokio::test]
async fn browser_upload_capabilities_match_type_size_and_error_contracts() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    for (name, content, size) in [
        ("settings.html", b"{}".as_slice(), 2),
        ("settings.json", b"{}".as_slice(), 99),
    ] {
        let response = server
            .http
            .post(format!("{}/ipc/host/file-upload", server.base))
            .header("cookie", &cookie)
            .json(&json!({
                "purpose":"import",
                "name":name,
                "size":size,
                "data":STANDARD.encode(content),
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{name}");
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["message"],
            "The selected file is unavailable",
            "{name}"
        );
    }
    let yaml = server
        .http
        .post(format!("{}/ipc/host/file-upload", server.base))
        .header("cookie", &cookie)
        .json(&json!({
            "purpose":"import",
            "name":"settings.yaml",
            "size":15,
            "data":STANDARD.encode("model_list: []\n"),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(yaml.status(), 200);
    assert!(yaml.json::<Value>().await.unwrap()["token"].is_string());
}

#[tokio::test]
async fn web_session_store_survives_restart_and_logout_removes_its_digest() {
    let mut server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let token = cookie.split_once('=').unwrap().1.to_owned();
    let digest = format!("{:x}", Sha256::digest(token.as_bytes()));
    let store = server.dir.path().join(".litellm-runtime/web-sessions.json");
    assert!(
        !server
            .dir
            .path()
            .join(".litellm-runtime/rust-web-sessions.json")
            .exists()
    );
    let persisted: Value = serde_json::from_slice(&fs::read(&store).unwrap()).unwrap();
    assert_eq!(persisted["version"], 1);
    let sessions = persisted["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["digest"], digest);
    let expiry = sessions[0]["expires_at"].as_i64().unwrap();
    let now = chrono::Utc::now().timestamp();
    assert!(expiry > now + 29 * 86400 && expiry <= now + 30 * 86400 + 5);

    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    drop(server);
    let server = Server::launch(dir);
    let resumed = server
        .http
        .post(format!("{}/ipc", server.base))
        .header("cookie", &cookie)
        .json(&json!({
            "protocol_version":1,
            "request_id":"resumed-session",
            "method":"snapshot",
            "params":{}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resumed.status(), 200);
    assert!(
        resumed.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .starts_with(&format!("web-session={token};"))
    );
    assert_eq!(resumed.json::<Value>().await.unwrap()["ok"], true);
    let hello = server
        .http
        .post(format!("{}/ipc/hello", server.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(hello.status(), 200);
    assert_eq!(
        hello.json::<Value>().await.unwrap(),
        json!({"protocol_version":1,"ok":true,"session":{"expires_in":2592000}})
    );

    let logout = server
        .http
        .post(format!("{}/ipc/web/logout", server.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), 200);
    assert_eq!(logout.json::<Value>().await.unwrap(), json!({"ok":true}));
    let persisted: Value = serde_json::from_slice(&fs::read(&store).unwrap()).unwrap();
    assert_eq!(persisted["version"], 1);
    assert_eq!(persisted["sessions"], json!([]));
    let gone = server
        .http
        .post(format!("{}/ipc/hello", server.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status(), 401);
}

#[tokio::test]
async fn patch_and_job_events_are_delivered_over_ipc_stream() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let subscription = server.ipc(&cookie, "subscribe", json!({})).await;
    let id = subscription["result"]["subscription_id"].as_str().unwrap();
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"runtime",
                    "type":"patch",
                    "payload":{"values":{"YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS":"23"}}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let snapshot = server
        .http
        .get(format!(
            "{}/ipc/events?subscription_id={id}&timeout=1",
            server.base
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(snapshot["event"]["event"], "snapshot", "{snapshot}");
    let staged = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":1,
                "action":{
                    "domain":"runtime",
                    "type":"patch",
                    "payload":{"values":{"YOUNG_ROUTER_REQUEST_TIMEOUT_SECONDS":"24"}}
                }
            }),
        )
        .await;
    assert_eq!(staged["ok"], true, "{staged}");
    let patch = server
        .http
        .get(format!(
            "{}/ipc/events?subscription_id={id}&timeout=1",
            server.base
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(patch["event"]["event"], "patch", "{patch}");
    assert_eq!(patch["event"]["revision"], 2, "{patch}");

    let jobs = server
        .ipc(&cookie, "subscribe", json!({"topics":["job"]}))
        .await;
    let job_subscription = jobs["result"]["subscription_id"].as_str().unwrap();
    let dispatched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":2,
                "action":{
                    "domain":"providers_models",
                    "type":"probe",
                    "payload":{"kind":"reachability","model_id":"missing-model"}
                }
            }),
        )
        .await;
    assert_eq!(dispatched["ok"], true, "{dispatched}");
    let job_id = dispatched["result"]["job_id"].as_str().unwrap();
    let running = server
        .http
        .get(format!(
            "{}/ipc/events?subscription_id={job_subscription}&timeout=2",
            server.base
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(running["event"]["event"], "job", "{running}");
    assert_eq!(running["event"]["job_id"], job_id);
    assert_eq!(running["event"]["state"], "running");
    let finished = server
        .http
        .get(format!(
            "{}/ipc/events?subscription_id={job_subscription}&timeout=2",
            server.base
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(finished["event"]["event"], "job", "{finished}");
    assert_eq!(finished["event"]["job_id"], job_id);
    assert_eq!(finished["event"]["state"], "done");
    assert!(finished["event"]["result"].is_object());
}

#[tokio::test]
async fn state_event_after_external_dispatch_returns_a_fresh_snapshot() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let subscription = server.ipc(&cookie, "subscribe", json!({})).await;
    let id = subscription["result"]["subscription_id"].as_str().unwrap();
    let changed = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{"domain":"providers_models","type":"provider.delete","payload":{"provider_id":"default"}}
            }),
        )
        .await;
    assert_eq!(changed["ok"], true, "{changed}");
    let event: Value = server
        .http
        .get(format!(
            "{}/ipc/events?subscription_id={id}&timeout=1",
            server.base
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        matches!(
            event["event"]["event"].as_str(),
            Some("snapshot" | "patch" | "resync")
        ),
        "{event}"
    );
    assert_eq!(event["event"]["revision"], 1, "{event}");
    let fresh = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        fresh["result"]["snapshot"]["providers_models"]["providers"],
        json!([]),
        "{fresh}"
    );
    assert_eq!(
        fresh["result"]["snapshot"]["revision"],
        event["event"]["revision"]
    );
}

#[tokio::test]
async fn logout_discards_session_bound_capabilities_and_subscriptions() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let owner = server.login_cookie().await;
    let other = server.login_cookie().await;
    let source = server.dir.path().join("logout-import.json");
    fs::write(
        &source,
        json!({
            "format":"young-router-core-package",
            "version":1,
            "sections":{"language":{"domain":"language","choice":"en"}}
        })
        .to_string(),
    )
    .unwrap();
    let register = |purpose: &str| {
        let path = source.clone();
        let purpose = purpose.to_owned();
        let server = &server;
        let owner = owner.clone();
        async move {
            server
                .http
                .post(format!("{}/ipc/host/file-capability", server.base))
                .header("cookie", owner)
                .json(&json!({"purpose":purpose,"path":path}))
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()["token"]
                .as_str()
                .unwrap()
                .to_owned()
        }
    };
    let source_token = register("import").await;
    let file_token = register("import").await;
    let plan = server
        .ipc(
            &owner,
            "import_preview",
            json!({"source_token":source_token,"revision":0}),
        )
        .await;
    assert_eq!(plan["ok"], true, "{plan}");
    let plan_token = plan["result"]["import_plan_token"].clone();
    let editor = server
        .ipc(
            &owner,
            "editor",
            json!({"domain":"claude","document":"settings"}),
        )
        .await;
    assert_eq!(editor["ok"], true, "{editor}");
    let editor_token = editor["result"]["editor_token"].clone();
    let subscription = server.ipc(&owner, "subscribe", json!({})).await;
    let subscription_id = subscription["result"]["subscription_id"].as_str().unwrap();

    let logout = server
        .http
        .post(format!("{}/ipc/web/logout", server.base))
        .header("cookie", &owner)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), 200);

    let expired_editor = server
        .ipc(
            &other,
            "editor",
            json!({"editor_token":editor_token,"text":"{}"}),
        )
        .await;
    assert_eq!(expired_editor["error"]["code"], "invalid_editor");
    let expired_plan = server
        .ipc(
            &other,
            "import",
            json!({"revision":0,"sections":["language"],"import_plan_token":plan_token}),
        )
        .await;
    assert_eq!(expired_plan["error"]["code"], "invalid_import_plan");
    let expired_file = server
        .ipc(
            &other,
            "import_preview",
            json!({"source_token":file_token,"revision":0}),
        )
        .await;
    assert_eq!(expired_file["error"]["code"], "invalid_file_capability");
    let gone = server
        .http
        .get(format!(
            "{}/ipc/events?subscription_id={subscription_id}&timeout=0",
            server.base
        ))
        .header("cookie", &other)
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status(), 410);
}
