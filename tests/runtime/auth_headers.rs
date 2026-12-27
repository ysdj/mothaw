use super::Server;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const ROUTER_KEY: &str = "router-test-key";
const UPSTREAM_KEY: &str = "upstream-test-key";
const UPSTREAM_AUTHORIZATION: &str = "Bearer upstream-test-key";

type HeaderCase = (&'static str, Vec<(&'static str, String)>);

#[derive(Clone)]
struct CapturedRequest {
    uri: String,
    headers: HeaderMap,
}

type Seen = Arc<Mutex<Vec<CapturedRequest>>>;

#[derive(Clone, Copy, Debug)]
enum Endpoint {
    Chat,
    Gemini,
}

impl Endpoint {
    fn label(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Gemini => "gemini",
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum AuthFailure {
    Missing,
    Malformed,
    Invalid,
}

impl AuthFailure {
    fn message(self) -> &'static str {
        match self {
            Self::Missing => "Authentication Error, No api key passed in.",
            Self::Malformed => {
                "Authentication Error, Malformed API Key passed in. Ensure Key has `Bearer ` prefix."
            }
            Self::Invalid => {
                "Authentication Error, Invalid proxy server token passed. The key does not match the master key, and no database is configured to look up virtual keys. Set DATABASE_URL to use virtual keys."
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Outcome {
    Accepted,
    Rejected(AuthFailure),
}

fn config(addr: std::net::SocketAddr) -> String {
    format!(
        r#"general_settings: {{master_key: {ROUTER_KEY}}}
model_list:
 - model_name: AuthModel
   litellm_params: {{model: openai/auth-upstream, api_key: {UPSTREAM_KEY}, api_base: http://{addr}/v1}}
   model_info: {{id: 11111111, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}
"#
    )
}

async fn upstream(
    State(seen): State<Seen>,
    uri: Uri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    seen.lock().unwrap().push(CapturedRequest {
        uri: uri.to_string(),
        headers,
    });
    Json(json!({
        "id": "chatcmpl-auth-headers",
        "object": "chat.completion",
        "model": body["model"],
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    }))
    .into_response()
}

async fn start_upstream() -> (std::net::SocketAddr, Seen, tokio::task::JoinHandle<()>) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(upstream).with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, seen, task)
}

async fn send(
    server: &Server,
    endpoint: Endpoint,
    headers: &[(&str, String)],
    query: Option<&str>,
) -> reqwest::Response {
    let (path, body) = match endpoint {
        Endpoint::Chat => (
            "/v1/chat/completions",
            json!({
                "model": "AuthModel",
                "messages": [{"role": "user", "content": "hello"}]
            }),
        ),
        Endpoint::Gemini => (
            "/v1beta/models/AuthModel:generateContent",
            json!({
                "contents": [{"role": "user", "parts": [{"text": "hello"}]}]
            }),
        ),
    };
    let url = match query {
        Some(query) => format!("{}{path}?{query}", server.base),
        None => format!("{}{path}", server.base),
    };
    let mut request = server.http.post(url).json(&body);
    for (name, value) in headers {
        request = request.header(*name, value.as_str());
    }
    request.send().await.unwrap()
}

fn captured_count(seen: &Seen) -> usize {
    seen.lock().unwrap().len()
}

fn assert_clean_upstream(captured: &CapturedRequest, context: &str) {
    assert_eq!(
        captured.uri, "/v1/chat/completions",
        "{context}: unexpected upstream URI"
    );
    assert_eq!(
        captured
            .headers
            .get_all(header::AUTHORIZATION)
            .iter()
            .count(),
        1,
        "{context}: expected exactly one provider authorization header"
    );
    assert_eq!(
        captured.headers[header::AUTHORIZATION],
        UPSTREAM_AUTHORIZATION,
        "{context}: inbound authorization replaced the provider credential"
    );
    for name in [
        "api-key",
        "x-api-key",
        "x-goog-api-key",
        "ocp-apim-subscription-key",
        "x-litellm-api-key",
    ] {
        assert!(
            !captured.headers.contains_key(name),
            "{context}: client credential header {name} leaked upstream"
        );
    }
    for value in captured.headers.values() {
        assert!(
            !value.to_str().unwrap_or_default().contains(ROUTER_KEY),
            "{context}: router credential leaked in upstream header {value:?}"
        );
    }
}

async fn assert_auth_error(response: reqwest::Response, expected: AuthFailure, context: &str) {
    assert_eq!(
        response.status().as_u16(),
        StatusCode::UNAUTHORIZED.as_u16(),
        "{context}"
    );
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body,
        json!({
            "error": {
                "message": expected.message(),
                "type": "auth_error",
                "param": null,
                "code": "401"
            }
        }),
        "{context}"
    );
}

async fn assert_outcome(
    server: &Server,
    seen: &Seen,
    endpoint: Endpoint,
    label: &str,
    headers: &[(&str, String)],
    query: Option<&str>,
    outcome: Outcome,
) {
    let context = format!("{} / {label}", endpoint.label());
    let before = captured_count(seen);
    let response = send(server, endpoint, headers, query).await;
    match outcome {
        Outcome::Accepted => {
            assert_eq!(
                response.status().as_u16(),
                StatusCode::OK.as_u16(),
                "{context}"
            );
            let _: Value = response.json().await.unwrap();
            assert_eq!(
                captured_count(seen),
                before + 1,
                "{context}: accepted credential did not reach upstream"
            );
            let captured = seen.lock().unwrap().last().cloned().unwrap();
            assert_clean_upstream(&captured, &context);
        }
        Outcome::Rejected(expected) => {
            assert_eq!(
                captured_count(seen),
                before,
                "{context}: rejected credential reached upstream"
            );
            assert_auth_error(response, expected, &context).await;
        }
    }
}

fn accepted_cases() -> Vec<HeaderCase> {
    let bearer = format!("Bearer {ROUTER_KEY}");
    let basic = format!("Basic {ROUTER_KEY}");
    let dpop = format!("DPoP {ROUTER_KEY}");
    let lower_bearer = format!("bearer {ROUTER_KEY}");
    let upper_bearer = format!("BEARER {ROUTER_KEY}");
    vec![
        (
            "x-litellm-api-key raw",
            vec![("x-litellm-api-key", ROUTER_KEY.to_owned())],
        ),
        (
            "x-litellm-api-key Bearer",
            vec![("x-litellm-api-key", bearer.clone())],
        ),
        (
            "x-litellm-api-key Basic",
            vec![("x-litellm-api-key", basic.clone())],
        ),
        (
            "x-litellm-api-key DPoP",
            vec![("x-litellm-api-key", dpop.clone())],
        ),
        (
            "x-litellm-api-key lowercase bearer",
            vec![("x-litellm-api-key", lower_bearer.clone())],
        ),
        (
            "Authorization Bearer",
            vec![("Authorization", bearer.clone())],
        ),
        (
            "Authorization Basic",
            vec![("Authorization", basic.clone())],
        ),
        (
            "Authorization lowercase bearer",
            vec![("Authorization", lower_bearer)],
        ),
        ("Authorization DPoP", vec![("Authorization", dpop)]),
        (
            "Authorization uppercase BEARER",
            vec![("Authorization", upper_bearer)],
        ),
        ("API-Key", vec![("API-Key", ROUTER_KEY.to_owned())]),
        ("x-api-key", vec![("x-api-key", ROUTER_KEY.to_owned())]),
        (
            "x-goog-api-key",
            vec![("x-goog-api-key", ROUTER_KEY.to_owned())],
        ),
        (
            "Ocp-Apim-Subscription-Key",
            vec![("Ocp-Apim-Subscription-Key", ROUTER_KEY.to_owned())],
        ),
    ]
}

#[tokio::test]
async fn accepted_litellm_credentials_authenticate_both_wires_and_are_not_forwarded() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));

    for endpoint in [Endpoint::Chat, Endpoint::Gemini] {
        for (label, headers) in accepted_cases() {
            assert_outcome(
                &server,
                &seen,
                endpoint,
                label,
                &headers,
                None,
                Outcome::Accepted,
            )
            .await;
        }
    }
    assert_outcome(
        &server,
        &seen,
        Endpoint::Gemini,
        "generateContent query key",
        &[],
        Some(&format!("alt=json&key={ROUTER_KEY}")),
        Outcome::Accepted,
    )
    .await;

    task.abort();
}

#[tokio::test]
async fn malformed_auth_and_empty_headers_match_litellm_precedence_semantics() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let raw_key = vec![("Authorization", ROUTER_KEY.to_owned())];
    let malformed_bearer = vec![
        ("Authorization", "Bearer".to_owned()),
        ("x-goog-api-key", ROUTER_KEY.to_owned()),
    ];
    let unknown_scheme = vec![
        ("Authorization", "Token client".to_owned()),
        ("x-goog-api-key", ROUTER_KEY.to_owned()),
    ];
    let unmatched_custom = vec![
        ("x-litellm-api-key", "Bearer".to_owned()),
        ("Authorization", format!("Bearer {ROUTER_KEY}")),
    ];

    for endpoint in [Endpoint::Chat, Endpoint::Gemini] {
        for (label, headers) in [
            ("no credential", Vec::new()),
            (
                "empty x-litellm-api-key",
                vec![("x-litellm-api-key", String::new())],
            ),
            (
                "empty Authorization",
                vec![("Authorization", String::new())],
            ),
            ("empty API-Key", vec![("API-Key", String::new())]),
            ("empty x-api-key", vec![("x-api-key", String::new())]),
            (
                "empty x-goog-api-key",
                vec![("x-goog-api-key", String::new())],
            ),
            (
                "empty Ocp-Apim-Subscription-Key",
                vec![("Ocp-Apim-Subscription-Key", String::new())],
            ),
            ("raw Authorization", raw_key.clone()),
            ("malformed Authorization Bearer", malformed_bearer.clone()),
            ("unknown Authorization scheme", unknown_scheme.clone()),
            ("unmatched x-litellm-api-key", unmatched_custom.clone()),
        ] {
            let expected = if label == "raw Authorization"
                || label == "malformed Authorization Bearer"
                || label == "unknown Authorization scheme"
            {
                AuthFailure::Malformed
            } else if label == "unmatched x-litellm-api-key" {
                AuthFailure::Invalid
            } else {
                AuthFailure::Missing
            };
            assert_outcome(
                &server,
                &seen,
                endpoint,
                label,
                &headers,
                None,
                Outcome::Rejected(expected),
            )
            .await;
        }

        for (label, headers) in [
            (
                "empty x-litellm-api-key falls through to Authorization",
                vec![
                    ("x-litellm-api-key", String::new()),
                    ("Authorization", format!("Bearer {ROUTER_KEY}")),
                ],
            ),
            (
                "empty Authorization falls through to API-Key",
                vec![
                    ("Authorization", String::new()),
                    ("API-Key", ROUTER_KEY.to_owned()),
                ],
            ),
            (
                "empty API-Key falls through to x-api-key",
                vec![
                    ("API-Key", String::new()),
                    ("x-api-key", ROUTER_KEY.to_owned()),
                ],
            ),
            (
                "empty x-api-key falls through to x-goog-api-key",
                vec![
                    ("x-api-key", String::new()),
                    ("x-goog-api-key", ROUTER_KEY.to_owned()),
                ],
            ),
            (
                "empty x-goog-api-key falls through to Ocp-Apim-Subscription-Key",
                vec![
                    ("x-goog-api-key", String::new()),
                    ("Ocp-Apim-Subscription-Key", ROUTER_KEY.to_owned()),
                ],
            ),
        ] {
            assert_outcome(
                &server,
                &seen,
                endpoint,
                label,
                &headers,
                None,
                Outcome::Accepted,
            )
            .await;
        }
    }

    assert_outcome(
        &server,
        &seen,
        Endpoint::Gemini,
        "empty Ocp-Apim-Subscription-Key falls through to query key",
        &[("Ocp-Apim-Subscription-Key", String::new())],
        Some(&format!("key={ROUTER_KEY}")),
        Outcome::Accepted,
    )
    .await;
    assert_outcome(
        &server,
        &seen,
        Endpoint::Gemini,
        "empty Authorization falls through to query key",
        &[("Authorization", String::new())],
        Some(&format!("key={ROUTER_KEY}")),
        Outcome::Accepted,
    )
    .await;

    task.abort();
}

#[tokio::test]
async fn fixed_header_order_and_route_scoped_query_fallback_match_litellm() {
    let (addr, seen, task) = start_upstream().await;
    let server = Server::start(&config(addr));
    let valid_authorization = format!("Bearer {ROUTER_KEY}");
    let valid_goog = ROUTER_KEY.to_owned();
    let valid_api_key = ROUTER_KEY.to_owned();
    let valid_x_api = ROUTER_KEY.to_owned();
    let valid_ocp = ROUTER_KEY.to_owned();
    let valid_query = format!("key={ROUTER_KEY}");
    let invalid_query = "key=not-the-router-key".to_owned();

    let shared_cases = [
        (
            "x-litellm-api-key invalid beats Authorization",
            vec![
                ("x-litellm-api-key", "wrong".to_owned()),
                ("Authorization", valid_authorization.clone()),
            ],
            Outcome::Rejected(AuthFailure::Invalid),
        ),
        (
            "Authorization valid beats API-Key invalid",
            vec![
                ("Authorization", valid_authorization.clone()),
                ("API-Key", "wrong".to_owned()),
            ],
            Outcome::Accepted,
        ),
        (
            "API-Key invalid beats x-api-key",
            vec![
                ("API-Key", "wrong".to_owned()),
                ("x-api-key", valid_x_api.clone()),
            ],
            Outcome::Rejected(AuthFailure::Invalid),
        ),
        (
            "x-api-key valid beats x-goog-api-key invalid",
            vec![
                ("x-api-key", valid_x_api.clone()),
                ("x-goog-api-key", "wrong".to_owned()),
            ],
            Outcome::Accepted,
        ),
        (
            "x-goog-api-key invalid beats Ocp-Apim-Subscription-Key",
            vec![
                ("x-goog-api-key", "wrong".to_owned()),
                ("Ocp-Apim-Subscription-Key", valid_ocp.clone()),
            ],
            Outcome::Rejected(AuthFailure::Invalid),
        ),
        (
            "x-goog-api-key valid beats Ocp-Apim-Subscription-Key invalid",
            vec![
                ("x-goog-api-key", valid_goog.clone()),
                ("Ocp-Apim-Subscription-Key", "wrong".to_owned()),
            ],
            Outcome::Accepted,
        ),
        (
            "malformed Authorization beats x-goog-api-key",
            vec![
                ("Authorization", "Bearer".to_owned()),
                ("x-goog-api-key", valid_goog.clone()),
            ],
            Outcome::Rejected(AuthFailure::Malformed),
        ),
        (
            "Bearer double space preserves the leading token separator",
            vec![("Authorization", format!("Bearer  {ROUTER_KEY}"))],
            Outcome::Rejected(AuthFailure::Invalid),
        ),
        (
            "Bearer tab is not a Bearer prefix",
            vec![("Authorization", format!("Bearer\t{ROUTER_KEY}"))],
            Outcome::Rejected(AuthFailure::Malformed),
        ),
    ];
    for endpoint in [Endpoint::Chat, Endpoint::Gemini] {
        for (label, headers, outcome) in &shared_cases {
            assert_outcome(&server, &seen, endpoint, label, headers, None, *outcome).await;
        }
    }

    assert_outcome(
        &server,
        &seen,
        Endpoint::Chat,
        "route-scoped query key is ignored by chat",
        &[],
        Some(&valid_query),
        Outcome::Rejected(AuthFailure::Missing),
    )
    .await;

    let gemini_cases = [
        (
            "Ocp-Apim-Subscription-Key invalid beats query key",
            vec![("Ocp-Apim-Subscription-Key", "wrong".to_owned())],
            Some(valid_query.as_str()),
            Outcome::Rejected(AuthFailure::Invalid),
        ),
        (
            "Ocp-Apim-Subscription-Key valid beats invalid query key",
            vec![("Ocp-Apim-Subscription-Key", valid_ocp)],
            Some(invalid_query.as_str()),
            Outcome::Accepted,
        ),
        (
            "x-goog-api-key invalid beats query key",
            vec![("x-goog-api-key", "wrong".to_owned())],
            Some(valid_query.as_str()),
            Outcome::Rejected(AuthFailure::Invalid),
        ),
        (
            "x-goog-api-key valid beats invalid query key",
            vec![("x-goog-api-key", valid_goog)],
            Some(invalid_query.as_str()),
            Outcome::Accepted,
        ),
        (
            "API-Key invalid beats query key",
            vec![("API-Key", "wrong".to_owned())],
            Some(valid_query.as_str()),
            Outcome::Rejected(AuthFailure::Invalid),
        ),
        (
            "API-Key valid beats invalid query key",
            vec![("API-Key", valid_api_key)],
            Some(invalid_query.as_str()),
            Outcome::Accepted,
        ),
        (
            "invalid query key",
            vec![],
            Some(invalid_query.as_str()),
            Outcome::Rejected(AuthFailure::Invalid),
        ),
        (
            "empty query key",
            vec![],
            Some("key="),
            Outcome::Rejected(AuthFailure::Missing),
        ),
    ];
    for (label, headers, query, outcome) in gemini_cases {
        assert_outcome(
            &server,
            &seen,
            Endpoint::Gemini,
            label,
            &headers,
            query,
            outcome,
        )
        .await;
    }

    task.abort();
}
