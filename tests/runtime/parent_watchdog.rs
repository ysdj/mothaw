use super::*;
use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[test]
fn stale_parent_pid_exits_zero_before_initialization() {
    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_young-router-rust"))
        .args([
            "--port",
            "0",
            "--address",
            "127.0.0.1",
            "--runtime-root",
            dir.path().to_str().unwrap(),
            "--config",
            dir.path().join("router.yaml").to_str().unwrap(),
            "--parent-pid",
            "999999",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(!dir.path().join("router.yaml").exists());
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn parent_watchdog_parent_change_runs_ordered_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("router.yaml");
    fs::write(
        &config,
        "general_settings: {master_key: client}\nmodel_list: []\n",
    )
    .unwrap();
    let endpoint = dir.path().join("endpoint.json");
    let log = dir.path().join("out.log");
    let binary = env!("CARGO_BIN_EXE_young-router-rust");
    let script = format!(
        "'{binary}' --port 0 --address 127.0.0.1 --runtime-root '{dir}' --client-home '{dir}' --endpoint-file '{endpoint}' --config '{config}' --parent-pid $$ > '{log}' 2>&1 & pid=$!; echo $pid; i=0; while [ $i -lt 200 ]; do grep -q 'Young Router listening on' '{log}' 2>/dev/null && break; sleep 0.05; i=$((i+1)); done; exit 0",
        dir = dir.path().display(),
        endpoint = endpoint.display(),
        config = config.display(),
        log = log.display(),
    );
    let output = Command::new("sh").arg("-c").arg(&script).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let pid: u32 = String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let started = Instant::now();
    while !endpoint.exists() && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        endpoint.exists(),
        "endpoint never appeared: {}",
        fs::read_to_string(&log).unwrap_or_default()
    );
    let started = Instant::now();
    while endpoint.exists() && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !endpoint.exists(),
        "parent change did not run the ordered shutdown path"
    );
    let started = Instant::now();
    let mut stat = String::new();
    while started.elapsed() < Duration::from_secs(20) {
        let state = Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "stat="])
            .output()
            .unwrap();
        stat = String::from_utf8_lossy(&state.stdout).trim().to_owned();
        if !state.status.success() || stat.is_empty() || stat.starts_with('Z') {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("core process {pid} is still alive: {stat}");
}
