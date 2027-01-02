use super::*;
use axum::{Json, Router, http::StatusCode, response::IntoResponse};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};

const PUBLIC: &str = "Routes[1m]";
const FIRST: &str = "aaaa1111";
const SECOND: &str = "bbbb2222";
const FALLBACK: &str = "cccc3333";
const MEDIA: &str = "dddd4444";
const LEGACY: &str = "Legacy[1m]";
const CATALOG_PROVIDER: &str = "catalog-fixture";
const CATALOG_KEY: &str = "fixture-catalog-secret";
const CATALOG_MODEL: &str = "Upstream-Only-v2";
const LEGACY_ROW: &str = r#"  - model_name: 'Legacy[1m]'
    litellm_params: {model: openai/legacy, order: 4}
    model_info: {provider: local, api_key_name: Default, mode: chat}
"#;

struct Upstream {
    addr: std::net::SocketAddr,
    requests: mpsc::UnboundedReceiver<(String, bool)>,
    release_tool_call: std::sync::Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Upstream {
    async fn start(first: First) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, requests) = mpsc::unbounded_channel();
        let release_tool_call = std::sync::Arc::new(Notify::new());
        let release = release_tool_call.clone();
        let router = Router::new().fallback(move |Json(body): Json<Value>| {
            let (tx, release) = (tx.clone(), release.clone());
            async move {
                assert!(body.get("deployment_id").is_none());
                let model = body["model"].as_str().unwrap();
                tx.send((model.to_owned(), body["stream"] == true)).unwrap();
                let mut message = match (model, first) {
                    ("first", First::Busy) => {
                        let echo = body["messages"]
                            .as_array()
                            .and_then(|messages| messages.iter().find(|m| m["role"] == "user"))
                            .and_then(|message| message["content"].as_str())
                            .unwrap_or_default();
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error":{"message":echo}})),
                        )
                            .into_response();
                    }
                    ("first", First::HeldToolCall) => {
                        release.notified().await;
                        json!({"role":"assistant","tool_calls":[{
                            "id":"call_status","type":"function",
                            "function":{"name":"get_app_status","arguments":"{}"}
                        }]})
                    }
                    ("first", First::RouteChanges) => route_change_reply(&body),
                    (_,First::DraftTask) if !body["tools"].as_array().unwrap().iter().any(|t|t["function"]["name"]=="draft_scheduled_task")=>{
                        assert!(body["tools"].as_array().unwrap().iter().all(|t|matches!(t["function"]["name"].as_str(),Some("list_routes"|"get_app_status"|"list_chat_models"|"list_upstream_providers"|"fetch_upstream_models"|"read_logs"|"list_scheduled_tasks"))));
                        assert!(body["messages"].as_array().unwrap().iter().any(|m|m["role"]=="user"&&m["content"]=="Count routes"));
                        json!({"role":"assistant","content":"agent completed"})
                    }
                    ("first", First::Diagnostics) => diagnostics_reply(&body),
                    ("first", First::Catalog) => catalog_reply(&body, &release).await,
                    ("first", First::DraftTask) => {
                        assert_eq!(body["reasoning_effort"], "high");
                        let tools = body["tools"].as_array().unwrap();
                        assert!(tools.iter().any(|t| t["function"]["name"] == "draft_scheduled_task"));
                        assert!(!tools.iter().any(|t| t["function"]["name"] == "save_scheduled_task"));
                        let last = body["messages"].as_array().unwrap().last().unwrap();
                        if last["role"] == "tool" {
                            let answer: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
                            assert!(answer["drafted"] == true && answer["saved"] == false && answer["executed"] == false);
                            json!({"role":"assistant","content":"Review the draft."})
                        } else {
                            json!({"role":"assistant","tool_calls":[{
                                "id":"fixture_draft","type":"function","function":{
                                    "name":"draft_scheduled_task","arguments":check_draft().to_string()
                                }
                            }]})
                        }
                    }
                    ("second", First::DraftTask) => {
                        assert!(body.get("reasoning_effort").is_none());
                        assert!(!body["messages"].as_array().unwrap().iter().any(|m| m["role"] == "tool"));
                        json!({"role":"assistant","content":"fixture completed"})
                    }
                    _ => json!({"role":"assistant","content":"fixture completed"}),
                };
                let finish = if message.get("tool_calls").is_some() {
                    "tool_calls"
                } else {
                    "stop"
                };
                if body["stream"] == true && !matches!(first, First::JsonOnly) {
                    if let Some(calls) = message["tool_calls"].as_array_mut() {
                        for (index, call) in calls.iter_mut().enumerate() {
                            call["index"] = index.into();
                        }
                    }
                    let chunk = |delta: Value, reason: Option<&str>| {
                        let value = json!({
                            "id":"fixture-reply", "object":"chat.completion.chunk", "created":123,
                            "model":model,"choices":[{"index":0,"delta":delta,"finish_reason":reason}]
                        });
                        format!("data: {value}\n\n")
                    };
                    let usage = json!({"id":"fixture-reply","object":"chat.completion.chunk","created":123,
                        "model":model,"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}});
                    let mut end = chunk(json!({}), Some(finish));
                    end.push_str(&format!("data: {usage}\n\ndata: [DONE]\n\n"));
                    let begin = if matches!(first, First::HeldText | First::Interrupted) {
                        end.insert_str(0, &chunk(json!({"content":"completed"}), None));
                        chunk(json!({"role":"assistant","content":"fixture "}), None)
                    } else {
                        chunk(message, None)
                    };
                    let stream = async_stream::stream! {
                        yield Ok::<_, std::convert::Infallible>(begin);
                        if matches!(first, First::Interrupted) {
                            return;
                        }
                        if matches!(first, First::HeldText) {
                            release.notified().await;
                        }
                        yield Ok(end);
                    };
                    return ([("content-type","text/event-stream; charset=utf-8")],axum::body::Body::from_stream(stream)).into_response();
                }
                Json(json!({
                    "id":"fixture-reply", "object":"chat.completion", "created":123,
                    "model":model,"choices":[{"index":0,"message":message,"finish_reason":finish}],
                    "usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}
                }))
                .into_response()
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            addr,
            requests,
            release_tool_call,
            task,
        }
    }

    fn server(&self) -> Server {
        self.server_with_legacy(false)
    }

    fn server_with_legacy(&self, include_legacy: bool) -> Server {
        self.start_server(include_legacy, None)
    }

    fn start_server(
        &self,
        include_legacy: bool,
        catalog_addr: Option<std::net::SocketAddr>,
    ) -> Server {
        let catalog_provider = catalog_addr.map_or_else(String::new, |addr| {
            format!(
                "  {CATALOG_PROVIDER}:\n    api_base: http://{addr}/v1\n    api_keys: [{{name: Default, value: fixture-default-catalog-key}}, {{name: Scoped, value: {CATALOG_KEY}}}]\n"
            )
        });
        let mut raw = format!(
            r#"general_settings: {{master_key: fixture-gateway}}
providers:
  local:
    api_base: http://{addr}/v1
    api_keys: [{{name: Default, value: fixture-provider}}]
{catalog_provider}router_settings:
  fallbacks: [{{'{PUBLIC}': [Fallback]}}]
model_list:
  - model_name: '{PUBLIC}'
    litellm_params: {{model: openai/first, order: 0}}
    model_info: {{id: {FIRST}, provider: local, api_key_name: Default, mode: chat}}
  - model_name: '{PUBLIC}'
    litellm_params: {{model: openai/second, order: 1}}
    model_info: {{id: {SECOND}, provider: local, api_key_name: Default, mode: chat}}
  - model_name: 'Fallback'
    litellm_params: {{model: openai/fallback, order: 2}}
    model_info: {{id: {FALLBACK}, provider: local, api_key_name: Default, mode: chat}}
  - model_name: 'Image'
    litellm_params: {{model: openai/gpt-image-1, order: 3}}
    model_info: {{id: {MEDIA}, provider: local, api_key_name: Default, mode: image_generation}}
"#,
            addr = self.addr,
        );
        if catalog_addr.is_some() {
            raw.push_str(&format!(
                "  - model_name: 'Catalog route'\n    litellm_params: {{model: openai/catalog-upstream, order: 5}}\n    model_info: {{id: eeee5555, provider: {CATALOG_PROVIDER}, api_key_name: Scoped, mode: chat}}\n"
            ));
        }
        if include_legacy {
            raw.push_str(LEGACY_ROW);
        }
        Server::start_with_env(
            &raw,
            &[
                (
                    "YOUNG_ROUTER_AUTO_STREAM_NON_STREAMING".into(),
                    "false".into(),
                ),
                ("YOUNG_ROUTER_SAME_DEPLOYMENT_RETRIES".into(), "0".into()),
                (
                    "YOUNG_ROUTER_DEPLOYMENT_COOLDOWN_FAILURES".into(),
                    "1".into(),
                ),
                ("YOUNG_ROUTER_RECOVERY_MAX_SECONDS".into(), "0".into()),
            ],
        )
    }

    async fn expect(&mut self, model: &str) {
        self.expect_request(model, true).await;
    }

    async fn expect_request(&mut self, model: &str, streaming: bool) {
        let selected = tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
            .await
            .expect("expected an upstream call");
        assert_eq!(selected, Some((model.to_owned(), streaming)));
    }

    fn no_pending_calls(&mut self) {
        assert!(matches!(
            self.requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}

#[derive(Clone, Copy)]
enum First {
    Busy,
    HeldText,
    Interrupted,
    JsonOnly,
    HeldToolCall,
    RouteChanges,
    DraftTask,
    Diagnostics,
    Catalog,
}

async fn catalog_reply(body: &Value, release: &Notify) -> Value {
    let messages = body["messages"].as_array().unwrap();
    let user = messages.iter().rposition(|m| m["role"] == "user").unwrap();
    let results: Vec<Value> = messages[user + 1..]
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| {
            let content = m["content"].as_str().unwrap();
            assert!(!content.contains(CATALOG_KEY));
            assert!(!content.contains("fixture-default-catalog-key"));
            assert!(!content.contains("fixture-provider"));
            serde_json::from_str(content).expect("expected a JSON tool result")
        })
        .collect();
    let call = |id: &str, name: &str, args: Value| {
        json!({"role":"assistant","tool_calls":[{
            "id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}
        }]})
    };
    match results.as_slice() {
        [] => {
            let tools = body["tools"].as_array().unwrap();
            for (name, fetch) in [
                ("list_upstream_providers", false),
                ("fetch_upstream_models", true),
            ] {
                let tool = tools
                    .iter()
                    .find(|tool| tool["function"]["name"] == name)
                    .unwrap_or_else(|| panic!("missing foreground tool {name}"));
                let schema = &tool["function"]["parameters"];
                let properties = &schema["properties"];
                assert_eq!(schema["additionalProperties"], false);
                if fetch {
                    assert_eq!(properties["targets"]["type"], "array");
                    assert_eq!(
                        properties["match_mode"]["enum"],
                        json!(["all", "family", "substring", "exact"])
                    );
                    assert_eq!(schema["required"], json!(["targets"]));
                } else {
                    assert_eq!(properties.as_object().unwrap().len(), 1);
                    assert!(schema["required"].is_null() || schema["required"] == json!([]));
                }
                assert_eq!(properties["query"]["type"], "string");
            }
            call(
                "fixture_providers",
                "list_upstream_providers",
                json!({"query":"catalog"}),
            )
        }
        [providers] => {
            let rows = providers["providers"].as_array().unwrap();
            assert_eq!(rows.len(), 1);
            assert!(rows[0]["route_targets"].as_array().is_some_and(|targets| {
                targets
                    .iter()
                    .any(|target| target["route_id"] == "eeee5555")
            }));
            assert!(providers["truncated"] == false);
            if body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "draft_scheduled_task")
            {
                release.notified().await;
            }
            call(
                "fixture_multi_target_catalog",
                "fetch_upstream_models",
                json!({"targets":[
                    {"provider_id":"nonexistent-catalog"},
                    {"provider_id":rows[0]["provider_id"],"route_id":"eeee5555"}
                ],"query":"upstream only","match_mode":"family"}),
            )
        }
        [_, fetched] => {
            assert!(fetched["truncated"] == false);
            let rows = fetched["results"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            let unknown = rows
                .iter()
                .find(|row| row["provider_id"] == "nonexistent-catalog")
                .unwrap();
            assert!(unknown["status"] == "failed");
            assert!(
                unknown["reason"]
                    .as_str()
                    .is_some_and(|reason| !reason.trim().is_empty() && !reason.contains("://"))
            );
            let catalog = rows
                .iter()
                .find(|row| row["provider_id"] == CATALOG_PROVIDER)
                .unwrap();
            assert!(catalog["source"] == "upstream");
            assert!(catalog["route_id"] == "eeee5555");
            assert!(
                catalog["complete"] == true && catalog["status"] == "complete",
                "expected a complete route catalog: {catalog}"
            );
            assert!(catalog["models"] == json!([CATALOG_MODEL]));
            json!({"role":"assistant","content":"Upstream catalog checked."})
        }
        _ => panic!("unexpected number of catalog tool results"),
    }
}

fn diagnostics_reply(body: &Value) -> Value {
    let messages = body["messages"].as_array().unwrap();
    let user = messages.iter().rposition(|m| m["role"] == "user").unwrap();
    let tools: Vec<_> = messages[user + 1..]
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    let names: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"read_logs") && names.contains(&"list_scheduled_tasks"));
    match tools.as_slice() {
        [] => json!({"role":"assistant","tool_calls":[{
            "id":"fixture_logs","type":"function","function":{
                "name":"read_logs","arguments":json!({"tab":"requests","limit":5}).to_string()
            }
        }]}),
        [logs] => {
            let answer: Value = serde_json::from_str(logs["content"].as_str().unwrap()).unwrap();
            assert_eq!(answer["tab"], "requests");
            assert!(answer["line_count"].as_u64().unwrap() >= 1);
            let records = answer["records"].as_array().unwrap();
            assert!(
                records
                    .iter()
                    .any(|record| record["public_model"] == PUBLIC && record["status"] == "failure")
            );
            json!({"role":"assistant","tool_calls":[{
                "id":"fixture_tasks","type":"function","function":{
                    "name":"list_scheduled_tasks","arguments":"{}"
                }
            }]})
        }
        [_, tasks] => {
            let answer: Value = serde_json::from_str(tasks["content"].as_str().unwrap()).unwrap();
            assert_eq!(answer["tasks"], json!([]));
            json!({"role":"assistant","content":"Diagnostics complete."})
        }
        _ => panic!("unexpected number of diagnostic tools"),
    }
}

fn check_draft() -> Value {
    json!({"title":"Fixture check", "interval_minutes":1, "prompt":"Check model availability"})
}

fn route_change_reply(body: &Value) -> Value {
    let messages = body["messages"].as_array().unwrap();
    let user = messages.iter().rposition(|m| m["role"] == "user").unwrap();
    let request = messages[user]["content"].as_str().unwrap();
    let (target, enabled) = request.split_once(' ').unwrap();
    let enabled = enabled.parse::<bool>().unwrap();
    let call = |id: &str, name: &str, args: Value| {
        json!({"role":"assistant","tool_calls":[{
            "id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}
        }]})
    };
    let tools: Vec<_> = messages[user + 1..]
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    match tools.as_slice() {
        [] => call("fixture_routes", "list_routes", json!({})),
        [routes] => {
            let result: Value = serde_json::from_str(routes["content"].as_str().unwrap()).unwrap();
            let route = result["routes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["route_id"] == target)
                .expect("target in current route list");
            assert_eq!(route["enabled"], !enabled);
            call(
                "fixture_propose",
                "propose_route_toggle",
                json!({
                    "provider_id":route["provider_id"], "route_id":route["route_id"], "enabled":enabled
                }),
            )
        }
        [_, proposed] => {
            let result: Value =
                serde_json::from_str(proposed["content"].as_str().unwrap()).unwrap();
            assert_eq!(result["confirmation_required"], true);
            assert_eq!(result["changed"], false);
            assert!(result.get("token").is_none());
            json!({"role":"assistant","content":"Review the route change."})
        }
        _ => panic!("unexpected number of tools"),
    }
}

async fn chat(server: &Server, session: &str, operation: &str, body: Value) -> (u16, Value) {
    let response = server
        .http
        .post(format!("{}/ipc/host/chat/{operation}", server.base))
        .header("cookie", session)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap())
}

fn ids(turn: &Value) -> Value {
    assert_eq!(turn["state"], "running");
    assert!(turn["conversation_id"].is_string() && turn["turn_id"].is_string());
    json!({"conversation_id":turn["conversation_id"],"turn_id":turn["turn_id"]})
}

async fn terminal(server: &Server, session: &str, turn: &Value) -> Value {
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let (status, reply) = chat(server, session, "poll", ids(turn)).await;
            assert_eq!(status, 200);
            if reply["state"] != "running" {
                return reply;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("assistant never reached a terminal state")
}

fn request_log(server: &Server) -> Vec<String> {
    runtime_store::read_records(&server.dir.path().join("recent-requests.jsonl"), 10_000).unwrap()
}

fn route_log(server: &Server) -> String {
    fs::read_to_string(server.dir.path().join("server.log")).unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn assistant_host_job_controls_and_result() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("host.json");
    fs::write(&file, json!({"tasks":[{"id":"demo","title":"Demo","executable":"/usr/bin/true","interval_minutes":60}]}).to_string()).unwrap();
    let server = Server::start_with_env(
        "model_list: []\n",
        &[(
            "YOUNG_ROUTER_HOST_TASKS_FILE".into(),
            file.display().to_string(),
        )],
    );
    let cookie = server.login_cookie().await;
    let call = |body| chat(&server, &cookie, "tasks", body);
    let wait = || async {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let (status, result) = call(json!({"action":"list"})).await;
                assert_eq!(status, 200);
                let row = &result["tasks"][0];
                assert_eq!(row["id"], "host:demo");
                assert!(row.get("executable").is_none());
                if row["queued"] == false && row["running"] == false {
                    assert_eq!(row["last_outcome"], "success");
                    return row.clone();
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap()
    };
    let row = wait().await;
    assert_eq!(row["next_run_at"].as_u64().unwrap() % 3600, 0);
    let pause = json!({"action":"set_enabled","id":"host:demo","revision":1,"enabled":false});
    assert_eq!(call(pause.clone()).await.0, 200);
    assert_eq!(call(pause).await.0, 409);
    let (status, queued) = call(json!({"action":"run_now","id":"host:demo","revision":2})).await;
    assert_eq!(status, 200);
    assert_eq!(queued["tasks"][0]["queued"], true);
    assert_eq!(wait().await["enabled"], false);
    let (_, resumed) =
        call(json!({"action":"set_enabled","id":"host:demo","revision":2,"enabled":true})).await;
    assert_eq!(resumed["tasks"][0]["enabled"], true);
}

#[tokio::test]
async fn task_draft_is_owned_by_its_chat_and_only_explicit_save_schedules_it() {
    let mut upstream = Upstream::start(First::DraftTask).await;
    let server = upstream.server();
    let capability = json!({"context_window":100000,"priority":40,"reasoning":true,
        "supported_reasoning_levels":["low","high"],"default_reasoning_level":"low"});
    fs::write(
        server.dir.path().join("model-contexts.json"),
        json!({"records":{"openai/first":capability,"openai/second":capability}}).to_string(),
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let list = json!({"action":"list"});
    assert_eq!(chat(&server, "", "tasks", list.clone()).await.0, 401);
    let (_, picker) = chat(&server, &cookie, "models", json!({})).await;
    assert_eq!(
        picker["models"][0]["supported_efforts"],
        json!(["low", "high"])
    );
    let mut start = json!({"model":PUBLIC,"deployment_id":FIRST,"reasoning_effort":"ultra","message":"fixture"});
    assert_eq!(chat(&server, &cookie, "start", start.clone()).await.0, 400);
    start["reasoning_effort"] = json!("high");
    let (status, first) = chat(&server, &cookie, "start", start).await;
    assert_eq!(status, 200);
    let answer = terminal(&server, &cookie, &first).await;
    assert_eq!(answer["state"], "complete");
    let mut expected = check_draft();
    expected["model"] = PUBLIC.into();
    assert!(answer["task_draft"] == expected);
    upstream.expect("first").await;
    upstream.expect("first").await;
    let (_, second) = chat(
        &server,
        &cookie,
        "start",
        json!({"model":PUBLIC,"deployment_id":SECOND,"message":"fixture"}),
    )
    .await;
    assert_ne!(first["conversation_id"], second["conversation_id"]);
    let sibling = terminal(&server, &cookie, &second).await;
    assert_eq!(sibling["state"], "complete");
    assert!(sibling.get("task_draft").is_none());
    upstream.expect("second").await;
    assert_eq!(
        chat(
            &server,
            &cookie,
            "reset",
            json!({"conversation_id":second["conversation_id"]})
        )
        .await
        .0,
        200
    );
    assert_eq!(chat(&server, &cookie, "poll", ids(&second)).await.0, 404);
    assert!(terminal(&server, &cookie, &first).await["task_draft"] == expected);
    assert_eq!(
        chat(&server, &cookie, "tasks", list.clone()).await.1["tasks"],
        json!([])
    );
    let mut draft = answer["task_draft"].clone();
    draft["prompt"] = json!("Count routes");
    let mut unnamed = draft.clone();
    unnamed["title"] = json!("");
    let preview = json!({"action":"preview", "draft":unnamed});
    let (status, result) = chat(&server, &cookie, "tasks", preview).await;
    assert_eq!(status, 200);
    assert_eq!(result["result"], "agent completed");
    upstream.expect("first").await;
    let invalid = json!({"action":"save", "draft":unnamed, "enabled":true});
    assert_eq!(chat(&server, &cookie, "tasks", invalid).await.0, 400);
    assert_eq!(
        chat(&server, &cookie, "tasks", list.clone()).await.1["tasks"],
        json!([])
    );
    let save = json!({"action":"save","draft":draft,"enabled":true});
    let (status, saved) = chat(&server, &cookie, "tasks", save).await;
    assert_eq!(status, 200);
    let row = &saved["tasks"][0];
    assert!(
        row["enabled"] == true && row["next_run_at"].is_number() && row["last_run_at"].is_null()
    );
    let id = row["id"].clone();
    // Simulate a missed interval only while the isolated instance is stopped.
    let server = server.restart_with(|root| {
        let path = root
            .join(runtime_paths::RUNTIME_DIRECTORY)
            .join("chat-tasks.json");
        runtime_store::update_document(&path, |doc| {
            assert!(doc["tasks"][0]["id"] == id);
            doc.get_mut("tasks").unwrap()[0]["next_run_at"] = json!(1);
        })
        .unwrap();
    });
    let cookie = server.login_cookie().await;
    let row = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let (_, tasks) = chat(&server, &cookie, "tasks", list.clone()).await;
            let row = &tasks["tasks"][0];
            if row["last_run_at"].is_number() {
                break row.clone();
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("scheduler did not run the persisted task");
    assert!(row["id"] == id && row["revision"] == 1 && row["last_result"] == "agent completed");
    upstream.expect("first").await;
    assert!(row["next_run_at"].as_u64().unwrap() > row["last_run_at"].as_u64().unwrap());
    let pause = json!({"action":"save","id":id,"revision":1,"draft":draft,"enabled":false});
    let (_, paused) = chat(&server, &cookie, "tasks", pause.clone()).await;
    assert!(paused["tasks"][0]["enabled"] == false && paused["tasks"][0]["next_run_at"].is_null());
    assert_eq!(chat(&server, &cookie, "tasks", pause).await.0, 409);
    let delete = json!({"action":"delete","id":id,"revision":2});
    assert_eq!(
        chat(&server, &cookie, "tasks", delete).await.1["tasks"],
        json!([])
    );
    assert_eq!(
        chat(&server, &cookie, "tasks", list).await.1["tasks"],
        json!([])
    );
    upstream.no_pending_calls();
}

async fn partial_reply(server: &Server, cookie: &str, upstream: &mut Upstream) -> Value {
    let (_, turn) = chat(
        server,
        cookie,
        "start",
        json!({"model":PUBLIC,"deployment_id":FIRST,"message":"check"}),
    )
    .await;
    upstream.expect("first").await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (_, snapshot) = chat(server, cookie, "poll", ids(&turn)).await;
            assert_eq!(snapshot["state"], "running");
            if snapshot["reply"] == "fixture " {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("assistant buffered the stream");
    turn
}

#[tokio::test]
async fn assistant_publishes_text_before_the_stream_finishes() {
    let mut upstream = Upstream::start(First::HeldText).await;
    let server = upstream.server();
    let cookie = server.login_cookie().await;
    let turn = partial_reply(&server, &cookie, &mut upstream).await;
    upstream.release_tool_call.notify_one();
    let answer = terminal(&server, &cookie, &turn).await;
    assert_eq!(answer["state"], "complete");
    assert_eq!(answer["reply"], "fixture completed");
    assert!(request_log(&server).iter().any(|line| {
        let row: Value = serde_json::from_str(line).unwrap();
        row["status"] == "success"
            && row["deployment_id"] == FIRST
            && row["stream"] == true
            && row["upstream_stream"] == true
            && row["upstream_format"] == "sse"
    }));
    upstream.no_pending_calls();
}

#[tokio::test]
async fn cancelling_a_stream_removes_partial_text_and_aborts_the_request() {
    let mut upstream = Upstream::start(First::HeldText).await;
    let server = upstream.server();
    let cookie = server.login_cookie().await;
    let turn = partial_reply(&server, &cookie, &mut upstream).await;
    assert_eq!(chat(&server, &cookie, "cancel", ids(&turn)).await.0, 200);
    let answer = terminal(&server, &cookie, &turn).await;
    assert_eq!(answer["state"], "cancelled");
    assert!(answer.get("reply").is_none());
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if request_log(&server).iter().any(|line| {
                let row: Value = serde_json::from_str(line).unwrap();
                row["status"] == "aborted"
                    && row["stream"] == true
                    && row.get("route_key").is_none()
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stream was not cancelled privately");
    upstream.no_pending_calls();
}

#[tokio::test]
async fn assistant_rejects_json_and_interrupted_streams_without_nonstream_retry() {
    for first in [First::JsonOnly, First::Interrupted] {
        let mut upstream = Upstream::start(first).await;
        let server = upstream.server();
        let cookie = server.login_cookie().await;
        let (_, turn) = chat(
            &server,
            &cookie,
            "start",
            json!({"model":PUBLIC,"deployment_id":FIRST,"message":"check"}),
        )
        .await;
        upstream.expect("first").await;
        let answer = terminal(&server, &cookie, &turn).await;
        assert_eq!(answer["state"], "failed");
        assert!(answer.get("reply").is_none());
        upstream.no_pending_calls();
    }
}

#[tokio::test]
async fn diagnostic_tools_read_sanitized_requests_and_scheduled_tasks() {
    let mut upstream = Upstream::start(First::Diagnostics).await;
    let server = upstream.server();
    fs::write(
        server.dir.path().join("recent-requests.jsonl"),
        format!(
            "{}\n",
            json!({
                "ts":"2026-08-01T04:10:00Z",
                "request_id":"diag-1",
                "status":"failure",
                "public_model":PUBLIC,
                "deployment_id":FIRST,
                "error":{"status_code":503,"reason":"upstream timed out"}
            })
        ),
    )
    .unwrap();
    let cookie = server.login_cookie().await;
    let (status, turn) = chat(
        &server,
        &cookie,
        "start",
        json!({"model":PUBLIC,"deployment_id":FIRST,"message":"diagnose latest failure"}),
    )
    .await;
    assert_eq!(status, 200);
    let answer = terminal(&server, &cookie, &turn).await;
    assert_eq!(answer["state"], "complete");
    assert_eq!(answer["reply"], "Diagnostics complete.");
    let records = answer["activities"].as_array().unwrap();
    assert!(
        records
            .iter()
            .any(|a| a["name"] == "read_logs" && a["state"] == "complete")
    );
    assert!(records.iter().any(|a| a["name"] == "list_scheduled_tasks"));
    upstream.expect("first").await;
    upstream.expect("first").await;
    upstream.expect("first").await;
    upstream.no_pending_calls();
}

#[tokio::test]
async fn assistant_fetches_the_configured_upstream_catalog_without_exposing_credentials() {
    use axum::{extract::Request, http::Method};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut catalog_requests) = mpsc::unbounded_channel();
    // Record even unexpected requests so a wrong method or URL cannot pass silently.
    let router = Router::new().fallback(move |request: Request| {
        let tx = tx.clone();
        async move {
            let exact_request = request.method() == Method::GET
                && request.uri().path_and_query().map(|uri| uri.as_str()) == Some("/v1/models");
            let mut auth = request.headers().get_all("authorization").iter();
            let expected_auth = format!("Bearer {CATALOG_KEY}");
            let exact_auth = auth.next().and_then(|value| value.to_str().ok())
                == Some(expected_auth.as_str())
                && auth.next().is_none();
            tx.send((exact_request, exact_auth)).unwrap();
            if !exact_request || !exact_auth {
                return StatusCode::BAD_REQUEST.into_response();
            }
            Json(json!({"object":"list","data":[{"id":CATALOG_MODEL},{"id":"Unrelated-v1"},{"id":format!("Upstream-Only-{CATALOG_KEY}")}]}))
                .into_response()
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut upstream = Upstream::start(First::Catalog).await;
    let server = upstream.start_server(false, Some(addr));
    let start =
        json!({"model":PUBLIC,"deployment_id":FIRST,"message":"Check the upstream catalog"});
    assert_eq!(chat(&server, "", "start", start.clone()).await.0, 401);
    let cookie = server.login_cookie().await;
    let (status, turn) = chat(&server, &cookie, "start", start).await;
    assert_eq!(status, 200);
    upstream.expect("first").await;
    // The next model turn is held before the batch query is issued.
    assert_eq!(
        catalog_requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    );
    upstream.release_tool_call.notify_one();
    let answer = terminal(&server, &cookie, &turn).await;
    let snapshot = answer.to_string();
    assert!(!snapshot.contains(CATALOG_KEY));
    assert!(!snapshot.contains("fixture-default-catalog-key"));
    assert!(!snapshot.contains("fixture-provider"));
    assert_eq!(answer["state"], "complete");
    assert_eq!(answer["reply"], "Upstream catalog checked.");
    upstream.expect("first").await;
    upstream.expect("first").await;
    upstream.no_pending_calls();
    assert_eq!(catalog_requests.try_recv(), Ok((true, true)));
    assert_eq!(
        catalog_requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    );
    let draft = json!({"title":"Catalog check","model":PUBLIC,"interval_minutes":1,"prompt":"Check the upstream catalog"});
    let (status, saved) = chat(
        &server,
        &cookie,
        "tasks",
        json!({"action":"save","draft":draft,"enabled":true}),
    )
    .await;
    assert_eq!(status, 200);
    let id = saved["tasks"][0]["id"].clone();
    let server = server.restart_with(|root| {
        let path = root
            .join(runtime_paths::RUNTIME_DIRECTORY)
            .join("chat-tasks.json");
        runtime_store::update_document(&path, |doc| {
            assert!(doc["tasks"][0]["id"] == id);
            doc.get_mut("tasks").unwrap()[0]["next_run_at"] = json!(1);
        })
        .unwrap();
    });
    let cookie = server.login_cookie().await;
    for _ in 0..3 {
        upstream.expect("first").await;
    }
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (_, rows) = chat(&server, &cookie, "tasks", json!({"action":"list"})).await;
            let row = &rows["tasks"][0];
            if row["last_run_at"].is_number() {
                break row.clone();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("scheduler did not publish the catalog result");
    assert_eq!(result["last_result"], "Upstream catalog checked.");
    assert_eq!(result["enabled"], true);
    assert_eq!(catalog_requests.try_recv(), Ok((true, true)));
    assert_eq!(
        catalog_requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    );
    upstream.no_pending_calls();
    task.abort();
}

#[tokio::test]
async fn selected_child_never_fails_over_and_chat_omits_content_from_logs() {
    let mut upstream = Upstream::start(First::Busy).await;
    let server = upstream.server();
    let cookie = server.login_cookie().await;
    let (status, picker) = chat(&server, &cookie, "models", json!({})).await;
    assert_eq!(status, 200);
    let models = picker["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0]["id"], PUBLIC);
    assert_eq!(
        models[0]["deployments"][0],
        json!({"id":FIRST,"name":"local / Default · first"})
    );
    assert_eq!(
        models[0]["deployments"][1],
        json!({"id":SECOND,"name":"local / Default · second"})
    );
    assert_eq!(models[1]["id"], "Fallback");
    for (model, deployment) in [
        ("routes[1m]", FIRST),
        (PUBLIC, FALLBACK),
        (PUBLIC, MEDIA),
        (PUBLIC, "AAAAAAAA"),
    ] {
        let (status, _) = chat(
            &server,
            &cookie,
            "start",
            json!({
                "model":model,"deployment_id":deployment,"message":"fixture"
            }),
        )
        .await;
        assert_eq!(status, 400);
    }
    upstream.no_pending_calls();

    const PRIVATE_FAILURE: &str = "chat-test-private-failure-sentinel";
    const PRIVATE_SUCCESS: &str = "chat-test-private-success-sentinel";
    let (status, first) = chat(
        &server,
        &cookie,
        "start",
        json!({
            "model":PUBLIC,"deployment_id":FIRST,"message":PRIVATE_FAILURE
        }),
    )
    .await;
    assert_eq!(status, 200);
    upstream.expect("first").await;
    let failure = terminal(&server, &cookie, &first).await;
    assert_eq!(failure["state"], "failed");
    assert!(!failure.to_string().contains(PRIVATE_FAILURE));
    upstream.no_pending_calls();

    // With no pin, the same public model can use its healthy sibling.
    let (status, second) = chat(
        &server,
        &cookie,
        "start",
        json!({
            "model":PUBLIC,"conversation_id":first["conversation_id"],"message":PRIVATE_SUCCESS
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        terminal(&server, &cookie, &second).await["reply"],
        "fixture completed"
    );
    upstream.expect("second").await;
    upstream.no_pending_calls();

    let logs = request_log(&server);
    let traces = route_log(&server);
    for marker in [PRIVATE_FAILURE, PRIVATE_SUCCESS] {
        assert!(
            !logs.iter().any(|line| line.contains(marker)),
            "assistant content in request log"
        );
        assert!(!traces.contains(marker), "assistant content in route trace");
    }
    // Check that actual attempts were recorded, not just that the logs were empty.
    let attempts: Vec<Value> = logs
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(
        attempts
            .iter()
            .any(|row| row["deployment_id"] == FIRST && row["status"] == "failure")
    );
    assert!(attempts.iter().any(|row| row["deployment_id"] == SECOND
        && row["status"] == "success"
        && row["usage"]["total_tokens"] == 18));
    assert!(attempts.iter().all(|row| row["stream"] == true));
    assert!(traces.contains(FIRST) && traces.contains(SECOND));

    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.proxy_base))
        .bearer_auth("fixture-gateway")
        .json(&json!({"model":PUBLIC,"messages":[{"role":"user","content":"ordinary fixture"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "fixture completed"
    );
    upstream.expect_request("second", false).await;
    upstream.no_pending_calls();
}

#[tokio::test]
async fn removed_child_is_revalidated_before_the_next_rig_inference() {
    let mut upstream = Upstream::start(First::HeldToolCall).await;
    let server = upstream.server();
    let cookie = server.login_cookie().await;
    let (status, turn) = chat(
        &server,
        &cookie,
        "start",
        json!({
            "model":PUBLIC,"deployment_id":FIRST,"message":"fixture status"
        }),
    )
    .await;
    assert_eq!(status, 200);
    upstream.expect("first").await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true);
    let edit = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":snapshot["result"]["snapshot"]["revision"], "apply":true,
                "action":{"domain":"providers_models","type":"model.patch","payload":{
                    "provider_id":"local","model_id":FIRST,"changes":{"enabled":false}
                }}
            }),
        )
        .await;
    assert_eq!(edit["ok"], true);
    assert_eq!(edit["result"]["action_summary"]["applied"], true);
    let (_, picker) = chat(&server, &cookie, "models", json!({})).await;
    assert_eq!(
        picker["models"][0]["deployments"],
        json!([{"id":SECOND,"name":"local / Default · second"}])
    );
    upstream.release_tool_call.notify_one();
    let reply = terminal(&server, &cookie, &turn).await;
    assert_eq!(reply["state"], "failed");
    assert!(reply["proposal"].is_null());
    upstream.no_pending_calls();
}

fn stored_routes(server: &Server, companion: bool) -> Vec<Value> {
    let (file, key) = if companion {
        ("router.disabled-models.yaml", "disabled_model_list")
    } else {
        ("router.yaml", "model_list")
    };
    let file = server.dir.path().join(file);
    if companion && !file.exists() {
        return Vec::new();
    }
    let doc: Value = serde_yaml::from_str(&fs::read_to_string(file).unwrap()).unwrap();
    doc[key].as_array().unwrap().clone()
}

fn route_names(rows: &[Value]) -> Vec<&str> {
    rows.iter()
        .map(|row| row["litellm_params"]["model"].as_str().unwrap())
        .collect()
}

async fn picker_children(server: &Server, cookie: &str, model: &str) -> Vec<String> {
    let (status, picker) = chat(server, cookie, "models", json!({})).await;
    assert_eq!(status, 200);
    picker["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == model)
        .map(|row| {
            row["deployments"]
                .as_array()
                .unwrap()
                .iter()
                .map(|child| child["id"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

async fn propose_change(
    server: &Server,
    cookie: &str,
    previous: Option<&Value>,
    target: &str,
    enabled: bool,
) -> (Value, Value) {
    let snapshot = server.ipc(cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true);
    let mut request =
        json!({"model":PUBLIC,"deployment_id":FIRST,"message":format!("{target} {enabled}")});
    if let Some(turn) = previous {
        request["conversation_id"] = turn["conversation_id"].clone();
    }
    let (status, turn) = chat(server, cookie, "start", request).await;
    assert_eq!(status, 200);
    let reply = terminal(server, cookie, &turn).await;
    assert_eq!(
        reply["state"], "complete",
        "error: {}",
        reply["error"]["code"]
    );
    assert_eq!(reply["proposal"]["enabled"], enabled);
    assert_eq!(
        reply["proposal"]["revision"],
        snapshot["result"]["snapshot"]["revision"]
    );
    assert!(matches!(
        reply["proposal"]["remaining_ms"].as_u64(),
        Some(1..=300_000)
    ));
    assert_eq!(reply["reply"], "Review the route change.");
    let mut confirmation = ids(&turn);
    confirmation["token"] = reply["proposal"]["token"].clone();
    confirmation["approve"] = true.into();
    (turn, confirmation)
}

#[tokio::test]
async fn confirmation_changes_only_the_approved_route_on_disk_and_in_the_gateway() {
    let mut upstream = Upstream::start(First::RouteChanges).await;
    let server = upstream.server_with_legacy(true);
    let cookie = server.login_cookie().await;
    let stranger = server.login_cookie().await;
    let original = stored_routes(&server, false);
    assert_eq!(picker_children(&server, &cookie, LEGACY).await, ["route-4"]);

    // An actual Rig tool call produced the proposal, but the route stays put.
    let (turn, confirmation) = propose_change(&server, &cookie, None, SECOND, false).await;
    assert_eq!(stored_routes(&server, false), original);
    assert!(stored_routes(&server, true).is_empty());
    assert_eq!(
        picker_children(&server, &cookie, PUBLIC).await,
        [FIRST, SECOND]
    );
    assert_eq!(chat(&server, &stranger, "poll", ids(&turn)).await.0, 404);
    assert_eq!(
        chat(&server, &stranger, "confirm", confirmation.clone())
            .await
            .0,
        404
    );
    let mut denied = confirmation.clone();
    denied["approve"] = false.into();
    let (status, response) = chat(&server, &cookie, "confirm", denied).await;
    assert_eq!(status, 200);
    assert_eq!(response["applied"], false);
    assert_eq!(chat(&server, &cookie, "confirm", confirmation).await.0, 409);
    assert_eq!(stored_routes(&server, false), original);
    assert!(stored_routes(&server, true).is_empty());

    let (turn, confirm) = propose_change(&server, &cookie, Some(&turn), SECOND, false).await;
    let (first, retry) = tokio::join!(
        chat(&server, &cookie, "confirm", confirm.clone()),
        chat(&server, &cookie, "confirm", confirm),
    );
    assert_eq!(first.0, 200, "{}", first.1["error"]["code"]);
    assert_eq!(first.1["applied"], true);
    assert_eq!(first, retry);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["result"]["snapshot"]["revision"], 1);
    assert_eq!(picker_children(&server, &cookie, PUBLIC).await, [FIRST]);
    assert_eq!(picker_children(&server, &cookie, LEGACY).await, ["route-3"]);
    let disabled = stored_routes(&server, true);
    assert_eq!(route_names(&disabled), ["openai/second"]);
    assert_eq!(disabled[0]["model_info"]["id"], SECOND);
    assert_eq!(
        route_names(&stored_routes(&server, false)),
        [
            "openai/first",
            "openai/fallback",
            "openai/gpt-image-1",
            "openai/legacy"
        ]
    );

    // This editor ID is positional. Read the committed row, not whatever
    // happens to occupy the old position after moving it to the companion.
    let (_, confirm) = propose_change(&server, &cookie, Some(&turn), "route-3", false).await;
    let (status, response) = chat(&server, &cookie, "confirm", confirm).await;
    assert_eq!(status, 200, "{}", response["error"]["code"]);
    assert_eq!(response["applied"], true);
    assert!(picker_children(&server, &cookie, LEGACY).await.is_empty());
    assert_eq!(
        route_names(&stored_routes(&server, true)),
        ["openai/legacy", "openai/second"]
    );
    assert_eq!(
        route_names(&stored_routes(&server, false)),
        ["openai/first", "openai/fallback", "openai/gpt-image-1"]
    );

    let server = server.restart_with(|_| {});
    let cookie = server.login_cookie().await;
    assert_eq!(picker_children(&server, &cookie, PUBLIC).await, [FIRST]);
    assert!(picker_children(&server, &cookie, LEGACY).await.is_empty());
    assert_eq!(
        route_names(&stored_routes(&server, true)),
        ["openai/legacy", "openai/second"]
    );
    let (turn, confirm) = propose_change(&server, &cookie, None, "route-3", true).await;
    assert_eq!(
        chat(&server, &cookie, "confirm", confirm).await.1["applied"],
        true
    );
    assert_eq!(picker_children(&server, &cookie, LEGACY).await, ["route-3"]);
    let (_, confirm) = propose_change(&server, &cookie, Some(&turn), SECOND, true).await;
    assert_eq!(
        chat(&server, &cookie, "confirm", confirm).await.1["applied"],
        true
    );
    assert_eq!(
        picker_children(&server, &cookie, PUBLIC).await,
        [FIRST, SECOND]
    );
    assert!(stored_routes(&server, true).is_empty());
    let active = stored_routes(&server, false);
    assert_eq!(
        route_names(&active),
        [
            "openai/first",
            "openai/fallback",
            "openai/gpt-image-1",
            "openai/legacy",
            "openai/second"
        ]
    );
    for row in active {
        let original = original
            .iter()
            .find(|original| original["litellm_params"]["model"] == row["litellm_params"]["model"])
            .unwrap();
        assert_eq!(row["model_name"], original["model_name"]);
        assert_eq!(row["model_info"]["id"], original["model_info"]["id"]);
    }
    for _ in 0..15 {
        upstream.expect("first").await;
    }
    upstream.no_pending_calls();
}
