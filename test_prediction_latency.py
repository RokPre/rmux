import asyncio
import fcntl
import json
import os
import pty
import re
import select
import socket
import struct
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
        self.relay = UnixStreamRelay(
            listen_path, upstream_path, server_to_client_gate=self.s2c
        )
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()
        if not self.ready.wait(5):
            raise RuntimeError("relay did not become ready")
        if self.error:
            raise self.error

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
        self.capture = self.root / "pty-input"
        self.processes = []
        self.fds = []
        self.output_bytes = 0
        self.controls = []
        self.states = {}
        self.control_responses = []
        self.yanks = []
        self.checkpoints = []
        self.row_frames = []
        self.acks = set()
        self.condition = threading.Condition()
        self.terminal = CursorTerminal()
        self.relay = None
        self.reader_threads = []
        self._start_session()

    def _start_session(self):
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        if self._testMethodName in (
            "test_lazy_history_prediction_fetches_once_and_reconciles",
            "test_search_with_incomplete_retained_history_stays_authoritative",
        ):
            history = b"".join(f"HISTORY-{row:03d}\r\n".encode() for row in range(64))
            initial_output = history + b"\x1b[2J\x1b[Habcdef\x1b[H"
        else:
            initial_output = b"abcdef\x1b[H"
        app = (
            "import os,select,tty; "
            f"os.write(1,{initial_output!r}); tty.setraw(0); "
            f"open({str(self.ready_file)!r},'w').close(); "
            "exec(\"while True:\\n"
            " r,_,_=select.select([0],[],[],0.05)\\n"
            " if r:\\n"
            "  d=os.read(0,4096)\\n"
            f"  open({str(self.capture)!r},'ab').write(d)\")"
        )
        process = subprocess.Popen(
            [str(RMUX), "new", self.name, "--", "python3", "-u", "-c", app],
            env=self.env, stdin=slave, stdout=slave, stderr=slave,
            start_new_session=True,
        )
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
        self.direct_input(1, b"\x1b\x1b")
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

    def _read_target_terminal(self, fd):
        while True:
            try:
                data = os.read(fd, 65536)
                if not data:
                    return
                with self.condition:
                    self.terminal.feed(data)
                    self.output_bytes += len(data)
                    self.condition.notify_all()
            except OSError:
                return

    def _start_client(self, *args, env, capture_terminal=False):
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        process = subprocess.Popen([str(RMUX), *args], env=env,
                                   stdin=slave, stdout=slave, stderr=slave,
                                   start_new_session=True)
        os.close(slave)
        self.processes.append(process)
        self.fds.append(master)
        reader = self._read_target_terminal if capture_terminal else self._drain
        self._start_reader(master, reader)
        return process, master

    def attach_control(self, runtime, **capabilities):
        path = runtime / "rmux-v2" / "sessions" / f"{self.name}.sock"
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(8)
        sock.connect(str(path))
        request = {"op": "attach", "name": self.name, "rows": 24,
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
                    elif kind == INITIAL_CHECKPOINT:
                        self.checkpoints.append(json.loads(payload))
                    elif kind in (ROW_CHECKPOINT, ROW_UPDATE):
                        self.row_frames.append(kind)
                    elif kind == YANK:
                        self.yanks.append(payload)
                    elif kind == INPUT_ACK and len(payload) == 8:
                        self.acks.add(int.from_bytes(payload, "big"))
                    self.condition.notify_all()
        except (OSError, EOFError):
            return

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
        self.set_gate(False)
        bounded_start = len(self.terminal.cursor_events)
        self.target_input(b"l" * 65)
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 65,
                      "server did not process stalled cursor inputs")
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
        initial_row = self.latest_state()["cursor_row"]
        initial_cursor = self.terminal.cursor_events[-1]
        self.target_input(b"\x1bp")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "prediction toggle disturbed normal mode")
        with self.condition:
            initial_output = self.output_bytes
        self.set_gate(False)
        self.target_input(b"k")
        self.wait_for(
            lambda: self.latest_state().get("cursor_row") == initial_row - 1,
            "server did not process the cold-history motion exactly once",
        )
        self.assertEqual(self.terminal.cursor_events[-1], initial_cursor,
                         "cold-history fallback moved before server-to-client release")
        self.set_gate(True)
        self.wait_for(lambda: b"HISTORY-040" in self.terminal.data,
                      "fetched retained history was not visible in the target output")
        fetched_row = self.latest_state()["cursor_row"]
        with self.condition:
            cached_output = self.output_bytes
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
        with self.condition:
            predicted_output = self.output_bytes
        self.set_gate(True)
        self.wait_for(lambda: self.output_bytes > predicted_output,
                      "cached-history authoritative reply did not reconcile")
        self.assertEqual(self.latest_state()["cursor_row"], fetched_row - 1,
                         "cached-history prediction was duplicated or rewound")
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "normal-mode history motions leaked to the application's PTY")

        # Cached complete history permits counted movement and one-line
        # scroll prediction while the authoritative reply is held.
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
        with self.condition:
            counted_prediction_output = self.output_bytes
        self.set_gate(True)
        self.wait_for(
            lambda: self.output_bytes > counted_prediction_output,
            "counted motion reply did not reconcile",
        )

        before_scroll = self.latest_state()["cursor_row"]
        before_scrollback = self.latest_state()["scrollback"]
        with self.condition:
            before_scroll_output = self.output_bytes
        self.set_gate(False)
        self.target_input(b"K")
        self.wait_for(
            lambda: self.output_bytes > before_scroll_output,
            "cached-history scroll did not predict before its reply",
        )
        self.wait_for(
            lambda: self.latest_state().get("scrollback", before_scrollback)
            == before_scrollback + 1,
            "server did not apply scroll exactly once",
        )
        self.assertEqual(
            self.latest_state()["cursor_row"],
            before_scroll - 1,
            "scroll cursor displacement did not match the Vim engine",
        )
        with self.condition:
            scroll_prediction_output = self.output_bytes
        self.set_gate(True)
        self.wait_for(
            lambda: self.output_bytes > scroll_prediction_output,
            "scroll reply did not reconcile",
        )
        self.assertEqual(self.latest_state()["cursor_row"], before_scroll - 1)
        self.assertEqual(counted_row, before_count - 2)

        with self.condition:
            before_visual_output = self.output_bytes
        self.set_gate(False)
        self.target_input(b"v")
        self.wait_for(
            lambda: self.output_bytes > before_visual_output,
            "Normal -> Visual entry did not render before its server reply",
        )
        with self.condition:
            visual_prediction_output = self.output_bytes
        self.wait_for(
            lambda: self.latest_state().get("mode") == "visual",
            "server did not accept Visual entry",
        )
        self.set_gate(True)
        self.wait_for(
            lambda: self.output_bytes > visual_prediction_output,
            "Visual entry did not reconcile to authoritative mode",
        )

        self.set_gate(False)
        self.target_input(b"\x1b")
        self.wait_for(
            lambda: self.latest_state().get("mode") == "normal",
            "Visual Escape did not return to Normal mode",
        )
        self.set_gate(True)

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




    def test_visual_yank_previews_safely_and_copies_confirmed_text_once(self):
        # Prime prediction with replies flowing, then hold authoritative updates
        # while the selection and yank are being previewed.
        self.target_input(b"\x1bp")
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 1,
                      "prediction did not become active")
        self.wait_for(lambda: self.terminal.column() == 1,
                      "prediction setup did not render")
        self.target_input(b"h")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 0,
                      "cursor did not reset before visual selection")
        self.wait_for(lambda: self.terminal.column() == 0,
                      "cursor reset did not render")

        self.set_gate(False)
        before = self.output_bytes
        for key in (b"v", b"3", b"l"):
            self.target_input(key)
            self.wait_for(
                lambda: self.output_bytes > before,
                f"Visual input {key!r} did not render before server confirmation",
            )
            before = self.output_bytes
        self.wait_for(
            lambda: self.latest_state().get("mode") == "visual"
            and self.latest_state().get("cursor_col") == 3,
            "server did not accept counted Visual movement",
        )
        self.assertEqual(self.terminal.column(), 3,
                         "predicted selection cursor did not move while replies were held")
        self.assertEqual(self.latest_state().get("selection_anchor"), [0, 0])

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


if __name__ == "__main__":
    unittest.main()
