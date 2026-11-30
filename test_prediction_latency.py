import signal

import asyncio
import fcntl
import json
import os
import pty
import re
import select
import socket
import struct
import shutil
import subprocess
import sys
import tempfile
import termios
import threading
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent
RMUX = ROOT / "target" / "debug" / "rmux"
sys.path.insert(0, str(ROOT / "scripts"))
import relay_core
from relay_core import DirectionGate, UnixStreamRelay

INPUT_SYNC = 21
VIM_STATE = 7
INITIAL_CHECKPOINT = 24
ROW_CHECKPOINT = 31
ROW_UPDATE = 32
YANK = 8
INPUT_ACK = 9


class CursorTerminal:
    """Track cursor positions exposed by completed, visible terminal redraws."""

    _csi = re.compile(rb"\x1b\[([0-?]*)([ -/]*)?([@-~])")

    def __init__(self):
        self.data = bytearray()
        self.row = None
        self.col = None
        self.visible = True
        self.cursor_events = []
        self._seen_cursor_sequences = set()

    def feed(self, data):
        self.data.extend(data)
        for match in self._csi.finditer(self.data):
            if match.end() in self._seen_cursor_sequences:
                continue
            self._seen_cursor_sequences.add(match.end())
            params, _, final = match.groups()
            if final in (b"H", b"f"):
                values = params.split(b";")
                try:
                    self.row = int(values[0]) if values[0] else 1
                    self.col = int(values[1]) if len(values) > 1 and values[1] else 1
                except ValueError:
                    continue
                if self.visible:
                    self.cursor_events.append((self.row - 1, self.col - 1))
            elif params == b"?25" and final in (b"h", b"l"):
                self.visible = final == b"h"
                if self.visible and self.row is not None and self.col is not None:
                    self.cursor_events.append((self.row - 1, self.col - 1))

    def column(self):
        return None if not self.cursor_events else self.cursor_events[-1][1]


class RelayThread:
    """Run the asyncio relay on its own loop and apply gates synchronously."""

    def __init__(self, listen_path, upstream_path):
        self.loop = asyncio.new_event_loop()
        self.ready = threading.Event()
        self.stopped = None
        self.error = None
        self.s2c = DirectionGate()
        self.observed_lock = threading.Lock()
        self.client_bytes = bytearray()
        self.server_bytes = bytearray()
        self.server_forwarded_bytes = bytearray()
        self.pause_after_server_bytes = None
        self.pause_reached = threading.Event()
        self.relay = UnixStreamRelay(
            listen_path, upstream_path, server_to_client_gate=self.s2c,
            client_to_server_observer=lambda data: self._observe(self.client_bytes, data),
            server_to_client_observer=lambda data: self._observe(self.server_bytes, data),
            server_to_client_forwarded_observer=self._observe_forwarded,
        )
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()
        if not self.ready.wait(5):
            raise RuntimeError("relay did not become ready")
        if self.error:
            raise self.error

    def _observe(self, destination, data):
        with self.observed_lock:
            destination.extend(data)

    def _observe_forwarded(self, data):
        pause = False
        with self.observed_lock:
            self.server_forwarded_bytes.extend(data)
            if self.pause_after_server_bytes is not None:
                self.pause_after_server_bytes -= len(data)
                if self.pause_after_server_bytes <= 0:
                    self.pause_after_server_bytes = None
                    pause = True
        if pause:
            self.s2c.close()
            self.pause_reached.set()

    def pause_after_next_server_bytes(self, count):
        self.pause_reached.clear()
        with self.observed_lock:
            self.pause_after_server_bytes = count

    def wait_for_server_pause(self):
        if not self.pause_reached.wait(3):
            raise RuntimeError("server-to-client relay did not reach the mid-frame gate")

    @staticmethod
    def _frames(data):
        frames = []
        offset = 0
        while offset < len(data):
            if data[offset] == ord("{"):
                newline = data.find(b"\n", offset)
                if newline < 0:
                    break
                offset = newline + 1
                continue
            if len(data) - offset < 5:
                break
            kind = data[offset]
            length = int.from_bytes(data[offset + 1:offset + 5], "big")
            end = offset + 5 + length
            if end > len(data):
                break
            frames.append((kind, bytes(data[offset + 5:end])))
            offset = end
        return frames

    def trailing_server_frame_bytes(self):
        with self.observed_lock:
            data = bytes(self.server_forwarded_bytes)
        offset = 0
        while offset < len(data):
            if data[offset] == ord("{"):
                newline = data.find(b"\n", offset)
                if newline < 0:
                    return len(data) - offset
                offset = newline + 1
                continue
            if len(data) - offset < 5:
                return len(data) - offset
            length = int.from_bytes(data[offset + 1:offset + 5], "big")
            end = offset + 5 + length
            if end > len(data):
                return len(data) - offset
            offset = end
        return 0

    def wait_for_server_drain(self):
        deadline = time.monotonic() + 2
        quiet_since = None
        previous_size = None
        while time.monotonic() < deadline:
            with self.observed_lock:
                received = len(self.server_bytes)
                forwarded = len(self.server_forwarded_bytes)
            now = time.monotonic()
            if received == forwarded and received == previous_size:
                quiet_since = quiet_since or now
                if now - quiet_since >= 0.03:
                    return
            else:
                quiet_since = None
            previous_size = received if received == forwarded else None
            time.sleep(0.005)
        raise RuntimeError("server-to-client relay did not reach a frame boundary")

    def attach_request_count(self):
        with self.observed_lock:
            client = bytes(self.client_bytes)
        return len(re.findall(rb'"op"\s*:\s*"attach"', client))

    def history_fetches(self):
        with self.observed_lock:
            client = bytes(self.client_bytes)
            server = bytes(self.server_bytes)
        requests = {
            int.from_bytes(payload[28:36], "big"): {
                "buffer": int.from_bytes(payload[0:8], "big"),
                "epoch": int.from_bytes(payload[8:16], "big"),
                "start": int.from_bytes(payload[16:24], "big"),
                "count": int.from_bytes(payload[24:28], "big"),
            }
            for kind, payload in self._frames(client)
            if kind == 34 and len(payload) == 36
        }
        response_parts = {}
        for kind, payload in self._frames(server):
            if kind != 35:
                continue
            try:
                decoded = json.loads(payload)
            except (UnicodeDecodeError, json.JSONDecodeError):
                continue
            request_id = decoded.get("request_id")
            if not isinstance(request_id, int):
                continue
            previous = response_parts.get(request_id)
            if previous is None:
                response_parts[request_id] = decoded
                continue
            if (decoded.get("buffer") != previous.get("buffer")
                    or decoded.get("epoch") != previous.get("epoch")):
                continue
            rows = {
                row["i"]: row
                for row in (*previous.get("rows", []), *decoded.get("rows", []))
                if isinstance(row, dict) and isinstance(row.get("i"), int)
            }
            merged = dict(previous)
            merged["start"] = min(previous.get("start", 0), decoded.get("start", 0))
            merged["rows"] = [rows[row_id] for row_id in sorted(rows)]
            response_parts[request_id] = merged
        return requests, response_parts

    @staticmethod
    def matching_history_responses(requests, responses):
        matched = {}
        for request_id, request in requests.items():
            response = responses.get(request_id)
            if response is None:
                continue
            start = response.get("start")
            rows = response.get("rows")
            row_ids = [row.get("i") for row in rows] if isinstance(rows, list) else None
            if (response.get("buffer") != request["buffer"]
                    or response.get("epoch") != request["epoch"]
                    or not isinstance(start, int)
                    or not isinstance(rows, list)
                    or row_ids != list(range(start, start + len(rows)))
                    or start < request["start"]
                    or start > request["start"] + request["count"]
                    or start + len(rows) > request["start"] + request["count"]):
                continue
            matched[request_id] = response
        return matched
    def trace_summary(self):
        with self.observed_lock:
            client = bytes(self.client_bytes)
            server = bytes(self.server_bytes)
        return (
            f"client_bytes={len(client)}, client_head={client[:16].hex()}, "
            f"server_bytes={len(server)}, server_head={server[:16].hex()}, "
            f"client_frames={[(kind, len(payload)) for kind, payload in self._frames(client)]}, "
            f"server_frames={[(kind, len(payload)) for kind, payload in self._frames(server)]}"
        )

    def _run(self):
        asyncio.set_event_loop(self.loop)

        async def serve():
            self.stopped = asyncio.Event()
            try:
                await self.relay.start()
            except BaseException as error:
                self.error = error
                self.ready.set()
                return
            self.ready.set()
            await self.stopped.wait()
            await self.relay.close()

        self.loop.run_until_complete(serve())
        self.loop.close()

    def gate(self, opened):
        callback = self.s2c.open if opened else self.s2c.close
        applied = threading.Event()

        def update():
            callback()
            applied.set()

        self.loop.call_soon_threadsafe(update)
        if not applied.wait(2):
            raise RuntimeError("relay gate change was not applied")

    def close(self):
        self.loop.call_soon_threadsafe(self.stopped.set)
        self.thread.join(timeout=5)
        if self.thread.is_alive():
            raise RuntimeError("relay thread did not stop")


class PredictionLatency(unittest.TestCase):
    """Exercise prediction through a real rmux attach and gated Unix relay."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="rmux-prediction-")
        self.root = Path(self.tmp.name)
        self.server_runtime = self.root / "server-runtime"
        self.client_runtime = self.root / "client-runtime"
        for runtime in (self.server_runtime, self.client_runtime):
            (runtime / "rmux-v2" / "sessions").mkdir(parents=True, mode=0o700)
        config = self.root / "config"
        config.mkdir()
        self.env = dict(os.environ, XDG_RUNTIME_DIR=str(self.server_runtime),
                        XDG_CONFIG_HOME=str(config), HOME=str(self.root), TERM="xterm")
        self.client_env = dict(self.env, XDG_RUNTIME_DIR=str(self.client_runtime))
        self.clipboard_log = self.root / "clipboard-writes.jsonl"
        fake_bin = self.root / "fake-bin"
        fake_bin.mkdir()
        fake_xclip = fake_bin / "xclip"
        fake_xclip.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "payload = sys.stdin.buffer.read()\n"
            "with open(os.environ['RMUX_CLIPBOARD_LOG'], 'a', encoding='utf-8') as log:\n"
            "    log.write(json.dumps({'args': sys.argv[1:], 'payload': payload.decode()}) + '\\n')\n"
        )
        fake_xclip.chmod(0o700)
        self.client_env["PATH"] = str(fake_bin) + os.pathsep + self.client_env.get("PATH", "")
        self.client_env["RMUX_CLIPBOARD_LOG"] = str(self.clipboard_log)
        self.name = f"predict-{os.getpid()}"
        self.ready_file = self.root / "app-ready"
        self.output_trigger = self.root / "emit-output"
        self.reset_trigger = self.root / "reset-history"
        self.capture = self.root / "pty-input"
        self.resize_seen = self.root / "app-resized"
        self.processes = []
        self.fds = []
        self.output_bytes = 0
        self.controls = []
        self.states = {}
        self.control_responses = []
        self.yanks = []
        self.checkpoints = []
        self.row_frames = []
        self.vim_state_update_count = 0
        self.acks = set()
        self.condition = threading.Condition()
        self.terminal = CursorTerminal()
        self.relay = None
        self.reader_threads = []
        self.nvim_path = shutil.which("nvim")
        self.nvim_socket = self.root / "nvim.sock"
        self.nvim_init = self.root / "nvim-init.lua"
        if self._testMethodName == "test_app_controlled_neovim_gates_prediction_and_forwards_once":
            if not self.nvim_path:
                self.skipTest("Neovim is required for app-control acceptance")
            self.nvim_init.write_text(
                "vim.opt.swapfile = false\n"
                "vim.api.nvim_create_autocmd('VimEnter', { callback = function()\n"
                "  vim.api.nvim_buf_set_lines(0, 0, -1, false, {'abcdef'})\n"
                "  vim.api.nvim_win_set_cursor(0, {1, 0})\n"
                f"  vim.fn.writefile({{ 'ready' }}, {str(self.ready_file)!r})\n"
                "  vim.api.nvim_create_user_command('RmuxAcquire', function()\n"
                "    io.stdout:write('\\27]777;rmux-app;acquire;' .. vim.fn.getpid() .. '\\7')\n"
                "    io.stdout:flush()\n"
                "  end, {})\n"
                "end })\n"
                "vim.api.nvim_create_autocmd('VimLeavePre', { callback = function()\n"
                "  io.stdout:write('\\27]777;rmux-app;release;' .. vim.fn.getpid() .. '\\7')\n"
                "  io.stdout:flush()\n"
                "end })\n"
            )
        self.previous_relay_chunk_size = relay_core._CHUNK_SIZE
        if self._testMethodName == "test_prediction_and_reconciliation_over_gated_real_attach":
            relay_core._CHUNK_SIZE = 5

        self._start_session()

    def _start_session(self):
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        if self._testMethodName in (
            "test_search_with_incomplete_retained_history_stays_authoritative",
            "test_truncated_cached_history_falls_back_then_recovers",
        ):
            history = b"".join(f"HISTORY-{row:03d}\r\n".encode() for row in range(64))
            initial_output = history + b"\x1b[2J\x1b[Habcdef\x1b[H"
        else:
            initial_output = b"abcdef\x1b[H"
        if self._testMethodName == "test_history_reset_during_pending_prediction_falls_back_and_recovers":
            trigger_action = (
                f"  os.unlink({str(self.output_trigger)!r}); "
                "  [print('TRUNCATION-%04d' % i, flush=True) "
                "for i in range(2100)]\\n"
            )
        elif self._testMethodName == "test_lazy_history_prediction_fetches_once_and_reconciles":
            trigger_action = (
                f"  os.unlink({str(self.output_trigger)!r}); "
                "  [print('HISTORY-%03d' % i, flush=True) for i in range(64)]\\n"
            )
        elif self._testMethodName in (
            "test_complete_cached_viewport_predicts_j_before_reply",
            "test_complete_cached_viewport_predicts_k_before_reply",
        ):
            trigger_action = (
                f"  os.unlink({str(self.output_trigger)!r}); "
                "  [os.write(1, ('OUTPUT-%04d\\\\r\\\\n' % i).encode()) "
                "for i in range(512)]\\n"
            )
        else:
            trigger_action = (
                f"  os.unlink({str(self.output_trigger)!r}); "
                "  [print('OUTPUT-%04d' % i, flush=True) for i in range(512)]\\n"
            )
        app = (
            "import os,select,tty,signal; "
            f"os.write(1,{initial_output!r}); tty.setraw(0); "
            f"signal.signal(signal.SIGWINCH,lambda *_: open({str(self.resize_seen)!r},'w').write('resized')); "
            f"open({str(self.ready_file)!r},'w').close(); "
            "exec(\"while True:\\n"
            " r,_,_=select.select([0],[],[],0.05)\\n"
            f" if os.path.exists({str(self.output_trigger)!r}):\\n"
            f"{trigger_action}"
            f" if os.path.exists({str(self.reset_trigger)!r}):\\n"
            f"  os.unlink({str(self.reset_trigger)!r}); os.write(1,b'\\\\x1b[3J\\\\x1b[1;2H')\\n"
            " if r:\\n"
            "  d=os.read(0,4096)\\n"
            f"  open({str(self.capture)!r},'ab').write(d)\")"
        )
        if self._testMethodName == "test_app_controlled_neovim_gates_prediction_and_forwards_once":
            command = [self.nvim_path, "--clean", "-u", str(self.nvim_init),
                       "--listen", str(self.nvim_socket)]
        else:
            command = ["python3", "-u", "-c", app]
        try:
            process = subprocess.Popen(
                [str(RMUX), "new", self.name, "--", *command],
                env=self.env, stdin=slave, stdout=slave, stderr=slave,
                start_new_session=True,
            )
        finally:
            os.close(slave)
        self.processes.append(process)
        self.fds.append(master)
        self._start_reader(master, self._drain)
        self.wait_for(lambda: self.ready_file.exists(), "PTY application did not start")
        server_socket = self.server_runtime / "rmux-v2" / "sessions" / f"{self.name}.sock"
        self.wait_for(lambda: server_socket.exists(), "rmux session socket did not appear")

        relay_socket = self.client_runtime / "rmux-v2" / "sessions" / f"{self.name}.sock"
        self.relay = RelayThread(relay_socket, server_socket)
        self.observer = self.attach_control(self.server_runtime)
        self.wait_for(lambda: bool(self.states), "observer received no Vim state")
        if self._testMethodName != "test_app_controlled_neovim_gates_prediction_and_forwards_once":
            self.direct_input(1, b"\x1b\x1b")
            self.acks.clear()
            self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                          "control input did not establish a Normal baseline")
        self.target, self.target_fd = self._start_client(
            "attach", self.name, env=self.client_env, capture_terminal=True
        )
        self.wait_for(lambda: self.terminal.column() is not None,
                      "target PTY did not render an absolute cursor position")
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "initial rendered cursor disagrees with Vim state")

    def _start_reader(self, fd, reader, *args):
        thread = threading.Thread(target=reader, args=(fd, *args), daemon=True)
        thread.start()
        self.reader_threads.append(thread)

    @staticmethod
    def _drain(fd):
        while True:
            try:
                if not os.read(fd, 65536):
                    return
            except OSError:
                return

    def _read_target_terminal(self, fd, terminal):
        while True:
            try:
                data = os.read(fd, 65536)
                if not data:
                    return
                with self.condition:
                    terminal.feed(data)
                    self.output_bytes += len(data)
                    self.condition.notify_all()
            except OSError:
                return

    def _start_client(self, *args, env, capture_terminal=False, terminal=None):
        master, slave = pty.openpty()
        rows = 26 if self._testMethodName == "test_lazy_history_prediction_fetches_once_and_reconciles" else 24
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, 80, 0, 0))
        process = subprocess.Popen([str(RMUX), *args], env=env,
                                   stdin=slave, stdout=slave, stderr=slave,
                                   start_new_session=True)
        os.close(slave)
        self.processes.append(process)
        self.fds.append(master)
        reader = self._read_target_terminal if capture_terminal else self._drain
        reader_args = (terminal or self.terminal,) if capture_terminal else ()
        self._start_reader(master, reader, *reader_args)
        return process, master

    def attach_control(self, runtime, **capabilities):
        path = runtime / "rmux-v2" / "sessions" / f"{self.name}.sock"
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(8)
        sock.connect(str(path))
        rows = 26 if self._testMethodName == "test_lazy_history_prediction_fetches_once_and_reconciles" else 24
        request = {"op": "attach", "name": self.name, "rows": rows,
                   "cols": 80, "resize_step": 5, **capabilities}
        sock.sendall(json.dumps(request).encode() + b"\n")
        response = json.loads(self._readline(sock))
        self.assertTrue(response["ok"])
        self.control_responses.append(response)
        self.controls.append(sock)
        self._start_reader(sock.fileno(), self._read_control, sock)
        return sock

    @staticmethod
    def _readline(sock):
        data = bytearray()
        while not data.endswith(b"\n"):
            part = sock.recv(1)
            if not part:
                raise EOFError("session closed before attach response")
            data.extend(part)
        return bytes(data)

    @staticmethod
    def _read_exact(sock, size):
        data = bytearray()
        while len(data) < size:
            part = sock.recv(size - len(data))
            if not part:
                raise EOFError("session closed during frame")
            data.extend(part)
        return bytes(data)

    @classmethod
    def _read_frame(cls, sock):
        header = cls._read_exact(sock, 5)
        return header[0], cls._read_exact(sock, int.from_bytes(header[1:], "big"))

    @staticmethod
    def _send_frame(sock, kind, payload):
        sock.sendall(bytes([kind]) + len(payload).to_bytes(4, "big") + payload)

    def _read_control(self, _fd, sock):
        try:
            while True:
                kind, payload = self._read_frame(sock)
                with self.condition:
                    if kind == VIM_STATE:
                        state = json.loads(payload)
                        self.states[state["buffer"]] = state
                        self.vim_state_update_count += 1
                    elif kind == INITIAL_CHECKPOINT:
                        self.checkpoints.append(json.loads(payload))
                    elif kind in (ROW_CHECKPOINT, ROW_UPDATE):
                        self.row_frames.append(kind)
                    elif kind == YANK:
                        self.yanks.append(payload)
                    elif kind == INPUT_ACK and len(payload) in (8, 16):
                        self.acks.add(int.from_bytes(payload[:8], "big"))
                    self.condition.notify_all()
        except (OSError, EOFError):
            return

    def observer_state_update_count(self):
        with self.condition:
            return self.vim_state_update_count

    def latest_state(self):
        return next(iter(self.states.values()), {})

    def wait_for(self, predicate, message, timeout=8):
        deadline = time.monotonic() + timeout
        with self.condition:
            while not predicate():
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    self.fail(message)
                self.condition.wait(min(remaining, 0.05))

    def target_input(self, data):
        os.write(self.target_fd, data)

    def direct_input(self, sequence, data):
        with self.condition:
            self.acks.discard(sequence)
        self._send_frame(self.observer, INPUT_SYNC,
                         sequence.to_bytes(8, "big") + data)
        self.wait_for(lambda: sequence in self.acks,
                      f"direct input sequence {sequence} was not acknowledged")

    def set_gate(self, opened):
        self.relay.gate(opened)

    def assert_cursor(self, column):
        self.assertEqual(self.terminal.column(), column,
                         f"rendered cursor column was {self.terminal.column()}, expected {column}")

    def tearDown(self):
        for sock in self.controls:
            try:
                sock.close()
            except OSError:
                pass
        if self.relay:
            self.relay.close()
        relay_core._CHUNK_SIZE = self.previous_relay_chunk_size

        for process in self.processes:
            if process.poll() is None:
                process.terminate()
            try:
                process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
        for fd in self.fds:
            try:
                os.close(fd)
            except OSError:
                pass
        subprocess.run([str(RMUX), "kill", self.name], env=self.env,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5)
        self.tmp.cleanup()

    def test_prediction_and_reconciliation_over_gated_real_attach(self):
        # Disabled: server state advances while this client's terminal is gated.
        self.set_gate(False)
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 1,
                      "server did not process prediction-disabled cursor input")
        self.assert_cursor(0)
        self.set_gate(True)
        self.wait_for(lambda: self.terminal.column() == 1,
                      "disabled prediction did not render authoritative cursor")

        # Enable prediction and let its checkpoint/reconciliation complete ungated.
        self.target_input(b"\x1bp")
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 2,
                      "server did not process the post-toggle cursor input")
        self.wait_for(lambda: self.terminal.column() == 2,
                      "post-toggle cursor input did not render")
        self.target_input(b"h")
        self.target_input(b"h")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 0,
                      "cursor did not return to column zero after enabling")
        self.wait_for(lambda: self.terminal.column() == 0,
                      "cursor return to zero did not render")

        # The first gated move must appear before the server can confirm it.
        self.set_gate(False)
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 1,
                      "server did not process predicted cursor input")
        self.wait_for(lambda: self.terminal.column() == 1,
                      "prediction did not move the real terminal cursor before confirmation")
        # A matching checkpoint may redraw the cursor, but must not visibly
        # rewind it while confirming the optimistic move.
        confirmation_start = len(self.terminal.cursor_events)
        self.set_gate(True)
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 2,
                      "follow-up input did not confirm the prior prediction")
        self.wait_for(lambda: self.terminal.column() == 2,
                      "cursor did not remain stable through confirmation")
        confirmation_columns = [
            col for _, col in self.terminal.cursor_events[confirmation_start:]
        ]
        self.assertTrue(confirmation_columns, "confirmation produced no cursor output")
        self.assertEqual(confirmation_columns, sorted(confirmation_columns),
                         "matching confirmation visibly rewound the cursor")

        self.target_input(b"h")
        self.target_input(b"h")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 0,
                      "cursor did not reset before the ordered-input check")
        self.wait_for(lambda: self.terminal.column() == 0,
                      "cursor reset did not render before the ordered-input check")
        self.set_gate(False)
        self.target_input(b"h")
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 1,
                      "server did not process both in-flight inputs")
        self.wait_for(lambda: self.terminal.column() == 1,
                      "ordered predictions for two in-flight inputs were not rendered")
        self.set_gate(True)
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 2,
                      "follow-up input did not pass two-input confirmations")
        self.wait_for(lambda: self.terminal.column() == 2,
                      "cursor did not remain stable after two-input confirmation")

        # A direct client changes the authoritative position before reply release.
        self.set_gate(False)
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 3,
                      "target input did not move to column three")
        self.wait_for(lambda: self.terminal.column() == 3,
                      "target's optimistic cursor did not reach column three")
        self.direct_input(1, b"h")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 2,
                      "competing direct client did not change authoritative cursor")
        self.set_gate(True)
        self.wait_for(lambda: self.terminal.column() == 2,
                      "target did not reconcile the competing cursor change")
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 3,
                      "follow-up input did not pass competing-client confirmation")
        self.wait_for(lambda: self.terminal.column() == 3,
                      "cursor did not remain stable after competing-client confirmation")
        # Hold server replies past the pending-prediction limit. Prediction
        # must stay inside the screen, then settle on the authoritative cursor.
        for _ in range(3):
            self.target_input(b"h")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 0,
                      "cursor did not reset before the stalled-input bound check")
        self.wait_for(lambda: self.terminal.column() == 0,
                      "cursor did not render its reset position")

        self.relay.wait_for_server_drain()
        self.assertEqual(self.relay.trailing_server_frame_bytes(), 0,
                         "server-to-client stream was not at a frame boundary")
        with self.relay.observed_lock:
            relay_frame_count = len(self.relay._frames(bytes(self.relay.client_bytes)))
        bounded_start = len(self.terminal.cursor_events)
        self.relay.pause_after_next_server_bytes(1)
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 1,
                      "server did not process the first stalled cursor input")
        self.relay.wait_for_server_pause()
        time.sleep(0.05)
        self.assertEqual(self.relay.trailing_server_frame_bytes(), 5,
                         "relay did not pause after the five-byte frame header")
        self.target_input(b"l" * 64)
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 65,
                      "server did not process the remaining stalled cursor inputs")
        with self.relay.observed_lock:
            frames = self.relay._frames(bytes(self.relay.client_bytes))
        stalled_inputs = [
            (int.from_bytes(payload[:8], "big"), payload[8:])
            for kind, payload in frames[relay_frame_count:]
            if kind == INPUT_SYNC and len(payload) >= 8
        ]
        self.assertEqual(b"".join(data for _, data in stalled_inputs), b"l" * 65,
                         "server relay did not receive all 65 stalled inputs exactly once")
        sequences = [sequence for sequence, _ in stalled_inputs]
        self.assertTrue(sequences, "server relay received no stalled input frames")
        self.assertEqual(sequences, list(range(sequences[0], sequences[0] + len(sequences))),
                         "stalled input sequence numbers were not contiguous")
        stalled_columns = [
            col for _, col in self.terminal.cursor_events[bounded_start:]
        ]
        self.assertTrue(all(0 <= col < 80 for col in stalled_columns),
                        f"stalled prediction escaped the 80-column terminal: {stalled_columns}")
        with self.condition:
            released_output_bytes = self.output_bytes
        self.set_gate(True)
        self.wait_for(lambda: self.output_bytes > released_output_bytes,
                      "stalled server replies did not reach the target terminal")
        self.wait_for(lambda: self.terminal.column() == 65,
                      "bounded stalled predictions did not reconcile to authority")

        # Restore column zero after the 65-column stalled-input case.
        for expected_column in reversed(range(65)):
            self.target_input(b"h")
            self.wait_for(
                lambda expected_column=expected_column:
                    self.latest_state().get("cursor_col") == expected_column,
                f"cursor did not move back to column {expected_column}",
            )
        self.wait_for(lambda: self.terminal.column() == 0,
                      "cursor return to zero did not render")

        # Prove the app-input capture works, and that normal-mode l/h did not leak.
        self.target_input(b"i")
        self.wait_for(lambda: self.latest_state().get("mode") == "insert",
                      "target did not enter insert mode for PTY input check")
        self.target_input(b"Z")
        self.wait_for(lambda: self.capture.exists(),
                      "insert-mode input did not reach the application's PTY")
        self.assertEqual(self.capture.read_bytes(), b"Z",
                         "normal-mode cursor keys were duplicated to the application's PTY")

    def test_lazy_history_prediction_fetches_once_and_reconciles(self):
        # Retained numbered rows predate this target attach. The first upward
        # motion misses the local row cache; after its fetch, another k must
        # render from that cache while server-to-client traffic is paused.
        # Create retained rows after the initial checkpoint so the server has
        # stable row IDs. Reconnecting gives this client a genuinely cold cache.
        with self.condition:
            history_output = self.output_bytes
        self.output_trigger.touch()
        self.wait_for(lambda: self.latest_state().get("history_len", 0) > 0,
                      "server did not retain numbered history rows")
        self.wait_for(lambda: self.output_bytes > history_output,
                      "target did not receive the numbered history output")
        old_target, old_target_fd = self.target, self.target_fd
        old_target.terminate()
        old_target.wait(timeout=3)
        self.reader_threads[-1].join(timeout=1)
        os.close(old_target_fd)
        self.terminal = CursorTerminal()
        with self.condition:
            self.output_bytes = 0
        self.target, self.target_fd = self._start_client(
            "attach", self.name, env=self.client_env, capture_terminal=True
        )
        self.wait_for(lambda: self.terminal.column() is not None,
                      "reattached target did not render a cursor baseline")
        initial_row = self.latest_state()["cursor_row"]
        initial_column = self.latest_state()["cursor_col"]
        initial_cursor = self.terminal.cursor_events[-1]
        with self.condition:
            before_toggle = self.output_bytes
        self.target_input(b"\x1bp")
        self.wait_for(lambda: self.output_bytes > before_toggle,
                      "prediction toggle was not rendered before history fetch")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "prediction toggle disturbed normal mode")
        # A completed predicted round trip proves the target's initial row
        # checkpoint is ready before the cold-history key is sent.
        self.set_gate(False)
        with self.condition:
            preflight_output = self.output_bytes
        self.target_input(b"l")
        self.wait_for(
            lambda: self.output_bytes > preflight_output
            and self.terminal.column() == initial_column + 1,
            "target was not ready to predict a cursor move before its reply",
        )
        self.wait_for(lambda: self.latest_state().get("cursor_col") == initial_column + 1,
                      "server did not process the prediction-readiness move")
        with self.condition:
            predicted_output = self.output_bytes
        self.set_gate(True)
        self.wait_for(lambda: self.output_bytes > predicted_output
                      and self.terminal.column() == self.latest_state()["cursor_col"],
                      "prediction-readiness move did not reconcile")
        self.target_input(b"h")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == initial_column,
                      "target cursor did not return to its baseline")
        self.wait_for(lambda: self.terminal.column() == initial_column,
                      "target cursor baseline did not render")
        self.set_gate(False)
        history_output_start = len(self.terminal.data)
        self.target_input(b"k")
        self.wait_for(
            lambda: self.latest_state().get("cursor_row") == initial_row - 1,
            "server did not process the cold-history motion exactly once",
        )
        self.assertEqual(self.terminal.cursor_events[-1], initial_cursor,
                         "cold-history fallback moved before server-to-client release")
        self.set_gate(True)
        def completed_history_fetch():
            requests, responses = self.relay.history_fetches()
            return bool(self.relay.matching_history_responses(requests, responses))

        try:
            self.wait_for(
                completed_history_fetch,
                "target client did not send a history request and receive its matching response",
            )
        except AssertionError:
            requests, responses = self.relay.history_fetches()
            matched = self.relay.matching_history_responses(requests, responses)
            self.fail(
                f"target client did not complete a matching history fetch: "
                f"requests={requests}, responses={responses}, matched={matched}, "
                f"{self.relay.trace_summary()}"
            )
        def fetched_row_record():
            requests, responses = self.relay.history_fetches()
            matched = self.relay.matching_history_responses(requests, responses)
            return next(
                (
                    row
                    for response in matched.values()
                    for row in response["rows"]
                    if row.get("i") == initial_row - 1
                ),
                None,
            )

        self.wait_for(
            lambda: fetched_row_record() is not None,
            "history fetch did not return the row reached by the original motion",
        )
        requests, responses = self.relay.history_fetches()
        matched_responses = self.relay.matching_history_responses(requests, responses)
        retained_rows = [
            row for response in matched_responses.values() for row in response["rows"]
        ]
        self.assertTrue(retained_rows, "matching history response contained no retained rows")
        self.assertTrue(
            any(
                "".join(cell.get("t", "") for cell in row.get("c", [])).strip()
                for row in retained_rows
            ),
            "matching history response contained no retained row content",
        )
        target_history_row = fetched_row_record()
        target_row_text = "".join(
            cell.get("t", "") for cell in target_history_row.get("c", [])
        ).rstrip()
        self.assertTrue(target_row_text.strip(), "fetched cursor row contained no retained text")
        cached_history_row = next(
            (
                row
                for response in matched_responses.values()
                for row in response["rows"]
                if row.get("i") == initial_row - 2
            ),
            None,
        )
        self.assertIsNotNone(cached_history_row, "response omitted the next cached history row")
        cached_row_text = "".join(
            cell.get("t", "") for cell in cached_history_row.get("c", [])
        ).rstrip()
        self.assertTrue(cached_row_text.strip(), "next cached history row contained no text")
        self.assertEqual(
            self.latest_state()["cursor_row"],
            initial_row - 1,
            "the original motion was replayed after its history fetch",
        )
        try:
            self.wait_for(
                lambda: target_row_text.encode() in self.terminal.data[history_output_start:],
                "the fetched cursor row was not drawn to the client terminal",
            )
        except AssertionError:
            self.fail(
                "the fetched cursor row was not drawn to the client terminal; "
                f"row_id={initial_row - 1}, row_text={target_row_text!r}, "
                f"state={self.latest_state()}, cursor={self.terminal.cursor_events[-5:]}, "
                f"visible={self.terminal.visible}, "
                f"terminal_tail={bytes(self.terminal.data[-256:])!r}"
            )
        fetched_row = self.latest_state()["cursor_row"]
        with self.condition:
            cached_output = self.output_bytes
        cached_render_start = len(self.terminal.data)
        self.set_gate(False)
        self.target_input(b"k")
        self.wait_for(
            lambda: self.output_bytes > cached_output,
            "cached-history motion did not render before server reply release",
        )
        self.wait_for(
            lambda: self.latest_state().get("cursor_row") == fetched_row - 1,
            "server did not process the cached-history motion exactly once",
        )
        self.wait_for(
            lambda: cached_row_text.encode() in self.terminal.data[cached_render_start:],
            "cached-history prediction did not draw its fetched row",
        )
        with self.condition:
            predicted_output = self.output_bytes
        self.set_gate(True)
        self.wait_for(lambda: self.output_bytes > predicted_output,
                      "cached-history authoritative reply did not reconcile")
        self.assertEqual(self.latest_state()["cursor_row"], fetched_row - 1,
                         "cached-history prediction was duplicated or rewound")
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "normal-mode history motions leaked to the application's PTY")

        # Counted movement remains exact after a history response is cached.
        before_count = self.latest_state()["cursor_row"]
        with self.condition:
            before_count_output = self.output_bytes
        self.target_input(b"2")
        self.wait_for(
            lambda: self.latest_state().get("count") == 2,
            "server did not retain the partial Vim count",
        )
        self.target_input(b"k")
        self.wait_for(
            lambda: self.output_bytes > before_count_output,
            "counted motion did not predict before its authoritative reply",
        )
        self.wait_for(
            lambda: self.latest_state().get("cursor_row") == before_count - 2,
            "server did not apply the counted motion exactly once",
        )
        counted_row = self.latest_state()["cursor_row"]
        counted_prediction_cursor_events = len(self.terminal.cursor_events)
        counted_prediction_cursor = self.terminal.cursor_events[-1]
        self.set_gate(True)
        self.wait_for(
            lambda: len(self.terminal.cursor_events) > counted_prediction_cursor_events
            and self.terminal.cursor_events[-1] == counted_prediction_cursor,
            "counted motion did not render its authoritative cursor at the target",
        )
        self.assertEqual(counted_row, before_count - 2)

        # An unsupported Normal -> Insert transition is a prediction barrier;
        # subsequent text is still forwarded once by the authoritative path.
        self.set_gate(False)
        self.target_input(b"i")
        self.wait_for(
            lambda: self.latest_state().get("mode") == "insert",
            "mode transition was not applied by the server",
        )
        self.target_input(b"Z")
        self.wait_for(lambda: self.capture.exists(),
                      "insert text did not reach the application")
        self.assertEqual(self.capture.read_bytes(), b"Z",
                         "speculative mode transition duplicated PTY input")
        self.set_gate(True)
    def _prepare_complete_cached_viewport(self):
        self.output_trigger.touch()
        self.wait_for(
            lambda: self.latest_state().get("history_len", 0) >= 450,
            "server did not retain the live output rows",
        )
        self.wait_for(
            lambda: b"OUTPUT-0511" in self.terminal.data,
            "target did not render the end of live output",
        )

        last_output = [None, time.monotonic()]

        def output_is_settled():
            with self.condition:
                current_output = self.output_bytes
            now = time.monotonic()
            if current_output != last_output[0]:
                last_output[:] = [current_output, now]
                return False
            return now - last_output[1] >= 0.2

        self.wait_for(
            output_is_settled,
            "live output did not settle before viewport scrolling",
        )
        toggle_start = len(self.terminal.data)
        self.target_input(b"\x1bp")
        self.wait_for(
            lambda: b"Predict on" in self.terminal.data[toggle_start:],
            "prediction did not enable after live history output",
        )
        self.target_input(b"G")
        self.wait_for(
            lambda: self.latest_state().get("cursor_row", 0) >= 500,
            "server did not move to the end of the live output",
        )
        output_row_offset = self.latest_state()["cursor_row"] - 511
        self.wait_for(
            lambda: self.terminal.column() == self.latest_state()["cursor_col"],
            "end-of-output cursor did not render before scrolling",
        )

        # Walk through live history with real k inputs so each missing row is
        # fetched and applied to this target's cache before testing viewport
        # scroll prediction.
        for _ in range(40):
            before_motion = self.latest_state()
            requests_before_motion, _ = self.relay.history_fetches()
            motion_output = len(self.terminal.data)
            motion_events = len(self.terminal.cursor_events)
            self.target_input(b"k")
            self.wait_for(
                lambda: self.latest_state().get("cursor_row")
                != before_motion["cursor_row"],
                "history warm-up k did not move the cursor",
            )
            self.wait_for(
                lambda: self.output_bytes > motion_output
                and len(self.terminal.cursor_events) > motion_events
                and self.terminal.column() == self.latest_state()["cursor_col"],
                "history warm-up k did not render at the target",
            )
            requests_after_motion, responses_after_motion = (
                self.relay.history_fetches()
            )
            previous_ids = set(requests_before_motion)
            new_ids = set(requests_after_motion) - previous_ids
            if new_ids:
                def has_matching_response():
                    requests_now, responses_now = self.relay.history_fetches()
                    matched = self.relay.matching_history_responses(
                        requests_now, responses_now
                    )
                    return bool(new_ids & set(matched))

                self.wait_for(
                    has_matching_response,
                    "history warm-up request had no complete matching response",
                )
        # Fetch the row immediately above the warmed viewport, then return the
        # cursor so the following K exercises the now-complete cache.
        preflight_row = self.latest_state()["cursor_row"]
        preflight_output = len(self.terminal.data)
        self.target_input(b"k")
        self.wait_for(
            lambda: self.latest_state()["cursor_row"] == preflight_row - 1,
            "history preflight k did not move above the cached viewport",
        )
        self.wait_for(
            lambda: self.output_bytes > preflight_output
            and self.terminal.column() == self.latest_state()["cursor_col"],
            "history preflight k did not render the fetched row",
        )
        self.target_input(b"j")
        self.wait_for(
            lambda: self.latest_state()["cursor_row"] == preflight_row,
            "history preflight j did not restore the cursor",
        )
        self.wait_for(
            lambda: self.terminal.column() == self.latest_state()["cursor_col"],
            "history preflight j did not render the restored cursor",
        )
        return output_row_offset
    def test_complete_cached_viewport_predicts_j_before_reply(self):
        output_row_offset = self._prepare_complete_cached_viewport()

        state_before_down = self.latest_state()
        requests_before_down, _ = self.relay.history_fetches()
        scroll_output_start = len(self.terminal.data)
        cursor_events_before_down = len(self.terminal.cursor_events)
        expected_j_row = state_before_down["cursor_row"] + 1

        self.set_gate(False)
        self.target_input(b"J")
        self.wait_for(
            lambda: self.latest_state().get("scrollback")
            == state_before_down["scrollback"] - 1,
            "server did not apply J scroll exactly once",
        )
        self.assertEqual(
            self.latest_state()["cursor_row"],
            expected_j_row,
            "J did not move the cursor to the viewport bottom",
        )

        expected_output_row = expected_j_row - output_row_offset
        self.assertGreaterEqual(expected_output_row, 0)
        self.assertLess(expected_output_row, 512)
        expected_j_text = f"OUTPUT-{expected_output_row:04d}".encode()
        def compact_terminal_text(data):
            without_csi = CursorTerminal._csi.sub(b"", bytes(data))
            return re.sub(rb"\s+", b"", without_csi)

        try:
            self.wait_for(
                lambda: expected_j_text
                in compact_terminal_text(self.terminal.data[scroll_output_start:])
                and len(self.terminal.cursor_events) > cursor_events_before_down,
                "complete cached viewport did not draw J's expected row before reply",
            )
        except AssertionError:
            self.fail(
                "complete cached viewport did not draw J's expected row before reply; "
                f"row={expected_output_row}, expected={expected_j_text!r}, "
                f"state={self.latest_state()}, "
                f"segment={bytes(self.terminal.data[scroll_output_start:])!r}"
            )
        requests_after_down, _ = self.relay.history_fetches()
        self.assertEqual(
            len(requests_after_down),
            len(requests_before_down),
            "J requested history despite the warmed viewport cache",
        )
        j_predicted_output = self.output_bytes
        j_predicted_events = len(self.terminal.cursor_events)
        self.set_gate(True)
        self.wait_for(
            lambda: self.output_bytes > j_predicted_output
            and len(self.terminal.cursor_events) > j_predicted_events
            and self.terminal.column() == self.latest_state()["cursor_col"],
            "authoritative J reply did not render after its prediction",
        )
    def test_complete_cached_viewport_predicts_k_before_reply(self):
        self._prepare_complete_cached_viewport()

        state_before_up = self.latest_state()
        requests_before_up, _ = self.relay.history_fetches()
        scroll_output_start = len(self.terminal.data)
        cursor_events_before_up = len(self.terminal.cursor_events)
        self.set_gate(False)
        self.target_input(b"K")
        self.wait_for(
            lambda: self.latest_state().get("scrollback")
            == state_before_up["scrollback"] + 1,
            "server did not apply K scroll exactly once",
        )
        self.assertNotEqual(
            self.latest_state()["cursor_row"],
            state_before_up["cursor_row"],
            "K did not move the cursor with the viewport",
        )
        try:
            self.wait_for(
                lambda: self.output_bytes > scroll_output_start
                and len(self.terminal.cursor_events) > cursor_events_before_up,
                "complete cached viewport did not predict K before reply",
            )
        except AssertionError:
            requests, responses = self.relay.history_fetches()
            self.fail(
                "complete cached viewport did not predict K before reply; "
                f"before={state_before_up}, after={self.latest_state()}, "
                f"requests={requests}, responses={responses}, "
                f"segment={bytes(self.terminal.data[scroll_output_start:])!r}"
            )
        self.assertIn(
            b"OUTPUT-",
            self.terminal.data[scroll_output_start:],
            "predicted K did not draw cached row content",
        )
        requests_after_up, _ = self.relay.history_fetches()
        self.assertEqual(
            len(requests_after_up),
            len(requests_before_up),
            "K requested history despite the warmed viewport cache",
        )
        k_predicted_output = self.output_bytes
        k_predicted_events = len(self.terminal.cursor_events)
        self.set_gate(True)
        self.wait_for(
            lambda: self.output_bytes > k_predicted_output
            and len(self.terminal.cursor_events) > k_predicted_events
            and self.terminal.column() == self.latest_state()["cursor_col"],
            "authoritative K reply did not render after the prediction",
        )

    def test_pending_prediction_reconnects_and_recovers(self):
        toggle_start = len(self.terminal.data)
        self.target_input(b"\x1bp")
        self.wait_for(
            lambda: b"Predict on" in self.terminal.data[toggle_start:],
            "prediction toggle did not render before the pending move",
        )
        self.set_gate(False)
        previous_state_events = self.observer_state_update_count()
        self.target_input(b"l")
        self.wait_for(
            lambda: self.terminal.column() == 1,
            "cursor prediction did not render while replies were held",
        )
        self.wait_for(
            lambda: self.latest_state().get("cursor_col") == 1,
            "server did not process the predicted cursor move",
        )
        self.wait_for(
            lambda: self.observer_state_update_count() > previous_state_events,
            "observer did not see the pending cursor-move revision",
        )
        old_target = self.target
        old_reader = self.reader_threads[-1]
        old_terminal = self.terminal
        self.assertEqual(old_terminal.column(), 1)
        old_target.terminate()
        old_target.wait(timeout=3)
        old_reader.join(timeout=1)

        replacement_terminal = CursorTerminal()
        self.terminal = replacement_terminal
        previous_attach_count = self.relay.attach_request_count()
        # attach probes the session through the relay before opening its stream.
        # Drop the old client while the prediction is pending; only then open
        # the gate so the replacement can pass that probe.
        self.set_gate(True)
        replacement_target, replacement_fd = self._start_client(
            "attach", self.name, env=self.client_env, capture_terminal=True,
            terminal=replacement_terminal,
        )
        self.wait_for(
            lambda: self.relay.attach_request_count() > previous_attach_count,
            "replacement client did not reconnect to the existing session",
        )
        self.target, self.target_fd = replacement_target, replacement_fd
        self.wait_for(
            lambda: self.terminal.column() == self.latest_state()["cursor_col"],
            "reattached client did not render the authoritative cursor baseline",
        )
        authoritative_column = self.latest_state()["cursor_col"]
        self.assertEqual(authoritative_column, 1)
        self.assertEqual(self.terminal.column(), authoritative_column)
        toggle_start = len(self.terminal.data)
        self.target_input(b"\x1bp")
        self.wait_for(
            lambda: b"Predict on" in self.terminal.data[toggle_start:],
            "replacement client did not enable cursor prediction",
        )
        authoritative_column = self.latest_state()["cursor_col"]
        self.set_gate(False)
        previous_state_events = self.observer_state_update_count()
        self.target_input(b"l")
        self.wait_for(
            lambda: self.terminal.column() == authoritative_column + 1,
            "replacement client could not predict a cursor move",
        )
        self.wait_for(
            lambda: self.latest_state().get("cursor_col") == authoritative_column + 1,
            "replacement client's predicted move was not processed exactly once",
        )
        self.wait_for(
            lambda: self.observer_state_update_count() > previous_state_events,
            "observer did not see the replacement cursor-move revision",
        )
        self.set_gate(True)
        self.wait_for(
            lambda: self.terminal.column() == self.latest_state()["cursor_col"],
            "replacement client's prediction did not reconcile",
        )

    def test_resize_during_pending_prediction_reconciles_cursor(self):
        initial_column = self.latest_state()["cursor_col"]
        self.target_input(b"\x1bp")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "prediction setup did not leave Normal mode")
        self.set_gate(False)
        self.target_input(b"l")
        self.wait_for(lambda: self.terminal.column() == initial_column + 1,
                      "cursor prediction did not render before resize")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == initial_column + 1,
                      "server did not process the pending cursor move")

        with self.condition:
            pending_output = self.output_bytes
        self.resize_seen.unlink(missing_ok=True)
        fcntl.ioctl(self.target_fd, termios.TIOCSWINSZ,
                    struct.pack("HHHH", 20, 60, 0, 0))
        os.kill(self.target.pid, signal.SIGWINCH)
        self.wait_for(lambda: self.resize_seen.exists(),
                      "server did not apply the resized terminal while input was pending")
        self.wait_for(lambda: self.latest_state()["cursor_col"] == initial_column + 1,
                      "resize changed the server's already-processed input")
        self.wait_for(
            lambda: self.output_bytes > pending_output,
            "resize fallback was not rendered locally",
        )
        self.assertFalse(
            self.terminal.visible and self.terminal.column() == initial_column + 1,
            f"resize left the unacknowledged predicted cursor visible; "
            f"visible={self.terminal.visible}, column={self.terminal.column()}, "
            f"terminal_tail={bytes(self.terminal.data[-160:])!r}",
        )
        self.set_gate(True)
        self.wait_for(
            lambda: self.terminal.visible
            and self.terminal.column() == self.latest_state()["cursor_col"],
            "resize and pending input did not restore the authoritative cursor",
        )
    def test_history_reset_during_pending_prediction_falls_back_and_recovers(self):
        initial_column = self.latest_state()["cursor_col"]
        self.set_gate(False)
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 1,
                      "server did not process prediction-disabled input")
        self.assertEqual(self.terminal.column(), initial_column,
                         "disabled prediction rendered before authoritative output")
        self.set_gate(True)
        self.wait_for(lambda: self.terminal.column() == 1,
                      "disabled prediction did not reconcile")
        with self.condition:
            toggle_output = self.output_bytes
        self.target_input(b"\x1bp")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "prediction setup did not leave Normal mode")
        self.wait_for(lambda: self.output_bytes > toggle_output,
                      "prediction toggle did not render")
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 1,
                      "prediction did not become active")
        self.wait_for(lambda: self.terminal.column() == 1,
                      "prediction setup did not render")
        self.target_input(b"h")
        self.target_input(b"h")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 0,
                      "cursor did not reset before gated history truncation")
        self.wait_for(lambda: self.terminal.column() == 0,
                      "cursor reset did not render before gated history truncation")

        self.set_gate(False)
        with self.condition:
            prediction_output = self.output_bytes
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == initial_column + 1,
                      "pending cursor motion was not applied exactly once")
        self.wait_for(lambda: self.output_bytes > prediction_output,
                      "cursor motion did not predict while replies were gated")
        self.wait_for(lambda: self.terminal.column() == initial_column + 1,
                      "pending cursor motion did not render optimistically")

        # Fill and truncate bounded history, then clear it while the predicted
        # motion's authoritative output remains gated.
        self.output_trigger.touch()
        self.wait_for(lambda: self.latest_state().get("history_len") == 2000,
                      f"scrollback did not reach 2000 rows: state={self.latest_state()}, "
                      f"trigger_pending={self.output_trigger.exists()}", timeout=20)
        self.reset_trigger.touch()
        self.wait_for(lambda: self.latest_state().get("history_len") == 0,
                      "server did not report the history reset")
        self.assertEqual(self.latest_state()["cursor_col"], initial_column + 1,
                         "history reset unexpectedly lost the pending input")

        with self.condition:
            reset_output = self.output_bytes
        self.set_gate(True)
        self.wait_for(lambda: self.output_bytes > reset_output,
                      "pending reset and motion output did not reach the client")
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "client did not reconverge after the pending history reset")
        self.assertEqual(self.latest_state()["cursor_col"], initial_column + 1,
                         "pending input was duplicated or lost across history reset")
        self.assertEqual(self.latest_state().get("history_len"), 0,
                         "history reset was not retained after reply release")
        # An incomplete count provides an observable server-state fence for
        # the no-op history motion, whose cursor row cannot advance here.
        self.set_gate(False)
        row_after_reset = self.latest_state()["cursor_row"]
        with self.condition:
            count_output = self.output_bytes
        self.target_input(b"2")
        self.wait_for(
            lambda: self.latest_state().get("count") == 2,
            "server did not retain the fallback motion count",
        )
        self.wait_for(
            lambda: self.output_bytes > count_output,
            "partial motion count did not render before the fallback",
        )
        with self.condition:
            fallback_output = self.output_bytes
            fallback_render_start = len(self.terminal.data)
            fallback_cursor = self.terminal.cursor_events[-1]
        self.target_input(b"k")
        self.wait_for(
            lambda: self.latest_state().get("count") == 0,
            "server did not consume the fallback motion after its count",
        )
        self.assertEqual(
            self.latest_state().get("cursor_row"),
            row_after_reset,
            "empty-history fallback changed the authoritative row",
        )
        self.assertEqual(
            self.terminal.cursor_events[-1],
            fallback_cursor,
            "empty-history motion speculated a cursor move from stale rows",
        )
        self.assertNotIn(
            b"abcdef",
            self.terminal.data[fallback_render_start:],
            "old cached screen content was redrawn after the history reset",
        )
        self.set_gate(True)
        self.wait_for(lambda: self.output_bytes > fallback_output,
                      "empty-history fallback did not render its authoritative response")
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "empty-history fallback did not reconcile")

        column_after_reset = self.latest_state()["cursor_col"]
        self.set_gate(False)
        with self.condition:
            recovery_output = self.output_bytes
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == column_after_reset + 1,
                      "ordinary prediction did not recover after history reset")
        self.wait_for(lambda: self.output_bytes > recovery_output,
                      "post-reset ordinary motion did not predict while replies were gated")
        with self.condition:
            predicted_output = self.output_bytes
        self.set_gate(True)
        self.wait_for(lambda: self.output_bytes > predicted_output,
                      "post-reset prediction did not receive authoritative output")
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "post-reset prediction did not reconverge")

    def test_visual_yank_previews_safely_and_copies_confirmed_text_once(self):
        toggle_terminal_start = len(self.terminal.data)
        self.target_input(b"\x1bp")
        self.wait_for(
            lambda: b"Predict on" in self.terminal.data[toggle_terminal_start:],
            "prediction toggle did not render before selection setup",
        )
        self.wait_for(
            lambda: self.terminal.column() == self.latest_state()["cursor_col"],
            "clean Normal cursor baseline did not render",
        )

        self.set_gate(False)
        visual_cursor_events = len(self.terminal.cursor_events)
        for key in (b"v", b"3", b"l"):
            self.target_input(key)
        self.wait_for(
            lambda: self.latest_state().get("mode") == "visual"
            and self.latest_state().get("cursor_col") == 3
            and self.latest_state().get("selection_anchor") == [0, 0],
            "server did not accept counted Visual movement",
        )
        self.wait_for(
            lambda: len(self.terminal.cursor_events) > visual_cursor_events
            and self.terminal.column() == 3,
            "Visual movement did not render its predicted cursor before server confirmation",
        )
        authoritative_visual_events = len(self.terminal.cursor_events)
        self.set_gate(True)
        self.wait_for(
            lambda: len(self.terminal.cursor_events) > authoritative_visual_events
            and self.terminal.column() == 3,
            "authoritative Visual cursor render did not reach the target",
        )
        self.set_gate(False)

        self.target_input(b"o")
        self.wait_for(
            lambda: self.latest_state().get("selection_anchor") == [0, 3]
            and self.latest_state().get("cursor_col") == 0,
            "Visual 'o' did not reverse selection orientation",
        )
        self.target_input(b"2")
        self.target_input(b"l")
        self.wait_for(
            lambda: self.latest_state().get("selection_anchor") == [0, 3]
            and self.latest_state().get("cursor_col") == 2,
            "reverse counted movement lost the anchor orientation",
        )
        self.target_input(b"V")
        self.wait_for(lambda: self.latest_state().get("mode") == "visual-line",
                      "linewise Visual transition was not authoritative")
        self.target_input(b"\x16")
        self.wait_for(lambda: self.latest_state().get("mode") == "visual-block",
                      "blockwise Visual transition was not authoritative")
        self.target_input(b"t")
        self.wait_for(lambda: self.latest_state().get("mode") == "visual",
                      "Visual shape cycle did not return to characterwise mode")

        self.direct_input(1, b"h")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 1,
                      "competing client did not change authoritative selection")
        self.target_input(b"y")
        self.wait_for(lambda: self.latest_state().get("mode") == "insert",
                      "server did not confirm visual yank")
        self.assertFalse(self.clipboard_log.exists(),
                         "clipboard changed before the delayed YANK frame arrived")
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "visual selection or yank leaked speculative PTY input")

        self.set_gate(True)
        self.wait_for(
            lambda: self.clipboard_log.exists()
            and len(self.clipboard_log.read_text().splitlines()) == 2,
            "confirmed yank did not finish both clipboard selection writes",
        )
        writes = [json.loads(line) for line in self.clipboard_log.read_text().splitlines()]
        self.assertEqual(len(writes), 2,
                         f"confirmed yank produced {len(writes)} clipboard selection writes")
        self.assertEqual([write["args"] for write in writes],
                         [["-selection", "clipboard"], ["-selection", "primary"]])
        self.assertEqual([write["payload"] for write in writes], ["bcd", "bcd"],
                         "clipboard did not use the server-authoritative selection exactly once")
        self.assertFalse(self.yanks, "non-initiating attached client received YANK")
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "visual selection or yank leaked speculative PTY input")
        self.target_input(b"x")
        self.wait_for(lambda: self.capture.exists()
                      and self.capture.read_bytes() == b"x",
                      "post-yank Insert input was remapped instead of reaching the PTY")
    def test_row_attach_v2_count_checkpoint_eligibility_is_negotiated(self):
        self.target_input(b"2")
        self.wait_for(lambda: self.latest_state().get("count") == 2,
                      "server did not retain the pending count")

        legacy_start = len(self.checkpoints)
        self.attach_control(self.server_runtime, initial_attach_version=2)
        legacy_response = self.control_responses[-1]
        self.assertEqual(legacy_response.get("initial_attach_version"), 2)
        self.assertIsNone(legacy_response.get("continuation_version"))
        self.wait_for(lambda: len(self.checkpoints) > legacy_start,
                      "legacy row attach received no initial Vim checkpoint")
        self.wait_for(lambda: ROW_CHECKPOINT in self.row_frames,
                      "initial_attach_version=2 did not retain row checkpoint framing")
        legacy_checkpoint = self.checkpoints[legacy_start]
        self.assertEqual(legacy_checkpoint.get("checkpoint_version"), 1)
        self.assertEqual(legacy_checkpoint.get("count"), 2)
        self.assertIsNone(legacy_checkpoint.get("continuation_version"))
        self.assertFalse(legacy_checkpoint["continuation_eligible"],
                         "legacy checkpoint treated an unreported count as safe")

        continuation_start = len(self.checkpoints)
        self.attach_control(
            self.server_runtime,
            initial_attach_version=2,
            continuation_version=2,
        )
        continuation_response = self.control_responses[-1]
        self.assertEqual(continuation_response.get("initial_attach_version"), 2)
        self.assertEqual(continuation_response.get("continuation_version"), 2)
        self.wait_for(lambda: len(self.checkpoints) > continuation_start,
                      "continuation-capable attach received no checkpoint")
        continuation_checkpoint = self.checkpoints[continuation_start]
        self.assertEqual(continuation_checkpoint.get("checkpoint_version"), 1)
        self.assertEqual(continuation_checkpoint.get("continuation_version"), 2)
        self.assertEqual(continuation_checkpoint.get("count"), 2)
        self.assertTrue(continuation_checkpoint["continuation_eligible"])

    def test_search_prompt_match_and_navigation_predict_before_delayed_ack(self):
        before_toggle = self.output_bytes
        self.target_input(b"\x1bp")
        self.wait_for(lambda: self.output_bytes > before_toggle,
                      "prediction toggle was not processed by the target")
        self.set_gate(False)
        start = len(self.terminal.data)
        self.target_input(b"/")
        self.wait_for(lambda: self.latest_state().get("mode") == "search",
                      "server did not enter search mode")
        self.wait_for(lambda: b"/" in self.terminal.data[start:],
                      "predicted search prompt was not rendered before ACK")
        self.target_input(b"c")
        self.wait_for(lambda: self.latest_state().get("prompt") == "c",
                      "server did not receive the search query")
        try:
            self.wait_for(lambda: b"/c" in self.terminal.data[start:],
                          "predicted search prompt was not rendered before ACK")
        except AssertionError:
            self.fail(f"predicted search prompt was not rendered before ACK; "
                      f"terminal tail={bytes(self.terminal.data[start:])[-256:]!r}")
        self.target_input(b"\r")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal"
                      and self.latest_state().get("search") == "c",
                      "server did not commit the search")
        self.wait_for(lambda: self.terminal.column() == 2,
                      "search preview did not move to the matching cell before ACK")
        self.target_input(b"n")
        self.wait_for(lambda: self.terminal.column() == 2,
                      "match navigation was not predicted before ACK")
        self.set_gate(True)
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 2,
                      "authoritative search state did not reconcile")
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "search keys were duplicated to the application's PTY")

    def test_search_with_incomplete_retained_history_stays_authoritative(self):
        self.target_input(b"\x1bp")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "prediction toggle did not leave the target in Normal mode")
        self.set_gate(False)
        start = len(self.terminal.data)
        self.target_input(b"/")
        self.wait_for(lambda: self.latest_state().get("mode") == "search",
                      "server did not enter search mode")
        self.target_input(b"HISTORY")
        self.wait_for(lambda: self.latest_state().get("prompt") == "HISTORY",
                      "server did not receive incomplete-history search input")
        self.target_input("é".encode())
        self.wait_for(lambda: self.latest_state().get("prompt") == "HISTORYé",
                      "server did not preserve UTF-8 search input across byte events")
        self.assertNotIn(
            b"/HISTORY",
            bytes(self.terminal.data[start:]),
            "an incomplete history cache must not speculate a search prompt",
        )
        self.set_gate(True)
        self.wait_for(lambda: b"/HISTORY\xc3\xa9" in self.terminal.data,
                      "authoritative UTF-8 search prompt did not render after gate release")
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "search keys were duplicated to the application's PTY")

    def nvim_expr(self, expression):
        result = subprocess.run(
            [self.nvim_path, "--server", str(self.nvim_socket),
             "--remote-expr", expression],
            text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=5,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def test_app_controlled_neovim_gates_prediction_and_forwards_once(self):
        self.wait_for(
            lambda: self.latest_state() is not None,
            "Neovim did not initialize its Vim state",
        )
        self.assertFalse(self.latest_state().get("app_control"))
        mode_render_start = len(self.terminal.cursor_events)
        self.direct_input(1, b"\x1b\x1b")
        self.wait_for(
            lambda: self.latest_state().get("mode") == "normal",
            "control input did not establish a Normal mode before app control",
        )
        self.wait_for(
            lambda: len(self.terminal.cursor_events) > mode_render_start
            and self.terminal.column() == self.latest_state()["cursor_col"],
            "target client did not render the Normal-mode state",
        )
        toggle_output_start = self.output_bytes
        toggle_terminal_start = len(self.terminal.data)
        self.target_input(b"\x1bp")
        self.wait_for(
            lambda: self.output_bytes > toggle_output_start
            and b"Predict on" in self.terminal.data[toggle_terminal_start:],
            "prediction toggle did not render its fresh enabled status",
        )
        self.nvim_expr("execute('RmuxAcquire')")
        self.wait_for(
            lambda: self.latest_state().get("app_control"),
            "Neovim did not acquire app control through its OSC request",
        )
        self.assertEqual(self.nvim_expr("string(getcurpos()[2])"), "1")
        acquire_render_start = len(self.terminal.cursor_events)
        self.nvim_expr("execute('normal! l')")
        self.wait_for(
            lambda: self.nvim_expr("string(getcurpos()[2])") == "2"
            and len(self.terminal.cursor_events) > acquire_render_start
            and self.terminal.column() == 1,
            "target client did not render Neovim's acquired app-controlled state",
        )
        reset_render_start = len(self.terminal.cursor_events)
        self.nvim_expr("execute('call cursor(1, 1)')")
        self.wait_for(
            lambda: self.nvim_expr("string(getcurpos()[2])") == "1"
            and len(self.terminal.cursor_events) > reset_render_start
            and self.terminal.column() == 0,
            "target client did not render the restored Neovim cursor baseline",
        )

        # Prediction is visibly enabled, but app-controlled output remains
        # authoritative while its reply is held behind the relay gate.
        self.set_gate(False)
        initial_output = self.output_bytes
        initial_column = self.terminal.column()
        self.target_input(b"l")
        self.wait_for(lambda: self.nvim_expr("string(getcurpos()[2])") == "2",
                      "Neovim did not receive the app-controlled motion")
        self.assertEqual(self.output_bytes, initial_output,
                         "app-controlled input rendered before Neovim output")
        self.assertEqual(self.terminal.column(), initial_column,
                         "app-controlled input moved the client cursor optimistically")
        self.set_gate(True)
        self.wait_for(lambda: self.terminal.column() == 1,
                      "delayed Neovim cursor output did not reconcile")

        # A second app-controlled motion also forwards once and does not use
        # the previous render as a stale prediction baseline.
        self.set_gate(False)
        delayed_output = self.output_bytes
        self.target_input(b"l")
        self.wait_for(lambda: self.nvim_expr("string(getcurpos()[2])") == "3",
                      "Neovim did not receive the second app-controlled motion")
        self.assertEqual(self.output_bytes, delayed_output,
                         "app-controlled motion was speculated locally")
        self.set_gate(True)
        self.wait_for(lambda: self.terminal.column() == 2,
                      "delayed Neovim output did not reconcile the second motion")

        # An application-controlled Insert sequence must be delivered as one
        # exact key stream, not once by prediction and again by the PTY path.
        self.target_input(b"0iZ\x1b")
        self.wait_for(lambda: self.nvim_expr("getline(1)") == "Zabcdef",
                      "Neovim did not receive the inserted character exactly once")


if __name__ == "__main__":
    unittest.main()
