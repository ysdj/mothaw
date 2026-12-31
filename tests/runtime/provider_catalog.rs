use super::*;

#[tokio::test]
async fn managed_auth_kind_is_projected_for_the_provider_workbench() {
    let raw = r#"
general_settings: {master_key: client}
providers:
  workbuddy:
    enabled: true
    api_base: https://workbuddy.example/v1
    api_keys: [{name: account, value: secret}]
    x-young-router-provider-auth: {kind: workbuddy_global_login}
model_list:
  - model_name: workbuddy-chat
    litellm_params: {model: workbuddy/auto, api_key_name: account}
    model_info: {id: 1234abcd, provider: workbuddy}
"#;
    let server = Server::start(raw);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let row = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"][0];
    assert_eq!(row["auth_kind"], "workbuddy_global_login");
    assert_eq!(row["provider_type"], "custom");
}

#[tokio::test]
async fn agent_model_catalog_hides_generation_routes_by_default_and_can_show_them() {
    let raw = r#"
general_settings: {master_key: client}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: secret}]
model_list:
  - model_name: chat-route
    litellm_params: {model: openai/gpt-4.1}
    model_info: {provider: relay, api_key_name: primary, max_input_tokens: 1000000}
  - model_name: image-route
    litellm_params: {model: openai/gpt-image-1, mode: image_generation}
    model_info: {provider: relay, api_key_name: primary, mode: image_generation}
"#;
    let default_server = Server::start(raw);
    for path in ["/v1/models", "/models", "/codex/models"] {
        let response: Value = default_server
            .http
            .get(format!("{}{path}", default_server.base))
            .header("user-agent", "Codex/0.154.0")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let rows = response["data"]
            .as_array()
            .or_else(|| response["models"].as_array())
            .unwrap();
        assert!(
            rows.iter()
                .any(|row| row["id"] == "chat-route" || row["slug"] == "chat-route")
        );
        assert!(
            !rows
                .iter()
                .any(|row| row["id"] == "image-route" || row["slug"] == "image-route")
        );
    }
    let browser: Value = default_server
        .http
        .get(format!("{}/v1/models", default_server.base))
        .header("user-agent", "Mozilla/5.0")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        browser["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "image-route")
    );

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("runtime-settings.env"),
        "YOUNG_ROUTER_AGENT_MODEL_LIST_HIDE_GENERATION=0\n",
    )
    .unwrap();
    let unfiltered_server = Server::launch(dir);
    let response: Value = unfiltered_server
        .http
        .get(format!("{}/v1/models", unfiltered_server.base))
        .header("user-agent", "Codex/0.154.0")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        response["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "image-route")
    );
}

#[tokio::test]
async fn tagged_credentials_identify_generic_agent_clients() {
    let raw = r#"
general_settings: {master_key: client}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: secret}]
model_list:
  - model_name: chat-route
    litellm_params: {model: openai/gpt-4.1}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: image-route
    litellm_params: {model: openai/gpt-image-1, mode: image_generation}
    model_info: {provider: relay, api_key_name: primary, mode: image_generation}
"#;
    let server = Server::start(raw);
    let ids = |response: Value| {
        response["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    for credential in ["Bearer client-qoder", "Bearer client-Qoder"] {
        let response: Value = server
            .http
            .get(format!("{}/v1/models", server.base))
            .header("user-agent", "Bun/1.3.14")
            .header("authorization", credential)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ids(response), ["chat-route"], "{credential}");
    }
    let response: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("user-agent", "Bun/1.3.14")
        .header("x-api-key", "client-qoder")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ids(response), ["chat-route"]);
    let response: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("user-agent", "Bun/1.3.14")
        .bearer_auth("client")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ids(response), ["chat-route", "image-route"]);
    for user_agent in ["myzed/1.0", "xcontinue/1.0", "almanac/1.0"] {
        let response: Value = server
            .http
            .get(format!("{}/v1/models", server.base))
            .header("user-agent", user_agent)
            .bearer_auth("client")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ids(response), ["chat-route", "image-route"], "{user_agent}");
    }
    let response: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("user-agent", "curl/8.7.1")
        .header("x-gateway-client", "   ")
        .bearer_auth("client")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ids(response), ["chat-route", "image-route"]);
    for invalid in [
        "client-",
        "client-bad!",
        "client-abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklm",
    ] {
        let response = server
            .http
            .get(format!("{}/v1/models", server.base))
            .header("user-agent", "Bun/1.3.14")
            .bearer_auth(invalid)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401, "{invalid}");
    }
}

#[tokio::test]
async fn model_selector_accepts_only_supported_surfaces_and_requires_the_gateway_key() {
    let raw = r#"
general_settings: {master_key: client}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: secret}]
model_list:
  - model_name: exact-model
    litellm_params: {model: openai/gpt-4.1, order: 1}
    model_info: {provider: relay, api_key_name: primary, max_input_tokens: 1000000}
"#;
    let server = Server::start(raw);
    for surface in ["cc", "ccd", "ccr"] {
        let response = server
            .http
            .get(format!("{}/api/model_selector/{surface}", server.base))
            .bearer_auth("client")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{surface}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["model_selector_config"][0]["id"], surface);
        assert_eq!(
            body["model_selector_config"][0]["models"][0]["id"],
            "exact-model"
        );
    }

    for surface in ["", "other", "cc/extra"] {
        let response = server
            .http
            .get(format!("{}/api/model_selector/{surface}", server.base))
            .bearer_auth("client")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "{surface:?}");
        assert_eq!(
            response.json::<Value>().await.unwrap()["detail"],
            "Not Found"
        );
    }

    let unauthorized = server
        .http
        .get(format!("{}/api/model_selector/cc", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401);

    let head = server
        .http
        .head(format!("{}/api/model_selector/cc", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 405);
    assert_eq!(head.headers()["allow"], "GET");

    let post = server
        .http
        .post(format!("{}/api/model_selector/cc", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(post.status(), 405);
    assert_eq!(post.headers()["allow"], "GET");
}

#[tokio::test]
async fn provider_catalog_reads_unrouted_models_with_selected_key() {
    use axum::{Json, Router, http::HeaderMap, response::IntoResponse, routing::get};
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new((
        String::new(),
        String::new(),
        String::new(),
        String::new(),
    )));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/v1/models",
        get(move |headers: HeaderMap| {
            let value = |name: &str| {
                headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned()
            };
            *capture.lock().unwrap() = (
                value("authorization"),
                value("accept"),
                value("accept-language"),
                value("user-agent"),
            );
            async {
                Json(serde_json::json!({"data":[{"id":"MiNi"},{"id":"plain"}]})).into_response()
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  demo:\n    api_base: {base}/v1\n    api_keys:\n      - {{name: One, value: secret-one}}\n      - {{name: Two, value: secret-two}}\nmodel_list: []\n"
    );
    let server = Server::start(&raw);
    let cookie = server.login_cookie().await;
    let result = server
        .ipc(
            &cookie,
            "dispatch",
            serde_json::json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"provider_id":"demo","api_key_name":"Two"}
                }
            }),
        )
        .await;
    let summary = &result["result"]["action_summary"];
    assert_eq!(summary["operation"], "fetch_models", "{result}");
    assert_eq!(summary["available"], true, "{result}");
    assert_eq!(summary["models"], serde_json::json!(["MiNi", "plain"]));
    assert_eq!(summary["api_key_name"], "Two");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.0, "Bearer secret-two");
    assert_eq!(seen.1, "application/json");
    assert_eq!(seen.2, "zh-CN,zh;q=0.9,en;q=0.8");
    assert!(seen.3.starts_with("Mozilla/5.0"), "{}", seen.3);
    assert!(
        !seen.3.to_ascii_lowercase().contains("young router"),
        "{}",
        seen.3
    );
    drop(seen);
    assert!(!result.to_string().contains("secret-two"));
    task.abort();
}

#[tokio::test]
async fn provider_catalog_publishes_declared_capabilities_and_persists_selected_imports() {
    use axum::{Json, Router, response::IntoResponse, routing::get};
    let budget = json!({
        "instructions":"Verify the result.",
        "deadline_template":"Finish by {{ deadline }}.",
        "budget_seconds":3600
    });
    let catalog = json!({"data":[
        {"id":"model-b","supported_tools":["web_search"]},
        {
            "id":"new-cog",
            "supported_endpoint_types":["openai", "video-create", "task-query", "content"],
            "supported_reasoning_levels":[{"effort":"persistent"}],
            "model_messages":{"persistent_turn_budget":budget}
        },
        {
            "id":"model-image",
            "type":"image",
            "architecture":{
                "input_modalities":["text","image"],
                "output_modalities":["image"]
            },
            "supported_parameters":["size","quality"],
            "default_parameters":{"quality":"auto"}
        },
        {"id":"model-a","supports_web_search":false},
        {"id":"unlisted-voice","output_modalities":["audio"]},
        {"id":"model-a","supports_web_search":true},
        {"id":"model-compact","capabilities":{"supports_responses_compaction":true}},
        {"id":"gpt-native","model_info":{"supports_codex_persistent_mode":false}},
        {"id":"undeclared","supported_reasoning_levels":[{"effort":"high"}]}
    ]});
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let response = catalog.clone();
    let app = Router::new().route(
        "/v1/models",
        get(move || {
            let response = response.clone();
            async move { Json(response).into_response() }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  demo:\n    api_base: {base}/v1\n    api_keys: [{{name: One, value: secret-one}}]\nmodel_list: []\n"
    );
    let server = Server::start(&raw);
    let cookie = server.login_cookie().await;
    let fetched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"provider_id":"demo","api_key_name":"One"}
                }
            }),
        )
        .await;
    assert_eq!(fetched["ok"], true, "{fetched}");
    let summary = &fetched["result"]["action_summary"];
    assert_eq!(summary["models"].as_array().unwrap().len(), 8);
    assert!(summary.get("video_models").is_none());
    assert!(summary.get("image_models").is_none());
    let cache: Value =
        serde_json::from_slice(&fs::read(server.dir.path().join("model-contexts.json")).unwrap())
            .unwrap();
    assert_eq!(cache["video_generators"]["new-cog"], true);
    assert_eq!(
        summary["model_capabilities"]["model-b"],
        json!({"supports_web_search":true})
    );
    assert_eq!(
        summary["model_capabilities"]["model-a"],
        json!({"supports_web_search":false})
    );
    assert_eq!(
        summary["model_capabilities"]["new-cog"],
        json!({
            "mode":"video_generation",
            "supports_codex_persistent_mode":true,
            "codex_persistent_turn_budget":budget
        })
    );
    assert_eq!(
        summary["model_capabilities"]["model-compact"],
        json!({"supports_responses_compaction":true})
    );
    assert_eq!(
        summary["model_capabilities"]["gpt-native"],
        json!({"supports_codex_persistent_mode":false})
    );
    assert_eq!(
        summary["model_capabilities"]["model-image"]["image_model_metadata"],
        json!({
            "type":"image",
            "input_modalities":["text","image"],
            "output_modalities":["image"],
            "supported_parameters":["size","quality"],
            "default_parameters":{"quality":"auto"},
            "id":"model-image"
        })
    );
    assert!(summary["model_capabilities"].get("undeclared").is_none());
    assert_eq!(
        summary["model_capabilities"]["unlisted-voice"]["mode"],
        "audio_generation"
    );

    let added = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"model.add_many",
                    "payload":{
                        "provider_id":"demo",
                        "models":[
                            {
                                "name":"New alias",
                                "upstream_model":"new-cog",
                                "api_key_name":"One",
                                "model_info_extra":summary["model_capabilities"]["new-cog"],
                                "supports_codex_persistent_mode":true,
                                "codex_persistent_turn_budget":budget
                            },
                            {
                                "name":"Audio route",
                                "upstream_model":"unlisted-voice",
                                "api_key_name":"One",
                                "model_info_extra":summary["model_capabilities"]["unlisted-voice"]
                            },
                            {
                                "name":"Web route",
                                "upstream_model":"model-b",
                                "api_key_name":"One",
                                "supports_web_search":true
                            },
                            {
                                "name":"Compact route",
                                "upstream_model":"model-compact",
                                "api_key_name":"One",
                                "supports_compaction":true
                            }
                        ]
                    }
                }
            }),
        )
        .await;
    assert_eq!(added["ok"], true, "{added}");
    let revision = added["result"]["revision"].as_u64().unwrap();
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"domain":"providers_models","revision":revision}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let saved: serde_yaml::Value =
        serde_yaml::from_str(&fs::read_to_string(server.dir.path().join("router.yaml")).unwrap())
            .unwrap();
    let rows = saved["model_list"].as_sequence().unwrap();
    let saved_model = |name: &str| {
        rows.iter()
            .find(|row| row["model_name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("missing saved model {name}"))
    };
    let persistent = saved_model("New alias");
    assert_eq!(
        persistent["model_info"]["mode"].as_str(),
        Some("video_generation")
    );
    assert_eq!(
        saved_model("Audio route")["model_info"]["mode"].as_str(),
        Some("audio_generation")
    );
    assert_eq!(
        persistent["litellm_params"]["model"].as_str(),
        Some("openai/new-cog")
    );
    assert_eq!(
        persistent["model_info"]["upstream_url_surface"].as_str(),
        Some("openai/responses")
    );
    assert_eq!(
        persistent["model_info"]["upstream_protocol_mode"].as_str(),
        Some("fixed")
    );
    assert_eq!(
        persistent["model_info"]["supports_codex_persistent_mode"].as_bool(),
        Some(true)
    );
    assert_eq!(
        persistent["model_info"]["codex_persistent_turn_budget"],
        serde_yaml::to_value(&budget).unwrap()
    );
    assert_eq!(
        saved_model("Web route")["model_info"]["supports_web_search"].as_bool(),
        Some(true)
    );
    assert_eq!(
        saved_model("Compact route")["model_info"]["supports_responses_compaction"].as_bool(),
        Some(true)
    );
    let listing: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("user-agent", "Mozilla/5.0")
        .bearer_auth("client")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let video = listing["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "New alias")
        .unwrap_or_else(|| panic!("missing remembered video route: {listing}"));
    assert_eq!(video["conversation"], false);
    task.abort();
}

#[tokio::test]
async fn provider_catalog_merges_registry_image_metadata_without_overriding_catalog_values() {
    use axum::{Json, Router, response::IntoResponse, routing::get};
    let catalog = json!({"data":[
        {"id":"relay-image-cached"},
        {"id":"relay-image-direct","type":"image","supported_parameters":["direct"]},
        {"id":"plain-model"}
    ]});
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let response = catalog.clone();
    let app = Router::new().route(
        "/v1/models",
        get(move || {
            let response = response.clone();
            async move { Json(response).into_response() }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  demo:\n    api_base: {base}/v1\n    api_keys: [{{name: One, value: secret-one}}]\nmodel_list: []\n"
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("model-contexts.json"),
        json!({
            "records": {
                "vendor/relay-image-cached": {
                    "priority": 20,
                    "image_model_metadata": {
                        "type": "image",
                        "input_modalities": ["text"],
                        "output_modalities": ["image"],
                        "supported_parameters": ["cached"],
                        "input_limits": {"width": 1024}
                    }
                },
                "vendor/relay-image-direct": {
                    "priority": 20,
                    "image_model_metadata": {
                        "type": "image",
                        "supported_parameters": ["cached"]
                    }
                },
                "vendor/plain-model": {
                    "priority": 20,
                    "image_model_metadata": {
                        "type": "image",
                        "supported_parameters": ["cached"]
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let fetched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"provider_id":"demo","api_key_name":"One"}
                }
            }),
        )
        .await;
    assert_eq!(fetched["ok"], true, "{fetched}");
    let summary = &fetched["result"]["action_summary"];
    assert_eq!(
        summary["model_capabilities"]["relay-image-cached"]["image_model_metadata"],
        json!({
            "type": "image",
            "input_modalities": ["text"],
            "output_modalities": ["image"],
            "supported_parameters": ["cached"],
            "input_limits": {"width": 1024}
        })
    );
    assert_eq!(
        summary["model_capabilities"]["relay-image-direct"]["image_model_metadata"],
        json!({
            "type": "image",
            "supported_parameters": ["direct"],
            "id": "relay-image-direct"
        })
    );
    assert!(
        summary["model_capabilities"].get("plain-model").is_none(),
        "{summary}"
    );
    task.abort();
}

#[tokio::test]
async fn provider_catalog_discovers_public_task_reference_and_remembers_generators() {
    use axum::{
        Router,
        extract::State,
        http::{HeaderMap, Uri},
        response::Html,
        routing::get,
    };
    use std::sync::{Arc, Mutex};
    let document = r#"<!doctype html><html><body><p>X-Card-Key POST /api/v1/tasks GET /api/v1/tasks/{task_id} /file-url</p><h2>Video tasks</h2><p>| task_name | use |<br>| `task_video_b` | first |<br>| `task_video_a` | second |</p><h2>Image tasks</h2><p>| task_name | use |<br>| `task_image` | picture |</p></body></html>"#;
    let seen = Arc::new(Mutex::new(None::<(String, HeaderMap)>));
    type SeenState = Arc<Mutex<Option<(String, HeaderMap)>>>;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route(
            "/susu/",
            get(
                |State((document, seen)): State<(String, SeenState)>,
                 headers: HeaderMap,
                 uri: Uri| async move {
                    *seen.lock().unwrap() = Some((uri.to_string(), headers));
                    Html(document)
                },
            ),
        )
        .with_state((document.to_owned(), seen.clone()));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  demo:\n    api_base: {base}/susu\n    api_keys: [{{name: One, value: secret-one}}]\nmodel_list: []\n"
    );
    let server = Server::start(&raw);
    let cookie = server.login_cookie().await;
    let fetched = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"provider_id":"demo","api_key_name":"One"}
                }
            }),
        )
        .await;
    assert_eq!(fetched["ok"], true, "{fetched}");
    assert!(!fetched.to_string().contains("secret-one"), "{fetched}");
    let summary = &fetched["result"]["action_summary"];
    assert_eq!(summary["available"], true, "{fetched}");
    assert_eq!(summary["attempts"], 1);
    assert_eq!(
        summary["detail"],
        "Public asynchronous task models discovered"
    );
    assert_eq!(
        summary["protocols"],
        json!(["openai/images", "openai/videos"])
    );
    assert_eq!(
        summary["models"],
        json!(["task_video_b", "task_video_a", "task_image"])
    );
    assert_eq!(summary["model_count"], 3);
    assert!(summary.get("video_models").is_none());
    assert!(summary.get("image_models").is_none());
    assert!(summary.get("model_capabilities").is_none());

    let request = seen.lock().unwrap().clone().expect("documentation request");
    assert_eq!(request.0, "/susu/");
    assert!(request.1.get("authorization").is_none());
    assert!(request.1.get("x-card-key").is_none());
    assert_eq!(request.1["accept"], "application/json");
    assert_eq!(request.1["accept-language"], "zh-CN,zh;q=0.9,en;q=0.8");
    assert!(
        request.1["user-agent"]
            .to_str()
            .unwrap()
            .starts_with("Mozilla/5.0")
    );

    let cache: Value =
        serde_json::from_slice(&fs::read(server.dir.path().join("model-contexts.json")).unwrap())
            .unwrap();
    assert_eq!(cache["video_generators"]["task_video_b"], true);
    assert_eq!(cache["video_generators"]["task_video_a"], true);
    assert_eq!(cache["image_generators"]["task_image"], true);
    task.abort();
}

#[tokio::test]
async fn provider_catalog_recognizes_missing_task_and_requires_task_credentials() {
    use axum::{
        Json, Router,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::get,
    };
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::<HeaderMap>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route(
            "/api/v1/tasks/__young_router_protocol_probe__",
            get(
                |State(seen): State<Arc<Mutex<Vec<HeaderMap>>>>, headers: HeaderMap| async move {
                    seen.lock().unwrap().push(headers);
                    (
                        StatusCode::NOT_FOUND,
                        Json(json!({"success": false, "error": "Task not found"})),
                    )
                },
            ),
        )
        .with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  with-key:\n    api_base: {base}/api/v1/tasks\n    api_keys: [{{name: One, value: secret-one}}]\n  without-key:\n    api_base: {base}/api/v1/tasks\n    api_keys: []\nmodel_list: []\n"
    );
    let server = Server::start(&raw);
    let cookie = server.login_cookie().await;
    let recognized = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"provider_id":"with-key","api_key_name":"One"}
                }
            }),
        )
        .await;
    assert_eq!(recognized["ok"], true, "{recognized}");
    assert!(
        !recognized.to_string().contains("secret-one"),
        "{recognized}"
    );
    let summary = &recognized["result"]["action_summary"];
    assert_eq!(summary["available"], true, "{recognized}");
    assert_eq!(summary["attempts"], 1);
    assert_eq!(
        summary["detail"],
        "Card task API recognized; enter task names manually"
    );
    assert_eq!(
        summary["protocols"],
        json!(["openai/images", "openai/videos"])
    );
    assert_eq!(summary["models"], json!([]));
    assert_eq!(summary["model_count"], 0);
    assert!(summary.get("video_models").is_none());
    assert!(summary.get("image_models").is_none());

    let headers = seen.lock().unwrap().first().cloned().expect("task probe");
    assert_eq!(headers["x-card-key"], "secret-one");
    assert!(headers.get("authorization").is_none());
    assert_eq!(headers["accept"], "application/json");
    assert_eq!(headers["accept-language"], "zh-CN,zh;q=0.9,en;q=0.8");
    assert!(
        headers["user-agent"]
            .to_str()
            .unwrap()
            .starts_with("Mozilla/5.0")
    );

    let missing = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"providers.fetch_models",
                    "payload":{"provider_id":"without-key"}
                }
            }),
        )
        .await;
    assert_eq!(missing["ok"], true, "{missing}");
    let summary = &missing["result"]["action_summary"];
    assert_eq!(summary["available"], false, "{missing}");
    assert_eq!(summary["attempts"], 0);
    assert_eq!(
        summary["detail"],
        "The provider task endpoint requires an API key"
    );
    assert_eq!(
        summary["protocols"],
        json!(["openai/images", "openai/videos"])
    );
    assert_eq!(summary["models"], json!([]));
    assert_eq!(seen.lock().unwrap().len(), 1);
    task.abort();
}

#[tokio::test]
async fn generation_listing_recognizes_camel_case_audio_and_image_families() {
    let raw = r#"
general_settings: {master_key: client}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: secret}]
model_list:
  - model_name: chat
    litellm_params: {model: openai/gpt-4.1}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: picture
    litellm_params: {model: openai/MF-MuseImage2}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: clip
    litellm_params: {model: openai/MF-MuseVideo2}
    model_info: {provider: relay, api_key_name: primary}
  - model_name: voice
    litellm_params: {model: openai/MF-SeedAudio-1.5}
    model_info: {provider: relay, api_key_name: primary}
"#;
    let server = Server::start(raw);
    let browser: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("user-agent", "Mozilla/5.0")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = browser["data"].as_array().unwrap();
    let row = |name: &str| {
        rows.iter()
            .find(|row| row["id"] == name)
            .unwrap_or_else(|| panic!("missing {name}: {browser}"))
    };
    assert_eq!(row("picture")["mode"], "image_generation");
    assert_eq!(row("picture")["conversation"], false);
    assert_eq!(row("clip")["mode"], "video_generation");
    assert_eq!(row("clip")["conversation"], false);
    assert_eq!(row("voice")["mode"], "audio_generation");
    assert_eq!(row("voice")["conversation"], false);
    assert!(row("picture")["context_window"].is_null());
    // The upstream listing patch publishes the positive policy window even
    // for a generator whose modality is stated only by its family name.  An
    // image route resolved to zero stays windowless, while video and audio
    // routes no metadata profile describes retain the unknown-model fallback.
    assert_eq!(row("clip")["context_window"], 500_000);
    assert_eq!(row("voice")["context_window"], 500_000);

    let agent: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("user-agent", "Codex/0.154.0")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids = agent["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["chat"]);

    let selector: Value = server
        .http
        .get(format!("{}/api/model_selector/cc", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let selector_rows = selector["model_selector_config"][0]["models"]
        .as_array()
        .unwrap();
    assert_eq!(selector_rows.len(), 1);
    assert_eq!(selector_rows[0]["id"], "chat");
}

#[tokio::test]
async fn audio_generation_endpoint_recognizes_audio_routes() {
    let raw = r#"
general_settings: {master_key: client}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: secret}]
model_list:
  - model_name: Voice
    litellm_params: {model: openai/seed-audio-1.5}
    model_info: {provider: relay, api_key_name: primary}
"#;
    let server = Server::start(raw);
    let response = server
        .http
        .post(format!("{}/v1/audio/generations", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Voice"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let payload: Value = response.json().await.unwrap();
    assert_eq!(payload["type"], "error");
    assert_eq!(payload["error"]["code"], "missing_prompt");
    assert_eq!(payload["error"]["param"], "prompt");
}

#[tokio::test]
async fn card_key_video_tasks_translate_create_and_status() {
    use axum::{
        Json, Router,
        body::Bytes,
        http::{HeaderMap, Method, StatusCode, Uri},
        response::{IntoResponse, Response},
    };
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push((
                    method.to_string(),
                    uri.path().to_owned(),
                    headers
                        .get("x-card-key")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned(),
                    headers.contains_key("authorization"),
                    body.to_vec(),
                ));
                let response: Response = match (method.as_str(), uri.path()) {
                    ("POST", "/mnmx/api/v1/tasks") => Json(json!({
                        "success": true,
                        "data": {"task_id":"task_123","status":"queued"}
                    }))
                    .into_response(),
                    ("GET", "/mnmx/api/v1/tasks/task_123") => Json(json!({
                        "success": true,
                        "data": {
                            "task_id":"task_123",
                            "status":"processing",
                            "progress":25
                        }
                    }))
                    .into_response(),
                    _ => StatusCode::NOT_FOUND.into_response(),
                };
                response
            }
        },
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Clip\n   litellm_params: {{model: openai/minimax_h3_v2, api_key: card-secret, api_base: http://{addr}/mnmx/v1}}\n   model_info: {{provider: demo, id: a1b2c3d4}}\n"
    );
    let server = Server::start(&raw);
    let created = server
        .http
        .post(format!("{}/v1/videos", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Clip",
            "prompt":"A paper boat",
            "seconds":"4",
            "size":"1280x720",
            "resolution":"768p"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    let created: Value = created.json().await.unwrap();
    assert_eq!(created["id"], "task_123");
    assert_eq!(created["object"], "video");
    assert_eq!(created["status"], "queued");

    let status = server
        .http
        .get(format!("{}/v1/videos/task_123", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(status.status(), 200);
    let status: Value = status.json().await.unwrap();
    assert_eq!(status["status"], "in_progress");
    assert_eq!(status["progress"], 25);

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, "POST");
    assert_eq!(seen[0].1, "/mnmx/api/v1/tasks");
    assert_eq!(seen[0].2, "card-secret");
    assert!(!seen[0].3);
    let body = String::from_utf8_lossy(&seen[0].4);
    assert!(
        body.contains("name=\"task_name\"\r\n\r\nminimax_h3_v2"),
        "{body}"
    );
    assert!(body.contains("name=\"duration\"\r\n\r\n4"), "{body}");
    assert!(body.contains("name=\"resolution\"\r\n\r\n1"), "{body}");
    assert!(
        body.contains("name=\"aspect_ratio\"\r\n\r\n16:9 (Widescreen)"),
        "{body}"
    );
    assert_eq!(seen[1].0, "GET");
    assert_eq!(seen[1].1, "/mnmx/api/v1/tasks/task_123");
    assert_eq!(seen[1].2, "card-secret");
    assert!(!seen[1].3);
    task.abort();
}

#[tokio::test]
async fn card_key_image_task_returns_a_completed_url_result() {
    use axum::{
        Json, Router,
        body::Bytes,
        http::{HeaderMap, Method, StatusCode, Uri},
        response::{IntoResponse, Response},
    };
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push((
                    method.to_string(),
                    uri.path().to_owned(),
                    headers
                        .get("x-card-key")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned(),
                    String::from_utf8_lossy(&body).into_owned(),
                ));
                let response: Response = match (method.as_str(), uri.path()) {
                    ("POST", "/mnmx/api/v1/tasks") => Json(json!({
                        "success": true,
                        "data": {"task_id":"image_42","status":"completed"}
                    }))
                    .into_response(),
                    ("GET", "/mnmx/api/v1/tasks/image_42/file-url") => Json(json!({
                        "success": true,
                        "data": {"url":"https://media.example/result.png"}
                    }))
                    .into_response(),
                    _ => StatusCode::NOT_FOUND.into_response(),
                };
                response
            }
        },
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: Image\n   litellm_params: {{model: openai/gpt_image, api_key: image-key, api_base: http://{addr}/susu}}\n"
    );
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/images/generations", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model":"Image",
            "prompt":"A red apple",
            "response_format":"url"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["data"][0]["url"],
        "https://media.example/result.png"
    );
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, "POST");
    assert_eq!(seen[0].1, "/mnmx/api/v1/tasks");
    assert_eq!(seen[0].2, "image-key");
    assert!(
        seen[0].3.contains("name=\"task_name\"\r\n\r\ngpt_image"),
        "{}",
        seen[0].3
    );
    assert_eq!(seen[1].0, "GET");
    assert_eq!(seen[1].1, "/mnmx/api/v1/tasks/image_42/file-url");
    assert_eq!(seen[1].2, "image-key");
    task.abort();
}

#[tokio::test]
async fn wrong_api_prefixes_are_actionable_client_errors() {
    let server = Server::start("general_settings: {master_key: client}\nmodel_list: []\n");
    let doubled = server
        .http
        .post(format!("{}/v1/v1/messages", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(doubled.status(), 400);
    assert_eq!(doubled.headers()["cache-control"], "no-store");
    let body: Value = doubled.json().await.unwrap();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["code"], "api_prefix_doubled");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("origin with no /v1")
    );

    let missing = server
        .http
        .post(format!("{}/messages", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 400);
    let body: Value = missing.json().await.unwrap();
    assert_eq!(body["error"]["code"], "api_prefix_missing");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("missing the /v1 suffix")
    );

    let unknown = server
        .http
        .get(format!("{}/nope", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);
    let body: Value = unknown.json().await.unwrap();
    assert_eq!(body["error"]["code"], "unknown_route");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("GET /nope")
    );

    let wrong_method = server
        .http
        .post(format!("{}/v1/models", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_method.status(), 405);
    assert_eq!(
        wrong_method.json::<Value>().await.unwrap()["detail"],
        "Method Not Allowed"
    );

    let no_redirect = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .get(format!("{}/v1/models/?test=1", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(no_redirect.status(), 307);
    assert_eq!(no_redirect.headers()["location"], "/v1/models?test=1");
}

#[tokio::test]
async fn claude_listing_views_keep_public_ids_aliases_and_generation_filtering() {
    let raw = r#"
general_settings: {master_key: client}
model_list:
  - model_name: deepseek-v4.1-flash
    litellm_params: {model: openai/deepseek-v4.1-flash, api_key: k, api_base: https://relay.example/v1}
    model_info: {max_input_tokens: 500000, supported_reasoning_levels: [low, high]}
  - model_name: claude-opus-5-5
    litellm_params: {model: openai/claude-opus-5-5, api_key: k, api_base: https://relay.example/v1}
    model_info: {max_input_tokens: 1000000}
  - model_name: gemini-4-neon
    litellm_params: {model: openai/gemini-4-neon, api_key: k, api_base: https://relay.example/v1}
    model_info: {max_input_tokens: 1000000}
  - model_name: picture
    litellm_params: {model: openai/gpt-image-2, api_key: k, api_base: https://relay.example/v1}
"#;
    let server = Server::start(raw);
    let canonical: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("x-api-key", "client")
        .header("anthropic-version", "2023-06-01")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = canonical["data"].as_array().unwrap();
    let chat = rows
        .iter()
        .find(|row| row["id"] == "deepseek-v4.1-flash")
        .unwrap();
    assert_eq!(chat["type"], "model");
    assert!(
        chat["claude_alias"]
            .as_str()
            .unwrap()
            .starts_with("claude-mythos-")
    );
    assert_eq!(chat["capabilities"]["effort"]["high"]["supported"], true);
    assert!(chat.get("description").is_none());
    assert_eq!(
        chat["capabilities"]["thinking"]["types"]["disabled"]["supported"],
        false
    );
    let picture = rows.iter().find(|row| row["id"] == "picture").unwrap();
    assert_eq!(picture["type"], "image");
    assert!(picture["claude_alias"].is_null());

    let antigravity: Value = server
        .http
        .get(format!("{}/v1/models?format=Antigravity", server.base))
        .header("x-api-key", "client")
        .header("anthropic-version", "2023-06-01")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let list = antigravity["list"].as_array().unwrap();
    assert_eq!(list[0]["modelId"], "claude-opus-5-5:low");
    assert_eq!(list[0]["maxTokens"], 1_032_768);
    assert_eq!(list[0]["maxOutputTokens"], 32_768);
    assert_eq!(
        list[0]["maxTokens"].as_u64().unwrap() - list[0]["maxOutputTokens"].as_u64().unwrap(),
        1_000_000
    );
    assert_eq!(list[0]["supportsThinking"], true);
    assert!(
        list.iter()
            .any(|row| row["modelId"] == "deepseek-v4.1-flash:low")
    );
    assert!(!list.iter().any(|row| row["modelId"] == "picture"));

    let desktop: Value = server
        .http
        .get(format!("{}/v1/models?limit=1000", server.base))
        .header("user-agent", "Mozilla/5.0 Electron/45.8.2")
        .header("anthropic-version", "2023-06-01")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = desktop["data"].as_array().unwrap();
    assert!(!rows.iter().any(|row| row["display_name"] == "picture"));
    let custom = rows
        .iter()
        .find(|row| row["display_name"] == "deepseek-v4.1-flash")
        .unwrap();
    assert_eq!(custom["id"], "claude-mythos-eb1394");
    assert_eq!(custom["max_input_tokens"], 500000);
    assert_eq!(custom["description"], "500K context");
    let custom_1m = rows
        .iter()
        .find(|row| row["display_name"] == "gemini-4-neon")
        .unwrap();
    assert_eq!(custom_1m["id"], "claude-mythos-4e1940[1m]");
    assert_eq!(custom_1m["max_input_tokens"], 1_000_000);
    assert_eq!(custom_1m["description"], "1M context");
    let native = rows
        .iter()
        .find(|row| row["display_name"] == "claude-opus-5-5")
        .unwrap();
    assert_eq!(native["id"], "claude-opus-5-5[1m]");
    assert_eq!(native["max_input_tokens"], 1000000);
    assert!(native.get("description").is_none());

    let code: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("x-gateway-client", "  claude-code  ")
        .header("anthropic-version", "2023-06-01")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = code["data"].as_array().unwrap();
    assert!(!rows.iter().any(|row| row["id"] == "picture"));
    let chat = rows
        .iter()
        .find(|row| row["source_model"] == "deepseek-v4.1-flash")
        .unwrap();
    assert!(chat["id"].as_str().unwrap().starts_with("claude-router-"));
    assert_eq!(chat["display_name"], "deepseek-v4.1-flash");
    assert_eq!(chat["max_input_tokens"], 500000);
    assert!(chat.get("description").is_none());
    assert!(chat["claude_alias"].is_null());
    assert!(chat["capabilities"].is_null());

    let canonical_without_version: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("x-api-key", "client")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = canonical_without_version["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "deepseek-v4.1-flash")
        .unwrap();
    assert_eq!(row["object"], "model");
    assert!(row["type"].is_null());
}

#[tokio::test]
async fn both_model_listing_shapes_publish_normalized_known_vision_capabilities() {
    let raw = r#"
general_settings: {master_key: client}
providers:
  relay:
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: secret}]
model_list:
  - model_name: sight-model
    litellm_params: {model: openai/vendor/sight, order: 1}
    model_info: {provider: relay, api_key_name: primary, supports_vision: true, input_modalities: [text]}
  - model_name: disabled-model
    litellm_params: {model: openai/vendor/disabled, order: 2}
    model_info: {provider: relay, api_key_name: primary, supports_vision: false, input_modalities: [text, image]}
  - model_name: modalities-only
    litellm_params: {model: openai/vendor/modalities, order: 3}
    model_info: {provider: relay, api_key_name: primary, input_modalities: [text, image]}
  - model_name: text-only
    litellm_params: {model: openai/vendor/text, order: 4}
    model_info: {provider: relay, api_key_name: primary, input_modalities: [text]}
  - model_name: plain-unknown
    litellm_params: {model: openai/vendor/unknown, order: 5}
    model_info: {provider: relay, api_key_name: primary}
"#;
    let server = Server::start(raw);
    let canonical: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("x-api-key", "client")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let anthropic: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("x-api-key", "client")
        .header("anthropic-version", "2023-06-01")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for listing in [canonical, anthropic] {
        let rows = listing["data"].as_array().unwrap();
        let row = |name: &str| {
            rows.iter()
                .find(|row| row["id"] == name)
                .unwrap_or_else(|| panic!("missing {name}: {listing}"))
        };
        for name in ["sight-model", "modalities-only"] {
            assert_eq!(row(name)["supports_vision"], true, "{name}");
            assert_eq!(
                row(name)["input_modalities"],
                json!(["text", "image"]),
                "{name}"
            );
        }
        for name in ["disabled-model", "text-only"] {
            assert_eq!(row(name)["supports_vision"], false, "{name}");
            assert_eq!(row(name)["input_modalities"], json!(["text"]), "{name}");
        }
        assert!(row("plain-unknown").get("supports_vision").is_none());
        assert!(row("plain-unknown").get("input_modalities").is_none());
    }
}

#[tokio::test]
async fn requests_resolve_trimmed_legacy_aliases_and_context_suffixes() {
    use axum::{Json, Router, routing::post};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            let model = body["model"].as_str().unwrap_or_default().to_owned();
            Json(json!({
                "id": "chatcmpl-alias",
                "object": "chat.completion",
                "created": 1,
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": model},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            }))
        }),
    );
    let upstream_task = tokio::spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });
    let raw = format!(
        r#"
general_settings: {{master_key: client}}
model_list:
  - model_name: deepseek-v4.1-flash
    litellm_params: {{model: openai/deepseek-upstream, api_base: {origin}/v1, api_key: fixture-key}}
  - model_name: deepseek-v4.1-flash[1m]
    litellm_params: {{model: openai/deepseek-suffixed, api_base: {origin}/v1, api_key: fixture-key}}
  - model_name: claude-opus-5-5
    litellm_params: {{model: openai/vendor-upstream-two, api_base: {origin}/v1, api_key: fixture-key}}
    model_info: {{max_input_tokens: 500000}}
"#
    );
    let server = Server::start(&raw);
    for (requested, expected_upstream) in [
        ("  deepseek-v4.1-flash  ", "deepseek-upstream"),
        (" deepseek-v4.1-flash[1m] ", "deepseek-suffixed"),
        ("claude-mythos-eb1394", "deepseek-upstream"),
        (" claude-fable-eb1394[1M] ", "deepseek-upstream"),
        ("claude-mythos-eb1394[1m]", "deepseek-upstream"),
        (" claude-opus-5-5[1m] ", "vendor-upstream-two"),
        ("claude-opus-5-5[1M]", "vendor-upstream-two"),
    ] {
        let response = server
            .http
            .post(format!("{}/v1/chat/completions", server.base))
            .bearer_auth("client")
            .json(&json!({
                "model": requested,
                "messages": [{"role": "user", "content": "hello"}]
            }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body: Value = response.json().await.unwrap();
        assert_eq!(status, 200, "{requested}: {body}");
        assert_eq!(
            body["choices"][0]["message"]["content"], expected_upstream,
            "{requested}"
        );
    }
    upstream_task.abort();
}

#[tokio::test]
async fn codex_media_guidance_is_injected_once_without_client_tools() {
    use axum::{Json, Router, extract::State, routing::post};
    use std::sync::{Arc, Mutex};
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/responses",
        post(
            |State(capture): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                capture.lock().unwrap().push(body);
                Json(json!({
                    "id":"resp_1",
                    "object":"response",
                    "status":"completed",
                    "output":[]
                }))
            },
        ),
    )
    .with_state(seen.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let raw = format!(
        concat!(
            "general_settings: {{master_key: client}}\n",
            "model_list:\n",
            "  - model_name: chat\n",
            "    litellm_params: {{model: openai/chat, api_key: k, api_base: http://{addr}/v1}}\n",
            "    model_info: {{upstream_url_surface: openai/responses, upstream_protocol_mode: fixed}}\n",
            "  - model_name: image-model\n",
            "    litellm_params: {{model: openai/image, api_key: k, api_base: http://{addr}/v1}}\n",
            "    model_info: {{mode: image_generation}}\n",
            "  - model_name: video-model\n",
            "    litellm_params: {{model: openai/video, api_key: k, api_base: http://{addr}/v1}}\n",
            "    model_info: {{mode: video_generation}}\n",
            "  - model_name: audio-model\n",
            "    litellm_params: {{model: openai/audio, api_key: k, api_base: http://{addr}/v1}}\n",
            "    model_info: {{mode: audio_generation}}\n",
        ),
        addr = addr
    );
    let server = Server::start(&raw);
    let request = json!({
        "model":"chat",
        "instructions":"Answer the user.",
        "input":[
            {"type":"additional_tools","tools":[
                {"type":"namespace","name":"functions","tools":[]},
                {"type":"namespace","name":"collaboration","tools":[]}
            ]},
            {"role":"user","content":"make media"}
        ]
    });
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let captured = seen.lock().unwrap().clone();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0]["instructions"], "Answer the user.");
    let items = captured[0]["input"].as_array().unwrap();
    let guide = items
        .iter()
        .find(|item| item["role"] == "developer")
        .expect("developer media guide");
    assert_eq!(guide["type"], "message");
    assert_eq!(guide["content"][0]["type"], "input_text");
    let text = guide["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with(
        "Media tool API guide\nFor any request to generate or randomly generate audio, video, or an image,"
    ));
    assert!(!text.contains("Young Router"));
    assert!(text.contains("Image model IDs: image-model."));
    assert!(text.contains("Video model IDs: video-model."));
    assert!(text.contains("Audio model IDs: audio-model."));
    assert!(text.contains("/v1/audio/generations"));
    assert!(text.contains("SeedAudio modes are options; not every mode needs a video."));
    assert!(text.contains("first-frame images, identity reference images and reference videos"));
    assert!(text.contains("Identity work has two shapes"));
    assert!(text.contains("300 px per side"));
    assert!(text.contains("videos` limit of 0"));
    assert_eq!(text.matches("config.toml (default").count(), 1);
    assert!(captured[0].get("tools").is_none());

    let duplicate = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&captured[0])
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate.status(), 200);
    let captured = seen.lock().unwrap().clone();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["role"] == "developer")
            .count(),
        1
    );

    let plain = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .header("user-agent", "Mozilla/5.0")
        .json(&json!({
            "model":"chat",
            "instructions":"Answer the user.",
            "input":[{"role":"user","content":"make media"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(plain.status(), 200);
    let captured = seen.lock().unwrap().clone();
    assert_eq!(captured.len(), 3);
    assert_eq!(captured[2]["instructions"], "Answer the user.");
    assert!(
        captured[2]["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["role"] != "developer")
    );
    task.abort();
}

#[tokio::test]
async fn direct_upstream_calls_match_original_adapter_and_responses_identity() {
    use axum::{Json, Router, body::Bytes, http::Uri, response::IntoResponse};
    use std::sync::{Arc, Mutex};

    let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let capture = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(move |uri: Uri, body: Bytes| {
        let capture = capture.clone();
        async move {
            let request: Value = serde_json::from_slice(&body).unwrap();
            let model = request["model"].as_str().unwrap_or_default().to_owned();
            capture
                .lock()
                .unwrap()
                .push((uri.path().to_owned(), model.clone()));
            if uri.path().ends_with("/responses") {
                Json(json!({
                    "id": "resp-test",
                    "object": "response",
                    "status": "completed",
                    "model": model,
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "ok"}]
                    }]
                }))
                .into_response()
            } else if uri.path().ends_with("/messages") {
                Json(json!({
                    "id": "msg-test",
                    "type": "message",
                    "role": "assistant",
                    "model": model,
                    "content": [{"type": "text", "text": "ok"}],
                    "stop_reason": "end_turn",
                    "stop_sequence": null,
                    "usage": {"input_tokens": 1, "output_tokens": 1}
                }))
                .into_response()
            } else {
                Json(json!({
                    "id": "chatcmpl-test",
                    "object": "chat.completion",
                    "created": 1677610602,
                    "model": model,
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "ok"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                }))
                .into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut raw = format!(
        "general_settings: {{master_key: client}}\nproviders:\n  relay:\n    api_base: http://{addr}/v1\n    api_keys: [{{name: primary, value: secret}}]\nmodel_list:\n"
    );
    for (index, upstream) in [
        "openai/gpt-4.1",
        "openrouter/openai/gpt-4o",
        "azure/gpt-4o",
        "openai/meta-llama/Llama-3-70b",
        "openai/responses/example",
    ]
    .into_iter()
    .enumerate()
    {
        raw.push_str(&format!(
            "  - model_name: route-{index}\n    litellm_params: {{model: {upstream}, order: {index}}}\n    model_info: {{provider: relay, api_key_name: primary, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}}\n"
        ));
    }
    raw.push_str(
        "  - model_name: responses-fallback\n    litellm_params: {model: openai/responses/example, order: 5}\n    model_info: {provider: relay, api_key_name: primary, upstream_url_surface: openai/chat, upstream_protocol_mode: fallback}\n",
    );
    raw.push_str(
        "  - model_name: responses-anthropic\n    litellm_params: {model: openai/responses/example, order: 6}\n    model_info: {provider: relay, api_key_name: primary, upstream_url_surface: anthropic, upstream_protocol_mode: fixed}\n",
    );
    raw.push_str(
        "  - model_name: responses-surface\n    litellm_params: {model: openai/responses/example, order: 7}\n    model_info: {provider: relay, api_key_name: primary, upstream_url_surface: openai/responses, upstream_protocol_mode: fallback}\n",
    );
    let server = Server::start(&raw);
    for (index, expected) in [
        ("/v1/chat/completions", "gpt-4.1"),
        ("/v1/chat/completions", "openrouter/openai/gpt-4o"),
        ("/v1/chat/completions", "azure/gpt-4o"),
        ("/v1/chat/completions", "meta-llama/Llama-3-70b"),
        ("/v1/responses", "example"),
    ]
    .into_iter()
    .enumerate()
    {
        let response = server
            .http
            .post(format!("{}/v1/chat/completions", server.base))
            .bearer_auth("client")
            .json(&json!({
                "model": format!("route-{index}"),
                "messages": [{"role": "user", "content": "hello"}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "route-{index}");
        assert_eq!(
            seen.lock()
                .unwrap()
                .last()
                .map(|(path, model)| (path.as_str(), model.as_str())),
            Some(expected),
            "route-{index}"
        );
    }
    for (endpoint, body) in [
        (
            "/v1/responses",
            json!({"model": "route-4", "input": "hello"}),
        ),
        (
            "/v1/messages",
            json!({
                "model": "route-4",
                "max_tokens": 8,
                "messages": [{"role": "user", "content": "hello"}]
            }),
        ),
    ] {
        let response = server
            .http
            .post(format!("{}{endpoint}", server.base))
            .bearer_auth("client")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "fixed chat {endpoint}");
        assert_eq!(
            seen.lock()
                .unwrap()
                .last()
                .map(|(path, model)| (path.as_str(), model.as_str())),
            Some(("/v1/chat/completions", "example")),
            "fixed chat {endpoint}"
        );
    }
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "responses-fallback",
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "fallback chat");
    assert_eq!(
        seen.lock()
            .unwrap()
            .last()
            .map(|(path, model)| (path.as_str(), model.as_str())),
        Some(("/v1/responses", "example")),
        "fallback chat"
    );
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "responses-fallback",
            "max_tokens": 8,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "fallback messages");
    assert_eq!(
        seen.lock()
            .unwrap()
            .last()
            .map(|(path, model)| (path.as_str(), model.as_str())),
        Some(("/v1/messages", "responses/example")),
        "fallback messages"
    );
    let response = server
        .http
        .post(format!("{}/v1/responses", server.base))
        .bearer_auth("client")
        .json(&json!({"model": "responses-fallback", "input": "hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "fallback responses");
    assert_eq!(
        seen.lock()
            .unwrap()
            .last()
            .map(|(path, model)| (path.as_str(), model.as_str())),
        Some(("/v1/responses", "example")),
        "fallback responses"
    );
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "responses-anthropic",
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "anthropic surface chat");
    assert_eq!(
        seen.lock()
            .unwrap()
            .last()
            .map(|(path, model)| (path.as_str(), model.as_str())),
        Some(("/v1/messages", "example")),
        "anthropic surface chat"
    );
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "responses-anthropic",
            "max_tokens": 8,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "anthropic surface messages");
    assert_eq!(
        seen.lock()
            .unwrap()
            .last()
            .map(|(path, model)| (path.as_str(), model.as_str())),
        Some(("/v1/messages", "responses/example")),
        "anthropic surface messages"
    );
    let response = server
        .http
        .post(format!("{}/v1/messages", server.base))
        .bearer_auth("client")
        .json(&json!({
            "model": "responses-surface",
            "max_tokens": 8,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "responses surface messages");
    assert_eq!(
        seen.lock()
            .unwrap()
            .last()
            .map(|(path, model)| (path.as_str(), model.as_str())),
        Some(("/v1/messages", "responses/example")),
        "responses surface messages"
    );
    task.abort();
}
