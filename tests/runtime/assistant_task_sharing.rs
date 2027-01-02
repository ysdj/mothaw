use super::*;
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Definitions {
    reads: u64,
    writes: u64,
    body: Bytes,
    next_readers: Option<Arc<tokio::sync::Barrier>>,
}

type Dav = Arc<Mutex<Definitions>>;

async fn definitions(
    State(dav): State<Dav>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method == Method::GET {
        let snapshot = {
            let file = dav.lock().unwrap();
            file.next_readers
                .as_ref()
                .map(|gate| (gate.clone(), file.writes, file.body.clone()))
        };
        if let Some((gate, version, body)) = snapshot {
            gate.wait().await;
            dav.lock().unwrap().next_readers = None;
            return ([(header::ETAG, format!("\"definitions-{version}\""))], body).into_response();
        }
    }
    let mut file = dav.lock().unwrap();
    let etag = |version| format!("\"definitions-{version}\"");
    let exists = file.writes != 0;
    match method {
        Method::GET | Method::HEAD if !exists => StatusCode::NOT_FOUND.into_response(),
        Method::GET | Method::HEAD => {
            if method == Method::GET {
                file.reads += 1;
            }
            ([(header::ETAG, etag(file.writes))], file.body.clone()).into_response()
        }
        Method::PUT => {
            let matches = if exists {
                !headers.contains_key(header::IF_NONE_MATCH)
                    && headers
                        .get(header::IF_MATCH)
                        .is_some_and(|v| v == etag(file.writes).as_str())
            } else {
                !headers.contains_key(header::IF_MATCH)
                    && headers.get(header::IF_NONE_MATCH).is_some_and(|v| v == "*")
            };
            if !matches {
                return StatusCode::PRECONDITION_FAILED.into_response();
            }
            file.writes += 1;
            file.body = body;
            let status = if exists {
                StatusCode::NO_CONTENT
            } else {
                StatusCode::CREATED
            };
            (status, [(header::ETAG, etag(file.writes))]).into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

// Compare without printing the document or prompt on failure.
fn stored(dav: &Dav, tasks: &Value) -> (u64, u64) {
    let file = dav.lock().unwrap();
    let doc: Value = serde_json::from_slice(&file.body).expect("DAV definitions JSON");
    let generation = doc["generation"].as_u64().expect("definition generation");
    assert!(&doc["tasks"] == tasks, "unexpected DAV definitions");
    (file.writes, generation)
}

struct Machine {
    server: Server,
    cookie: String,
}

impl Machine {
    async fn start(url: &str, source: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let runtime = root.join(".litellm-runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join("webdav-sync.enabled"), "1\n").unwrap();
        fs::write(
            root.join("webdav-sync.json"),
            json!({"url":url}).to_string(),
        )
        .unwrap();
        fs::write(root.join("router.yaml"), "model_list: []\n").unwrap();
        let jobs = root.join("host.json");
        fs::write(&jobs, r#"{"tasks":[]}"#).unwrap();
        let server = Server::launch_with(
            dir,
            "300",
            &[
                (
                    "YOUNG_ROUTER_HOST_TASKS_FILE".into(),
                    jobs.display().to_string(),
                ),
                (
                    "YOUNG_ROUTER_HOST_TASKS_WEBDAV_SOURCE".into(),
                    source.into(),
                ),
            ],
        );
        let cookie = server.login_cookie().await;
        Self { server, cookie }
    }

    async fn post(&self, body: Value, expected: StatusCode) -> reqwest::Response {
        let response = self
            .server
            .http
            .post(format!("{}/ipc/host/chat/tasks", self.server.base))
            .header("cookie", &self.cookie)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            expected,
            "task action {}",
            body["action"]
        );
        response
    }

    async fn tasks(&self, action: &str) -> Vec<Value> {
        let response = self.post(json!({"action":action}), StatusCode::OK).await;
        let mut list: Value = response.json().await.unwrap();
        assert!(list["ok"] == true && list["sharing_available"] == true);
        std::mem::take(list["tasks"].as_array_mut().expect("task array"))
    }

    async fn task(&self, action: &str, draft: &Value, enabled: bool) -> (String, u64) {
        let rows = self.tasks(action).await;
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert!(row["kind"] == "shared_prompt");
        assert_eq!(row["enabled"].as_bool(), Some(enabled));
        for (key, value) in draft.as_object().unwrap() {
            assert!(row.get(key) == Some(value), "mismatched draft field: {key}");
        }
        let id = row["id"].as_str().expect("task ID");
        let uuid = id.strip_prefix("shared:").expect("shared task prefix");
        assert!(uuid::Uuid::parse_str(uuid).is_ok());
        (
            id.to_owned(),
            row["revision"].as_u64().expect("task revision"),
        )
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_definitions_use_revisions_but_enablement_is_local() {
    let dav = Dav::default();
    let app = Router::new()
        .route("/dav/assistant-task-definitions.json", any(definitions))
        .with_state(dav.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/dav/config.json", listener.local_addr().unwrap());
    let server_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let a = Machine::start(&url, "first").await;
    let b = Machine::start(&url, "second").await;
    assert!(a.tasks("list").await.is_empty());
    assert!(b.tasks("list").await.is_empty());
    assert_eq!(dav.lock().unwrap().writes, 0);

    let draft = json!({"title":"First", "interval_minutes":1440, "model":"fixture",
        "prompt":uuid::Uuid::new_v4().to_string()});
    a.post(
        json!({"action":"save_shared","draft":draft,"enabled":true}),
        StatusCode::OK,
    )
    .await;
    let (id, revision) = a.task("list", &draft, true).await;
    let (_, created) = stored(&dav, &json!([{"id":id,"revision":revision,"draft":draft}]));
    let reads = dav.lock().unwrap().reads;
    assert_eq!(
        b.task("refresh_shared", &draft, false).await,
        (id.clone(), revision)
    );
    assert!(dav.lock().unwrap().reads > reads, "refresh skipped DAV GET");

    let mut edit = draft.clone();
    edit["title"] = json!("Other");
    edit["prompt"] = json!(uuid::Uuid::new_v4().to_string());
    b.post(
        json!({"action":"save_shared","id":id,"revision":revision,"draft":edit}),
        StatusCode::OK,
    )
    .await;
    let (edited_id, current) = b.task("list", &edit, false).await;
    assert_eq!(edited_id, id);
    assert!(current > revision);
    let expected = json!([{"id":id,"revision":current,"draft":edit}]);
    let edited = stored(&dav, &expected);
    assert!(edited.1 > created);

    // Submit the first editor snapshot before refreshing the first machine.
    a.post(
        json!({"action":"save_shared","id":id,"revision":revision,"draft":draft}),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(stored(&dav, &expected), edited, "stale edit rewrote DAV");
    let identity = (id.clone(), current);
    assert_eq!(a.task("refresh_shared", &edit, true).await, identity);

    a.post(
        json!({"action":"set_local_enabled","id":id,"revision":current,"enabled":false}),
        StatusCode::OK,
    )
    .await;
    b.post(
        json!({"action":"set_local_enabled","id":id,"revision":current,"enabled":true}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(a.task("refresh_shared", &edit, false).await, identity);
    assert_eq!(b.task("refresh_shared", &edit, true).await, identity);
    assert_eq!(stored(&dav, &expected), edited, "local changes rewrote DAV");

    a.post(
        json!({"action":"delete_shared","id":id,"revision":current}),
        StatusCode::OK,
    )
    .await;
    assert!(stored(&dav, &json!([])).1 > edited.1);
    assert!(a.tasks("list").await.is_empty());
    assert!(b.tasks("refresh_shared").await.is_empty());
    assert!(b.tasks("list").await.is_empty());

    a.post(
        json!({"action":"save","draft":draft,"enabled":true}),
        StatusCode::OK,
    )
    .await;
    let (id, rev) = a.task("list", &draft, true).await;
    b.task("refresh_shared", &draft, false).await;
    // Both writers see exactly the same revision and ETag, forcing a PUT race.
    let before = dav.lock().unwrap().writes;
    dav.lock().unwrap().next_readers = Some(Arc::new(tokio::sync::Barrier::new(2)));
    let attempt = |m: &Machine, title: &str| {
        let mut d = draft.clone();
        d["title"] = json!(title);
        m.server
            .http
            .post(format!("{}/ipc/host/chat/tasks", m.server.base))
            .header("cookie", &m.cookie)
            .json(&json!({"action":"save_shared","id":id,"revision":rev,"draft":d}))
            .send()
    };
    let (x, y) = tokio::join!(attempt(&a, "A"), attempt(&b, "B"));
    let mut codes = [x.unwrap().status().as_u16(), y.unwrap().status().as_u16()];
    codes.sort();
    assert_eq!(codes, [200, 409]);
    assert_eq!(dav.lock().unwrap().writes, before + 1);
    let first = a.tasks("refresh_shared").await;
    let second = b.tasks("refresh_shared").await;
    assert!(
        first[0]["title"] == second[0]["title"]
            && first[0]["enabled"] == true
            && second[0]["enabled"] == false
    );
    assert!(first[0]["revision"].as_u64().unwrap() > rev);
    server_task.abort();
}
