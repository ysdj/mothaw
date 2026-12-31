use super::*;

fn revision(reply: &Value) -> u64 {
    reply["result"]["revision"].as_u64().unwrap()
}

async fn dispatch(
    server: &Server,
    cookie: &str,
    revision: u64,
    kind: &str,
    payload: Value,
) -> Value {
    server
        .ipc(
            cookie,
            "dispatch",
            json!({
                "revision":revision,
                "action":{"domain":"relay_accounts","type":kind,"payload":payload}
            }),
        )
        .await
}

async fn apply(server: &Server, cookie: &str, revision: u64) -> Value {
    server
        .ipc(
            cookie,
            "apply",
            json!({"revision":revision,"domain":"relay_accounts"}),
        )
        .await
}

async fn native_session(server: &Server) -> String {
    let desc: Value =
        serde_json::from_slice(&fs::read(server.dir.path().join("endpoint.json")).unwrap())
            .unwrap();
    server
        .http
        .post(format!("{}/ipc/hello", server.base))
        .bearer_auth(desc["bootstrap_token"].as_str().unwrap())
        .send()
        .await
        .unwrap()
        .headers()["x-litellm-core-session"]
        .to_str()
        .unwrap()
        .to_owned()
}

async fn two_stations_and_accounts(server: &Server, cookie: &str) -> (u64, Value, Value) {
    let reply = dispatch(
        server,
        cookie,
        0,
        "station.add",
        json!({"name":"One","origin":"https://one.example.test","type":"newapi"}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let reply = dispatch(
        server,
        cookie,
        revision(&reply),
        "station.add",
        json!({"name":"Two","origin":"https://two.example.test","type":"newapi"}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let current = revision(&reply);
    let snapshot = server.ipc(cookie, "snapshot", json!({})).await;
    let stations = snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["stations"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(stations.len(), 2, "{snapshot}");
    let first_station = stations[0]["id"].clone();
    let second_station = stations[1]["id"].clone();
    let reply = dispatch(
        server,
        cookie,
        current,
        "account.add",
        json!({
            "station_id":first_station,"type":"newapi","label":"First","username":"first"
        }),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let reply = dispatch(
        server,
        cookie,
        revision(&reply),
        "account.add",
        json!({
            "station_id":second_station,"type":"newapi","label":"Second","username":"second"
        }),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    (revision(&reply), first_station, second_station)
}

#[tokio::test]
async fn account_update_move_persists_station_identity_and_tombstone() {
    let s = Server::start(include_str!("../../config.example.yaml"));
    let cookie = s.login_cookie().await;
    let file = relay_fixture(s.dir.path());
    let (accounts_revision, first_station, second_station) =
        two_stations_and_accounts(&s, &cookie).await;
    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    let first_account =
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]["id"].clone();

    let reply = dispatch(
        &s,
        &cookie,
        accounts_revision,
        "account.update",
        json!({"id":first_account,"station_id":second_station}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let moved_revision = revision(&reply);
    assert!(!file.exists(), "dispatch must remain a draft");
    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["station_count"], 1, "{snapshot}");
    assert_eq!(relay["account_count"], 2, "{snapshot}");
    assert_eq!(relay["stations"][0]["id"], second_station);
    assert_eq!(relay["accounts"][0]["station_id"], second_station);
    assert_eq!(relay["accounts"][0]["origin"], "https://two.example.test");

    let applied = apply(&s, &cookie, moved_revision).await;
    assert_eq!(applied["ok"], true, "{applied}");
    let stored: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(stored["version"], 3);
    assert_eq!(stored["stations"].as_array().unwrap().len(), 1);
    assert_eq!(stored["stations"][0]["id"], second_station);
    assert!(
        stored["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|account| account["station_id"] == second_station
                && account.get("origin").is_none())
    );
    assert_eq!(stored["removed_stations"][0]["id"], first_station);

    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["station_count"], 1);
    assert_eq!(relay["accounts"][0]["origin"], "https://two.example.test");
}

#[tokio::test]
async fn station_update_merge_persists_target_identity_and_absorbed_tombstone() {
    let s = Server::start(include_str!("../../config.example.yaml"));
    let cookie = s.login_cookie().await;
    let file = relay_fixture(s.dir.path());
    let (accounts_revision, source_station, target_station) =
        two_stations_and_accounts(&s, &cookie).await;

    let reply = dispatch(
        &s,
        &cookie,
        accounts_revision,
        "station.update",
        json!({"id":source_station,"name":"Merged","origin":"https://two.example.test"}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let merged_revision = revision(&reply);
    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["station_count"], 1, "{snapshot}");
    assert_eq!(relay["account_count"], 2, "{snapshot}");
    assert_eq!(relay["stations"][0]["id"], target_station);
    assert_eq!(relay["stations"][0]["name"], "Merged");
    assert!(
        relay["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|account| account["station_id"] == target_station
                && account["origin"] == "https://two.example.test")
    );

    let applied = apply(&s, &cookie, merged_revision).await;
    assert_eq!(applied["ok"], true, "{applied}");
    let stored: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(stored["stations"].as_array().unwrap().len(), 1);
    assert_eq!(stored["stations"][0]["id"], target_station);
    assert_eq!(stored["removed_stations"][0]["id"], source_station);
    assert!(
        stored["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|account| account["station_id"] == target_station
                && account.get("origin").is_none())
    );
}

#[tokio::test]
async fn account_add_creates_and_deduplicates_station_through_ipc() {
    let s = Server::start(include_str!("../../config.example.yaml"));
    let cookie = s.login_cookie().await;
    let file = relay_fixture(s.dir.path());

    let reply = dispatch(
        &s,
        &cookie,
        0,
        "account.add",
        json!({
            "type":"newapi","label":"account-one",
            "origin":"https://RELAY.example.test:443/v1/","station_name":"Relay A"
        }),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let first_revision = revision(&reply);
    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["station_count"], 1, "{snapshot}");
    assert_eq!(relay["account_count"], 1, "{snapshot}");
    assert_eq!(relay["stations"][0]["name"], "Relay A");
    assert_eq!(relay["stations"][0]["type"], "newapi");
    assert_eq!(
        relay["stations"][0]["origin"],
        "https://RELAY.example.test:443"
    );
    let station = relay["stations"][0]["id"].clone();
    assert_eq!(relay["accounts"][0]["station_id"], station);
    assert_eq!(
        relay["accounts"][0]["origin"],
        "https://RELAY.example.test:443"
    );
    assert_eq!(relay["accounts"][0]["label"], "account-one");

    let reply = dispatch(
        &s,
        &cookie,
        first_revision,
        "account.add",
        json!({
            "type":"newapi","label":"account-two",
            "origin":"https://relay.example.test"
        }),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    let created_revision = revision(&reply);
    assert!(!file.exists(), "dispatch must remain a draft");
    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["station_count"], 1, "{snapshot}");
    assert_eq!(relay["account_count"], 2, "{snapshot}");
    assert_eq!(relay["stations"][0]["id"], station);
    assert_eq!(relay["stations"][0]["name"], "Relay A");
    assert_eq!(relay["stations"][0]["account_count"], 2);
    assert!(
        relay["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|account| account["station_id"] == station
                && account["origin"] == "https://RELAY.example.test:443")
    );

    let applied = apply(&s, &cookie, created_revision).await;
    assert_eq!(applied["ok"], true, "{applied}");
    let stored: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(stored["version"], 3);
    assert_eq!(stored["stations"].as_array().unwrap().len(), 1);
    assert_eq!(stored["stations"][0]["id"], station);
    assert_eq!(stored["stations"][0]["name"], "Relay A");
    assert_eq!(
        stored["stations"][0]["origin"],
        "https://RELAY.example.test:443"
    );
    assert_eq!(stored["accounts"].as_array().unwrap().len(), 2);
    assert!(
        stored["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|account| account["station_id"] == station && account.get("origin").is_none())
    );

    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["station_count"], 1);
    assert_eq!(relay["account_count"], 2);
    assert_eq!(
        relay["accounts"][1]["origin"],
        "https://RELAY.example.test:443"
    );
}

#[tokio::test]
async fn legacy_relay_storage_migrates_on_core_startup() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let file = relay_fixture(dir.path());
    fs::write(
        &file,
        serde_json::to_vec(&json!({
            "version":1,
            "accounts":[
                {
                    "id":"account-a","type":"newapi","label":"Relay",
                    "origin":"https://relay.example.test/v1"
                },
                {
                    "id":"account-b","type":"newapi","label":"Relay",
                    "origin":"https://RELAY.example.test:443"
                }
            ],
            "pending_credential_cleanups":[{
                "account_id":" deleted-account ",
                "label":" Deleted Relay ",
                "kind":"credentials",
                "ignored":"field"
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["station_count"], 1, "{snapshot}");
    assert_eq!(relay["account_count"], 2, "{snapshot}");
    assert_eq!(relay["stations"][0]["name"], "Relay");
    assert_eq!(relay["stations"][0]["origin"], "https://relay.example.test");
    assert!(relay["accounts"].as_array().unwrap().iter().all(|account| {
        account["station_id"] == relay["stations"][0]["id"]
            && account["origin"] == "https://relay.example.test"
            && account["login_status"] == "unknown"
    }));
    assert_eq!(
        relay["pending_cleanups"],
        json!([{
            "account_id":"deleted-account",
            "label":"Deleted Relay",
            "kind":"credentials"
        }])
    );

    let stored: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(stored["version"], 3);
    assert_eq!(stored["stations"].as_array().unwrap().len(), 1);
    assert!(
        stored["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|account| {
                account["station_id"] == stored["stations"][0]["id"]
                    && account.get("origin").is_none()
            })
    );
    assert_eq!(
        stored["pending_credential_cleanups"],
        json!([{
            "account_id":"deleted-account",
            "label":"Deleted Relay",
            "kind":"credentials"
        }])
    );
}

#[tokio::test]
async fn staged_key_mutations_merge_and_staged_create_materializes_through_ipc() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let file = relay_fixture(dir.path());
    fs::write(
        &file,
        serde_json::to_vec(&json!({
            "version":3,
            "stations":[{
                "id":"station-a","name":"Alpha",
                "origin":"https://alpha.example.test","type":"newapi"
            }],
            "accounts":[{
                "id":"account-a","station_id":"station-a","type":"newapi","label":"Alpha",
                "login_status":"signed_in","session":{"cookie":"session=alpha"},
                "auto_grouping":false,
                "groups":[
                    {"id":"g1","name":"Group One"},
                    {"id":"g2","name":"Group Two"}
                ],
                "resources":[{
                    "id":"key-a","name":"Key A","api_name":"Key A",
                    "api_base":"https://alpha.example.test/v1","key_hint":"sk-demo",
                    "enabled":true,"models":["model-a"],
                    "models_observed_at":"2026-12-20T01:02:03Z","models_group_id":"g1",
                    "group_id":"g1","group_name":"Group One"
                }]
            }],
            "pending_credential_cleanups":[],
            "removed_stations":[],
            "removed_accounts":[]
        }))
        .unwrap(),
    )
    .unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let mut current = 0;
    for (kind, payload) in [
        (
            "api_key.update",
            json!({"account_id":"account-a","resource_id":"key-a","name":"First"}),
        ),
        (
            "api_key.update",
            json!({"account_id":"account-a","resource_id":"key-a","name":"Second"}),
        ),
        (
            "api_key.set_group",
            json!({"account_id":"account-a","resource_id":"key-a","group_id":"g1"}),
        ),
        (
            "api_key.set_group",
            json!({"account_id":"account-a","resource_id":"key-a","group_id":"g2"}),
        ),
        (
            "api_key.set_enabled",
            json!({"account_id":"account-a","resource_id":"key-a","enabled":false}),
        ),
        (
            "api_key.set_enabled",
            json!({"account_id":"account-a","resource_id":"key-a","enabled":true}),
        ),
    ] {
        let reply = dispatch(&server, &cookie, current, kind, payload).await;
        assert_eq!(reply["ok"], true, "{reply}");
        current = revision(&reply);
    }

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["pending_operation_count"], 3, "{snapshot}");
    let mut kinds: Vec<&str> = relay["pending_operations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|operation| operation["kind"].as_str().unwrap())
        .collect();
    kinds.sort_unstable();
    assert_eq!(
        kinds,
        ["api_key_set_enabled", "api_key_set_group", "api_key_update"]
    );
    let resource = &relay["accounts"][0]["resources"][0];
    assert_eq!(resource["name"], "Second", "{snapshot}");
    assert_eq!(resource["api_name"], "Second", "{snapshot}");
    assert_eq!(resource["group_id"], "g2", "{snapshot}");
    assert_eq!(resource["group_name"], "Group Two", "{snapshot}");
    assert_eq!(resource["enabled"], true, "{snapshot}");
    assert_eq!(resource["models"], json!([]), "{snapshot}");
    assert_eq!(resource["models_observed_at"], "", "{snapshot}");
    assert_eq!(resource["models_group_id"], "", "{snapshot}");

    let created = dispatch(
        &server,
        &cookie,
        current,
        "api_key.create",
        json!({"account_id":"account-a","group_id":"g1","enabled":false}),
    )
    .await;
    assert_eq!(created["ok"], true, "{created}");
    current = revision(&created);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let account = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0];
    assert_eq!(
        account["resources"].as_array().unwrap().len(),
        2,
        "{snapshot}"
    );
    let pending = account["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|resource| {
            resource["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("pending-"))
        })
        .unwrap()
        .clone();
    assert_eq!(pending["name"], "API 2", "{snapshot}");
    assert_eq!(pending["api_name"], "API 2", "{snapshot}");
    assert_eq!(
        pending["api_base"], "https://alpha.example.test/v1",
        "{snapshot}"
    );
    assert_eq!(pending["enabled"], false, "{snapshot}");
    assert_eq!(pending["group_id"], "g1", "{snapshot}");
    assert_eq!(pending["group_name"], "Group One", "{snapshot}");
    assert_eq!(
        pending["pending_operation_kinds"],
        json!(["api_key_create"])
    );
    let pending_id = pending["id"].as_str().unwrap().to_owned();

    for (kind, payload) in [
        (
            "api_key.update",
            json!({"account_id":"account-a","resource_id":pending_id,"name":"Final name"}),
        ),
        (
            "api_key.set_group",
            json!({"account_id":"account-a","resource_id":pending_id,"group_id":"g2"}),
        ),
        (
            "api_key.set_enabled",
            json!({"account_id":"account-a","resource_id":pending_id,"enabled":true}),
        ),
    ] {
        let reply = dispatch(&server, &cookie, current, kind, payload).await;
        assert_eq!(reply["ok"], true, "{reply}");
        current = revision(&reply);
    }
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["pending_operation_count"], 4, "{snapshot}");
    assert_eq!(
        relay["accounts"][0]["resources"].as_array().unwrap().len(),
        2,
        "{snapshot}"
    );
    let pending = relay["accounts"][0]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|resource| resource["id"] == pending_id)
        .unwrap();
    assert_eq!(pending["name"], "Final name", "{snapshot}");
    assert_eq!(pending["api_name"], "Final name", "{snapshot}");
    assert_eq!(pending["group_id"], "g2", "{snapshot}");
    assert_eq!(pending["group_name"], "Group Two", "{snapshot}");
    assert_eq!(pending["enabled"], true, "{snapshot}");
    assert_eq!(pending["pending_operation_count"], 1, "{snapshot}");
    assert_eq!(
        pending["pending_operation_kinds"],
        json!(["api_key_create"])
    );

    let canceled = dispatch(
        &server,
        &cookie,
        current,
        "api_key.delete",
        json!({"account_id":"account-a","resource_id":pending_id}),
    )
    .await;
    assert_eq!(canceled["ok"], true, "{canceled}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["pending_operation_count"], 3, "{snapshot}");
    assert_eq!(
        relay["accounts"][0]["resources"].as_array().unwrap().len(),
        1,
        "{snapshot}"
    );
    assert!(
        relay["pending_operations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|operation| operation["kind"] != "api_key_create"),
        "{snapshot}"
    );
}

#[tokio::test]
async fn auto_grouping_toggle_restores_a_preexisting_manual_stage_through_ipc() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let file = relay_fixture(dir.path());
    let initial = serde_json::to_vec(&json!({
        "version":3,
        "stations":[{
            "id":"station-a","name":"Alpha",
            "origin":"https://alpha.example.test","type":"newapi"
        }],
        "accounts":[
            {
                "id":"account-a","station_id":"station-a","type":"newapi","label":"A",
                "login_status":"signed_in","session":{"cookie":"session=a"},
                "auto_grouping":false,
                "groups":[
                    {"id":"g1","name":"Group One"},
                    {"id":"g2","name":"Group Two"}
                ],
                "resources":[
                    {
                        "id":"key-a","name":"Old A","enabled":true,"group_id":"g1",
                        "models":["kept-a"],"models_observed_at":"2026-12-20T01:02:03Z",
                        "models_group_id":"g1"
                    },
                    {
                        "id":"key-b","name":"Orphan","enabled":false,"group_id":"gone"
                    }
                ]
            },
            {
                "id":"account-b","station_id":"station-a","type":"newapi","label":"B",
                "login_status":"signed_in","session":{"cookie":"session=b"},
                "auto_grouping":false,
                "groups":[{"id":"g1","name":"Group One"}],
                "resources":[{
                    "id":"key-c","name":"Old B","enabled":true,"group_id":"g1"
                }]
            }
        ],
        "pending_credential_cleanups":[],
        "removed_stations":[],
        "removed_accounts":[]
    }))
    .unwrap();
    fs::write(&file, &initial).unwrap();
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let mut current = 0;

    let reply = dispatch(
        &server,
        &cookie,
        current,
        "api_key.update",
        json!({"account_id":"account-a","resource_id":"key-a","name":"Manual A"}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    current = revision(&reply);
    let reply = dispatch(
        &server,
        &cookie,
        current,
        "api_key.set_auto_grouping",
        json!({"account_id":"account-a","enabled":true}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    current = revision(&reply);
    let reply = dispatch(
        &server,
        &cookie,
        current,
        "api_key.update",
        json!({"account_id":"account-b","resource_id":"key-c","name":"After auto B"}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    current = revision(&reply);
    let reply = dispatch(
        &server,
        &cookie,
        current,
        "api_key.set_auto_grouping",
        json!({"account_id":"account-a","enabled":false}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");

    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["pending_operation_count"], 2, "{snapshot}");
    let pending = relay["pending_operations"].as_array().unwrap();
    assert_eq!(pending.len(), 2, "{snapshot}");
    assert_eq!(pending[0]["account_id"], "account-b", "{snapshot}");
    assert_eq!(pending[0]["kind"], "api_key_update", "{snapshot}");
    assert_eq!(pending[1]["account_id"], "account-a", "{snapshot}");
    assert_eq!(pending[1]["kind"], "api_key_update", "{snapshot}");
    assert_eq!(pending[1]["resource_id"], "key-a", "{snapshot}");

    let account_a = &relay["accounts"][0];
    assert_eq!(account_a["auto_grouping"], false, "{snapshot}");
    assert_eq!(account_a["pending_operation_count"], 1, "{snapshot}");
    assert_eq!(
        account_a["resources"].as_array().unwrap().len(),
        2,
        "{snapshot}"
    );
    assert_eq!(account_a["resources"][0]["id"], "key-a");
    assert_eq!(account_a["resources"][0]["name"], "Manual A");
    assert_eq!(account_a["resources"][1]["id"], "key-b");
    assert_eq!(account_a["resources"][1]["name"], "Orphan");
    assert_eq!(relay["accounts"][1]["resources"][0]["name"], "After auto B");
    assert_eq!(fs::read(&file).unwrap(), initial);
}

#[tokio::test]
async fn relay_removal_preview_and_detach_metadata_flow_through_core_ipc() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("router.yaml"),
        include_str!("../../config.example.yaml"),
    )
    .unwrap();
    let file = relay_fixture(dir.path());
    let original = json!({
        "version":3,
        "stations":[{"id":"station-a","name":"Alpha","origin":"https://alpha.example.test","type":"newapi"}],
        "accounts":[{
            "id":"account-a","station_id":"station-a","type":"newapi","label":"Alpha",
            "login_status":"signed_in","session":{"cookie":"session=alpha"},
            "auto_grouping":false,
            "resources":[{"id":"key-a","name":"Key A","enabled":true,"group_id":"","models":[]}],
            "groups":[]
        }],
        "pending_credential_cleanups":[],"removed_stations":[],"removed_accounts":[]
    });
    let persisted = serde_json::to_string_pretty(&original).unwrap();
    fs::write(&file, &persisted).unwrap();
    let s = Server::launch(dir);
    let cookie = s.login_cookie().await;
    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    let mut current = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();

    let preview = dispatch(
        &s,
        &cookie,
        current,
        "relay_account_remove_preview",
        json!({"id":"account-a"}),
    )
    .await;
    assert_eq!(preview["ok"], true, "{preview}");
    let expected_preview = json!({
        "kind":"account_remove_preview",
        "account_count":1,
        "resource_count":1,
        "linked_model_count":0,
        "dependency_policies":["delete_models","detach","rebind"],
        "resources":[{
            "station_id":"station-a",
            "account_id":"account-a",
            "resource_id":"key-a",
            "linked_model_count":0
        }],
        "account_id":"account-a",
        "station_id":"station-a"
    });
    current = revision(&preview);
    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["last_action"],
        expected_preview
    );
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["relay_accounts"]["dirty"], false,
        "{snapshot}"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), persisted);

    let staged = dispatch(
        &s,
        &cookie,
        current,
        "api_key.delete",
        json!({"account_id":"account-a","resource_id":"key-a","dependency_policy":"detach"}),
    )
    .await;
    assert_eq!(staged["ok"], true, "{staged}");
    current = revision(&staged);
    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["pending_operation_count"],
        1
    );

    let detached = dispatch(
        &s,
        &cookie,
        current,
        "relay.api-key.detach",
        json!({"id":"account-a","key_id":"key-a"}),
    )
    .await;
    assert_eq!(detached["ok"], true, "{detached}");
    let expected_detach = json!({
        "kind":"api_key_detach",
        "account_id":"account-a",
        "station_id":"station-a",
        "resource_id":"key-a",
        "dependency_policy":"detach",
        "resources":[{
            "station_id":"station-a",
            "account_id":"account-a",
            "resource_id":"key-a"
        }]
    });
    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["pending_operation_count"], 0, "{snapshot}");
    assert_eq!(relay["last_action"], expected_detach);
    assert_eq!(fs::read_to_string(&file).unwrap(), persisted);
}

#[tokio::test]
async fn relay_account_removal_applies_default_dependency_policy_through_core() {
    let config = r#"
general_settings: {master_key: client}
providers:
  Relay:
    enabled: true
    api_base: https://old.example.test/v1
    api_keys: []
    x-young-router-provider-source: {kind: relay, station_id: station-a}
    x-young-router-relay-keys:
      version: 1
      slots:
        - id: slot-a
          api_key_name: Alpha
          source: {kind: relay, station_id: station-a, account_id: account-a, resource_id: newapi-21}
model_list:
  - model_name: linked
    litellm_params: {model: openai/linked}
    model_info: {id: a1b2c3d4, provider: Relay, x-young-router-provider-key-id: slot-a, api_key_name: Alpha}
  - model_name: unbound
    litellm_params: {model: openai/unbound}
    model_info: {id: a1b2c3d5, provider: Relay}
"#;
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("router.yaml"), config).unwrap();
    let file = relay_fixture(dir.path());
    fs::write(
        &file,
        serde_json::to_vec(&json!({
            "version":3,
            "stations":[{"id":"station-a","name":"Old","origin":"https://old.example.test","type":"newapi"}],
            "accounts":[{
                "id":"account-a","station_id":"station-a","type":"newapi","label":"Alpha",
                "login_status":"signed_in","session":{"cookie":"synthetic=session"},
                "groups":[{"id":"g","name":"Group"}],
                "resources":[{"id":"newapi-21","name":"Alpha","enabled":true}]
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let s = Server::launch(dir);
    let cookie = s.login_cookie().await;

    let removed = dispatch(&s, &cookie, 0, "account.delete", json!({"id":"account-a"})).await;
    assert_eq!(removed["ok"], true, "{removed}");
    assert_eq!(removed["result"]["revision"], 1, "{removed}");

    let snapshot = s.ipc(&cookie, "snapshot", json!({})).await;
    let providers = &snapshot["result"]["snapshot"]["domains"]["providers_models"]["providers"];
    assert_eq!(providers.as_array().unwrap().len(), 1, "{snapshot}");
    assert_eq!(providers[0]["model_count"], 1, "{snapshot}");
    assert_eq!(providers[0]["models"][0]["model_name"], "unbound");
    assert_eq!(providers[0]["key_states"], json!([]));
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["account_count"], 0, "{snapshot}");
    assert_eq!(relay["station_count"], 0, "{snapshot}");
    assert_eq!(relay["pending_operation_count"], 0);
    assert_eq!(relay["pending_cleanups"].as_array().unwrap().len(), 1);
    assert_eq!(relay["pending_cleanups"][0]["account_id"], "account-a");
}

#[tokio::test]
async fn relay_login_identity_matches_preserved_station_origin_canonically() {
    let s = Server::start(include_str!("../../config.example.yaml"));
    let file = relay_fixture(s.dir.path());
    fs::write(
        &file,
        json!({
            "version":3,
            "stations":[{
                "id":"site-one","name":"Relay A",
                "origin":"https://RELAY.example.test:443","type":"newapi"
            }],
            "accounts":[{
                "id":"account-one","station_id":"site-one","type":"newapi",
                "label":"One","username":"one@example.test","login_status":"signed_out",
                "remember_session":true,"remember_password":false,"password":"",
                "session":{},"resources":[],"groups":[]
            }],
            "pending_credential_cleanups":[],"removed_stations":[],"removed_accounts":[]
        })
        .to_string(),
    )
    .unwrap();
    let native = native_session(&s).await;

    let existing = s
        .http
        .post(format!("{}/ipc/host/relay/login", s.base))
        .bearer_auth(&native)
        .json(&json!({
            "account_id":"account-one","type":"newapi","label":"One",
            "origin":"https://relay.example.test","username":"one@example.test",
            "cookie":"session=one","pending_account":false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(existing.status(), reqwest::StatusCode::OK);
    let existing: Value = existing.json().await.unwrap();
    assert_eq!(existing["login_status"], "signed_in", "{existing}");
    let stored: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(stored["stations"].as_array().unwrap().len(), 1);
    assert_eq!(
        stored["stations"][0]["origin"],
        "https://RELAY.example.test:443"
    );
    assert_eq!(stored["accounts"][0]["session"]["cookie"], "session=one");

    let pending = s
        .http
        .post(format!("{}/ipc/host/relay/login", s.base))
        .bearer_auth(&native)
        .json(&json!({
            "account_id":"account-two","type":"newapi","label":"Two",
            "origin":"https://relay.example.test","username":"two@example.test",
            "cookie":"session=two","pending_account":true,"station_name":"Relay A"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pending.status(), reqwest::StatusCode::OK);
    let pending: Value = pending.json().await.unwrap();
    assert_eq!(pending["login_status"], "signed_in", "{pending}");
    let stored: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(stored["stations"].as_array().unwrap().len(), 1);
    assert_eq!(
        stored["stations"][0]["origin"],
        "https://RELAY.example.test:443"
    );
    assert_eq!(stored["accounts"].as_array().unwrap().len(), 2);
    assert_eq!(stored["accounts"][1]["station_id"], "site-one");
    assert_eq!(stored["accounts"][1]["session"]["cookie"], "session=two");
}

#[tokio::test]
async fn removing_a_draft_only_account_cancels_dirty_and_persists_cleanup() {
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let file = relay_fixture(server.dir.path());

    let added = dispatch(
        &server,
        &cookie,
        0,
        "account.add",
        json!({
            "type":"newapi",
            "label":"Draft only",
            "origin":"https://draft.example.test"
        }),
    )
    .await;
    assert_eq!(added["ok"], true, "{added}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["relay_accounts"]["dirty"], true,
        "{snapshot}"
    );
    let account_id =
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
    let station_id =
        snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["stations"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();

    let removed = dispatch(
        &server,
        &cookie,
        1,
        "account.delete",
        json!({"id":account_id}),
    )
    .await;
    assert_eq!(removed["ok"], true, "{removed}");
    assert_eq!(removed["result"]["revision"], 2, "{removed}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["drafts"]["relay_accounts"]["dirty"], false,
        "{snapshot}"
    );
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["accounts"], json!([]), "{snapshot}");
    assert_eq!(relay["stations"], json!([]), "{snapshot}");
    assert_eq!(relay["pending_cleanups"][0]["account_id"], account_id);
    assert_eq!(relay["pending_cleanups"][0]["label"], "Draft only");

    let stored: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(stored["accounts"], json!([]));
    assert_eq!(stored["stations"], json!([]));
    assert_eq!(stored["removed_accounts"][0]["id"], account_id);
    assert_eq!(stored["removed_stations"][0]["id"], station_id);
    assert_eq!(
        stored["pending_credential_cleanups"][0]["account_id"],
        account_id
    );
}

#[tokio::test]
async fn automatic_grouping_shows_pending_row_until_refresh_then_reapplies_edits() {
    use axum::{
        Json, Router,
        http::{StatusCode, Uri},
        response::IntoResponse,
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().fallback(|uri: Uri| async move {
        match uri.path() {
            "/api/v1/keys" => Json(json!({"data":{"items":[
                {"id":1,"name":"Old","status":"inactive","group_id":7},
                {"id":2,"name":"Duplicate","status":"active","group_id":7},
                {"id":3,"name":"Retired","status":"active","group_id":9}
            ]}}))
            .into_response(),
            "/api/v1/groups/available" => Json(json!({"data":[
                {"id":7,"name":"Main"},
                {"id":8,"name":"Create Me"}
            ]}))
            .into_response(),
            _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let file = relay_fixture(server.dir.path());
    fs::write(
        &file,
        json!({
            "version":3,
            "stations":[{"id":"s","type":"sub2api","origin":origin}],
            "accounts":[{
                "id":"a","station_id":"s","type":"sub2api","label":"Fixture",
                "login_status":"signed_in","session":{"cookie":"fixture=session"},
                "groups":[{"id":"7","name":"Main"},{"id":"8","name":"Create Me"}],
                "resources":[
                    {"id":"sub2api-1","group_id":"7","name":"Old","enabled":false},
                    {"id":"sub2api-2","group_id":"7","name":"Duplicate","enabled":true},
                    {"id":"sub2api-3","group_id":"9","name":"Retired","enabled":true}
                ]
            }]
        })
        .to_string(),
    )
    .unwrap();

    let refreshed = server
        .http
        .post(format!("{}/ipc/host/relay/resources", server.base))
        .header("cookie", &cookie)
        .json(&json!({"account_id":"a","revision":0}))
        .send()
        .await
        .unwrap();
    assert_eq!(refreshed.status(), StatusCode::OK);
    assert_eq!(refreshed.json::<Value>().await.unwrap()["revision"], 1);

    let aligned = dispatch(
        &server,
        &cookie,
        1,
        "api_key.set_auto_grouping",
        json!({"account_id":"a","enabled":true}),
    )
    .await;
    assert_eq!(aligned["ok"], true, "{aligned}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["pending_operation_count"], 5, "{snapshot}");
    let rows = relay["accounts"][0]["resources"].as_array().unwrap();
    assert_eq!(rows.len(), 4, "{snapshot}");
    assert_eq!(rows[0]["id"], "sub2api-1");
    assert_eq!(rows[0]["name"], "Main");
    assert_eq!(rows[0]["enabled"], true);
    assert_eq!(rows[1]["id"], "sub2api-2");
    assert_eq!(rows[1]["pending_delete"], true);
    assert_eq!(rows[2]["id"], "sub2api-3");
    assert_eq!(rows[2]["pending_delete"], true);
    assert_eq!(rows[3]["name"], "Create Me");
    assert_eq!(rows[3]["group_id"], "8");
    assert!(rows[3]["id"].as_str().unwrap().starts_with("pending-"));

    let refreshed = server
        .http
        .post(format!("{}/ipc/host/relay/resources", server.base))
        .header("cookie", &cookie)
        .json(&json!({"account_id":"a","revision":2}))
        .send()
        .await
        .unwrap();
    assert_eq!(refreshed.status(), StatusCode::OK);
    assert_eq!(refreshed.json::<Value>().await.unwrap()["revision"], 3);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["pending_operation_count"], 5, "{snapshot}");
    let rows = relay["accounts"][0]["resources"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{snapshot}");
    assert_eq!(rows[0]["id"], "sub2api-1");
    assert_eq!(rows[0]["name"], "Main");
    assert_eq!(rows[0]["enabled"], true);
    assert_eq!(rows[1]["name"], "Create Me");
    assert_eq!(rows[1]["group_id"], "8");
    assert!(rows[1]["id"].as_str().unwrap().starts_with("pending-"));

    let aligned_again = dispatch(
        &server,
        &cookie,
        3,
        "api_key.auto_group_align",
        json!({"account_id":"a"}),
    )
    .await;
    assert_eq!(aligned_again["ok"], true, "{aligned_again}");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["pending_operation_count"], 5, "{snapshot}");
    assert_eq!(
        relay["accounts"][0]["resources"].as_array().unwrap().len(),
        2,
        "{snapshot}"
    );
    let next_revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();

    let refreshed_again = server
        .http
        .post(format!("{}/ipc/host/relay/resources", server.base))
        .header("cookie", &cookie)
        .json(&json!({"account_id":"a","revision":next_revision}))
        .send()
        .await
        .unwrap();
    let refreshed_again_status = refreshed_again.status();
    let refreshed_again_body = refreshed_again.text().await.unwrap();
    assert_eq!(
        refreshed_again_status,
        StatusCode::OK,
        "{refreshed_again_body}"
    );
    let refreshed_again: Value = serde_json::from_str(&refreshed_again_body).unwrap();
    assert_eq!(refreshed_again["revision"], next_revision + 1);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let relay = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"];
    assert_eq!(relay["pending_operation_count"], 5, "{snapshot}");
    assert_eq!(
        relay["accounts"][0]["resources"].as_array().unwrap().len(),
        2,
        "{snapshot}"
    );
    upstream.abort();
}

#[tokio::test]
async fn main_key_actions_write_through_without_relay_drafts() {
    use axum::{
        Json, Router,
        http::{Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{Arc, Mutex};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let key = Arc::new(Mutex::new(Value::Null));
    let router = Router::new().fallback(move |method: Method, uri: Uri, body: String| {
        let key = key.clone();
        async move {
            let mut key = key.lock().unwrap();
            match (method.as_str(), uri.path()) {
                ("POST", "/api/v1/keys") => {
                    let mut row: Value = serde_json::from_str(&body).unwrap();
                    row["id"] = 1.into();
                    row["status"] = "active".into();
                    *key = row;
                    Json(json!({"data":{"id":1}})).into_response()
                }
                ("PUT", "/api/v1/keys/1") => {
                    let patch: Value = serde_json::from_str(&body).unwrap();
                    if patch["name"] == "Rejected" {
                        return StatusCode::BAD_REQUEST.into_response();
                    }
                    key.as_object_mut()
                        .unwrap()
                        .extend(patch.as_object().unwrap().clone());
                    StatusCode::NO_CONTENT.into_response()
                }
                ("GET", "/api/v1/keys") => Json(json!({"data":{"items":[*key]}})).into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let file = relay_fixture(server.dir.path());
    fs::write(
        &file,
        json!({
            "version":3,"stations":[{"id":"s","type":"sub2api","origin":origin}],
            "accounts":[{"id":"a","station_id":"s","type":"sub2api","label":"Fixture",
                "login_status":"signed_in","session":{"cookie":"fixture=session"},
                "groups":[{"id":"7","name":"Group"}],"resources":[]}]
        })
        .to_string(),
    )
    .unwrap();
    let mut rev = 0;
    for (kind, payload, expected, success) in [
        (
            "api_key.create",
            json!({"account_id":"a","name":"First","group_id":"7","enabled":false}),
            "First",
            true,
        ),
        (
            "api_key.update",
            json!({"account_id":"a","resource_id":"sub2api-1","name":"Second"}),
            "Second",
            true,
        ),
        (
            "api_key.update",
            json!({"account_id":"a","resource_id":"sub2api-1","name":"Rejected"}),
            "Second",
            false,
        ),
    ] {
        let reply = server.ipc(&cookie,"dispatch",json!({
            "revision":rev,"apply":true,"action":{"domain":"relay_accounts","type":kind,"payload":payload}
        })).await;
        assert_eq!(reply["ok"], success, "{reply}");
        if success {
            assert_eq!(reply["result"]["action_summary"]["applied"], true);
            rev += 1;
            assert_eq!(revision(&reply), rev);
        }
        let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
        let snapshot = &snapshot["result"]["snapshot"];
        assert_eq!(snapshot["drafts"]["relay_accounts"]["dirty"], false);
        let relay = &snapshot["domains"]["relay_accounts"];
        assert_eq!(relay["pending_operation_count"], 0);
        let key = &relay["accounts"][0]["resources"][0];
        assert_eq!(key["name"], expected);
        assert_eq!(key["enabled"], false);
        assert_eq!(key["group_id"], "7");
        let disk: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(disk["accounts"][0]["resources"][0]["name"], expected);
    }
    upstream.abort();
}

#[tokio::test]
async fn uncertain_create_does_not_block_a_staged_delete() {
    use axum::{
        Json, Router,
        http::{Method, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let rows = Arc::new(Mutex::new(vec![
        json!({"id":1,"name":"Delete Me","status":"active","group_id":7}),
        json!({"id":2,"name":"Keep Me","status":"active","group_id":7}),
    ]));
    let deleted = Arc::new(AtomicUsize::new(0));
    let station_rows = rows.clone();
    let station_deleted = deleted.clone();
    let router = Router::new().fallback(move |method: Method, uri: Uri, _body: String| {
        let rows = station_rows.clone();
        let deleted = station_deleted.clone();
        async move {
            match (method.as_str(), uri.path()) {
                ("GET", "/api/v1/keys") => {
                    let items = rows.lock().unwrap().clone();
                    Json(json!({"data":{"items":items}})).into_response()
                }
                ("POST", "/api/v1/keys") => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                ("DELETE", "/api/v1/keys/1") => {
                    rows.lock().unwrap().retain(|row| row["id"] != 1);
                    deleted.fetch_add(1, SeqCst);
                    StatusCode::NO_CONTENT.into_response()
                }
                ("GET", "/v1/models") => {
                    Json(json!({"data":[{"id":"group-model"}]})).into_response()
                }
                _ => panic!("unexpected request {method} {uri}"),
            }
        }
    });
    let upstream = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut server = Server::start(include_str!("../../config.example.yaml"));
    let cookie = server.login_cookie().await;
    let file = relay_fixture(server.dir.path());
    fs::write(
        &file,
        json!({
            "version":3,
            "stations":[{"id":"s","type":"sub2api","origin":origin}],
            "accounts":[{
                "id":"a","station_id":"s","type":"sub2api","label":"Fixture",
                "login_status":"signed_in","session":{"cookie":"fixture=session"},
                "groups":[{"id":"7","name":"Group"}],
                "resources":[
                    {"id":"sub2api-1","name":"Delete Me","group_id":"7","enabled":true},
                    {"id":"sub2api-2","name":"Keep Me","group_id":"7","enabled":true}
                ]
            }]
        })
        .to_string(),
    )
    .unwrap();

    let created = dispatch(
        &server,
        &cookie,
        0,
        "api_key.create",
        json!({"account_id":"a","name":"Uncertain","group_id":"7"}),
    )
    .await;
    assert_eq!(created["ok"], true, "{created}");
    let removed = dispatch(
        &server,
        &cookie,
        1,
        "api_key.delete",
        json!({"account_id":"a","resource_id":"sub2api-1"}),
    )
    .await;
    assert_eq!(removed["ok"], true, "{removed}");

    let first = apply(&server, &cookie, 2).await;
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(first["result"]["status"], "partial", "{first}");
    assert_eq!(first["result"]["applied"], false, "{first}");
    assert_eq!(first["result"]["completed_operations"], 0, "{first}");
    assert_eq!(first["result"]["pending_operations"], 2, "{first}");
    assert_eq!(
        first["result"]["issues"],
        json!([{
            "code":"relay_apply",
            "message":"Relay synchronization has work that still needs attention."
        }]),
        "{first}"
    );
    assert_eq!(first["result"]["domains"], json!([]), "{first}");
    assert_eq!(deleted.load(SeqCst), 0);
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let account = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0];
    let resources = account["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 2, "{snapshot}");
    assert_eq!(resources[0]["id"], "sub2api-1", "{snapshot}");
    assert_eq!(resources[0]["pending_delete"], true, "{snapshot}");
    assert_eq!(resources[1]["id"], "sub2api-2", "{snapshot}");
    assert_eq!(account["pending_operation_count"], 2, "{snapshot}");

    let journal = server.dir.path().join("relay-apply-operations.json");
    let saved: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    assert_eq!(saved["operations"].as_array().unwrap().len(), 2);
    assert_eq!(saved["operations"][0]["state"], "local_pending");
    assert_eq!(saved["operations"][0]["reconciles"], 1);
    assert_eq!(saved["operations"][0]["sends"], 1);
    assert_eq!(
        saved["operations"][0]["error"],
        "Created relay API key requires reconciliation"
    );
    assert_eq!(saved["operations"][1]["kind"], "api_key_delete");
    assert_eq!(saved["operations"][1]["state"], "staged");

    let current = revision(&first);
    let second = apply(&server, &cookie, current).await;
    assert_eq!(second["ok"], false, "{second}");
    assert_eq!(second["error"]["code"], "relay_not_ready", "{second}");
    assert_eq!(
        second["error"]["message"], "Fix the relay connection or binding issues",
        "{second}"
    );
    assert_eq!(deleted.load(SeqCst), 0);
    let saved: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    assert_eq!(saved["operations"][0]["state"], "local_pending");
    assert_eq!(saved["operations"][0]["reconciles"], 2);
    assert_eq!(saved["operations"][1]["state"], "staged");
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    assert_eq!(
        snapshot["result"]["snapshot"]["revision"], current,
        "{snapshot}"
    );

    let third = apply(&server, &cookie, current).await;
    assert_eq!(third["ok"], false, "{third}");
    assert_eq!(third["error"]["code"], "relay_not_ready", "{third}");
    let saved: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    assert_eq!(saved["operations"][0]["reconciles"], 2);
    assert_eq!(deleted.load(SeqCst), 0);

    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let dir = std::mem::replace(&mut server.dir, tempfile::tempdir().unwrap());
    drop(server);
    let server = Server::launch(dir);
    let cookie = server.login_cookie().await;
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let revision = snapshot["result"]["snapshot"]["revision"].as_u64().unwrap();
    let drained = apply(&server, &cookie, revision).await;
    assert_eq!(drained["ok"], true, "{drained}");
    assert_eq!(drained["result"]["status"], "applied", "{drained}");
    assert_eq!(drained["result"]["applied"], true, "{drained}");
    assert_eq!(drained["result"]["completed_operations"], 2, "{drained}");
    assert_eq!(drained["result"]["pending_operations"], 0, "{drained}");
    assert_eq!(drained["result"]["issues"], json!([]), "{drained}");
    assert_eq!(
        drained["result"]["domains"],
        json!(["relay_accounts"]),
        "{drained}"
    );
    assert_eq!(deleted.load(SeqCst), 1);
    let saved: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    assert_eq!(saved["operations"], json!([]));
    let snapshot = server.ipc(&cookie, "snapshot", json!({})).await;
    let account = &snapshot["result"]["snapshot"]["domains"]["relay_accounts"]["accounts"][0];
    assert_eq!(account["pending_operation_count"], 0, "{snapshot}");
    assert_eq!(
        account["resources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|resource| resource["id"].clone())
            .collect::<Vec<_>>(),
        vec![json!("sub2api-2")],
        "{snapshot}"
    );
    upstream.abort();
}
