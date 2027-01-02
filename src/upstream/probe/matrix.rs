use super::*;

fn video_retry(body: &Value) -> Option<Value> {
    for error in [body, &body["error"]] {
        let code = error["code"].as_str().unwrap_or_default();
        let kind = error["type"].as_str().unwrap_or_default();
        let param = error["param"].as_str().unwrap_or_default();
        let message = error["message"].as_str().unwrap_or_default().to_lowercase();
        if code == "video_reference_required"
            || kind == "video_reference_required"
            || matches!(param, "reference_image_urls" | "reference_videos")
        {
            return Some(
                if param == "reference_videos"
                    || message.contains("参考视频")
                    || message.contains("reference video")
                {
                    json!({"aspect_ratio":"16:9","reference_videos":["https://example.com/probe.mp4"]})
                } else {
                    json!({"aspect_ratio":"16:9","reference_image_urls":["https://example.com/probe.png"]})
                },
            );
        }
        if code == "video_tariff_unavailable"
            || kind == "video_tariff_unavailable"
            || message.contains("duration is required")
        {
            return Some(json!({"duration":5}));
        }
    }
    None
}

pub(super) async fn media(app: &App, route: &Route) -> Value {
    let (surface, operation) = if route.audio {
        ("openai/audio", "audio/generations")
    } else if route.video() {
        ("openai/videos", "videos")
    } else {
        ("openai/images", "images/generations")
    };
    if let Some(tasks) = crate::gateway::tasks::tasks_url(&route.base) {
        let url = format!("{tasks}/ping-connectivity-check");
        let mut status = "invalid_config";
        if !route.key.is_empty() {
            match app
                .client
                .get(&url)
                .header("X-Card-Key", &route.key)
                .header("Accept", "application/json")
                .timeout(Duration::from_secs_f64(
                    app.settings
                        .seconds("YOUNG_ROUTER_MODEL_PROBE_TIMEOUT_SECONDS"),
                ))
                .send()
                .await
            {
                Err(error) if error.is_timeout() => status = "timeout",
                Err(error) if error.is_connect() => status = "refused",
                Err(_) => status = "network_error",
                Ok(response) => {
                    let code = response.status().as_u16();
                    let successful = response.status().is_success();
                    let bytes = response.bytes().await.unwrap_or_default();
                    let missing = code == 404
                        && serde_json::from_slice::<Value>(&bytes).is_ok_and(|body| {
                            body["success"] == false
                                && matches!(
                                    body["error"].as_str(),
                                    Some("任务不存在" | "Task not found")
                                )
                        });
                    status = if successful || missing {
                        "ok"
                    } else {
                        match code {
                            401 | 403 => "auth_error",
                            404 | 405 => "unsupported",
                            429 => "rate_limited",
                            _ => "http_error",
                        }
                    };
                }
            }
        }
        let ok = status == "ok";
        let original = json!({
            "method": "GET",
            "url": url,
            "headers": {"X-Card-Key":"[configured API key]"},
            "body": {}
        });
        return json!({
            "ok": ok,
            "available": ok,
            "unreachable": matches!(status, "timeout" | "refused" | "network_error"),
            "kind": "reachability",
            "model_id": route.id,
            "provider_id": route.info["provider"],
            "protocols": if ok { vec![surface] } else { vec![] },
            "surfaces": [{
                "surface": surface,
                "available": ok,
                "status": status,
                "original_request": original
            }],
            "detail": status
        });
    }
    let url = endpoint_for(&route.base, operation);
    let mut body =
        json!({"model":route.probe_model(),"prompt":"A grey square on a white background."});
    if !route.video() && !route.audio {
        body["n"] = 1.into();
        body["size"] = "1024x1024".into();
    }
    let mut status = "invalid_config";
    if !route.key.is_empty() {
        for attempt in 0..=2 {
            let response = app
                .client
                .post(&url)
                .bearer_auth(&route.key)
                .json(&body)
                .timeout(Duration::from_secs_f64(
                    app.settings
                        .seconds("YOUNG_ROUTER_MODEL_PROBE_TIMEOUT_SECONDS"),
                ))
                .send()
                .await;
            let mut response = match response {
                Err(e) => {
                    status = if e.is_timeout() {
                        "timeout"
                    } else if e.is_connect() {
                        "refused"
                    } else {
                        "network_error"
                    };
                    break;
                }
                Ok(response) => response,
            };
            let code = response.status().as_u16();
            let limit = if route.video() { 16 * 1024 } else { 2 * 1024 };
            let mut bytes = Vec::new();
            while bytes.len() < limit {
                match response.chunk().await {
                    Ok(Some(chunk)) => {
                        let count = (limit - bytes.len()).min(chunk.len());
                        bytes.extend_from_slice(&chunk[..count]);
                    }
                    Ok(None) => break,
                    Err(_) => {
                        status = "network_error";
                        break;
                    }
                }
            }
            if status == "network_error" {
                break;
            }
            let parsed = serde_json::from_slice::<Value>(&bytes).ok();
            if route.video()
                && matches!(code, 400 | 422)
                && attempt < 2
                && let Some(fields) = parsed.as_ref().and_then(video_retry)
            {
                let mut added = false;
                for (key, value) in fields.as_object().unwrap() {
                    if body.get(key).is_none() {
                        body[key] = value.clone();
                        added = true;
                    }
                }
                if added {
                    continue;
                }
            }
            status = match code {
                200..=299 => {
                    let head = String::from_utf8_lossy(&bytes);
                    let has_error = head
                        .chars()
                        .take(512)
                        .collect::<String>()
                        .contains("\"error\"");
                    let valid = if route.video() {
                        parsed.as_ref().map_or_else(
                            || head.contains("\"id\"") || head.contains("\"task_id\""),
                            |v| {
                                (v.get("id").is_some_and(|x| !x.is_null() && x != "")
                                    || v.get("task_id").is_some_and(|x| !x.is_null() && x != ""))
                                    && (v["object"] == "video"
                                        || v.get("status").is_some()
                                        || v.get("task_id").is_some())
                            },
                        )
                    } else {
                        head.contains("\"data\"")
                            || head.contains("\"b64_json\"")
                            || head.contains("\"url\"")
                    };
                    if !has_error && valid {
                        "ok"
                    } else {
                        "invalid_response"
                    }
                }
                401 | 403 => "auth_error",
                404 | 405 => "unsupported",
                429 => "rate_limited",
                _ => "http_error",
            };
            break;
        }
    }
    let ok = status == "ok";
    let original = json!({"method":"POST","url":url,"headers":{"Accept":"application/json","Content-Type":"application/json"},"body":body});
    json!({"ok":ok,"available":ok,"unreachable":matches!(status, "timeout" | "refused" | "network_error"),"kind":"reachability","model_id":route.id,"provider_id":route.info["provider"],"protocols":if ok {vec![surface]} else {vec![]},"surfaces":[{"surface":surface,"available":ok,"status":status,"original_request":original}],"detail":status})
}

fn surface(wire: Wire) -> &'static str {
    match wire {
        Wire::Chat => "openai/chat",
        Wire::Responses => "openai/responses",
        Wire::Messages => "anthropic",
        Wire::Images => "openai/images",
    }
}

async fn ask(app: &App, route: &Route, wire: Wire) -> Value {
    let surface = surface(wire);
    let mut body = match wire {
        Wire::Chat => {
            json!({"model":route.probe_model(),"messages":[{"role":"user","content":"Reply with OK."}],"max_tokens":8,"stream":false})
        }
        Wire::Responses => {
            json!({"model":route.probe_model(),"input":"Reply with OK.","max_output_tokens":8,"stream":false})
        }
        Wire::Messages => {
            json!({"model":route.probe_model(),"messages":[{"role":"user","content":"Reply with OK."}],"max_tokens":8})
        }
        Wire::Images => unreachable!(),
    };
    let workbuddy = route
        .managed_provider
        .as_deref()
        .filter(|provider| crate::workbuddy::PROVIDERS.contains(provider));
    if workbuddy.is_some() && wire == Wire::Chat {
        crate::gateway::workbuddy::prepare_chat_body(&mut body);
    }
    let mut headers = json!({"Accept":"application/json","Content-Type":"application/json"});
    if wire == Wire::Messages {
        headers["anthropic-version"] = "2023-06-01".into()
    }
    let original = json!({
        "method":"POST",
        "url":super::endpoint_for_route(&route.base, route.managed_provider.as_deref(), wire),
        "headers":headers,
        "body":body.clone()
    });
    let status = if route.key.is_empty() {
        "invalid_config"
    } else {
        match super::request(app, route, wire, &body)
            .await
            .timeout(Duration::from_secs_f64(
                app.settings
                    .seconds("YOUNG_ROUTER_MODEL_PROBE_TIMEOUT_SECONDS"),
            ))
            .send()
            .await
        {
            Err(e) if e.is_timeout() => "timeout",
            Err(e) if e.is_connect() => "refused",
            Err(_) => "network_error",
            Ok(mut response) => {
                let status = response.status().as_u16();
                let mut bytes = Vec::new();
                let mut failed = false;
                loop {
                    match response.chunk().await {
                        Ok(Some(chunk)) if bytes.len() + chunk.len() <= 256 * 1024 => {
                            bytes.extend_from_slice(&chunk)
                        }
                        Ok(None) => break,
                        _ => {
                            failed = true;
                            break;
                        }
                    }
                }
                let body = serde_json::from_slice::<Value>(&bytes).ok();
                match status {
                    200..=299 if !failed => {
                        let valid = body.as_ref().is_some_and(|v| {
                            v.is_object()
                                && !v["error"].is_object()
                                && match wire {
                                    Wire::Chat => v["choices"].is_array(),
                                    Wire::Responses => ["id", "output", "output_text"]
                                        .into_iter()
                                        .any(|key| v.get(key).is_some()),
                                    Wire::Messages => v["content"].is_array(),
                                    Wire::Images => false,
                                }
                        });
                        if valid
                            || (workbuddy.is_some()
                                && wire == Wire::Chat
                                && valid_workbuddy_chat_stream(&bytes))
                        {
                            "ok"
                        } else {
                            "invalid_response"
                        }
                    }
                    401 | 403
                        if body
                            .as_ref()
                            .is_some_and(|v| v["error"]["type"] == "permission_error") =>
                    {
                        "egress_blocked"
                    }
                    401 | 403 => "auth_error",
                    404 | 405 => "unsupported",
                    429 => "rate_limited",
                    _ => "http_error",
                }
            }
        }
    };
    json!({"surface":surface,"available":status=="ok","status":status,"original_request":original})
}

fn valid_workbuddy_chat_stream(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut data_lines = Vec::new();
    let mut saw_chat_chunk = false;
    let mut saw_terminal_chunk = false;
    let mut saw_done = false;

    let mut finish_event = |data: &str| {
        if data == "[DONE]" {
            if !saw_chat_chunk || !saw_terminal_chunk {
                return false;
            }
            saw_done = true;
            return true;
        }
        if saw_done {
            return false;
        }
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            return false;
        };
        if event.get("error").is_some_and(|error| !error.is_null()) {
            return false;
        }
        let Some(choices) = event["choices"]
            .as_array()
            .filter(|choices| !choices.is_empty())
        else {
            return false;
        };
        saw_chat_chunk = true;
        saw_terminal_chunk |= choices.iter().any(|choice| {
            choice
                .get("finish_reason")
                .is_some_and(|reason| !reason.is_null() && reason != "")
        });
        true
    };

    for line in text.lines() {
        if line.is_empty() {
            if !data_lines.is_empty() {
                let data = data_lines.join("\n");
                if !finish_event(&data) {
                    return false;
                }
                data_lines.clear();
            }
        } else if let Some(data) = line.strip_prefix("data:") {
            data_lines.push(data.strip_prefix(' ').unwrap_or(data).to_owned());
        }
    }

    saw_done && data_lines.is_empty()
}

pub(super) async fn run(app: &App, route: &Route, measured: Option<&Value>) -> Value {
    if route.image() || route.video() || route.audio {
        return media(app, route).await;
    }
    let order = [route.wire, Wire::Responses, Wire::Chat, Wire::Messages];
    let mut wires = Vec::new();
    for wire in order {
        if wire != Wire::Images && !wires.contains(&wire) {
            wires.push(wire);
        }
    }
    let surfaces = join_all(wires.iter().map(|wire| async move {
        if let Some(result) = measured.filter(|v| v["surface"] == surface(*wire)) {
            measured_surface(result)
        } else {
            ask(app, route, *wire).await
        }
    }))
    .await;
    summarize(route, surfaces)
}

fn measured_surface(result: &Value) -> Value {
    let status = &result["status"];
    json!({"surface":result["surface"],"available":status=="ok","status":status,"original_request":result["original_request"]})
}

pub(super) fn speed_only(route: &Route, speed: &Value) -> Value {
    let mut reply = summarize(route, vec![measured_surface(speed)]);
    reply["detail"] = "".into();
    reply
}

fn summarize(route: &Route, surfaces: Vec<Value>) -> Value {
    let available = surfaces
        .iter()
        .filter(|s| s["available"] == true)
        .filter_map(|s| s["surface"].as_str())
        .collect::<Vec<_>>();
    let unavailable = surfaces
        .iter()
        .filter(|s| s["available"] != true)
        .filter_map(|s| s["surface"].as_str())
        .collect::<Vec<_>>();
    let transport = |s: &Value| {
        matches!(
            s["status"].as_str(),
            Some("timeout" | "refused" | "network_error")
        )
    };
    let unreachable = surfaces
        .iter()
        .filter(|s| transport(s))
        .filter_map(|s| s["surface"].as_str())
        .collect::<Vec<_>>();
    let status_map = surfaces
        .iter()
        .map(|s| {
            (
                s["surface"].as_str().unwrap_or("").to_owned(),
                s["status"].clone(),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let blocked = surfaces.first().is_some_and(transport);
    let recommended = if blocked {
        None
    } else {
        available.first().copied()
    };
    let ok = recommended.is_some();
    let unreachable_all = !surfaces.is_empty() && unreachable.len() == surfaces.len();
    let status = if unreachable_all && surfaces.iter().all(|v| v["status"] == "timeout") {
        "timeout"
    } else if unreachable_all && surfaces.iter().all(|v| v["status"] == "refused") {
        "refused"
    } else if !unreachable.is_empty() {
        "mixed"
    } else {
        ""
    };
    let rate = surfaces
        .iter()
        .filter(|v| v["status"] == "rate_limited")
        .filter_map(|v| v["surface"].as_str())
        .collect::<Vec<_>>();
    let detail = if ok {
        "Model probe completed".to_owned()
    } else if blocked {
        "The configured surface could not be reached; no protocol change is recommended".into()
    } else if !rate.is_empty() {
        format!(
            "The upstream rate-limited the probe (HTTP 429 on {}); no protocol change is recommended",
            rate.join("; ")
        )
    } else {
        "No usable model API surface was found".into()
    };
    json!({"ok":ok,"available":ok,"unreachable":unreachable_all,"provider_id":route.info["provider"],"model_id":route.id,"protocols":available,"recommended_surface":recommended,"summary":{"available_surfaces":available,"unavailable_surfaces":unavailable,"unreachable_surfaces":unreachable,"transport":status,"statuses":status_map},"detail":detail,"surfaces":surfaces})
}

#[cfg(test)]
mod tests {
    use super::valid_workbuddy_chat_stream;

    const VALID: &str = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );

    #[test]
    fn workbuddy_chat_stream_needs_a_valid_completed_chat_response() {
        assert!(valid_workbuddy_chat_stream(VALID.as_bytes()));
        assert!(!valid_workbuddy_chat_stream(b"data: [DONE]\n\n"));
        assert!(!valid_workbuddy_chat_stream(
            b"data: {\"choices\":[{\"delta\":{}}]}\n\n"
        ));
        assert!(!valid_workbuddy_chat_stream(
            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n"
        ));
        assert!(!valid_workbuddy_chat_stream(
            b"data: not-json\n\ndata: [DONE]\n\n"
        ));
        assert!(!valid_workbuddy_chat_stream(
            b"data: [DONE]\n\ndata: {}\n\n"
        ));
    }
}
