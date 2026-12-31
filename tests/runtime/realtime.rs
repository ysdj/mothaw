use super::*;
use axum::{
    Router,
    extract::ws::{Message, WebSocketUpgrade},
    http::{HeaderMap, StatusCode, Uri},
};
use futures_util::{SinkExt, StreamExt};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::time::{Duration, timeout};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message as Frame, client::IntoClientRequest},
};

type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
const PATH: &str = "/v1/realtime?model=Voice%2BOne";

fn deployment(addr: &str, id: &str, order: usize, mode: &str) -> String {
    format!(
        " - model_name: Voice+One\n   litellm_params: {{model: openai/voice+test/1, api_key: upstream-test, api_base: http://{addr}/prefix/v1}}\n   model_info: {{id: {id}, mode: {mode}, order: {order}, max_concurrency: 1}}\n"
    )
}

async fn listen(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr.to_string()
}

fn config(addr: &str) -> String {
    format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n{}",
        deployment(addr, "a101beef", 1, "realtime")
    )
}

async fn connect(server: &Server, path: &str, auth: Option<&str>) -> Result<Client, StatusCode> {
    let mut request = format!("{}{path}", server.base.replace("http://", "ws://"))
        .into_client_request()
        .unwrap();
    if let Some(auth) = auth {
        request
            .headers_mut()
            .insert("authorization", auth.parse().unwrap());
    }
    match timeout(Duration::from_secs(5), connect_async(request))
        .await
        .unwrap()
    {
        Ok((socket, response)) => {
            assert_eq!(response.status(), 101);
            Ok(socket)
        }
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => Err(response.status()),
        Err(_) => panic!("unexpected transport error"),
    }
}

async fn open(server: &Server) -> Client {
    connect(server, PATH, Some("Bearer client")).await.unwrap()
}

async fn next(client: &mut Client) -> Frame {
    timeout(Duration::from_secs(5), client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

fn dialogue() -> Vec<(bool, Value)> {
    vec![
        (true, json!({"type":"session.created"})),
        (
            false,
            json!({"type":"session.update","session":{"type":"realtime"}}),
        ),
        (
            false,
            json!({"type":"input_audio_buffer.append","audio":"AQID"}),
        ),
        (
            false,
            json!({"type":"input_audio_buffer.append","audio":"BAUG"}),
        ),
        (
            true,
            json!({"type":"response.output_audio.delta","delta":"BwgJ"}),
        ),
        (false, json!({"type":"response.cancel"})),
        (
            true,
            json!({"type":"response.done","response":{"status":"cancelled"}}),
        ),
        (true, json!({"type":"error","error":{"code":"recoverable"}})),
        (false, json!({"type":"response.create"})),
        (
            true,
            json!({"type":"response.function_call_arguments.done","arguments":"{}"}),
        ),
        (
            true,
            json!({"type":"response.done","response":{"status":"completed","usage":{"input_tokens":2,"output_tokens":3}}}),
        ),
    ]
}

#[tokio::test]
async fn realtime_duplex_audio_interrupt_and_second_turn() {
    let addr = listen(Router::new().fallback(
        |ws: WebSocketUpgrade, uri: Uri, h: HeaderMap| async move {
            assert_eq!(uri.path(), "/prefix/v1/realtime");
            assert_eq!(uri.query(), Some("model=voice%2Btest%2F1"));
            assert!(h["authorization"] == "Bearer upstream-test");
            assert!(!h.contains_key("sec-websocket-protocol"));
            ws.on_upgrade(|mut upstream| async move {
                for (emit, event) in dialogue() {
                    if emit {
                        upstream
                            .send(Message::Text(event.to_string().into()))
                            .await
                            .unwrap();
                    } else {
                        let Message::Text(text) = upstream.recv().await.unwrap().unwrap() else {
                            panic!("expected event")
                        };
                        assert!(serde_json::from_str::<Value>(&text).unwrap() == event);
                    }
                }
                upstream
                    .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                        code: 4001,
                        reason: "finished".into(),
                    })))
                    .await
                    .unwrap();
            })
        },
    ))
    .await;
    let server = Server::start(&config(&addr));
    let mut client = open(&server).await;
    for (emit, event) in dialogue() {
        if emit {
            let Frame::Text(text) = next(&mut client).await else {
                panic!("expected text event")
            };
            assert!(serde_json::from_str::<Value>(&text).unwrap() == event);
        } else {
            client
                .send(Frame::Text(event.to_string().into()))
                .await
                .unwrap();
        }
    }
    assert!(
        matches!(next(&mut client).await,Frame::Close(Some(close)) if u16::from(close.code)==4001 && close.reason=="finished")
    );
    let row = trace(&server).await;
    assert_eq!(row["deployment_id"], "a101beef");
    assert_eq!(row["attempts"], 1);
    assert_eq!(row["error_events"], 1);
    assert_eq!(row["reason"], "upstream_close");
    assert_eq!(row["usage"], json!({"input_tokens":2,"output_tokens":3}));
    assert!(row["first_audio_ms"].is_number() && row["first_event_ms"].is_number());
}

async fn trace(server: &Server) -> Value {
    let cookie = server.login_cookie().await;
    for _ in 0..30 {
        let audit = server
            .ipc(&cookie, "logs", json!({"tab":"route-trace"}))
            .await;
        for private in [
            "upstream-test",
            "Bearer client",
            "AQID",
            "BwgJ",
            "recoverable",
        ] {
            assert!(!audit.to_string().contains(private));
            assert!(
                !fs::read_to_string(server.dir.path().join("server.log"))
                    .unwrap()
                    .contains(private)
            );
        }
        if let Some(row) = audit["result"]["log"]["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["event"] == "realtime_session_end")
        {
            return row.clone();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("missing realtime trace")
}

#[tokio::test]
async fn realtime_rejects_unauthorized_invalid_and_non_voice_before_dial() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let addr = listen(Router::new().fallback(move || {
        count.fetch_add(1, Ordering::SeqCst);
        async { StatusCode::BAD_GATEWAY }
    }))
    .await;
    let server = Server::start(
        &(config(&addr)
            + &deployment(&addr, "a201beef", 0, "audio_generation").replace("Voice+One", "Audio")),
    );
    for (auth, path, status) in [
        (None, PATH, 401),
        (Some("Bearer wrong"), PATH, 401),
        (Some("Bearer client"), "/v1/realtime", 400),
        (Some("Bearer client"), "/v1/realtime?model=Audio", 400),
        (Some("Bearer client"), "/v1/realtime?model=voice%2BOne", 404),
        (
            Some("Bearer client"),
            "/v1/realtime?model=Voice%2BOne&model=Audio",
            400,
        ),
        (
            Some("Bearer client"),
            "/v1/realtime?model=Voice%2BOne&api_base=http://localhost",
            400,
        ),
    ] {
        assert_eq!(
            connect(&server, path, auth).await.err().unwrap().as_u16(),
            status
        );
    }
    for (header, value) in [
        ("origin", "https://example.test"),
        ("sec-websocket-protocol", "untrusted"),
    ] {
        let mut req = format!("{}{PATH}", server.base.replace("http://", "ws://"))
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("authorization", "Bearer client".parse().unwrap());
        req.headers_mut().insert(header, value.parse().unwrap());
        assert!(
            matches!(connect_async(req).await,Err(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status()==403 && !response.headers().contains_key("sec-websocket-protocol"))
        );
    }
    let listing: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let model = listing["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "Voice+One")
        .unwrap();
    assert_eq!(model["mode"], "realtime");
    assert_eq!(model["conversation"], false);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

async fn waiting_server() -> String {
    listen(Router::new().fallback(|ws: WebSocketUpgrade| async move {
        ws.on_upgrade(|mut ws| async move {
            ws.send(Message::Text(r#"{"type":"session.created"}"#.into()))
                .await
                .unwrap();
            while let Some(Ok(message)) = ws.recv().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
        })
    }))
    .await
}

async fn reopen(server: &Server) -> Client {
    for _ in 0..50 {
        match connect(server, PATH, Some("Bearer client")).await {
            Ok(mut client) => {
                assert!(next(&mut client).await.is_text());
                return client;
            }
            Err(StatusCode::TOO_MANY_REQUESTS) => {
                tokio::time::sleep(Duration::from_millis(20)).await
            }
            Err(status) => panic!("unexpected reconnect status: {status}"),
        }
    }
    panic!("deployment permit was not released")
}

#[tokio::test]
async fn realtime_permit_ping_size_idle_and_client_disconnect() {
    let addr = waiting_server().await;
    let server = Server::start(&config(&addr).replace(
        "master_key: client",
        "master_key: client, realtime_max_message_bytes: 128, realtime_idle_timeout_seconds: 1",
    ));
    let mut client = reopen(&server).await;
    assert_eq!(
        connect(&server, PATH, Some("Bearer client")).await.err(),
        Some(StatusCode::TOO_MANY_REQUESTS)
    );
    client.send(Frame::Ping(vec![4, 2].into())).await.unwrap();
    assert!(matches!(next(&mut client).await,Frame::Pong(bytes) if bytes[..]==[4,2]));
    client
        .send(Frame::Text("z".repeat(129).into()))
        .await
        .unwrap();
    assert!(
        matches!(next(&mut client).await,Frame::Close(Some(close)) if u16::from(close.code)==1009)
    );
    let mut client = reopen(&server).await;
    assert!(
        matches!(next(&mut client).await,Frame::Close(Some(close)) if close.reason=="idle_timeout")
    );
    drop(reopen(&server).await);
    let mut client = reopen(&server).await;
    client.close(None).await.unwrap();
    assert!(matches!(next(&mut client).await, Frame::Close(None)));
    drop(reopen(&server).await);
}

#[tokio::test]
async fn realtime_fails_over_only_at_handshake_and_never_replays() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let failed = listen(Router::new().fallback(move || {
        count.fetch_add(1, Ordering::SeqCst);
        async { StatusCode::SERVICE_UNAVAILABLE }
    }))
    .await;
    let addr = listen(Router::new().fallback(|ws: WebSocketUpgrade| async move {
        ws.on_upgrade(|mut ws| async move {
            ws.send(Message::Text(r#"{"type":"session.created"}"#.into()))
                .await
                .unwrap();
            let _ = ws.recv().await;
        })
    }))
    .await;
    let raw = config(&failed)
        + &deployment(&failed, "a202beef", 0, "chat")
        + &deployment(&addr, "a303beef", 2, "realtime")
        + &deployment(&failed, "a404beef", 3, "realtime");
    let server = Server::start(&raw);
    let mut client = reopen(&server).await;
    client
        .send(Frame::Text(
            r#"{"type":"input_audio_buffer.append","audio":"AQID"}"#.into(),
        ))
        .await
        .unwrap();
    assert!(
        matches!(next(&mut client).await,Frame::Close(Some(close)) if u16::from(close.code)==1011)
    );
    let row = trace(&server).await;
    assert_eq!(row["attempts"], 2);
    assert_eq!(row["deployment_id"], "a303beef");
    assert_eq!(row["reason"], "upstream_disconnected");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop(reopen(&server).await);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn realtime_handshake_and_first_event_deadlines() {
    let count = Arc::new(AtomicUsize::new(0));
    let addr = listen(Router::new().fallback(move |ws: WebSocketUpgrade| {
        let attempt = count.fetch_add(1, Ordering::SeqCst);
        async move {
            if attempt == 0 {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            ws.on_upgrade(move |mut ws| async move {
                if attempt == 1 {
                    let _ = ws.recv().await;
                } else {
                    let _ = ws.send(Message::Text("{}".into())).await;
                }
            })
        }
    }))
    .await;
    let server=Server::start(&config(&addr).replace("master_key: client","master_key: client, realtime_handshake_timeout_seconds: 1, realtime_first_event_timeout_seconds: 1"));
    assert_eq!(
        connect(&server, PATH, Some("Bearer client")).await.err(),
        Some(StatusCode::BAD_GATEWAY)
    );
    let mut client = open(&server).await;
    assert!(
        matches!(next(&mut client).await,Frame::Close(Some(close)) if close.reason=="first_event_timeout")
    );
    drop(reopen(&server).await);
}

#[tokio::test]
async fn realtime_voice_tool_returns_only_public_session_instructions() {
    let addr=listen(Router::new().fallback(|axum::Json(body): axum::Json<Value>| async move {
        assert_eq!(body["model"],"chat-model");
        let tools=body["tools"].as_array().unwrap();
        assert_eq!(tools.len(),1);
        assert_eq!(tools[0]["function"]["name"],"realtime_voice");
        assert_eq!(tools[0]["function"]["parameters"]["properties"],json!({}));
        axum::Json(json!({"id":"chatcmpl-voice","object":"chat.completion","model":"chat-model","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"rt","type":"function","function":{"name":"realtime_voice","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}))
    })).await;
    let raw = config(&addr)
        + &deployment(&addr, "a222beef", 2, "realtime")
        + &deployment(&addr, "a333beef", 3, "chat").replace("voice+test/1", "chat-model");
    let server = Server::start(&raw);
    let response = server
        .http
        .post(format!("{}/v1/chat/completions", server.base))
        .bearer_auth("client")
        .json(&json!({"model":"Voice+One","messages":[{"role":"user","content":"voice"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let message = &body["choices"][0]["message"];
    assert!(message["tool_calls"].is_null());
    let guide = message["content"].as_str().unwrap();
    for expected in [
        "Realtime voice model IDs: Voice+One.",
        "/v1/realtime?model=",
        "input_audio_buffer.append",
        "response.output_audio.delta",
        "response.cancel",
        "response.done",
    ] {
        assert!(guide.contains(expected));
    }
    for private in [
        "voice+test/1",
        "upstream-test",
        addr.as_str(),
        "/audio/generations",
    ] {
        assert!(!guide.contains(private));
    }
}

#[tokio::test]
async fn realtime_voice_guidance_respects_client_ownership_switch_and_codex() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let addr = listen(
        Router::new().fallback(move |axum::Json(body): axum::Json<Value>| {
            tx.send(body).unwrap();
            async {
                axum::Json(
                    json!({"id":"resp_voice","object":"response","status":"completed","output":[]}),
                )
            }
        }),
    )
    .await;
    let raw=config(&addr)+&deployment(&addr,"a201beef",2,"chat").replace("Voice+One","Chat").replace("mode: chat","mode: chat, upstream_url_surface: openai/responses, upstream_protocol_mode: fixed, supports_responses_function_tools: true");
    for (switch, own, codex) in [
        (true, false, true),
        (false, false, false),
        (true, true, false),
    ] {
        let server = Server::start_with_env(
            &raw,
            &[(
                "YOUNG_ROUTER_REALTIME_VOICE_GUIDANCE_ENABLED".into(),
                if switch { "1" } else { "0" }.into(),
            )],
        );
        let mut body = json!({"model":"Chat","input":"voice"});
        if own {
            body["tools"] = json!([{"type":"function","name":"realtime_voice","description":"client-owned","parameters":{"type":"object","properties":{}}}]);
        }
        let mut req = server
            .http
            .post(format!("{}/v1/responses", server.base))
            .bearer_auth("client")
            .json(&body);
        if codex {
            req = req.header("originator", "Codex Desktop");
        }
        assert!(req.send().await.unwrap().status().is_success());
        let seen = timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            seen["input"].to_string().contains("/v1/realtime?model="),
            codex
        );
        assert_eq!(
            seen["tools"].to_string().matches("realtime_voice").count(),
            usize::from(own)
        );
        if own {
            assert_eq!(seen["tools"][0]["description"], "client-owned");
        }
    }
}

#[tokio::test]
async fn realtime_wss_starts_tls_without_sending_plaintext_credentials() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = Server::start(
        &config(&listener.local_addr().unwrap().to_string()).replace("http://", "https://"),
    );
    let tls = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut record = [0; 6];
        stream.read_exact(&mut record).await.unwrap();
        assert_eq!(&record[..2], &[22, 3]);
        assert_eq!(record[5], 1);
    };
    let (result, hello) = tokio::join!(
        connect(&server, PATH, Some("Bearer client")),
        timeout(Duration::from_secs(4), tls)
    );
    hello.unwrap();
    assert_eq!(result.err(), Some(StatusCode::BAD_GATEWAY));
}

#[tokio::test]
async fn realtime_session_limit_and_binary_rejection_release_permit() {
    let addr = waiting_server().await;
    let raw = config(&addr).replace(
        "master_key: client",
        "master_key: client, realtime_session_limit_seconds: 1",
    );
    let server = Server::start(&raw);
    let mut client = reopen(&server).await;
    assert!(
        matches!(next(&mut client).await,Frame::Close(Some(close)) if close.reason=="session_limit")
    );
    let mut client = reopen(&server).await;
    client.send(Frame::Binary(vec![0, 1].into())).await.unwrap();
    assert!(
        matches!(next(&mut client).await,Frame::Close(Some(close)) if u16::from(close.code)==1003)
    );
    drop(reopen(&server).await);
}

#[tokio::test]
async fn realtime_slow_reader_does_not_block_cancel_or_hold_permit() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let addr = listen(Router::new().fallback(move |ws: WebSocketUpgrade| {
        let tx = tx.clone();
        async move {
            ws.on_upgrade(move |mut ws| async move {
                if ws
                    .send(Message::Text(r#"{"type":"session.created"}"#.into()))
                    .await
                    .is_err()
                {
                    return;
                }
                let (mut sink, mut stream) = ws.split();
                let flood = async {
                    let data = Message::Text("a".repeat(256 * 1024).into());
                    for _ in 0..128 {
                        if sink.send(data.clone()).await.is_err() {
                            break;
                        }
                    }
                };
                let read = async {
                    if let Some(Ok(Message::Text(text))) = stream.next().await
                        && text.contains("response.cancel")
                    {
                        let _ = tx.send(());
                    }
                };
                tokio::join!(flood, read);
            })
        }
    }))
    .await;
    let raw = config(&addr).replace(
        "master_key: client",
        "master_key: client, realtime_idle_timeout_seconds: 2",
    );
    let server = Server::start(&raw);
    let mut client = reopen(&server).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    client
        .send(Frame::Text(r#"{"type":"response.cancel"}"#.into()))
        .await
        .unwrap();
    timeout(Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(3100)).await;
    drop(reopen(&server).await);
    drop(client);
}
