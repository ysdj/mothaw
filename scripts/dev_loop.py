"""Sync the current macOS app. Use --isolated only for scratch instances."""

import argparse
import fcntl
import http.client
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

for key in ("CPATH", "SDKROOT", "LIBRARY_PATH"):
    original = os.environ.pop("YR_ORIGINAL_" + key, None)
    if original is None:
        continue
    if original:
        os.environ[key] = original[1:]
    else:
        os.environ.pop(key, None)

parser = argparse.ArgumentParser(prog="scripts/dev-loop.sh", description=__doc__,
    epilog="check runs formatting and cargo check. test [FILTER] runs cargo test.")
parser.add_argument("action", nargs="?", choices=["serve", "desktop", "prepare", "status", "stop", "restore"])
parser.add_argument("--isolated", action="store_true", help="use a scratch instance instead of updating the running app")
parser.add_argument("--app", type=Path, help="running local Young Router.app (macOS)")
parser.add_argument("--wait", action="store_true", help="return the actual result synchronously")
parser.add_argument("--desktop", action="store_true", help="prepare the desktop feature")
parser.add_argument("--web", action="store_true", help="rebuild and sync the installed app's browser UI too")
parser.add_argument("--probe", default="/v1/models", help="additional local GET path (expect HTTP 200)")
parser.add_argument("--expect-context", metavar="MODEL=TOKENS",
                    help="check a public window on the model list and both Codex catalogs")
args = parser.parse_args()
args.action = args.action or ("serve" if args.isolated else "desktop")
if args.isolated and (args.app or args.action == "restore"):
    parser.error("--app and restore target the installed desktop only")
if not args.isolated and args.action in ("serve", "stop"):
    parser.error("serve and stop require --isolated")
if not args.isolated and any(k in os.environ for k in ("YOUNG_ROUTER_DEV_ROOT", "YOUNG_ROUTER_DEV_PORT")):
    parser.error("scratch settings require --isolated; unset them to update the current app")
if not args.isolated and sys.platform != "darwin" and args.action != "prepare":
    parser.error("current application sync requires macOS; use --isolated for a test instance")
if args.expect_context is not None:
    model, _, tokens = args.expect_context.rpartition("=")
    if args.action not in ("serve", "desktop") or not model or not tokens.isdecimal() or int(tokens) <= 0:
        parser.error("--expect-context needs a running mode and MODEL=positive_integer")
if args.desktop and args.action != "prepare":
    parser.error("--desktop is for prepare only")
if args.web and (args.isolated or args.action != "desktop"):
    parser.error("--web requires installed desktop sync")
if not args.probe.startswith("/") or args.probe.startswith("//"):
    parser.error("expected a local path")
os.umask(0o077)
if args.isolated:
    root = Path(os.getenv("YOUNG_ROUTER_DEV_ROOT", Path(tempfile.gettempdir()) / f"young-router-dev-{os.getuid()}")).resolve()
    if root in (Path.home(), Path.home() / ".young-router", Path.home() / ".young-router/.litellm-runtime"):
        parser.error("refusing to put a sandbox in a live home")
    port = int(os.getenv("YOUNG_ROUTER_DEV_PORT", "12490"))
else:
    import dev_macos
    selected = (args.app or Path("/Applications/Young Router.app")).expanduser()
    app = selected.parent.resolve() / selected.name
    root = Path.home() / "Library/Application Support/Young Router/dev-loop" / app.with_suffix(".local").as_posix().lstrip("/")
    port = int(os.getenv("YOUNG_ROUTER_APP_PORT", "12390"))
root.mkdir(parents=True, exist_ok=True)
pidfile = root / "gateway.pid"
log = root / "gateway.log"
result = root / "result"
if not 1 <= port <= 65535:
    parser.error("port must be in 1..65535")
host = "127.0.0.1"
home = root / "client-home"
config = root / "config.yaml"
runtime = root / "home"


def running(pid):
    ps = subprocess.run(["ps", "-ww", "-p", str(pid), "-o", "command="],
                        capture_output=True, text=True)
    owned = f"/young-router-rust --runtime-root {runtime} --client-home {home} --config {config} "
    return ps.returncode == 0 and owned in ps.stdout


def current():
    if pidfile.exists():
        pid = int(pidfile.read_text())
        if pid > 1 and running(pid):
            return pid
    return None


def stop():
    pid = current()
    if pid:
        os.kill(pid, signal.SIGTERM)
        deadline = time.monotonic() + 5
        while running(pid):
            if time.monotonic() > deadline:
                raise RuntimeError(f"PID {pid} did not stop")
            time.sleep(0.03)
    pidfile.unlink(missing_ok=True)


def probe(path):
    conn = http.client.HTTPConnection(host, port, timeout=10)
    try:
        conn.request("GET", path)
        response = conn.getresponse()
        if response.status != 200:
            raise RuntimeError(f"GET {path.split('?')[0]} returned {response.status}")
        body = response.read()
        if path == "/health/readiness" and json.loads(body)["status"] != "healthy":
            raise RuntimeError("gateway unhealthy")
        if path == "/v1/models" and not isinstance(json.loads(body)["data"], list):
            raise RuntimeError("invalid model list")
        return body
    finally:
        conn.close()


def check_context(name, expected):
    canonical = None
    for path, array, field in [
        ("/v1/models", "data", "id"),
        ("/v1/models?client_version=0.180.0", "models", "slug"),
        ("/models?client_version=0.180.0", "models", "slug"),
        ("/codex/models", "models", "slug"),
    ]:
        matches = [row for row in json.loads(probe(path))[array] if row.get(field) == name]
        if len(matches) != 1:
            raise RuntimeError(f"{path}: expected one {name} row; found {len(matches)}")
        window, maximum, percent = facts = tuple(matches[0].get(k) for k in (
            "context_window", "max_context_window", "effective_context_window_percent"))
        if (window != expected or not isinstance(maximum, int) or maximum < expected
                or not isinstance(percent, int) or not 0 < percent <= 100
                or canonical is not None and canonical != facts):
            raise RuntimeError(f"{path}: {name} window/max/percent={facts}, expected {canonical or expected}")
        canonical = facts
    return f" {name} context={window} max={maximum} effective={percent}%"


def sync_installed(pid, binary):
    def verify():
        probe("/v1/models")
        if args.probe != "/v1/models":
            probe(args.probe)
        return check_context(model, int(tokens)) if args.expect_context else ""

    live, action, details = dev_macos.deploy(app, root, port, pid, binary, probe, verify,
                                            web=Path("ui/dist") if args.web else None)
    return (f"ready http://{host}:{port} PID {live} {action} {app} (previous PID {pid}) "
            f"GET {args.probe.split('?')[0]} OK{details}")


def run():
    if args.action == "stop":
        stop()
        return "stopped"
    if not args.isolated and args.action != "prepare":
        pid = dev_macos.current_pid(app, port)
        if args.action == "restore":
            return sync_installed(pid, None)
    desktop = not args.isolated or args.action == "desktop" or args.desktop
    build = [os.getenv("CARGO", "cargo"), "build", "--locked", "--bin", "young-router-rust"]
    subprocess.run([build[0], "run", "--locked", "--quiet", "--manifest-path",
                    "src/upstream/check/Cargo.toml", "--target-dir", "target/upstream-check"], check=True)
    if args.web:
        subprocess.run(["sh", "scripts/build-web.sh"], check=True,
                       env={**os.environ, "YOUNG_ROUTER_UPSTREAMS_CHECKED": "1"})
    if desktop:
        build.extend(["--features", "desktop"])
    build.append("--message-format=json-render-diagnostics")
    binary = None
    with subprocess.Popen(build, stdout=subprocess.PIPE, text=True,
                          env={**os.environ, "YOUNG_ROUTER_UPSTREAMS_CHECKED": "1"}) as cargo:
        for line in cargo.stdout:
            event = json.loads(line)
            if event.get("reason") == "compiler-artifact" and event.get("executable") and event["target"]["name"] == "young-router-rust":
                binary = event["executable"]
        if cargo.wait():
            raise RuntimeError(f"cargo build failed ({cargo.returncode})")
    if not binary or not Path(binary).is_file():
        raise RuntimeError("Cargo did not report the gateway executable")
    if args.action == "prepare":
        return "built (running instance unchanged)"
    if not args.isolated:
        return sync_installed(pid, binary)
    home.mkdir(exist_ok=True)
    runtime.mkdir(exist_ok=True)
    if not config.exists():
        shutil.copyfile("config.example.yaml", config)
    env = dict(PATH=os.environ["PATH"], HOME=str(home), YOUNG_ROUTER_HOME=str(runtime),
               LITELLM_CONFIG_FILE=str(config), LITELLM_RUNTIME_ROOT=str(runtime),
               LITELLM_PORT=str(port), YOUNG_ROUTER_DISABLE_MODEL_CONTEXT_REFRESH="1")
    cmd = [str(binary), "--runtime-root", str(runtime), "--client-home", str(home),
           "--config", str(config), "--address", host, "--port", str(port), args.action]
    subprocess.run(cmd[:-1] + ["check"], env=env, check=True)
    stop()
    # Give this process the bound socket. An unrelated listener can never pass the probe.
    with socket.socket() as listener, log.open("w") as output:
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind((host, port))
        listener.listen()
        fd = listener.fileno()
        redirect = f"exec 3<&{fd} {fd}<&-; " if fd != 3 else ""
        launch = redirect + 'export LISTEN_PID=$$ LISTEN_FDS=1; exec "$@"'
        proc = subprocess.Popen(["/bin/sh", "-c", launch, "dev", *cmd], env=env,
                                pass_fds=(fd,), stdin=subprocess.DEVNULL, stdout=output,
                                stderr=subprocess.STDOUT, start_new_session=True)
    try:
        pidfile.write_text(str(proc.pid))
        probe("/health/readiness")
        if not args.expect_context or args.probe != "/v1/models":
            probe(args.probe)
        context = check_context(model, int(tokens)) if args.expect_context else ""
        if proc.poll() is not None:
            raise RuntimeError("gateway exited")
    except BaseException:
        if proc.poll() is None:
            proc.terminate()
        proc.wait(timeout=5)
        pidfile.unlink()
        raise
    return f"ready http://{host}:{port} PID {proc.pid} GET {args.probe.split('?')[0]} OK{context}"


if args.action == "status":
    try:
        pid = current() if args.isolated else dev_macos.current_pid(app, port)
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(f"current app unavailable: {error}")
    state = result.read_text() if result.exists() else "no previous run"
    print(state)
    print(f"running PID {pid}" if pid else "offline")
    if not pid or not state.startswith(f"ready http://{host}:{port} PID {pid} "):
        sys.exit(1)
    try:
        probe("/health/readiness")
    except (OSError, http.client.HTTPException, KeyError, ValueError, RuntimeError) as error:
        sys.exit(f"health check failed: {error}")
    sys.exit(0)

lock = (root / "lock").open("a")
background = not args.wait and args.action in ("desktop", "serve", "prepare")
try:
    fcntl.flock(lock, fcntl.LOCK_EX | (fcntl.LOCK_NB if background else 0))
except BlockingIOError:
    sys.exit("dev loop busy; use --wait to run after it finishes")
start = time.monotonic()
result.write_text(f"working on {args.action}")
if background:
    if os.fork():
        print(f"queued {args.action} (see {root}/build.log)", flush=True)
        sys.exit(0)
    os.setsid()
    with open(os.devnull) as null:
        os.dup2(null.fileno(), 0)
    if not sys.stdout.isatty():
        with open(os.devnull, "w") as null:
            os.dup2(null.fileno(), 1)
    os.dup2(1, 2)
console = os.dup(1)
with (root / "build.log").open("w") as build_log:
    os.dup2(build_log.fileno(), 1)
    os.dup2(1, 2)
    try:
        message = run()
        code = 0
    except Exception as error:
        message = f"failed: {error} (see {root}/build.log)"
        code = 1
    message += f" ({time.monotonic() - start:.2f}s)"
    result.write_text(message)
    print(message, flush=True)
    os.write(console, (message + "\n").encode())
sys.exit(code)
