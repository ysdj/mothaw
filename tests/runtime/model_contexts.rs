use super::*;

fn context_map(snapshot: &Value) -> &Value {
    &snapshot["result"]["snapshot"]["domains"]["providers_models"]["model_contexts"]
}

#[tokio::test]
async fn codex_discovery_uses_the_public_context_for_each_alias() {
    let dir = tempfile::tempdir().unwrap();
    let cache = json!({
        "records": {
            "openai/gpt-6.3-astra": {
                "context_window": 272_000,
                "max_context_window": 272_000,
                "priority": 40
            }
        }
    });
    fs::write(dir.path().join("model-contexts.json"), cache.to_string()).unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        r#"
general_settings: {master_key: client}
model_list:
  - model_name: gpt-6.3-astra
    litellm_params: {model: openai/gpt-6.3-astra, api_base: https://relay.example/v1}
  - model_name: gpt-6.3-astra(pro)
    litellm_params: {model: openai/gpt-6.3-astra, api_base: https://relay.example/v1}
    model_info: {max_input_tokens: 372000}
  - model_name: claude-sonnet-4-5
    litellm_params: {model: anthropic/claude-sonnet-4-5, api_base: https://relay.example/v1}
"#,
    )
    .unwrap();
    let server = Server::launch(dir);
    let windows = [
        ("gpt-6.3-astra", 500_000),
        ("gpt-6.3-astra(pro)", 372_000),
        ("claude-sonnet-4-5", 200_000),
    ];
    // Anthropic lists publish max_input_tokens. For a relay, the cost map's
    // upstream cap can exceed the public window advertised to the picker.
    let anthropic: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("anthropic-version", "2023-06-01")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let code: Value = server
        .http
        .get(format!("{}/v1/models", server.base))
        .header("anthropic-version", "2023-06-01")
        .header("user-agent", "claude-cli/2.1.0 (external, cli)")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let selector: Value = server
        .http
        .get(format!("{}/api/model_selector/cc", server.base))
        .bearer_auth("client")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    for (name, expected) in windows {
        let row = anthropic["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == name)
            .unwrap();
        assert_eq!(row["max_input_tokens"], expected, "Anthropic {name}");
        let code_row = code["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["source_model"] == name)
            .unwrap();
        assert_eq!(code_row["max_input_tokens"], expected, "Claude Code {name}");
        let option = selector["model_selector_config"][0]["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == name)
            .unwrap();
        assert_eq!(
            option["runtime"]["max_input_tokens"], expected,
            "selector {name}"
        );
    }
    for path in [
        "/v1/models?client_version=0.180.0",
        "/models?client_version=0.153.0",
        "/codex/models",
    ] {
        let listing: Value = server
            .http
            .get(format!("{}{path}", server.base))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        for (name, expected) in windows {
            let row = listing["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["slug"] == name)
                .unwrap();
            assert_eq!(row["context_window"], expected, "{path} {name}");
            assert_eq!(row["max_context_window"], expected, "{path} {name}");
            assert_eq!(row["effective_context_window_percent"], 95, "{path} {name}");
        }
    }
}

#[tokio::test]
async fn provider_workspace_publishes_registry_contexts_and_recommendations() {
    let raw = r#"
general_settings: {master_key: client}
providers:
  relay:
    enabled: true
    api_base: https://relay.example/v1
    api_keys: [{name: primary, value: relay-secret}]
model_list:
  - model_name: gpt-5.6-sol
    litellm_params: {model: openai/gpt-5.6-sol, api_base: https://relay.example/v1}
    model_info: {id: a1b2c3d4, provider: relay, api_key_name: primary}
  - model_name: kimi-k3
    litellm_params: {model: openai/kimi-k3, api_base: https://relay.example/v1}
    model_info: {id: a1b2c3d5, provider: relay, api_key_name: primary}
  - model_name: claude-opus-5
    litellm_params: {model: anthropic/claude-opus-5, api_base: https://relay.example/v1}
    model_info: {id: a1b2c3d6, provider: relay, api_key_name: primary}
  - model_name: claude-sonnet-4-5
    litellm_params: {model: anthropic/claude-sonnet-4-5, api_base: https://relay.example/v1}
    model_info: {id: a1b2c3db, provider: relay, api_key_name: primary}
  - model_name: image-route
    litellm_params: {model: openai/gpt-image-2.5-flare, api_base: https://relay.example/v1}
    model_info: {id: a1b2c3dc, provider: relay, api_key_name: primary}
  - model_name: minimax-m3.1-flash
    litellm_params: {model: openai/minimax-m3.1-flash, api_base: https://relay.example/v1}
    model_info: {id: a1b2c3d7, provider: relay, api_key_name: primary}
  - model_name: MiniMax-M3.1-Flash
    litellm_params: {model: openai/MiniMax-M3.1-Flash, api_base: https://relay.example/v1}
    model_info: {id: a1b2c3d8, provider: relay, api_key_name: primary}
  - model_name: gpt-6.2-astra(fast)
    litellm_params: {model: openai/gpt-6.2-astra, api_base: https://relay.example/v1}
    model_info: {id: a1b2c3d9, provider: relay, api_key_name: primary}
  - model_name: fresh-model
    litellm_params: {model: openai/fresh-model, api_base: https://relay.example/v1}
    model_info: {id: a1b2c3da, provider: relay, api_key_name: primary}
"#;
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), raw).unwrap();
    fs::write(
        dir.path().join("model-contexts.json"),
        json!({
            "records": {
                "openai/gpt-6.2-astra": {
                    "context_window": 272_000,
                    "max_context_window": 272_000,
                    "priority": 40
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let contexts = context_map(&snapshot);
    assert_eq!(
        contexts["gpt-5.6-sol"],
        json!({
            "context_window": 500_000,
            "max_context_window": 500_000,
            "recommended_context_window": 500_000
        })
    );
    assert_eq!(
        contexts["kimi-k3"],
        json!({
            "context_window": 262_144,
            "max_context_window": 1_048_576,
            "recommended_context_window": 262_144
        })
    );
    assert_eq!(contexts["claude-opus-5"]["context_window"], 1_000_000);
    assert_eq!(
        contexts["claude-opus-5"]["recommended_context_window"],
        1_000_000
    );
    assert_eq!(contexts["claude-sonnet-4-5"]["context_window"], 200_000);
    assert_eq!(
        contexts["claude-sonnet-4-5"]["recommended_context_window"],
        200_000
    );
    assert_eq!(contexts["image-route"]["context_window"], 0);
    assert_eq!(contexts["image-route"]["recommended_context_window"], 0);
    assert_eq!(contexts["minimax-m3.1-flash"]["context_window"], 500_000);
    assert_eq!(contexts["MiniMax-M3.1-Flash"]["context_window"], 500_000);
    assert_eq!(
        contexts["gpt-6.2-astra(fast)"],
        json!({
            "context_window": 500_000,
            "max_context_window": 500_000,
            "recommended_context_window": 272_000
        })
    );
    assert_eq!(contexts["fresh-model"]["context_window"], 500_000);
    for entry in contexts.as_object().unwrap().values() {
        let keys: std::collections::BTreeSet<_> =
            entry.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            [
                "context_window",
                "max_context_window",
                "recommended_context_window"
            ]
            .into_iter()
            .map(str::to_owned)
            .collect()
        );
        assert!(entry.get("max_input_tokens").is_none());
    }

    let custom = server
        .ipc(
            &cookie,
            "dispatch",
            json!({
                "revision":0,
                "action":{
                    "domain":"providers_models",
                    "type":"public.model_patch",
                    "payload":{
                        "public_model":"gpt-5.6-sol",
                        "changes":{"max_input_tokens":372_000}
                    }
                }
            }),
        )
        .await;
    assert_eq!(custom["ok"], true, "{custom}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        context_map(&snapshot)["gpt-5.6-sol"]["context_window"],
        500_000
    );
    let applied = server
        .ipc(
            &cookie,
            "apply",
            json!({"revision":1,"domain":"providers_models"}),
        )
        .await;
    assert_eq!(applied["ok"], true, "{applied}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        context_map(&snapshot)["gpt-5.6-sol"],
        json!({
            "context_window": 372_000,
            "max_context_window": 372_000,
            "recommended_context_window": 500_000
        })
    );

    fs::write(
        server.dir.path().join("model-contexts.json"),
        json!({
            "records": {
                "opencode/fresh-model": {
                    "context_window": 1_048_576,
                    "max_context_window": 1_048_576,
                    "priority": 40
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        context_map(&snapshot)["fresh-model"],
        json!({
            "context_window": 1_048_576,
            "max_context_window": 1_048_576,
            "recommended_context_window": 1_048_576
        })
    );

    fs::write(
        server.dir.path().join("model-contexts.json"),
        json!({
            "records": {"unrelated/placeholder": {
                "context_window": 1,
                "max_context_window": 1,
                "priority": 1
            }},
            "stated_windows": {"fresh-model": 960_000}
        })
        .to_string(),
    )
    .unwrap();
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        context_map(&snapshot)["fresh-model"],
        json!({
            "context_window": 960_000,
            "max_context_window": 960_000,
            "recommended_context_window": 960_000
        })
    );
}

fn set_cache_mtime(path: &std::path::Path, modified: std::time::SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
}

#[tokio::test]
async fn reasoning_registry_mtime_cache_rereads_only_when_the_cache_mtime_moves() {
    let raw = r#"
general_settings: {master_key: client}
model_list:
  - model_name: cache-route
    litellm_params: {model: openai/cache-model, api_base: http://127.0.0.1:9}
    model_info: {id: a1b2c3d4, upstream_url_surface: openai/chat, upstream_protocol_mode: fixed}
"#;
    let server = Server::start(raw);
    let cache = server.dir.path().join("model-contexts.json");
    let payload = |window: u64, levels: &[&str], default: &str| {
        json!({"records": {"openai/cache-model": {
            "context_window": window,
            "max_context_window": window,
            "effective_context_window_percent": 95,
            "source": "https://pi.dev/api/models",
            "priority": 40,
            "reasoning": true,
            "supported_reasoning_levels": levels,
            "default_reasoning_level": default
        }}})
        .to_string()
    };
    let first = payload(100_000, &["low", "high"], "low");
    fs::write(&cache, &first).unwrap();
    let first_mtime = fs::metadata(&cache).unwrap().modified().unwrap();
    let models = server.catalog().await;
    let row = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "cache-route")
        .unwrap_or_else(|| panic!("missing row: {models}"));
    assert_eq!(row["supported_efforts"], json!(["low", "high"]));
    assert_eq!(row["context_window"], 100_000);

    // A same-size in-place rewrite that puts the mtime back leaves the
    // original ``_reasoning_registry`` key and its ``_cache_file_state``
    // tuple untouched, so the registry in hand keeps answering.
    let second = payload(100_000, &["low", "none"], "low");
    assert_eq!(first.len(), second.len());
    fs::write(&cache, &second).unwrap();
    set_cache_mtime(&cache, first_mtime);
    let models = server.catalog().await;
    let row = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "cache-route")
        .unwrap();
    assert_eq!(row["supported_efforts"], json!(["low", "high"]));

    // Moving the mtime replaces the memoized registry and reads the rewrite.
    let next_mtime = first_mtime + std::time::Duration::from_secs(60);
    set_cache_mtime(&cache, next_mtime);
    let models = server.catalog().await;
    let row = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "cache-route")
        .unwrap();
    assert_eq!(row["supported_efforts"], json!(["off", "low"]));

    // A same-size atomic replacement with the same mtime arrives as a new
    // inode, which the registry's own state tuple stages as a fresh read.
    let third = payload(200_000, &["low", "none"], "low");
    assert_eq!(second.len(), third.len());
    let temporary = server.dir.path().join("replacement.json");
    fs::write(&temporary, &third).unwrap();
    set_cache_mtime(&temporary, next_mtime);
    fs::rename(&temporary, &cache).unwrap();
    let models = server.catalog().await;
    let row = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "cache-route")
        .unwrap();
    assert_eq!(row["context_window"], 200_000);

    // Disappearance is not evidence the route's reading became unknown: the
    // shared registry was built from a keyed mtime, so a missing file is a
    // new key and a fresh registry answers from the bundled records.
    fs::remove_file(&cache).unwrap();
    let models = server.catalog().await;
    let row = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "cache-route")
        .unwrap();
    assert_ne!(row["supported_efforts"], json!(["off", "low"]));
}
