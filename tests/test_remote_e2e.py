import fcntl
import json
import os
import pty
import select
import signal
import struct
import subprocess
import tempfile
import termios
import threading
import time
import unittest
from pathlib import Path


TARGET = os.environ.get('RMUX_SSH_TARGET')
RMUX = Path(os.environ.get('RMUX_BIN', Path(__file__).resolve().parents[1] / 'target/debug/rmux'))


FIXTURE_DIR = os.environ.get('RMUX_FIXTURE_DIR')
FIXTURE_TARGET = TARGET == 'rmux-fixture' and bool(FIXTURE_DIR)


@unittest.skipUnless(FIXTURE_TARGET and os.environ.get('RMUX_FIXTURE_ISOLATED') == '1',
                     'requires the isolated loopback rmux SSH fixture')
class RemoteSessions(unittest.TestCase):
    """SSH acceptance tests for the isolated loopback fixture with shared local/remote files."""

    @classmethod
    def setUpClass(cls):
        if not RMUX.is_file():
            raise unittest.SkipTest(f'rmux binary not found: {RMUX} (set RMUX_BIN)')
        fixture = Path(FIXTURE_DIR).resolve()
        home = Path(os.environ.get('HOME', '')).resolve()
        fixture_home = fixture / 'home'
        if (fixture.parent != Path('/tmp') or not fixture.name.startswith('rmux-ssh-fixture.')
                or not fixture.is_dir() or home != fixture_home):
            raise unittest.SkipTest('fixture paths do not prove isolated SSH account/config')
        mounts = [line.split() for line in Path('/proc/mounts').read_text().splitlines()]
        if not any(len(parts) >= 3 and parts[1] == '/tmp' and parts[2] == 'tmpfs'
                   for parts in mounts):
            raise unittest.SkipTest('/tmp is not the fixture-private tmpfs')
        if (os.getpid() == 1
                or any(os.readlink(f'/proc/self/ns/{namespace}') != os.readlink(f'/proc/1/ns/{namespace}')
                       for namespace in ('mnt', 'net', 'pid'))):
            raise unittest.SkipTest('process is outside the fixture mount/PID/network namespaces')
        namespace_init = Path('/proc/1/cmdline').read_bytes().split(b'\0')
        if os.fsencode(fixture) not in namespace_init:
            raise unittest.SkipTest('PID namespace init does not belong to the fixture runner')
        links = subprocess.run(['ip', '-o', 'link', 'show'], text=True,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        names = [line.split(':', 2)[1].strip().split('@', 1)[0]
                 for line in links.stdout.splitlines() if ':' in line]
        if links.returncode or names != ['lo']:
            raise unittest.SkipTest('network namespace is not loopback-only')
        ssh_config = fixture_home / '.ssh' / 'config'
        effective = subprocess.run(['ssh', '-G', 'rmux-fixture'], text=True,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                   env=os.environ.copy())
        if effective.returncode:
            raise unittest.SkipTest(f'cannot inspect fixture SSH config: {effective.stderr}')
        options = {}
        for line in effective.stdout.splitlines():
            key, _, value = line.partition(' ')
            options.setdefault(key, []).append(value)
        expected_port = os.environ.get('RMUX_SSH_PORT')
        expected_identity = str(fixture / 'client_key')
        expected_hosts = str(fixture / 'known_hosts')
        required = {
            'hostname': ['127.0.0.1'],
            'port': [expected_port],
            'user': ['root'],
            'identitiesonly': ['yes'],
            'stricthostkeychecking': ['true'],
        }
        if (not ssh_config.is_file()
                or any(options.get(key) != values for key, values in required.items())
                or options.get('proxycommand') not in (None, [''], ['none'])
                or options.get('proxyjump') not in (None, [''], ['none'])
                or options.get('identityfile') != [expected_identity]
                or options.get('userknownhostsfile') != [expected_hosts]
                or options.get('globalknownhostsfile') != ['/dev/null']):
            raise unittest.SkipTest('effective SSH config is not the isolated fixture connection')
        public_key = (fixture / 'client_key.pub').read_text().strip()
        if (public_key != (fixture / 'authorized_keys').read_text().strip()
                or not (fixture / 'host_key').is_file()
                or not (fixture / 'known_hosts').is_file()):
            raise unittest.SkipTest('SSH identity or host key is not fixture-owned')
        expected_host_key = ' '.join((fixture / 'host_key.pub').read_text().split()[:2])
        known_hosts_entries = [line.split() for line in
                               (fixture / 'known_hosts').read_text().splitlines()
                               if line.strip() and not line.startswith('#')]
        if (not known_hosts_entries
                or ' '.join(known_hosts_entries[0][1:3]) != expected_host_key):
            raise unittest.SkipTest('known_hosts does not contain the fixture sshd host key')
        smoke = subprocess.run(['ssh', '-n', '-o', 'BatchMode=yes', '-o',
                                'ConnectTimeout=5', 'rmux-fixture', 'true'],
                               stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, env=os.environ.copy(), timeout=7)
        if smoke.returncode:
            raise unittest.SkipTest(f'fixture SSH connection failed: {smoke.stderr.decode(errors="replace")}')

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix='rmux-remote-test-', dir=FIXTURE_DIR)
        self.root = Path(self.tmp.name)
        self.runtime_tmp = tempfile.TemporaryDirectory(prefix='rmux-rt-', dir='/tmp')
        runtime = Path(self.runtime_tmp.name)
        config = self.root / 'config'
        config.mkdir()
        # Preserve HOME and the fixture's SSH config/identity; only local rmux's
        # mutable runtime/config locations are redirected into this test tempdir.
        self.env = dict(os.environ, XDG_RUNTIME_DIR=str(runtime),
                        XDG_CONFIG_HOME=str(config), TERM='xterm')
        self.clients = []
        self.remote_names = set()
        self.local_names = set()
        self.stopped_clients = set()
        self.pty_drainers = []

    def tearDown(self):
        for process, master in self.clients:
            self.disconnect(process)
            try:
                os.close(master)
            except OSError:
                pass
        remote = self.run_rmux('ls', TARGET, check=False)
        if remote.returncode == 0:
            live = set(remote.stdout.splitlines())
            for name in self.remote_names.intersection(live):
                self.run_rmux('kill', f'{TARGET}:{name}', check=False)
        for name in self.local_names:
            self.run_rmux('kill', name, check=False)
        for thread in self.pty_drainers:
            thread.join(timeout=1)
        self.runtime_tmp.cleanup()
        self.tmp.cleanup()

    def run_rmux(self, *args, check=True, timeout=15, env=None):
        result = subprocess.run([str(RMUX), *map(str, args)], env=env or self.env,
                                text=True, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, timeout=timeout)
        if check and result.returncode:
            self.fail(f'rmux {args!r} exited {result.returncode}: {result.stderr}')
        return result

    def start_pty(self, *args, rows=24, cols=80, env=None, controlling_terminal=False):
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, 0, 0))
        process = subprocess.Popen([str(RMUX), *map(str, args)], env=env or self.env,
                                   stdin=slave, stdout=slave, stderr=slave,
                                   start_new_session=True,
                                   preexec_fn=(lambda: fcntl.ioctl(slave, termios.TIOCSCTTY, 0))
                                   if controlling_terminal else None)
        os.close(slave)
        self.clients.append((process, master))
        return process, master

    def wait_pty_output(self, fd, expected, timeout=12):
        output = bytearray()
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            ready, _, _ = select.select([fd], [], [], .1)
            if ready:
                try:
                    output.extend(os.read(fd, 65536))
                except OSError:
                    break
                if expected in output:
                    return bytes(output)
        self.fail(f'PTY did not render {expected!r}')

    @staticmethod
    def _process_record(pid):
        try:
            fields = Path(f'/proc/{pid}/stat').read_text().rsplit(') ', 1)[1].split()
            return fields[19], fields[0]
        except (OSError, IndexError):
            return None

    @classmethod
    def _recorded_process_running(cls, pid, start_time):
        record = cls._process_record(pid)
        return record is not None and record[0] == start_time and record[1] != 'Z'

    def _stop_client(self, process):
        identity = id(process)
        if identity in self.stopped_clients:
            return
        if process.poll() is not None:
            self.stopped_clients.add(identity)
            return
        try:
            os.kill(process.pid, signal.SIGINT)
        except ProcessLookupError:
            pass
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=5)
        self.stopped_clients.add(identity)

    def disconnect_abruptly(self, process):
        identity = id(process)
        if identity in self.stopped_clients:
            return
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=5)
        self.stopped_clients.add(identity)

    def disconnect(self, process):
        self._stop_client(process)

    def drain_pty(self, fd):
        output = bytearray()
        output_lock = threading.Lock()

        def drain():
            while True:
                try:
                    ready, _, _ = select.select([fd], [], [], .1)
                    if ready:
                        chunk = os.read(fd, 65536)
                        if not chunk:
                            return
                        with output_lock:
                            output.extend(chunk)
                except (OSError, ValueError):
                    return

        thread = threading.Thread(target=drain, daemon=True)
        thread.start()
        self.pty_drainers.append(thread)
        return output, output_lock

    def wait_drained_pty_output(self, drained, expected, timeout=12):
        output, output_lock = drained
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with output_lock:
                if expected in output:
                    return bytes(output)
            time.sleep(.01)
        self.fail(f'PTY did not render {expected!r}')
    def fake_ssh_env(self, label, body):
        fake_bin = self.root / f'fake-ssh-{label}'
        fake_bin.mkdir()
        fake_ssh = fake_bin / 'ssh'
        fake_ssh.write_text('#!/usr/bin/env python3\n' + body)
        fake_ssh.chmod(0o755)
        return dict(self.env, PATH=f'{fake_bin}:{self.env.get("PATH", "")}')

    def test_remote_prediction_toggle_preserves_exact_pty_input(self):
        name = self.session_name('remote-prediction')
        self.assertNotIn(name, self.remote_ls(), 'prediction test name already exists remotely')
        capture = self.root / 'remote-pty-input'
        app = (
            "import os,select,tty,sys\n"
            "os.write(1,b'abcdef\\x1b[H')\n"
            "tty.setraw(0)\n"
            "while True:\n"
            "    ready,_,_=select.select([0],[],[],0.05)\n"
            "    if ready:\n"
            "        data=os.read(0,4096)\n"
            "        if not data: break\n"
            "        with open(sys.argv[1],'ab') as capture: capture.write(data)\n"
            "        if data == b'Z': os.write(1,b'\\r\\nREMOTE_Z_ACK\\r\\n')\n"
        )
        proc, terminal = self.start_pty(
            'new', f'{TARGET}:{name}', '--', 'python3', '-u', '-c', app,
            str(capture),
        )
        self.wait_for(lambda: name in self.remote_ls(), 'remote prediction session did not start')
        self.remote_names.add(name)
        self.wait_pty_output(terminal, b'abcdef')
        drained = self.drain_pty(terminal)

        # Compare normal-mode keys with prediction off and on. Neither path
        # may leak cursor-navigation input to the application's PTY.
        os.write(terminal, b'\x1b\x1b')
        time.sleep(.1)
        os.write(terminal, b'\x1bp')
        self.wait_drained_pty_output(drained, b'Predict off')
        time.sleep(.2)
        os.write(terminal, b'lh')
        time.sleep(.2)
        self.assertFalse(capture.exists(), 'prediction-off cursor keys reached the application PTY')
        os.write(terminal, b'\x1bp')
        self.wait_drained_pty_output(drained, b'Predict active')
        os.write(terminal, b'lh')
        time.sleep(.2)
        self.assertFalse(capture.exists(), 'prediction-on cursor keys reached the application PTY')

        # Verify Insert input reaches the remote PTY once and its response
        # reaches the attached client after both navigation modes.
        os.write(terminal, b'i')
        time.sleep(.1)
        os.write(terminal, b'Z')
        self.wait_for(lambda: capture.exists() and capture.read_bytes() == b'Z',
                      'remote Insert input was lost or duplicated on the PTY')
        self.wait_drained_pty_output(drained, b'REMOTE_Z_ACK')
        os.write(terminal, b'\x1b')
        self.disconnect(proc)

    def test_remote_vim_yank_uses_isolated_local_xclip(self):
        name = self.session_name('remote-clipboard')
        self.assertNotIn(name, self.remote_ls(), 'clipboard test name already exists remotely')
        bin_dir = self.root / 'bin'
        bin_dir.mkdir()
        log = self.root / 'xclip-calls'
        xclip = bin_dir / 'xclip'
        xclip.write_text(
            '#!/usr/bin/python3\nimport sys\n'
            f'open({str(log)!r}, "a").write(sys.argv[2] + ":" + '
            'sys.stdin.buffer.read().decode() + chr(10))\n'
        )
        xclip.chmod(0o755)
        client_env = dict(self.env, PATH=f'{bin_dir}:{self.env.get("PATH", "")}')
        proc, terminal = self.start_pty('new', f'{TARGET}:{name}', '--', 'sh', '-c',
                                        "printf 'hello world\\033[H'; sleep 30",
                                        env=client_env)
        self.wait_for(lambda: name in self.remote_ls(), 'remote clipboard session did not start')
        self.remote_names.add(name)
        self.wait_pty_output(terminal, b'hello world')
        os.write(terminal, b'\x1b\x1b')
        time.sleep(.2)
        os.write(terminal, b'yiw')
        self.wait_for(log.exists, 'remote Vim yank did not invoke local fake xclip')
        self.wait_for(lambda: len(log.read_text().splitlines()) >= 2,
                      'clipboard did not write both X selections')
        calls = log.read_text().splitlines()
        self.assertEqual(calls, ['clipboard:hello', 'primary:hello'])
        self.disconnect(proc)

    def wait_for(self, predicate, message, timeout=12):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if predicate():
                return
            time.sleep(.05)
        self.fail(message)

    def pty_size(self, path):
        try:
            rows, cols = path.read_text().split()
            return int(rows), int(cols)
        except (OSError, ValueError):
            return None

    def session_name(self, prefix):
        return f'{prefix}-{self.root.name[-8:]}'

    def remote_ls(self):
        return self.run_rmux('ls', TARGET).stdout.splitlines()

    def start_local_session(self, prefix):
        name = self.session_name(prefix)
        self.local_names.add(name)
        process, _ = self.start_pty('new', name, '--', 'sh', '-c',
                                    'while :; do sleep 1; done')
        self.wait_for(lambda: name in self.run_rmux('ls').stdout.splitlines(),
                      'local control session did not start')
        self.disconnect(process)
        return name


    def test_remote_new_passes_terminal_type_to_buffer(self):
        name = self.session_name('remote-term')
        self.assertNotIn(name, self.remote_ls())
        env = dict(self.env, TERM='xterm-256color')
        proc, terminal = self.start_pty(
            'new', f'{TARGET}:{name}', '--', 'sh', '-c',
            'clear || exit 42; printf "TERM=%s\\n" "$TERM"; while :; do sleep 1; done',
            env=env,
        )
        self.wait_for(lambda: name in self.remote_ls(), 'remote session did not start')
        self.remote_names.add(name)
        self.wait_pty_output(terminal, b'TERM=xterm-256color')
        self.assertIsNone(proc.poll(), 'remote session exited')
        self.disconnect(proc)

    def test_remote_detached_creation_without_tty_preserves_cwd_and_argv(self):
        name = self.session_name("detached 'quoted; $(echo nope)")
        remote = f'{TARGET}:{name}'
        self.assertNotIn(name, self.remote_ls())
        self.remote_names.add(name)
        cwd = self.root / "work dir 'quoted; $(echo nope)"
        cwd.mkdir()
        marker = self.root / 'detached argv.json'
        duplicate_marker = self.root / 'duplicate argv.json'
        arguments = ['', 'two words', '$HOME', "quote'\"; $(echo nope)", '雪',
                     '--detached', '--cwd', '--']
        script = (
            'import json,os,sys,time\n'
            'path = sys.argv[1]\n'
            'with open(path + ".tmp", "w") as out:\n'
            ' json.dump({"cwd": os.getcwd(), "argv": sys.argv[2:]}, out)\n'
            'os.replace(path + ".tmp", path)\n'
            'print("REMOTE_DETACHED_READY", flush=True)\n'
            'time.sleep(180)\n'
        )

        def create(output):
            return subprocess.run(
                [str(RMUX), 'new', remote, '--detached', '--cwd', str(cwd), '--',
                 'python3', '-u', '-c', script, str(output), *arguments],
                env=self.env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, text=True, timeout=15, start_new_session=True,
            )

        result = create(marker)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.wait_for(marker.exists, 'remote detached command did not start')
        self.assertEqual(json.loads(marker.read_text()), {'cwd': str(cwd), 'argv': arguments})
        self.assertIn(name, self.remote_ls())

        def remote_status():
            return json.loads(self.run_rmux('ctl', remote, 'status', '--json').stdout)

        status = remote_status()
        self.assertEqual(status['session'], name)
        self.assertEqual(status['attached_clients'], 0)
        duplicate = create(duplicate_marker)
        self.assertNotEqual(duplicate.returncode, 0)
        self.assertIn('session already exists', duplicate.stderr)
        self.assertFalse(duplicate_marker.exists())
        self.assertEqual(remote_status()['attached_clients'], 0)

        attached, terminal = self.start_pty('attach', remote)
        self.wait_pty_output(terminal, b'REMOTE_DETACHED_READY')
        self.wait_for(lambda: remote_status()['attached_clients'] == 1,
                      'remote detached session did not count the attached client')
        self.disconnect(attached)
        self.wait_for(lambda: remote_status()['attached_clients'] == 0,
                      'remote detached session did not survive client disconnect')
        self.assertIn(name, self.remote_ls())

    def test_remote_new_attach_persists_after_disconnect_and_kill(self):
        name = self.session_name('remote-persist')
        self.assertNotIn(name, self.remote_ls(), 'persistence test name already exists remotely')
        marker = f'ready-{name}'
        proc, _ = self.start_pty('new', f'{TARGET}:{name}', '--', 'sh', '-c',
                                 f'printf \"{marker}\\\\n\"; while :; do sleep 1; done')
        self.wait_for(lambda: name in self.remote_ls(), 'remote new did not create session')
        self.remote_names.add(name)
        self.disconnect_abruptly(proc)
        self.assertIn(name, self.remote_ls(), 'session ended with SSH client disconnect')

        attached, terminal = self.start_pty('attach', f'{TARGET}:{name}')
        self.wait_pty_output(terminal, marker.encode())
        self.disconnect(attached)
        result = self.run_rmux('kill', f'{TARGET}:{name}')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.wait_for(lambda: name not in self.remote_ls(), 'remote kill left session listed')

    def test_remote_new_and_ls_local_selectors_with_same_name_isolated(self):
        name = self.session_name('same-name')
        self.assertNotIn(name, self.remote_ls(), 'same-name test name already exists remotely')
        self.local_names.add(name)
        local, _ = self.start_pty('new', name, '--', 'sh', '-c', 'while :; do sleep 1; done')
        self.wait_for(lambda: name in self.run_rmux('ls').stdout.splitlines(),
                      'local session did not start')
        self.disconnect(local)

        remote, _ = self.start_pty('new', f'{TARGET}:{name}', '--', 'sh', '-c',
                                   'while :; do sleep 1; done')
        self.wait_for(lambda: name in self.remote_ls(), 'remote new did not create session')
        self.remote_names.add(name)
        self.disconnect(remote)
        self.assertEqual(self.run_rmux('ls').stdout.splitlines(), [name])
        for selector in ('local', 'localhost'):
            self.assertEqual(self.run_rmux('ls', selector).stdout.splitlines(), [name])
        self.assertEqual(self.remote_ls(), [name], 'same-name remote session was not isolated')

    def test_remote_ctl_status_attached_detached_and_session_isolation(self):
        name = self.session_name("ctl 'quoted; $(echo nope)")
        self.assertNotIn(name, self.remote_ls())
        self.local_names.add(name)
        local, _ = self.start_pty('new', name, '--', 'sh', '-c', 'while :; do sleep 1; done')
        self.wait_for(lambda: name in self.run_rmux('ls').stdout.splitlines(),
                      'local status session did not start')
        self.disconnect(local)

        remote, terminal = self.start_pty('new', f'{TARGET}:{name}', '--', 'sh', '-c',
                                          'while :; do sleep 1; done')
        self.drain_pty(terminal)
        self.wait_for(lambda: name in self.remote_ls(), 'remote status session did not start')
        self.remote_names.add(name)

        def remote_status():
            return json.loads(self.run_rmux('ctl', f'{TARGET}:{name}', 'status', '--json').stdout)

        self.wait_for(lambda: remote_status()['attached_clients'] == 1,
                      'remote attachment was not counted')
        attached = remote_status()
        self.assertEqual(attached['session'], name)
        self.assertEqual(attached['layout']['buffers'], [1])
        self.assertEqual(attached['layout']['buffer_names'], {'1': '1'})
        self.assertEqual(attached['layout']['tree'], {'kind': 'window', 'id': 1, 'buffer': 1})
        self.assertEqual(attached['layout']['focused_window'], 1)
        self.assertEqual(attached['layout']['active_buffer'], 1)
        local_status = json.loads(self.run_rmux('ctl', name, 'status', '--json').stdout)
        self.assertEqual(local_status['attached_clients'], 0)
        text = self.run_rmux('ctl', f'{TARGET}:{name}', 'status').stdout
        self.assertIn('Attached clients: 1\n', text)
        self.assertIn('window 1: buffer 1\n', text)

        only_local = self.start_local_session('ctl-only-local')
        missing = self.run_rmux('ctl', f'{TARGET}:{only_local}', 'status', '--json', check=False)
        self.assertNotEqual(missing.returncode, 0)
        self.assertEqual(missing.stdout, '')
        self.assertIn(only_local, missing.stderr)
        self.assertNotIn(only_local, self.remote_ls())
        self.assertIn(only_local, self.run_rmux('ls').stdout.splitlines())

        self.disconnect(remote)
        self.wait_for(lambda: remote_status()['attached_clients'] == 0,
                      'remote detachment was not counted')
        self.assertEqual(remote_status()['layout'], attached['layout'])

    def test_remote_ctl_actions_preserve_arguments_and_apply_batches_atomically(self):
        name = self.session_name('ctl-actions')
        self.assertNotIn(name, self.remote_ls())
        remote = f'{TARGET}:{name}'
        process, terminal = self.start_pty('new', remote, '--', 'sh', '-c', 'exec sleep 180')
        self.drain_pty(terminal)
        self.remote_names.add(name)
        self.wait_for(lambda: name in self.remote_ls(), 'remote control session did not start')

        def layout():
            return json.loads(self.run_rmux('ctl', remote, 'status', '--json').stdout)['layout']

        cwd = self.root / 'cwd ; literal'
        cwd.mkdir()
        marker = self.root / 'control argv.json'
        sentinel = self.root / 'control injection'
        arguments = ['space value', 'semi;colon', f'$(touch {sentinel})', 'quote\'"', '雪']
        label = "remote 雪 ' ; literal"
        script = ('import json,os,sys,time; '
                  'open(sys.argv[1],"w").write(json.dumps([os.getcwd(),*sys.argv[2:]])); '
                  'time.sleep(180)')
        created = self.run_rmux('ctl', remote, 'new-buffer', '--hidden', '--name', label,
                                '--cwd', cwd, '--', 'python3', '-c', script, marker, *arguments)
        self.assertEqual(created.stdout, '2\n')
        self.wait_for(lambda: marker.is_file() and marker.stat().st_size > 0,
                      'remote control command did not write its arguments')
        self.assertEqual(json.loads(marker.read_text()), [str(cwd), *arguments])
        self.assertFalse(sentinel.exists())
        self.assertEqual(layout()['tree'], {'kind': 'window', 'id': 1, 'buffer': 1})

        self.run_rmux('ctl', remote, 'move-buffer', '--buffer', '2', 'left', '0')
        self.assertEqual(layout()['buffers'], [2, 1])
        renamed = "renamed ' 雪"
        self.run_rmux('ctl', remote, 'rename-buffer', '--buffer', '2', renamed)
        self.run_rmux('ctl', remote, 'show-buffer', '--buffer', '2')
        self.assertEqual(self.run_rmux('ctl', remote, 'split-vertical', '--buffer', '1').stdout,
                         '2\n')
        self.assertEqual(self.run_rmux('ctl', remote, 'split-horizontal', '--window', '2',
                                       '--buffer', '2').stdout, '3\n')
        self.run_rmux('ctl', remote, 'focus-window', '--window', '1')
        self.run_rmux('ctl', remote, 'resize-window', '--window', '1', 'right', '--step', '20')
        self.assertEqual(layout()['tree']['ratio'], 70)
        self.run_rmux('ctl', remote, 'equalize-windows')
        balanced = layout()
        self.assertEqual((balanced['tree']['ratio'], balanced['tree']['second']['ratio']), (33, 50))
        self.run_rmux('ctl', remote, 'move-window', '--window', '1', 'right')
        moved = layout()
        self.assertNotEqual(moved['tree'], balanced['tree'])
        self.assertEqual(moved['buffer_names']['2'], renamed)

        failed = self.run_rmux('ctl', remote, 'close-window', '--window', '2', '999', check=False)
        self.assertNotEqual(failed.returncode, 0)
        self.assertEqual(failed.stdout, '')
        self.assertTrue(failed.stderr)
        self.assertNotIn('outcome unknown', failed.stderr)
        self.assertEqual(layout(), moved)
        self.run_rmux('ctl', remote, 'close-window', '--window', '2', '3', '--window', '2')
        self.assertEqual(layout()['tree'], {'kind': 'window', 'id': 1, 'buffer': 2})
        self.run_rmux('ctl', remote, 'close-buffer', '--name', renamed)
        self.assertEqual(layout()['buffers'], [1])
        closed = self.run_rmux('ctl', remote, 'close-buffer', '--buffer', '1')
        self.assertEqual((closed.returncode, closed.stdout), (0, ''))
        self.wait_for(lambda: name not in self.remote_ls(), 'last remote buffer did not close')
        self.disconnect(process)

    def test_remote_ctl_acknowledgement_is_authoritative_and_never_retried(self):
        name = self.session_name('ctl-ack')
        self.assertNotIn(name, self.remote_ls())
        remote = f'{TARGET}:{name}'
        process, terminal = self.start_pty('new', remote, '--', 'sh', '-c', 'exec sleep 180')
        self.drain_pty(terminal)
        self.remote_names.add(name)
        self.wait_for(lambda: name in self.remote_ls(), 'remote control session did not start')
        log = self.root / 'ssh-control-attempts'
        body = '\n'.join((
            'import json, os, subprocess, sys',
            'args = sys.argv[1:]',
            "if '-M' in args or '-O' in args:",
            "    os.execv('/usr/bin/ssh', ['/usr/bin/ssh', *args])",
            "result = subprocess.run(['/usr/bin/ssh', *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE)",
            f"with open({str(log)!r}, 'a') as log:",
            "    log.write(json.dumps([result.returncode, len(result.stdout)]) + '\\n')",
            "mode = os.environ['RMUX_TEST_ACK_MODE']",
            "if mode == 'complete': sys.stdout.buffer.write(result.stdout)",
            "elif mode == 'partial': sys.stdout.buffer.write(result.stdout[:-1])",
            'sys.stderr.buffer.write(result.stderr)',
            'raise SystemExit(255)',
        ))
        env = self.fake_ssh_env('acknowledgement', body)
        for expected, mode in enumerate(('complete', 'partial', 'missing'), 2):
            with self.subTest(mode=mode):
                result = self.run_rmux('ctl', remote, 'new-buffer', '--hidden',
                                       '--name', f'ack-{mode}', '--', 'sleep', '180',
                                       check=False, env=dict(env, RMUX_TEST_ACK_MODE=mode))
                if mode == 'complete':
                    self.assertEqual((result.returncode, result.stdout), (0, f'{expected}\n'),
                                     result.stderr)
                else:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(result.stdout, '')
                    self.assertIn('outcome unknown', result.stderr)
                    self.assertIn('not retried', result.stderr)
                status = json.loads(self.run_rmux('ctl', remote, 'status', '--json').stdout)
                self.assertEqual(status['layout']['buffers'], list(range(1, expected + 1)))
                self.assertEqual(status['layout']['buffer_names'][str(expected)], f'ack-{mode}')
                attempts = [json.loads(line) for line in log.read_text().splitlines()]
                self.assertEqual(len(attempts), expected - 1)
                self.assertTrue(all(status == 0 and size > 1 for status, size in attempts))
        self.disconnect(process)

    def test_remote_cwd_and_argv_metacharacters_are_not_shell_interpreted(self):
        name = self.session_name('remote-argv')
        self.assertNotIn(name, self.remote_ls(), 'argv test name already exists remotely')
        cwd = self.root / 'cwd ; literal'
        cwd.mkdir()
        marker = self.root / 'argv result ; literal'
        sentinel = self.root / 'should-not-exist'
        args = ['space value', 'semi;colon', '$(touch ' + str(sentinel) + ')', 'quote\'"']
        script = ('import json,os,sys; open(sys.argv[1],"w").write(json.dumps('
                 '[os.getcwd(),*sys.argv[2:]]))')
        proc, _ = self.start_pty('new', f'{TARGET}:{name}', '--cwd', cwd, '--',
                                 'python3', '-c', script, str(marker), *args)
        self.wait_for(marker.exists, 'remote command did not write argv marker')
        self.disconnect(proc)
        actual = json.loads(marker.read_text())
        self.assertEqual(actual, [str(cwd), *args])
        self.assertFalse(sentinel.exists(), 'argv metacharacters were interpreted by a shell')

    def test_remote_errors_do_not_fall_back_to_local_sessions(self):
        local_name = self.session_name('fallback-check')
        self.local_names.add(local_name)
        local, _ = self.start_pty('new', local_name, '--', 'sh', '-c', 'while :; do sleep 1; done')
        self.wait_for(lambda: local_name in self.run_rmux('ls').stdout.splitlines(),
                      'local control session did not start')
        self.disconnect(local)
        self.assertNotIn(local_name, self.remote_ls(), 'fallback test name exists remotely')
        fallback, terminal = self.start_pty('attach', f'{TARGET}:{local_name}')
        output = self.wait_pty_output(terminal, b'session does not exist')
        fallback.wait(timeout=5)
        self.assertNotEqual(fallback.returncode, 0,
                            'remote attach fell back to the same-named local session')
        self.assertIn(b'session does not exist', output)

        missing = self.run_rmux('attach', f'{TARGET}:not-present', check=False)
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn('not-present', missing.stderr)
        bad = self.run_rmux('attach', f'{TARGET}:bad/name', check=False)
        self.assertNotEqual(bad.returncode, 0)
        invalid = self.run_rmux('ls', TARGET, 'extra', check=False)
        self.assertNotEqual(invalid.returncode, 0)
        unreachable_env = dict(self.env, RMUX_SSH_TARGET='rmux-unreachable.invalid')
        unreachable = self.run_rmux('ls', 'rmux-unreachable.invalid', check=False,
                                    timeout=8, env=unreachable_env)
        self.assertNotEqual(unreachable.returncode, 0)
        self.assertEqual(self.run_rmux('ls').stdout.splitlines(), [local_name])

    def test_invalid_local_config_blocks_remote_new_without_remote_session(self):
        name = self.session_name('invalid-config')
        config = Path(self.env['XDG_CONFIG_HOME']) / 'rmux' / 'config.toml'
        config.parent.mkdir()
        config.write_text('\n'.join(('[resize]', 'step_percent = 0', '')))
        result = self.run_rmux('new', f'{TARGET}:{name}', '--', 'sh', '-c', 'true',
                               check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('resize.step_percent', result.stderr)
        self.assertNotIn(name, self.remote_ls(), 'invalid local config created remote session')
        self.assertEqual(self.run_rmux('ls').returncode, 0)

    def test_ssh_authentication_rejection_does_not_touch_local_session(self):
        local_name = self.start_local_session('auth-reject-local')
        body = '\n'.join((
            'import sys',
            "print('Permission denied (publickey).', file=sys.stderr)",
            'raise SystemExit(255)',
        ))
        env = self.fake_ssh_env('auth-reject', body)
        result = self.run_rmux('ls', TARGET, check=False, env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Permission denied', result.stderr)
        self.assertEqual(self.run_rmux('ls').stdout.splitlines(), [local_name])

    def test_forwarding_denial_does_not_fall_back_to_local_name(self):
        local_name = self.start_local_session('forward-denied-local')
        body = '\n'.join((
            'import pathlib, sys, time',
            'args = sys.argv[1:]',
            "if '-M' in args:",
            "    pathlib.Path(args[args.index('-S') + 1]).write_text('master')",
            '    while True: time.sleep(10)',
            "if '-O' in args:",
            "    if args[args.index('-O') + 1] == 'forward':",
            "        print('administratively prohibited: forwarding disabled', file=sys.stderr)",
            '        raise SystemExit(255)',
            '    raise SystemExit(0)',
            "print('/run/user/0/rmux-v2/sessions/fake.sock')",
        ))
        env = self.fake_ssh_env('forward-denied', body)
        process, terminal = self.start_pty('new', f'{TARGET}:{local_name}', '--',
                                           'sh', '-c', 'true', env=env)
        output = self.wait_pty_output(terminal, f'rmux ls {TARGET}'.encode())
        process.wait(timeout=5)
        self.assertNotEqual(process.returncode, 0)
        self.assertIn(b'forwarding', output.lower())
        self.assertIn(b'may exist', output)
        self.assertIn(b'administratively prohibited', output)
        self.assertIn(f'rmux ls {TARGET}'.encode(), output)
        self.assertEqual(self.run_rmux('ls').stdout.splitlines(), [local_name])

    def test_missing_remote_rmux_does_not_fall_back_to_local_sessions(self):
        local_name = self.start_local_session('remote-binary-local')
        body = '\n'.join((
            'import pathlib, sys, time',
            'args = sys.argv[1:]',
            "if '-M' in args:",
            "    pathlib.Path(args[args.index('-S') + 1]).write_text('master')",
            '    while True: time.sleep(10)',
            "if '-O' in args:",
            '    raise SystemExit(0)',
            "print('sh: rmux: not found', file=sys.stderr)",
            'raise SystemExit(127)',
        ))
        env = self.fake_ssh_env('missing-rmux', body)
        result = self.run_rmux('ls', TARGET, check=False, env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('rmux: not found', result.stderr)
        self.assertEqual(self.run_rmux('ls').stdout.splitlines(), [local_name])

    def test_sigint_during_ssh_authentication_cleans_owned_child_and_directory(self):
        local_name = self.start_local_session('auth-local')
        fake_bin = self.root / 'fake-bin'
        fake_bin.mkdir()
        child_info_file = self.root / 'fake-ssh-info'
        fake_ssh = fake_bin / 'ssh'
        fake_ssh.write_text(
            '#!/usr/bin/env python3\n'
            'import json, os, sys, time\n'
            'args = sys.argv[1:]\n'
            'if \"-O\" in args:\n'
            '    raise SystemExit(0)\n'
            'stat = open(\"/proc/self/stat\").read().rsplit(\") \", 1)[1].split()\n'
            'control = args[args.index(\"-S\") + 1]\n'
            f'open({str(child_info_file)!r}, \"w\").write(json.dumps([os.getpid(), stat[19], control]))\n'
            'print(\"Password: \", flush=True)\n'
            'while True: time.sleep(10)\n'
        )
        fake_ssh.chmod(0o755)
        child_env = dict(self.env, PATH=f'{fake_bin}:{self.env.get("PATH", "")}')
        proc, terminal = self.start_pty('ls', TARGET, env=child_env)
        self.wait_pty_output(terminal, b'Password:')
        self.wait_for(child_info_file.exists, 'fake SSH child did not start')
        child_pid, start_time, control_path = json.loads(child_info_file.read_text())
        control_dir = Path(control_path).parent
        self.wait_for(control_dir.is_dir, 'SSH control directory was not created')
        self.assertEqual(self.run_rmux('ls').stdout.splitlines(), [local_name])

        os.kill(proc.pid, signal.SIGINT)
        proc.wait(timeout=5)
        self.stopped_clients.add(id(proc))
        self.assertNotEqual(proc.returncode, 0, 'interrupted remote command reported success')
        self.assertFalse(self._recorded_process_running(child_pid, start_time),
                         'cancelled invocation left its recorded SSH child running')
        self.assertFalse(control_dir.exists(),
                         'cancelled invocation left its SSH control directory')
        self.assertEqual(self.run_rmux('ls').stdout.splitlines(), [local_name],
                         'authentication cancellation touched local sessions')

    def test_remote_split_is_shared_and_terminal_resize_reaches_pty(self):
        name = self.session_name('remote-resize')
        self.assertNotIn(name, self.remote_ls(), 'resize test name already exists remotely')
        size_file = self.root / 'terminal-size'
        debug_log = self.root / 'debug.log'
        client_env = dict(self.env, RMUX_DEBUG_LOG=str(debug_log))
        proc, _ = self.start_pty('new', f'{TARGET}:{name}', '--', 'sh', '-c',
                                 f'printf \"shared-ready\\\\n\"; while :; do stty size > {size_file!s}; sleep .1; done',
                                 rows=26, cols=90, env=client_env, controlling_terminal=True)
        try:
            self.wait_for(lambda: self.pty_size(size_file) == (25, 90),
                          'remote command did not receive initial pane dimensions')
        except AssertionError:
            logs = debug_log.read_text() if debug_log.exists() else ''
            self.fail(f'initial PTY size was {self.pty_size(size_file)!r}; client={proc.poll()}; logs={logs}')
        self.assertIn(name, self.remote_ls(), 'resize test remote session was not created')
        self.remote_names.add(name)
        attached, master = self.start_pty('attach', f'{TARGET}:{name}', rows=26, cols=90,
                                          env=client_env, controlling_terminal=True)
        self.wait_pty_output(master, b'shared-ready')
        self.assertIsNone(attached.poll(), 'second remote client exited before interaction')
        self.drain_pty(master)
        os.write(master, b'\x1bv')
        try:
            self.wait_for(lambda: (size := self.pty_size(size_file)) is not None
                          and size[0] == 25 and 30 < size[1] < 90,
                          'split from the second client did not resize the shared remote pane')
        except AssertionError:
            self.fail(f'split did not resize remote PTY; observed {self.pty_size(size_file)!r}')
        before_resize = self.pty_size(size_file)
        self.assertIsNotNone(before_resize, 'remote pane dimensions unavailable before resize')
        self.disconnect(proc)
        time.sleep(.3)  # allow the SSH forward to close and the server to reap its client
        self.assertIn(name, self.remote_ls(), 'remote session ended when first client disconnected')
        self.assertIsNone(attached.poll(), 'second client ended when first client disconnected')
        self.assertIsNotNone(self.pty_size(size_file), 'remote command stopped updating after first disconnect')
        fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack('HHHH', 31, 101, 0, 0))
        actual_size = struct.unpack('HHHH', fcntl.ioctl(master, termios.TIOCGWINSZ, b'\0' * 8))
        self.assertEqual(actual_size[:2], (31, 101), 'test PTY did not accept resize ioctl')
        os.kill(attached.pid, signal.SIGWINCH)
        try:
            self.wait_for(lambda: (size := self.pty_size(size_file)) is not None
                          and size[0] == 30 and before_resize[1] < size[1] < 101,
                          'resizing the attached client did not reach the split remote PTY')
        except AssertionError:
            logs = debug_log.read_text() if debug_log.exists() else ''
            self.fail(f'resized split PTY had unexpected size {self.pty_size(size_file)!r}; logs={logs}')
        self.disconnect(attached)


if __name__ == '__main__':
    unittest.main()
