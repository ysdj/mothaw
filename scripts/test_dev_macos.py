from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

import dev_macos as mac


class Deployment(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir='/tmp')
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        home = patch.object(Path, 'home', return_value=self.root)
        home.start()
        self.addCleanup(home.stop)
        (self.root / '.young-router/.litellm-runtime').mkdir(parents=True)
        self.app = self.root / 'Young Router.app'
        self.app.mkdir()
        self.state = self.root / 'state'
        self.state.mkdir()
        self.mock = {}
        for name in ('current_pid', 'quit_desktop', 'verify_owner', 'launch', 'processes',
                     'validate', 'clone', 'exchange', 'backup_once'):
            p = patch.object(mac, name)
            self.mock[name] = p.start()
            self.addCleanup(p.stop)
        self.mock['current_pid'].return_value = 51
        self.mock['quit_desktop'].return_value = None
        self.mock['processes'].return_value = [62]
        self.mock['launch'].side_effect = [62, 73]
        p = patch.object(subprocess, 'run')
        self.commands = p.start()
        self.addCleanup(p.stop)
        self.commands.return_value.returncode = 1

    def sync(self, verify=lambda: 'ok', binary='debug'):
        return mac.deploy(self.app, self.state, 12390, 51, binary, Mock(), verify)

    def test_managed_bindings_only_reach_preflight(self):
        with patch.dict(os.environ, {'EXTERNAL_SETTING': 'unchanged'}, clear=True):
            self.sync()
            calls = [call for call in self.commands.call_args_list if 'env' in call.kwargs]
            self.assertEqual(len(calls), 1)
            self.assertEqual(calls[0].args[0][-1], 'check')
            env = calls[0].kwargs['env']
            self.assertTrue(env['YOUNG_ROUTER_WORKBUDDY_BASE'].startswith('http://127.0.0.1:'))
            self.assertEqual(env['EXTERNAL_SETTING'], 'unchanged')
            self.assertNotIn('MISSING_USER_KEY', env)
            self.assertNotIn('YOUNG_ROUTER_WORKBUDDY_BASE', os.environ)

    def test_config_error_leaves_current_process_running(self):
        def reject(command, **kwargs):
            if command[-1] == 'check':
                raise subprocess.CalledProcessError(1, command)
            return subprocess.CompletedProcess(command, 0)
        self.commands.side_effect = reject
        with self.assertRaises(subprocess.CalledProcessError):
            self.sync()
        self.mock['quit_desktop'].assert_not_called()
        self.mock['exchange'].assert_not_called()
        self.mock['launch'].assert_not_called()

    def test_target_changed_while_building(self):
        self.mock['current_pid'].return_value = 96
        with self.assertRaises(RuntimeError):
            self.sync()
        self.mock['quit_desktop'].assert_not_called()
        self.mock['exchange'].assert_not_called()

    def test_preflight_never_stops_app_on_failure(self):
        self.commands.side_effect = subprocess.CalledProcessError(1, 'install')
        with self.assertRaises(subprocess.CalledProcessError):
            self.sync()
        self.mock['quit_desktop'].assert_not_called()

    def test_one_restart_and_verified_owner(self):
        self.assertEqual(self.sync(), (62, 'updated', 'ok'))
        self.mock['quit_desktop'].assert_called_once()
        self.assertEqual(self.mock['quit_desktop'].call_args.args[:2], (self.app, 51))
        self.mock['verify_owner'].assert_called_once_with(self.app, 62, 12390)
        self.mock['backup_once'].assert_called_once()

    def test_failing_probe_rolls_back_previous_bundle(self):
        with self.assertRaisesRegex(RuntimeError, 'original app running again as PID 73'):
            self.sync(Mock(side_effect=RuntimeError('bad models')))
        self.assertEqual(self.mock['exchange'].call_count, 2)
        self.mock['quit_desktop'].assert_called_with(self.app, 62)

    def test_unchanged_does_not_restart(self):
        self.commands.return_value.returncode = 0
        self.assertEqual(self.sync(), (51, 'unchanged', 'ok'))
        self.mock['quit_desktop'].assert_not_called()

    def test_web_update_stages_assets_even_with_unchanged_binary(self):
        self.commands.return_value.returncode = 0
        web = self.root / 'dist'
        web.mkdir()
        (web / 'young_router_ui_bg.wasm').write_bytes(b'new web UI')
        def check_stage(app, stage):
            wasm = stage / 'Contents/Resources/web/young_router_ui_bg.wasm'
            self.assertEqual(wasm.read_bytes(), b'new web UI')
        self.mock['exchange'].side_effect = check_stage
        result = mac.deploy(self.app, self.state, 12390, 51, 'debug', Mock(), lambda: 'ok', web=web)
        self.assertEqual(result, (62, 'updated', 'ok'))
        self.mock['exchange'].assert_called_once()

    def test_restore_only_uses_original(self):
        with self.assertRaisesRegex(RuntimeError, 'no backup'):
            self.sync(binary=None)
        self.mock['quit_desktop'].assert_not_called()
        (self.state / 'original').mkdir()
        self.assertEqual(self.sync(binary=None), (62, 'restored', 'ok'))
        self.assertEqual(self.mock['clone'].call_args.args[0], self.state / 'original')
        self.mock['backup_once'].assert_not_called()


class Handoff(unittest.TestCase):
    def test_launch_services_stale_pid_retries_only_if_no_desktop_started(self):
        for running in [[], [62]]:
            with self.subTest(running=running), socket.create_server(('127.0.0.1', 0)) as listener:
                channel = Mock()
                channel.getsockname.return_value = '/tmp/test.sock'
                sender, receiver = socket.socketpair()
                with sender, receiver:
                    channel.accept.return_value = (sender, None)
                    receiver.sendall(b'L')
                    stale = subprocess.CalledProcessError(1, 'open', stderr='failed with error -600.')
                    with patch.object(subprocess, 'run', side_effect=[stale, None]) as run, \
                            patch.object(mac, 'processes', return_value=running), patch.object(mac.time, 'sleep'):
                        mac.open_desktop('app', listener.getsockname()[1], channel, listener)
                    self.assertEqual(run.call_count, 1 if running else 2)

    def test_update_without_an_offered_listener(self):
        with tempfile.TemporaryDirectory(dir='/tmp') as tmp, mac.restart_socket(Path(tmp), 51) as channel:
            with patch.object(mac, 'processes', side_effect=[[51], []]), patch.object(os, 'kill'):
                listener = mac.quit_desktop('app', 51, channel)
            self.assertIsNone(listener)
            with patch.object(subprocess, 'run') as run:
                mac.open_desktop('app', 12390, channel, listener)
                run.assert_called_once_with(['/usr/bin/open', 'app'], check=True, timeout=15)

    def test_failed_receiver_releases_listener_for_rollback(self):
        with tempfile.TemporaryDirectory(dir='/tmp') as tmp, mac.restart_socket(Path(tmp), 51) as channel:
            with socket.create_server(('127.0.0.1', 0)) as listener, socket.socket(socket.AF_UNIX) as incoming:
                address = listener.getsockname()
                incoming.connect(channel.getsockname())
                incoming.shutdown(socket.SHUT_WR)
                with patch.object(subprocess, 'run'), self.assertRaisesRegex(RuntimeError, 'did not accept'):
                    mac.open_desktop('app', address[1], channel, listener)
                self.assertEqual(listener.fileno(), -1)
            with socket.create_server(address):
                pass

    def test_connection_during_update_reaches_new_listener(self):
        with tempfile.TemporaryDirectory(dir='/tmp') as tmp, mac.restart_socket(Path(tmp), 51) as channel:
            path = channel.getsockname()
            with socket.create_server(('127.0.0.1', 0)) as original:
                address = original.getsockname()
                with socket.socket(socket.AF_UNIX) as outgoing:
                    outgoing.settimeout(2)
                    outgoing.connect(path)
                    socket.send_fds(outgoing, [b'L'], [original.fileno()])
                    with patch.object(mac, 'processes', side_effect=[[51], [51], []]), patch.object(os, 'kill'):
                        listener = mac.quit_desktop('app', 51, channel)
                    self.assertEqual(outgoing.recv(1), b'')
            with socket.create_connection(address, timeout=2) as queued, socket.socket(socket.AF_UNIX) as incoming:
                queued.sendall(b'queued')
                incoming.settimeout(2)
                incoming.connect(path)
                with patch.object(subprocess, 'run') as run, ThreadPoolExecutor(1) as pool:
                    opening = pool.submit(mac.open_desktop, 'app', address[1], channel, listener)
                    _, fds, _, _ = socket.recv_fds(incoming, 1, 1)
                    self.assertNotEqual(listener.fileno(), -1)
                    incoming.sendall(b'L')
                    opening.result(timeout=2)
                    self.assertEqual(run.call_args.args[0], [
                        '/usr/bin/open', '-n', '--env', 'YOUNG_ROUTER_DEV_LISTENER_SOCKET=' + path, 'app',
                    ])
                    self.assertEqual(listener.fileno(), -1)
                with socket.socket(fileno=fds[0]) as new:
                    new.settimeout(2)
                    with new.accept()[0] as conn:
                        self.assertEqual(conn.recv(6, socket.MSG_WAITALL), b'queued')
                        conn.sendall(b'ok')
                    self.assertEqual(queued.recv(2), b'ok')
        self.assertFalse(Path(path).exists())


class Identity(unittest.TestCase):
    def test_no_helpers_or_other_apps(self):
        app = Path('/Applications/Young Router.app')
        exe = app / mac.EXECUTABLE
        rows = f'71 {os.getuid()} {exe}\n72 {os.getuid()} {exe} image-context-mcp\n73 {os.getuid()} /tmp/{exe.name}\n'
        with patch.object(mac, 'output', return_value=rows):
            self.assertEqual(mac.processes(app), [71])

    def test_darwin_lsof_descriptor_lines_are_not_processes(self):
        app = Path('/Applications/Young Router.app')
        db = Path.home() / '.young-router/.litellm-runtime/runtime-state.db'
        files = f'p71\nftxt\nn{app / mac.EXECUTABLE}\nf9\nn{db}\n'
        with patch.object(mac, 'processes', return_value=[71]), patch.object(
                mac, 'output', side_effect=['p71\nf13\n', files]):
            mac.verify_owner(app, 71, 12390)

    def test_multiple_owners_are_rejected(self):
        with patch.object(mac, 'processes', return_value=[71]), patch.object(
                mac, 'output', return_value='p71\nf13\np72\nf9\n'):
            with self.assertRaisesRegex(RuntimeError, 'not owned'):
                mac.verify_owner(Path('/tmp/Young Router.app'), 71, 12390)

    def test_port_owner_mismatch(self):
        with patch.object(mac, 'processes', return_value=[71]), patch.object(mac, 'output', return_value='p72\n'):
            with self.assertRaisesRegex(RuntimeError, 'not owned'):
                mac.verify_owner(Path('/tmp/Young Router.app'), 71, 12390)
