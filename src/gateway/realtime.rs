//! Native Realtime sessions are pinned at handshake; never replay a live stream.
use crate::{
    Shared,
    config::{Config, Route},
};
use axum::{
    Json,
    extract::{
        FromRequestParts, Query, Request, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use std::error::Error as _;
use std::time::{Duration, Instant};
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{
        Error, Message as Frame,
        client::IntoClientRequest,
        protocol::{CloseFrame as RemoteClose, WebSocketConfig},
    },
};

type Upstream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Parameters {
    model: String,
}

struct Limits {
    handshake: Duration,
    first: Duration,
    idle: Duration,
    session: Duration,
    bytes: usize,
}

impl Limits {
    fn new(cfg: &Config) -> Self {
        let settings = &cfg.doc["general_settings"];
        let seconds = |key: &str, default| {
            Duration::from_secs(
                settings[key]
                    .as_u64()
                    .filter(|v| (1..=86400).contains(v))
                    .unwrap_or(default),
            )
        };
        Self {
            handshake: seconds("realtime_handshake_timeout_seconds", 10),
            first: seconds("realtime_first_event_timeout_seconds", 15),
            idle: seconds("realtime_idle_timeout_seconds", 120),
            session: seconds("realtime_session_limit_seconds", 3600),
            bytes: settings["realtime_max_message_bytes"]
                .as_u64()
                .filter(|v| *v > 0)
                .unwrap_or(24 * 1024 * 1024)
                .min(crate::launcher_settings::websocket_max_frame_bytes() as u64)
                as usize,
        }
    }
}

fn rejection(status: StatusCode, message: &'static str) -> Response {
    (
        status,
        Json(json!({"error":{"message":message,"code":status.as_u16()}})),
    )
        .into_response()
}

pub(super) fn eligible(cfg: &Config, route: &Route) -> bool {
    let provider = crate::config::text(&route.info["provider"]);
    let kind = crate::config::text(
        &cfg.doc["providers"][provider]["x-young-router-provider-auth"]["kind"],
    );
    matches!(kind, "" | "api_key")
        && !route.key.trim().is_empty()
        && !route.key.starts_with(crate::provider_auth::MARKER)
        && !route
            .managed_provider
            .as_deref()
            .is_some_and(|p| crate::workbuddy::PROVIDERS.contains(&p))
        && route
            .info
            .get("x-young-router-unresolved-environment")
            .is_none()
}

async fn dial(app: &Shared, route: &Route, bytes: usize) -> Option<Upstream> {
    let url = crate::wire::realtime_url(&route.base, &route.upstream)?;
    let mut request = url.as_str().into_client_request().ok()?;
    let (key, _) = super::upstream_key(app, route).await?;
    let mut auth = header::HeaderValue::from_str(&format!("Bearer {key}")).ok()?;
    auth.set_sensitive(true);
    request.headers_mut().insert(header::AUTHORIZATION, auth);
    let config = WebSocketConfig::default()
        .max_message_size(Some(bytes))
        .max_frame_size(Some(bytes));
    connect_async_with_config(request, Some(config), true)
        .await
        .ok()
        .map(|(socket, _)| socket)
}

pub(crate) async fn upgrade(State(app): State<Shared>, request: Request) -> Response {
    let cfg = app.current();
    let (mut parts, _) = request.into_parts();
    if !super::authorized(&cfg, &super::auth_value(&parts.headers)) {
        return rejection(StatusCode::UNAUTHORIZED, "Invalid credentials");
    }
    if parts.headers.contains_key(header::ORIGIN)
        || parts.headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL)
    {
        return rejection(
            StatusCode::FORBIDDEN,
            "Browser sessions and subprotocols are not supported",
        );
    }
    let Ok(Query(query)) = Query::<Parameters>::try_from_uri(&parts.uri) else {
        return rejection(StatusCode::BAD_REQUEST, "Expected a single model parameter");
    };
    let Ok(upgrade) = WebSocketUpgrade::from_request_parts(&mut parts, &app).await else {
        return rejection(StatusCode::BAD_REQUEST, "WebSocket upgrade required");
    };
    let Some(name) = cfg.resolve(&query.model) else {
        return rejection(StatusCode::NOT_FOUND, "Unknown model");
    };
    let mut routes: Vec<_> = cfg
        .routes
        .iter()
        .filter(|r| r.name == name && r.realtime())
        .collect();
    if routes.is_empty() {
        return rejection(StatusCode::BAD_REQUEST, "Model does not support realtime");
    }
    let limits = Limits::new(&cfg);
    let gate = crate::relay::balance::Gate::load(&app);
    super::recovery::sync_all(&app.settings, &cfg.routes);
    routes.retain(|r| {
        eligible(&cfg, r)
            && !gate.blocks(&cfg, r)
            && !super::recovery::route_is_cooling(r, Instant::now())
    });
    super::rotate_peers(&cfg, name, &mut routes);
    let mut attempts = 0;
    let mut saturated = false;
    let started = Instant::now();
    for route in routes {
        if attempts > 0 {
            super::recovery::sync_all(&app.settings, &cfg.routes);
            if super::recovery::route_is_cooling(route, Instant::now()) {
                continue;
            }
        }
        let Some(permit) = route.slots.try_acquire_owned() else {
            saturated = true;
            continue;
        };
        attempts += 1;
        let attempt = Instant::now();
        let result = timeout(limits.handshake, dial(&app, route, limits.bytes)).await;
        let Ok(Some(upstream)) = result else {
            app.activity.record(
                "route-trace",
                json!({
                    "event": "realtime_handshake_failed",
                    "deployment_id": route.id,
                    "attempts": attempts,
                    "handshake_ms": attempt.elapsed().as_millis(),
                    "reason": if result.is_err() { "timeout" } else { "handshake_failed" },
                }),
            );
            continue;
        };
        let id = route.id.clone();
        let handshake = started.elapsed().as_millis();
        return upgrade
            .max_message_size(limits.bytes)
            .max_frame_size(limits.bytes)
            .on_upgrade(move |client| async move {
                let start = Instant::now();
                let mut stats = Stats::default();
                let reason = relay(client, upstream, &limits, start, &mut stats).await;
                drop(permit);
                app.activity.record(
                    "route-trace",
                    json!({
                        "event": "realtime_session_end",
                        "deployment_id": id,
                        "attempts": attempts,
                        "handshake_ms": handshake,
                        "first_event_ms": stats.first_event,
                        "first_audio_ms": stats.first_audio,
                        "duration_ms": start.elapsed().as_millis(),
                        "reason": reason,
                        "error_events": stats.errors,
                        "usage": {"input_tokens": stats.input, "output_tokens": stats.output},
                    }),
                );
            });
    }
    if attempts > 0 {
        rejection(StatusCode::BAD_GATEWAY, "Realtime handshake failed")
    } else if saturated {
        rejection(
            StatusCode::TOO_MANY_REQUESTS,
            "Route concurrency limit reached",
        )
    } else {
        rejection(
            StatusCode::SERVICE_UNAVAILABLE,
            "No available realtime deployment",
        )
    }
}

#[derive(Default)]
struct Stats {
    first_event: Option<u128>,
    first_audio: Option<u128>,
    input: u64,
    output: u64,
    errors: u64,
}

// Ignore event bodies and audio without materializing a JSON tree. Never log wire data.
#[derive(Deserialize)]
struct Event<'a> {
    r#type: &'a str,
    response: Option<Turn>,
}
#[derive(Deserialize)]
struct Turn {
    usage: Option<Usage>,
}
#[derive(Deserialize)]
struct Usage {
    input_tokens: u64,
    output_tokens: u64,
}

impl Stats {
    fn observe(&mut self, text: &str, started: Instant) {
        let ms = started.elapsed().as_millis();
        self.first_event.get_or_insert(ms);
        let Ok(event) = serde_json::from_str::<Event>(text) else {
            return;
        };
        match event.r#type {
            "response.audio.delta" | "response.output_audio.delta" => {
                self.first_audio.get_or_insert(ms);
            }
            "response.done" => {
                if let Some(usage) = event.response.and_then(|r| r.usage) {
                    self.input = self.input.saturating_add(usage.input_tokens);
                    self.output = self.output.saturating_add(usage.output_tokens);
                }
            }
            "error" => self.errors += 1,
            _ => {}
        }
    }
}

enum End {
    Client(Option<CloseFrame>),
    Server(Option<RemoteClose>),
    Stop(u16, &'static str),
}

async fn idle(mut changes: watch::Receiver<()>, limit: Duration) {
    while let Ok(Ok(())) = timeout(limit, changes.changed()).await {}
}

async fn relay(
    client: WebSocket,
    upstream: Upstream,
    limits: &Limits,
    start: Instant,
    stats: &mut Stats,
) -> &'static str {
    let (mut to_client, mut client) = client.split();
    let (mut to_server, mut server) = upstream.split();
    let (activity, changes) = watch::channel(());
    // One in-flight message per direction. Cancelling either pump drops both
    // reads and any blocked write before attempting a bounded close handshake.
    let end = {
        let upload = async {
            loop {
                let text = match client.next().await {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Close(frame))) => return End::Client(frame),
                    Some(Ok(Message::Binary(_))) => return End::Stop(1003, "text_required"),
                    // Tungstenite queues the pong and flushes it on the next poll.
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Err(err))
                        if matches!(
                            err.source().and_then(|e| e.downcast_ref::<Error>()),
                            Some(Error::Capacity(_))
                        ) =>
                    {
                        return End::Stop(1009, "client_message_too_large");
                    }
                    _ => return End::Stop(1011, "client_disconnected"),
                };
                activity.send_replace(());
                let bytes = axum::body::Bytes::from(text);
                let frame = Frame::Text(bytes.try_into().expect("WebSocket text is UTF-8"));
                match timeout(limits.idle, to_server.send(frame)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return End::Stop(1011, "upstream_disconnected"),
                    Err(_) => return End::Stop(1011, "upstream_write_timeout"),
                }
            }
        };
        let download = async {
            let deadline = tokio::time::Instant::from_std(start + limits.first);
            loop {
                let message = if stats.first_event.is_none() {
                    match tokio::time::timeout_at(deadline, server.next()).await {
                        Ok(item) => item,
                        Err(_) => return End::Stop(1011, "first_event_timeout"),
                    }
                } else {
                    server.next().await
                };
                let text = match message {
                    Some(Ok(Frame::Text(text))) => text,
                    Some(Ok(Frame::Close(frame))) => return End::Server(frame),
                    Some(Ok(Frame::Binary(_))) => return End::Stop(1003, "text_required"),
                    Some(Ok(Frame::Ping(_) | Frame::Pong(_) | Frame::Frame(_))) => continue,
                    Some(Err(Error::Capacity(_))) => {
                        return End::Stop(1009, "upstream_message_too_large");
                    }
                    _ => return End::Stop(1011, "upstream_disconnected"),
                };
                activity.send_replace(());
                stats.observe(&text, start);
                let bytes = axum::body::Bytes::from(text);
                let frame = Message::Text(bytes.try_into().expect("WebSocket text is UTF-8"));
                match timeout(limits.idle, to_client.send(frame)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return End::Stop(1011, "client_disconnected"),
                    Err(_) => return End::Stop(1011, "client_write_timeout"),
                }
            }
        };
        tokio::select! {
            end = upload => end,
            end = download => end,
            _ = idle(changes,limits.idle) => End::Stop(1001,"idle_timeout"),
            _ = sleep(limits.session) => End::Stop(1001,"session_limit"),
        }
    };
    let (reason, down, up) = match end {
        End::Client(frame) => (
            "client_close",
            None,
            Some(frame.map(|f| RemoteClose {
                code: f.code.into(),
                reason: f.reason.to_string().into(),
            })),
        ),
        End::Server(frame) => (
            "upstream_close",
            Some(frame.map(|f| CloseFrame {
                code: f.code.into(),
                reason: f.reason.to_string().into(),
            })),
            None,
        ),
        End::Stop(code, reason) => (
            reason,
            Some(Some(CloseFrame {
                code,
                reason: reason.into(),
            })),
            Some(Some(RemoteClose {
                code: code.into(),
                reason: reason.into(),
            })),
        ),
    };
    // The peer that initiated Close already has an automatic reply queued.
    let _ = timeout(Duration::from_secs(1), async {
        tokio::join!(
            async {
                match down {
                    Some(frame) => to_client.send(Message::Close(frame)).await,
                    None => to_client.flush().await,
                }
            },
            async {
                match up {
                    Some(frame) => to_server.send(Frame::Close(frame)).await,
                    None => to_server.flush().await,
                }
            },
        )
    })
    .await;
    reason
}
