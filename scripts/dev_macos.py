"""Update a running local macOS Young Router bundle, never a second host."""

from contextlib import ExitStack, contextmanager
import ctypes
import os
from pathlib import Path
import plistlib
import select
import shutil
import signal
import socket
import subprocess
import tempfile
import time


EXECUTABLE = 'Contents/MacOS/young-router-rust'
BUNDLE_ID = 'young.router.app'


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def output(*command):
    return subprocess.check_output(command, text=True, stderr=subprocess.STDOUT, timeout=15)


def validate(app):
    exe = app / EXECUTABLE
    require(app.suffix == '.app' and app.is_dir() and not app.is_symlink()
            and exe.is_file() and exe.resolve() == exe, f'not a local app bundle: {app}')
    with (app / 'Contents/Info.plist').open('rb') as info:
        metadata = plistlib.load(info)
    require(metadata.get('CFBundleIdentifier') == BUNDLE_ID
            and metadata.get('CFBundleExecutable') == exe.name, 'wrong bundle identity')
    signature = output('/usr/bin/codesign', '-dv', '--verbose=2', app).splitlines()
    require('Signature=adhoc' in signature and 'Identifier=' + BUNDLE_ID in signature,
            'only a local ad-hoc signed Young Router build may be replaced')
    subprocess.run(['/usr/bin/codesign', '--verify', app], check=True)


def processes(app):
    # A helper or an MCP command can share the executable, but not the desktop argv.
    exe = str(app / EXECUTABLE)
    pids = []
    for line in output('/bin/ps', '-axww', '-o', 'pid=,uid=,command=').splitlines():
        row = line.split(None, 2)
        if len(row) == 3 and row[2] == exe and int(row[1]) == os.getuid():
            pids.append(int(row[0]))
    return pids


def verify_owner(app, pid, port):
    require(pid > 1 and processes(app) == [pid], 'desktop process changed or ambiguous')
    ids = output('/usr/sbin/lsof', '-nP', '-iTCP:' + str(port), '-sTCP:LISTEN', '-Fp')
    # Darwin lsof also emits descriptor records (f12, f13) with -Fp.
    owners = {record for record in ids.splitlines() if record.startswith('p')}
    require(owners == {f'p{pid}'}, f'port {port} not owned by PID {pid}')
    files = output('/usr/sbin/lsof', '-nP', '-p', str(pid), '-Fn').splitlines()
    database = Path.home() / '.young-router/.litellm-runtime/runtime-state.db'
    require('n' + str(app / EXECUTABLE) in files and 'n' + str(database) in files,
            'expected executable and runtime not open in target PID')


def current_pid(app, port):
    validate(app)
    pids = processes(app)
    require(len(pids) == 1, f'expected one running desktop at {app}, found {len(pids)}')
    verify_owner(app, pids[0], port)
    return pids[0]


def quit_desktop(app, pid, channel=None):
    require(pid > 1 and processes(app) == [pid], 'will not terminate a different process')
    os.kill(pid, signal.SIGTERM)
    # Ordinary quits drain HTTP bodies. A dev-loop handoff disconnects them.
    deadline = time.monotonic() + 320
    listener = None
    while True:
        running = processes(app)
        if channel is not None and listener is None:
            if select.select([channel], [], [], 0.1 if pid in running else 0)[0]:
                with channel.accept()[0] as sender:
                    sender.settimeout(5)
                    _, fds, _, _ = socket.recv_fds(sender, 1, 1)
                    require(len(fds) == 1, 'desktop did not send a gateway listener')
                    listener = socket.socket(fileno=fds[0])
        elif pid in running:
            time.sleep(0.1)
        if pid not in running:
            break
        require(time.monotonic() < deadline, f'PID {pid} did not exit; no forced quit')
    require(not running, 'desktop restarted externally; refusing to replace it')
    return listener


@contextmanager
def restart_socket(runtime, pid):
    path = runtime / f'dev-loop-{pid}.sock'
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as channel:
        channel.bind(str(path))
        try:
            channel.listen(1)
            channel.settimeout(30)
            yield channel
        finally:
            path.unlink(missing_ok=True)


def open_desktop(app, port, channel, listener):
    if listener is None:
        subprocess.run(['/usr/bin/open', app], check=True, timeout=15)
        return
    with listener:
        require(listener.getsockname() == ('127.0.0.1', port), 'wrong gateway listener')
        env = 'YOUNG_ROUTER_DEV_LISTENER_SOCKET=' + channel.getsockname()
        command = ['/usr/bin/open', '-n', '--env', env, app]
        try:
            subprocess.run(command, check=True, timeout=15, stderr=subprocess.PIPE, text=True)
        except subprocess.CalledProcessError as error:
            # LaunchServices can still refer to the exited PID immediately after the swap.
            if 'error -600.' not in (error.stderr or ''):
                raise RuntimeError(error.stderr or str(error)) from error
            time.sleep(0.25)
            if not processes(app):
                subprocess.run(command, check=True, timeout=15)
        with channel.accept()[0] as receiver:
            receiver.settimeout(5)
            socket.send_fds(receiver, [b'L'], [listener.fileno()])
            require(receiver.recv(1) == b'L', 'new desktop did not accept the gateway listener')


def launch(app, port, previous, probe, channel=None, listener=None):
    open_desktop(app, port, channel, listener)
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        pids = processes(app)
        if len(pids) == 1 and pids[0] != previous:
            try:
                verify_owner(app, pids[0], port)
                probe('/health/readiness')
                return pids[0]
            except (OSError, RuntimeError, ValueError, subprocess.CalledProcessError):
                pass
        time.sleep(0.2)
    raise RuntimeError(f'{app} did not take ownership of port {port}')


def clone(src, dst):
    # APFS copy-on-write keeps the bundled runtimes out of the hot path.
    subprocess.run(['/bin/cp', '-cR', src, dst], check=True)


def exchange(app, stage):
    # Atomic directory swap. The old bundle stays intact until probes pass.
    rename = ctypes.CDLL(None, use_errno=True).renamex_np
    rename.argtypes = (ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint)
    if rename(os.fsencode(app), os.fsencode(stage), 2):  # RENAME_SWAP
        err = ctypes.get_errno()
        raise OSError(err, os.strerror(err))


def backup_once(app, state):
    backup = state / 'original'
    if not backup.exists():
        with tempfile.TemporaryDirectory(dir=state) as tmp:
            copy = Path(tmp) / app.name
            clone(app, copy)
            validate(copy)
            copy.rename(backup)
    return backup


def deploy(app, state, port, pid, binary, probe, verify, *, web=None):
    backup = state / 'original'
    restoring = binary is None
    if restoring:
        require(backup.is_dir() and not backup.is_symlink(), f'no backup at {backup}')
    with tempfile.TemporaryDirectory(prefix='.young-router-', dir=app.parent) as tmp, ExitStack() as stack:
        stage = Path(tmp) / app.name
        clone(backup if restoring else app, stage)
        if not restoring:
            subprocess.run(['/usr/bin/install', '-m', '755', binary, stage / EXECUTABLE], check=True)
            resources = stage / 'Contents/Resources'
            subprocess.run(['/usr/bin/install', '-m', '644', 'src/upstream/NOTICES.md',
                            resources / 'NOTICES.md'], check=True)
            if web is not None:
                shutil.copytree(web, resources / 'web', dirs_exist_ok=True)
            for name in ('antigravity-bridge', 'workbuddy', 'our-free-model', 'dsh-vision-router'):
                directory = resources / name
                if directory.is_dir():
                    shutil.rmtree(directory)
            for name in ('runtime/bin/bun', 'runtime/bin/node', 'runtime/bin/NODE_LICENSE',
                         'runtime/bin/BUN_VERSION', 'runtime/bin/BUN_LICENSE',
                         'our_free_model_worker.mjs', 'dsh_vision_worker.mjs'):
                (resources / name).unlink(missing_ok=True)
            subprocess.run(['/usr/bin/codesign', '--force', '--sign', '-', stage], check=True)
        validate(stage)
        config = Path.home() / '.young-router/.litellm-runtime/config.yaml'
        # Only desktop/serve initializes managed providers. Supply their bindings
        # to this read-only check, never to the app launched by LaunchServices.
        bindings = {
            'YOUNG_ROUTER_OUR_FREE_MODEL_BASE': 'http://127.0.0.1:1/v1',
            'YOUNG_ROUTER_OUR_FREE_MODEL_KEY': 'preflight-only',
            'YOUNG_ROUTER_OUR_FREE_MODEL_KILO_BASE': 'http://127.0.0.1:1/v1',
            'YOUNG_ROUTER_OUR_FREE_MODEL_KILO_KEY': 'preflight-only',
            'YOUNG_ROUTER_WORKBUDDY_AI_BASE': 'http://127.0.0.1:1/v1',
            'YOUNG_ROUTER_WORKBUDDY_BASE': 'http://127.0.0.1:1/v1',
            'YOUNG_ROUTER_WORKBUDDY_GLOBAL_BASE': 'http://127.0.0.1:1/v1',
            'YOUNG_ROUTER_WORKBUDDY_GLOBAL_KEY': 'preflight-only',
            'YOUNG_ROUTER_WORKBUDDY_KEY': 'preflight-only',
        }
        subprocess.run([stage / EXECUTABLE, '--config', config, 'check'],
                       env={**os.environ, **bindings}, check=True, timeout=30)
        require(current_pid(app, port) == pid, 'app changed while building')
        if not restoring:
            backup_once(app, state)
        identical = subprocess.run(['/usr/bin/cmp', '-s', stage / EXECUTABLE, app / EXECUTABLE])
        require(identical.returncode in (0, 1), 'could not compare the staged and running binaries')
        if identical.returncode == 0 and not restoring and web is None:
            probe('/health/readiness')
            result = verify()
            verify_owner(app, pid, port)
            return pid, 'unchanged', result
        channel = None if restoring else stack.enter_context(restart_socket(config.parent, pid))
        listener = quit_desktop(app, pid, channel)
        if listener is not None:
            stack.callback(listener.close)
        swapped = False
        try:
            exchange(app, stage)
            swapped = True
            new_pid = launch(app, port, pid, probe, channel, listener)
            result = verify()
            verify_owner(app, new_pid, port)
        except BaseException as failure:
            stack.close()
            if swapped:
                pids = processes(app)
                if pids:
                    quit_desktop(app, pids[0])
                exchange(app, stage)
            old_pid = launch(app, port, pid, probe)
            raise RuntimeError(f'{failure}; original app running again as PID {old_pid}') from failure
        return new_pid, 'restored' if restoring else 'updated', result
