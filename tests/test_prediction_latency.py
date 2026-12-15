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

ROOT = Path(__file__).resolve().parents[1]
RMUX = ROOT / "target" / "debug" / "rmux"
sys.path.insert(0, str(ROOT / "scripts"))
import relay_core
from relay_core import DirectionGate, UnixStreamRelay

INPUT_SYNC = 21
VIM_KEY_SYNC = 22
VIM_STATE = 7
INITIAL_CHECKPOINT = 24
ROW_CHECKPOINT = 31
ROW_UPDATE = 32
YANK = 8
INPUT_ACK = 9
STATE_CHECKPOINT_END = 26
STATE_CHECKPOINT_START = 30
STATE_RESYNC = 29
STATE_EVENT_END = 28
ROW_FRAME_HEADER = 24


class CursorTerminal:
    """Track cursor positions exposed by completed, visible terminal redraws."""

    _csi = re.compile(rb"\x1b\[([0-?]*)([ -/]*)?([@-~])")

    def __init__(self):
        self.data = bytearray()
        self.row = 0
        self.col = 0
        self.visible = True
        self.cursor_events = []
        self._parse_offset = 0
        self._foreground = None
        self._background = None
        self._attributes = set()
        self.cells = {}

    def _style(self):
        return (
            self._foreground,
            self._background,
            frozenset(self._attributes),
        )

    def _apply_sgr(self, params):
        values = [int(value) if value else 0 for value in params.split(b";")]
        index = 0
        while index < len(values):
            code = values[index]
            if code == 0:
                self._foreground = self._background = None
                self._attributes.clear()
            elif code == 1:
                self._attributes.add("bold")
            elif code == 2:
                self._attributes.add("dim")
            elif code == 3:
                self._attributes.add("italic")
            elif code == 4:
                self._attributes.add("underline")
            elif code == 7:
                self._attributes.add("reverse")
            elif code == 22:
                self._attributes.difference_update(("bold", "dim"))
            elif code == 23:
                self._attributes.discard("italic")
            elif code == 24:
                self._attributes.discard("underline")
            elif code == 27:
                self._attributes.discard("reverse")
            elif code == 39:
                self._foreground = None
            elif code == 49:
                self._background = None
            elif 30 <= code <= 37 or 90 <= code <= 97:
                self._foreground = (code,)
            elif 40 <= code <= 47 or 100 <= code <= 107:
                self._background = (code,)
            elif code in (38, 48) and index + 1 < len(values):
                color = values[index + 1:index + 5]
                if len(color) >= 2 and color[0] == 5:
                    value = ("indexed", color[1])
                    index += 2
                elif len(color) >= 4 and color[0] == 2:
                    value = ("rgb", *color[1:4])
                    index += 4
                else:
                    index += 1
                    continue
                if code == 38:
                    self._foreground = value
                else:
                    self._background = value
            index += 1

    def _clear(self, mode, line=False):
        if line:
            row = self.cells.get(self.row, {})
            if mode == 0:
                for col in tuple(row):
                    if col >= self.col:
                        del row[col]
            elif mode == 1:
                for col in tuple(row):
                    if col <= self.col:
                        del row[col]
            else:
                self.cells.pop(self.row, None)
            return
        if mode == 2:
            self.cells.clear()
        elif mode == 0:
            for row in tuple(self.cells):
                if row > self.row:
                    del self.cells[row]
                elif row == self.row:
                    self.cells[row] = {
                        col: cell for col, cell in self.cells[row].items()
                        if col < self.col
                    }

    def feed(self, data):
        self.data.extend(data)
        while self._parse_offset < len(self.data):
            offset = self._parse_offset
            byte = self.data[offset]
            if byte == 0x1B:
                if offset + 1 >= len(self.data):
                    break
                next_byte = self.data[offset + 1]
                if next_byte == ord("["):
                    match = self._csi.match(self.data, offset)
                    if match is None:
                        break
                    params, _, final = match.groups()
                    if final == b"m":
                        self._apply_sgr(params)
                    elif final in (b"H", b"f"):
                        values = params.split(b";")
                        self.row = max(0, int(values[0] or b"1") - 1)
                        self.col = max(
                            0,
                            int(values[1] or b"1") - 1 if len(values) > 1 else 0,
                        )
                        if self.visible:
                            self.cursor_events.append((self.row, self.col))
                    elif final in (b"h", b"l") and params == b"?25":
                        self.visible = final == b"h"
                        if self.visible:
                            self.cursor_events.append((self.row, self.col))
                    elif final in (b"A", b"B", b"C", b"D"):
                        amount = int(params or b"1")
                        if final == b"A":
                            self.row = max(0, self.row - amount)
                        elif final == b"B":
                            self.row += amount
                        elif final == b"C":
                            self.col += amount
                        else:
                            self.col = max(0, self.col - amount)
                    elif final in (b"J", b"K"):
                        self._clear(int(params or b"0"), line=final == b"K")
                    self._parse_offset = match.end()
                    continue
                if next_byte == ord("]"):
                    end = self.data.find(b"\x07", offset + 2)
                    st = self.data.find(b"\x1b\\", offset + 2)
                    ends = [value for value in (end, st) if value >= 0]
                    if not ends:
                        break
                    end = min(ends)
                    self._parse_offset = end + (2 if end == st else 1)
                    continue
                self._parse_offset += 2
                continue
            if byte == 0x0D:
                self.col = 0
            elif byte == 0x0A:
                self.row += 1
            elif byte == 0x08:
                self.col = max(0, self.col - 1)
            elif byte == 0x09:
                self.col = (self.col // 8 + 1) * 8
            elif byte >= 0x20 and byte != 0x7F:
                if byte < 0x80 or byte & 0xC0 != 0x80:
                    length = (
                        1 if byte < 0x80 else
                        2 if byte & 0xE0 == 0xC0 else
                        3 if byte & 0xF0 == 0xE0 else 4
                    )
                    if offset + length > len(self.data):
                        break
                    try:
                        char = bytes(self.data[offset:offset + length]).decode("utf-8")
                    except UnicodeDecodeError:
                        char = "\ufffd"
                        length = 1
                    self.cells.setdefault(self.row, {})[self.col] = (
                        char, self._style()
                    )
                    self.col += 2 if ord(char) >= 0x1100 and (
                        ord(char) <= 0x115F or ord(char) >= 0x2E80
                    ) else 1
                    self._parse_offset += length
                    continue
            self._parse_offset += 1

    def text_cell_styles(self, text, cell_offset):
        expected = list(text.decode("ascii"))
        for row in sorted(self.cells, reverse=True):
            cells = self.cells[row]
            for start in sorted(cells):
                if not all(
                    cells.get(start + offset, (None,))[0] == char
                    for offset, char in enumerate(expected)
                ):
                    continue
                selected = cells.get(start + cell_offset)
                adjacent = cells.get(start + cell_offset + 1)
                if selected is not None and adjacent is not None:
                    if selected[1] != adjacent[1]:
                        return selected[1], adjacent[1]
                # The renderer can place the Visual cursor in a padded cell
                # before the row's text. Find its themed cell on this same
                # terminal row rather than mistaking a later redraw for it.
                for col in sorted(cells):
                    cell = cells[col]
                    following = cells.get(col + 1)
                    if (
                        cell[1][1] is not None
                        and following is not None
                        and cell[1] != following[1]
                    ):
                        return cell[1], following[1]
        return None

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

    @classmethod
    def row_frame_cursors(cls, data):
        pending = {}
        cursors = []
        for kind, payload in cls._frames(data):
            if kind not in (ROW_CHECKPOINT, ROW_UPDATE):
                continue
            if len(payload) <= ROW_FRAME_HEADER:
                continue
            buffer = int.from_bytes(payload[:8], "big")
            epoch = int.from_bytes(payload[8:16], "big")
            part = int.from_bytes(payload[16:20], "big")
            parts = int.from_bytes(payload[20:24], "big")
            key = (kind, buffer, epoch)
            chunks = pending.setdefault(key, [None] * parts)
            chunks[part] = payload[ROW_FRAME_HEADER:]
            if all(chunk is not None for chunk in chunks):
                data = b"".join(chunks)
                if data.startswith(b"RW\x02") and len(data) >= 35:
                    cursors.append((
                        int.from_bytes(data[31:33], "big"),
                        int.from_bytes(data[33:35], "big"),
                    ))
                pending.clear()
        return cursors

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
        deadline = time.monotonic() + 5
        quiet_since = None
        previous_size = None
        while time.monotonic() < deadline:
            with self.observed_lock:
                received = len(self.server_bytes)
                forwarded = len(self.server_forwarded_bytes)
                at_frame_boundary = self._at_frame_boundary(self.server_forwarded_bytes)
            now = time.monotonic()
            if received == forwarded and received == previous_size and at_frame_boundary:
                quiet_since = quiet_since or now
                if now - quiet_since >= 0.1:
                    return
            else:
                quiet_since = None
            previous_size = received if received == forwarded else None
            time.sleep(0.005)
        raise RuntimeError("server-to-client relay did not reach a quiet frame boundary")

    @classmethod
    def _at_frame_boundary(cls, data):
        offset = 0
        while offset < len(data):
            if data[offset] == ord("{"):
                newline = data.find(b"\n", offset)
                if newline < 0:
                    return False
                offset = newline + 1
                continue
            if len(data) - offset < 5:
                return False
            end = offset + 5 + int.from_bytes(data[offset + 1:offset + 5], "big")
            if end > len(data):
                return False
            offset = end
        return True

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
        if self._testMethodName == "test_gated_visual_entry_on_cached_historical_row":
            self.client_env.pop("NO_COLOR", None)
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
            # Neovim's runtime uses this in tests to avoid a terminal-query
            # warning that otherwise blocks the TUI with an Enter prompt.
            self.env["NVIM_TEST"] = "1"
            self.nvim_init.write_text(
                "vim.opt.swapfile = false\n"
                "vim.api.nvim_create_autocmd('VimEnter', { callback = function()\n"
                "  vim.api.nvim_buf_set_lines(0, 0, -1, false, {'abcdef'})\n"
                "  vim.api.nvim_win_set_cursor(0, {1, 0})\n"
                "  vim.api.nvim_create_user_command('RmuxAcquire', function()\n"
                "    io.stdout:write('\\27]777;rmux-app;acquire;' .. vim.fn.getpid() .. '\\7')\n"
                "    io.stdout:flush()\n"
                "  end, {})\n"
                f"  vim.fn.writefile({{ 'ready' }}, {str(self.ready_file)!r})\n"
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
        elif self._testMethodName.startswith("test_gated_motion_matrix"):
            initial_output = (
                "  alpha 42,界 beta\r\n"
                "  gamma_delta 99\r\n"
                "last line\r\n\x1b[H"
            ).encode()
        else:
            initial_output = b"abcdef\x1b[H"
        if self._testMethodName == "test_history_reset_during_pending_prediction_falls_back_and_recovers":
            trigger_action = (
                f"  os.unlink({str(self.output_trigger)!r}); "
                "  [print('TRUNCATION-%04d' % i, flush=True) "
                "for i in range(2100)]\\n"
            )
        elif self._testMethodName in (
            "test_cold_K_fetches_history_once_then_navigates_from_cache",
            "test_cold_gg_fetches_history_once_then_navigates_from_cache",
            "test_cold_count_G_fetches_history_once_then_navigates_from_cache",
            "test_osc_title_preserves_cached_history_for_gated_motion",
        ):
            # Keep the demanded range within one bounded history response so
            # the warm motion tests rows actually made available by that fetch.
            trigger_action = (
                f"  os.unlink({str(self.output_trigger)!r}); "
                "  [print('HISTORY-%03d' % i, flush=True) for i in range(32)]\\n"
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
            f"  os.unlink({str(self.reset_trigger)!r}); "
            + (
                "os.write(1,b'\\x1b]0;harmless title update\\x07')\\n"
                if self._testMethodName == "test_osc_title_preserves_cached_history_for_gated_motion"
                else "os.write(1,b'\\\\x1b[3J\\\\x1b[1;2H')\\n"
            )
            + " if r:\\n"
            + "  d=os.read(0,4096)\\n"
            + f"  open({str(self.capture)!r},'ab').write(d)\")"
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
        if self._testMethodName == "test_app_controlled_neovim_gates_prediction_and_forwards_once":
            def target_matches_authoritative_pty_cursor():
                with self.relay.observed_lock:
                    cursors = RelayThread.row_frame_cursors(
                        bytes(self.relay.server_bytes)
                    )
                return bool(cursors) and self.terminal.column() == cursors[-1][1]

            self.wait_for(
                target_matches_authoritative_pty_cursor,
                "initial rendered cursor disagrees with Neovim's PTY cursor",
            )
        else:
            self.wait_for(
                lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                "initial rendered cursor disagrees with Vim state",
            )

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
        rows = 26 if self._testMethodName in (
            "test_cold_K_fetches_history_once_then_navigates_from_cache",
            "test_cold_gg_fetches_history_once_then_navigates_from_cache",
            "test_cold_count_G_fetches_history_once_then_navigates_from_cache",
            "test_lazy_history_prediction_fetches_once_and_reconciles",
        ) else 24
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
        rows = 26 if self._testMethodName in (
            "test_cold_K_fetches_history_once_then_navigates_from_cache",
            "test_cold_gg_fetches_history_once_then_navigates_from_cache",
            "test_cold_count_G_fetches_history_once_then_navigates_from_cache",
            "test_lazy_history_prediction_fetches_once_and_reconciles",
        ) else 24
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

    def test_bottom_scroll_queues_typing_until_gated_state_is_installed(self):
        self.output_trigger.touch()
        self.wait_for(lambda: self.latest_state().get("history_len", 0) > 10,
                      "history was not produced")
        self.target_input(b"K")
        self.wait_for(lambda: self.latest_state().get("scrollback") == 1,
                      "scroll up did not reach history")
        self.wait_for(lambda: self.terminal.column() is not None,
                      "client did not render history")
        self.set_gate(False)
        self.target_input(b"Jiy")
        self.wait_for(lambda: self.latest_state().get("mode") == "insert",
                      "server did not reach Insert")
        self.assertFalse(self.capture.exists(), "input crossed an unacknowledged scroll")
        self.set_gate(True)
        self.wait_for(lambda: self.capture.exists() and self.capture.read_bytes() == b"iy",
                      "queued input did not reach the application after acknowledgement")
        self.assertEqual(self.latest_state().get("scrollback"), 0)

    def test_prediction_and_reconciliation_over_gated_real_attach(self):
        # Prediction is enabled on attach: the local cursor moves before the
        # gated authoritative reply arrives.
        self.set_gate(False)
        self.target_input(b"l")
        self.wait_for(lambda: self.terminal.column() == 1,
                      "default prediction did not move the cursor before its reply")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 1,
                      "server did not process default-predicted cursor input")
        before_reconciliation = self.output_bytes
        self.set_gate(True)
        self.wait_for(
            lambda: self.output_bytes > before_reconciliation
            and self.terminal.column() == 1,
            "default-predicted cursor did not reconcile",
        )

        # Alt-P disables prediction; a gated move waits for authoritative output.
        self.target_input(b"\x1bp")
        self.set_gate(False)
        self.target_input(b"l")
        self.wait_for(lambda: self.latest_state().get("cursor_col") == 2,
                      "server did not process prediction-disabled cursor input")
        self.assert_cursor(1)
        self.set_gate(True)
        self.wait_for(lambda: self.terminal.column() == 2,
                      "disabled prediction did not render authoritative cursor")

        # Re-enable prediction and let its checkpoint/reconciliation complete.
        self.target_input(b"\x1bp")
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

    def _cold_history_demand_then_cached_navigation(self, key, expected_state):
        with self.condition:
            history_output = self.output_bytes
        self.output_trigger.touch()
        self.wait_for(lambda: self.latest_state().get("history_len", 0) > 0,
                      "server did not retain numbered history rows")
        self.wait_for(lambda: self.output_bytes > history_output,
                      "target did not receive numbered history output")

        old_target, old_target_fd = self.target, self.target_fd
        old_target.terminate()
        old_target.wait(timeout=3)
        self.reader_threads[-1].join(timeout=1)
        os.close(old_target_fd)
        # A detached client can leave the old relay at a partial frame
        # boundary. A fresh relay prevents that fragment joining the
        # reattached client's protocol trace.
        self.relay.close()
        relay_socket = self.client_runtime / "rmux-v2" / "sessions" / f"{self.name}.sock"
        server_socket = self.server_runtime / "rmux-v2" / "sessions" / f"{self.name}.sock"
        self.relay = RelayThread(relay_socket, server_socket)
        self.terminal = CursorTerminal()
        with self.condition:
            self.output_bytes = 0
        self.target, self.target_fd = self._start_client(
            "attach", self.name, env=self.client_env, capture_terminal=True
        )
        self.wait_for(lambda: self.terminal.column() is not None,
                      "reattached target did not render a cursor baseline")

        def target_input_frames():
            with self.relay.observed_lock:
                data = bytes(self.relay.client_bytes)
            return [
                (kind, payload) for kind, payload in self.relay._frames(data)
                if kind in (INPUT_SYNC, VIM_KEY_SYNC) and len(payload) >= 8
            ]

        def wait_for_target_ack(sequence, key):
            def acknowledged():
                with self.relay.observed_lock:
                    data = bytes(self.relay.server_forwarded_bytes)
                return any(
                    kind == INPUT_ACK and len(payload) in (8, 16)
                    and int.from_bytes(payload[:8], "big") == sequence
                    for kind, payload in self.relay._frames(data)
                )
            self.wait_for(acknowledged, f"{key!r} input ACK was not forwarded")

        initial_column = self.latest_state()["cursor_col"]
        self.set_gate(False)
        preflight_output = self.output_bytes
        cursor_events_before = len(self.terminal.cursor_events)
        frames_before = target_input_frames()
        self.target_input(b"l")
        self.wait_for(
            lambda: self.output_bytes > preflight_output
            and self.terminal.column() == initial_column + 1
            and self.latest_state().get("cursor_col") == initial_column + 1,
            "target was not ready to predict a cursor move before its reply",
        )
        frames_after = target_input_frames()
        self.assertEqual(len(frames_after), len(frames_before) + 1,
                         "prediction-readiness l was not delivered exactly once")
        self.assertEqual(frames_after[-1][1][8:], b"l")
        l_sequence = int.from_bytes(frames_after[-1][1][:8], "big")
        self.set_gate(True)
        wait_for_target_ack(l_sequence, b"l")
        self.wait_for(
            lambda: len(self.terminal.cursor_events) > cursor_events_before
            and self.terminal.column() == self.latest_state()["cursor_col"],
            "prediction-readiness move did not reconcile",
        )
        return_output = self.output_bytes
        cursor_events_before = len(self.terminal.cursor_events)
        frames_before = target_input_frames()
        self.target_input(b"h")
        self.wait_for(
            lambda: self.latest_state().get("cursor_col") == initial_column,
            "target cursor did not return to its baseline",
        )
        frames_after = target_input_frames()
        self.assertEqual(len(frames_after), len(frames_before) + 1,
                         "prediction-readiness h was not delivered exactly once")
        self.assertEqual(frames_after[-1][1][8:], b"h")
        h_sequence = int.from_bytes(frames_after[-1][1][:8], "big")
        wait_for_target_ack(h_sequence, b"h")
        self.wait_for(
            lambda: self.output_bytes > return_output
            and len(self.terminal.cursor_events) > cursor_events_before
            and self.terminal.column() == initial_column,
            "target did not render its return-to-baseline motion",
        )
        self.assertEqual(self.terminal.column(), self.latest_state()["cursor_col"],
                         "prediction-readiness output was not fully rendered")
        self.relay.wait_for_server_drain()

        before = self.latest_state()
        with self.relay.observed_lock:
            client_data = bytes(self.relay.client_bytes)
        input_frames_before = [
            (kind, payload) for kind, payload in self.relay._frames(client_data)
            if kind == INPUT_SYNC and len(payload) >= 8
        ]
        requests_before, _ = self.relay.history_fetches()

        self.set_gate(False)
        cold_cursor_event = self.terminal.cursor_events[-1]
        cold_output = self.output_bytes
        self.target_input(key)
        self.wait_for(
            lambda: expected_state(self.latest_state(), before),
            f"server did not apply cold {key!r} exactly once",
        )
        self.assertEqual(
            self.terminal.cursor_events[-1], cold_cursor_event,
            f"cold {key!r} moved the terminal cursor before history was fetched",
        )
        with self.relay.observed_lock:
            client_data = bytes(self.relay.client_bytes)
        input_frames_after = [
            (kind, payload) for kind, payload in self.relay._frames(client_data)
            if kind == INPUT_SYNC and len(payload) >= 8
        ]
        self.assertEqual(
            len(input_frames_after), len(input_frames_before) + 1,
            f"cold {key!r} was not delivered to the server exactly once",
        )
        self.assertEqual(
            b"".join(payload[8:] for _, payload in input_frames_after[len(input_frames_before):]),
            key, f"cold {key!r} input payload was changed or duplicated",
        )

        def new_history_request_ids():
            requests_now, _ = self.relay.history_fetches()
            return set(requests_now) - set(requests_before)

        self.wait_for(
            lambda: bool(new_history_request_ids()),
            f"cold {key!r} did not demand history",
        )
        new_request_ids = new_history_request_ids()
        self.set_gate(True)

        def complete_new_history_response():
            requests, responses = self.relay.history_fetches()
            matched = self.relay.matching_history_responses(requests, responses)
            return any(
                request_id in matched
                and len(matched[request_id]["rows"]) == requests[request_id]["count"]
                for request_id in new_request_ids
                if request_id in requests
            )
        self.wait_for(complete_new_history_response,
                      f"cold {key!r} history response omitted requested row IDs")
        self.wait_for(
            lambda: expected_state(self.latest_state(), before),
            f"cold {key!r} was replayed after its history response",
        )
        self.wait_for(
            lambda: self.output_bytes > cold_output
            and self.terminal.column() == self.latest_state().get("cursor_col"),
            f"cold {key!r} did not render after its history response",
        )
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         f"normal-mode {key!r} leaked to the application's PTY")


    def test_cold_K_fetches_history_once_then_navigates_from_cache(self):
        self._cold_history_demand_then_cached_navigation(
            b"K",
            lambda state, before:
                state.get("scrollback") == before.get("scrollback", 0) + 1
                and state.get("cursor_row") != before.get("cursor_row"),
        )

    def test_cold_gg_fetches_history_once_then_navigates_from_cache(self):
        self._cold_history_demand_then_cached_navigation(
            b"gg", lambda state, _before: state.get("cursor_row") == 0
        )

    def test_cold_count_G_fetches_history_once_then_navigates_from_cache(self):
        self._cold_history_demand_then_cached_navigation(
            b"3G", lambda state, _before: state.get("cursor_row") == 2
        )

    def test_osc_title_preserves_cached_history_for_gated_motion(self):
        self._cold_history_demand_then_cached_navigation(
            b"K",
            lambda state, before:
                state.get("scrollback") == before.get("scrollback", 0) + 1
                and state.get("cursor_row") != before.get("cursor_row"),
        )

        # A harmless title update must not invalidate the row-address mapping
        # learned from the completed cold-history response.
        with self.condition:
            title_output = self.output_bytes
        self.reset_trigger.touch()
        self.wait_for(
            lambda: self.output_bytes > title_output,
            "application title update did not reach the attached client",
        )
        self.relay.wait_for_server_drain()

        with self.relay.observed_lock:
            client_data = bytes(self.relay.client_bytes)
        input_frames_before = [
            (kind, payload) for kind, payload in self.relay._frames(client_data)
            if kind == INPUT_SYNC and len(payload) >= 8
        ]
        before = self.latest_state()
        expected_column = before["cursor_col"] + 1
        self.set_gate(False)
        with self.condition:
            predicted_output = self.output_bytes
        self.target_input(b"l")
        self.wait_for(
            lambda: self.latest_state().get("cursor_col") == expected_column,
            "server did not process the post-title motion exactly once",
        )
        with self.relay.observed_lock:
            client_data = bytes(self.relay.client_bytes)
            forwarded_data = bytes(self.relay.server_forwarded_bytes)
        input_frames_after = [
            (kind, payload) for kind, payload in self.relay._frames(client_data)
            if kind == INPUT_SYNC and len(payload) >= 8
        ]
        self.assertEqual(
            len(input_frames_after), len(input_frames_before) + 1,
            "post-title l was not delivered exactly once",
        )
        self.assertEqual(input_frames_after[-1][1][8:], b"l",
                         "post-title input frame did not contain exactly l")
        sequence = int.from_bytes(input_frames_after[-1][1][:8], "big")
        self.assertFalse(
            any(kind == INPUT_ACK and len(payload) in (8, 16)
                and int.from_bytes(payload[:8], "big") == sequence
                for kind, payload in self.relay._frames(forwarded_data)),
            "post-title l ACK crossed the closed gate before local prediction",
        )
        self.wait_for(
            lambda: self.output_bytes > predicted_output
            and self.terminal.column() == expected_column,
            "cached historical l did not predict locally while its ACK was gated",
        )
        self.set_gate(True)
        self.wait_for(
            lambda: any(
                kind == INPUT_ACK and len(payload) in (8, 16)
                and int.from_bytes(payload[:8], "big") == sequence
                for kind, payload in self.relay._frames(
                    bytes(self.relay.server_forwarded_bytes)
                )
            ),
            "post-title l ACK was not released",
        )
        self.wait_for(
            lambda: self.terminal.column() == self.latest_state().get("cursor_col"),
            "post-title cached motion did not reconcile",
        )
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "Normal-mode post-title l leaked to the application's PTY")
            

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
        # A detached connection can end mid-frame. Start a fresh relay so
        # protocol traces cannot join that fragment to the new connection.
        self.relay.close()
        relay_socket = self.client_runtime / "rmux-v2" / "sessions" / f"{self.name}.sock"
        server_socket = self.server_runtime / "rmux-v2" / "sessions" / f"{self.name}.sock"
        self.relay = RelayThread(relay_socket, server_socket)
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
        self.relay.wait_for_server_drain()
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
        # A completed cold-history fetch must leave retained rows eligible for
        # predicting Insert-mode Alt-D and Normal-mode Alt-F scrolling.
        def target_input_frames():
            with self.relay.observed_lock:
                data = bytes(self.relay.client_bytes)
            return [
                (kind, payload)
                for kind, payload in self.relay._frames(data)
                if kind in (INPUT_SYNC, VIM_KEY_SYNC)
            ]

        def wait_for_target_ack(sequence, key):
            def acknowledged():
                with self.relay.observed_lock:
                    data = bytes(self.relay.server_forwarded_bytes)
                return any(
                    kind == INPUT_ACK
                    and len(payload) in (8, 16)
                    and int.from_bytes(payload[:8], "big") == sequence
                    for kind, payload in self.relay._frames(data)
                )

            self.wait_for(acknowledged, f"{key!r} input sequence was not acknowledged")
        with self.relay.observed_lock:
            insert_row_cursors = RelayThread.row_frame_cursors(bytes(self.relay.server_bytes))
        self.assertTrue(insert_row_cursors, "Insert transition had no authoritative PTY cursor frame")
        insert_pty_cursor = insert_row_cursors[-1]
        # The target's two-line status/header region offsets application rows.
        insert_cursor_offset = 2
        insert_output_before = self.output_bytes
        insert_cursor_events_before = len(self.terminal.cursor_events)
        input_count_before_insert = len(target_input_frames())
        self.target_input(b"i")
        self.wait_for(lambda: len(target_input_frames()) > input_count_before_insert,
                      "Insert transition input did not reach the relay")
        insert_frames = target_input_frames()
        self.assertEqual(len(insert_frames), input_count_before_insert + 1,
                         "Insert transition was not delivered exactly once")
        insert_sequence = int.from_bytes(insert_frames[-1][1][:8], "big")
        self.wait_for(lambda: self.latest_state().get("mode") == "insert",
                      "i did not enter Insert after the history fetch")
        wait_for_target_ack(insert_sequence, b"i")
        expected_insert_cursor = (
            insert_pty_cursor[0] + insert_cursor_offset,
            insert_pty_cursor[1],
        )
        self.wait_for(
            lambda: self.output_bytes > insert_output_before
            and len(self.terminal.cursor_events) > insert_cursor_events_before
            and self.terminal.cursor_events[-1] == expected_insert_cursor,
            "Insert authoritative redraw did not place the cursor at the application PTY cursor",
        )



        # Insert-mode Alt-D scrolls up and returns to Normal.
        with self.relay.observed_lock:
            forwarded_before_scroll = len(self.relay.server_forwarded_bytes)
        before_scroll = dict(self.latest_state())
        terminal_start = len(self.terminal.data)
        cursor_events_before_scroll = len(self.terminal.cursor_events)
        input_count_before = len(target_input_frames())
        self.set_gate(False)
        self.target_input(b"\x1bd")
        self.wait_for(
            lambda: self.latest_state().get("mode") == "normal"
            and self.latest_state().get("scrollback") != before_scroll.get("scrollback"),
            "Insert-mode Alt-D did not scroll after the cached-history fetch",
        )
        try:
            self.wait_for(
                lambda: len(self.terminal.data) > terminal_start
                and len(self.terminal.cursor_events) > cursor_events_before_scroll
                and b"HISTORY-" in self.terminal.data[terminal_start:],
                "Insert-mode Alt-D did not predict cached viewport content before reply",
            )
        except AssertionError:
            self.fail(
                "Insert-mode Alt-D did not predict cached viewport content before reply; "
                f"before={before_scroll}, after={self.latest_state()}, "
                f"segment={bytes(self.terminal.data[terminal_start:])!r}"
            )
        input_frames = target_input_frames()
        self.assertEqual(len(input_frames), input_count_before + 1,
                         "Insert-mode Alt-D was not delivered exactly once")
        self.assertEqual(input_frames[-1][1][8:], b"\x1bd",
                         "Insert-mode Alt-D relay frame contained different input")
        alt_d_sequence = int.from_bytes(input_frames[-1][1][:8], "big")
        with self.relay.observed_lock:
            forwarded_before_reconciliation = len(self.relay.server_forwarded_bytes)
        self.assertEqual(
            forwarded_before_reconciliation,
            forwarded_before_scroll,
            "Insert-mode Alt-D received authoritative bytes before the gate opened",
        )
        predicted_cursor = self.terminal.cursor_events[-1]
        predicted_cursor_events = len(self.terminal.cursor_events)
        self.set_gate(True)
        wait_for_target_ack(alt_d_sequence, b"\x1bd")
        self.wait_for(
            lambda: len(self.terminal.cursor_events) > predicted_cursor_events
            and self.terminal.cursor_events[-1] == predicted_cursor,
            "Insert-mode Alt-D authoritative redraw omitted or changed the predicted cursor",
        )

        # Normal-mode Alt-F reverses that cached scroll from a non-boundary offset.
        with self.relay.observed_lock:
            forwarded_before_scroll = len(self.relay.server_forwarded_bytes)
        before_scroll = dict(self.latest_state())
        terminal_start = len(self.terminal.data)
        cursor_events_before_scroll = len(self.terminal.cursor_events)
        input_count_before = len(target_input_frames())
        self.set_gate(False)
        self.target_input(b"\x1bf")
        self.wait_for(
            lambda: self.latest_state().get("mode") == "normal"
            and self.latest_state().get("scrollback") != before_scroll.get("scrollback"),
            "Normal-mode Alt-F did not reverse the cached scroll",
        )
        self.wait_for(
            lambda: len(self.terminal.data) > terminal_start
            and len(self.terminal.cursor_events) > cursor_events_before_scroll
            and b"HISTORY-" in self.terminal.data[terminal_start:],
            "Normal-mode Alt-F did not predict cached viewport content before reply",
        )
        input_frames = target_input_frames()
        self.assertEqual(len(input_frames), input_count_before + 1,
                         "Normal-mode Alt-F was not delivered exactly once")
        self.assertEqual(input_frames[-1][1][8:], b"\x1bf",
                         "Normal-mode Alt-F relay frame contained different input")
        alt_f_sequence = int.from_bytes(input_frames[-1][1][:8], "big")
        with self.relay.observed_lock:
            self.assertEqual(
                len(self.relay.server_forwarded_bytes),
                forwarded_before_scroll,
                "Normal-mode Alt-F received authoritative bytes before the gate opened",
            )
        predicted_cursor = self.terminal.cursor_events[-1]
        predicted_cursor_events = len(self.terminal.cursor_events)
        self.set_gate(True)
        wait_for_target_ack(alt_f_sequence, b"\x1bf")
        self.wait_for(
            lambda: len(self.terminal.cursor_events) > predicted_cursor_events
            and self.terminal.cursor_events[-1] == predicted_cursor,
            "Normal-mode Alt-F did not reconcile after its cached prediction",
        )

        # Insert resets scrollback to zero. Alt-F is then a legitimate no-op,
        # but must still switch to Normal and be delivered/acknowledged once.
        self.target_input(b"i")
        self.wait_for(lambda: self.latest_state().get("mode") == "insert",
                      "i did not re-enter Insert before boundary Alt-F")
        self.wait_for(lambda: self.latest_state().get("scrollback") == 0,
                      "Insert mode did not reset scrollback before boundary Alt-F")
        before_boundary = dict(self.latest_state())
        boundary_input_count = len(target_input_frames())
        self.set_gate(False)
        self.target_input(b"\x1bf")
        self.wait_for(
            lambda: self.latest_state().get("mode") == "normal",
            "boundary Insert-mode Alt-F did not switch to Normal",
        )
        self.assertEqual(self.latest_state().get("scrollback"), before_boundary["scrollback"],
                         "boundary Insert-mode Alt-F changed scrollback")
        input_frames = target_input_frames()
        self.assertEqual(len(input_frames), boundary_input_count + 1,
                         "boundary Insert-mode Alt-F was not delivered exactly once")
        self.assertEqual(input_frames[-1][1][8:], b"\x1bf",
                         "boundary Insert-mode Alt-F relay frame contained different input")
        boundary_alt_f_sequence = int.from_bytes(input_frames[-1][1][:8], "big")

        def boundary_reply():
            with self.relay.observed_lock:
                server = RelayThread._frames(bytes(self.relay.server_bytes))
                forwarded = RelayThread._frames(
                    bytes(self.relay.server_forwarded_bytes)
                )
            def causal(frames):
                return (
                    any(kind == INPUT_ACK and len(payload) == 16
                        and int.from_bytes(payload[:8], "big")
                        == boundary_alt_f_sequence for kind, payload in frames)
                    and any(kind == STATE_EVENT_END and len(payload) == 16
                            and int.from_bytes(payload[8:], "big")
                            == boundary_alt_f_sequence for kind, payload in frames)
                )
            return causal(server), causal(forwarded)

        self.wait_for(
            lambda: boundary_reply()[0],
            "boundary Alt-F causal reply did not reach the closed gate",
        )
        self.assertFalse(boundary_reply()[1],
                         "boundary Alt-F causal reply crossed the closed gate")
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "Alt-D/F scroll input leaked to the application's PTY")
        self.set_gate(True)
        wait_for_target_ack(boundary_alt_f_sequence, b"\x1bf")
        self.wait_for(
            lambda: boundary_reply()[1],
            "boundary Alt-F causal reply did not cross the open gate",
        )

        self.set_gate(False)

        # Counted movement remains exact after a history response is cached.
        before_count = self.latest_state()["cursor_row"]
        count_input_before = len(target_input_frames())
        with self.condition:
            before_count_output = self.output_bytes
        self.target_input(b"2")
        self.wait_for(
            lambda: self.latest_state().get("count") == 2,
            "server did not retain the partial Vim count",
        )
        self.target_input(b"k")
        self.wait_for(lambda: len(target_input_frames()) > count_input_before + 1,
                      "counted motion inputs did not reach the relay")
        counted_frames = target_input_frames()
        self.assertEqual(len(counted_frames), count_input_before + 2,
                         "count prefix and motion were not delivered exactly once")
        self.assertEqual([frame[1][8:] for frame in counted_frames[count_input_before:]],
                         [b"2", b"k"], "counted motion relay inputs differed")
        counted_sequence = int.from_bytes(counted_frames[-1][1][:8], "big")
        self.wait_for(
            lambda: self.output_bytes > before_count_output,
            "counted motion did not predict before its authoritative reply",
        )
        self.wait_for(
            lambda: self.latest_state().get("cursor_row") == before_count - 2,
            "server did not apply the counted motion exactly once",
        )
        counted_row = self.latest_state()["cursor_row"]
        self.set_gate(True)
        wait_for_target_ack(counted_sequence, b"2k")
        self.wait_for(
            lambda: self.terminal.column() == self.latest_state()["cursor_col"],
            "counted motion did not reconcile its authoritative cursor",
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
        off_start = len(self.terminal.data)
        self.target_input(b"\x1bp")
        self.wait_for(lambda: b"Predict off" in self.terminal.data[off_start:],
                      "prediction was not disabled before live history output")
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
            lambda: b"Predict active" in self.terminal.data[toggle_start:],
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
    def test_gated_pagedown_input_frame_then_normal_binding(self):
        self._prepare_complete_cached_viewport()
        state_before = dict(self.latest_state())
        self.assertGreater(state_before.get("scrollback", 0), 0,
                           "fixture did not place the viewport in history")
        output_start = len(self.terminal.data)
        output_before = self.output_bytes
        cursor_events_before = len(self.terminal.cursor_events)
        with self.relay.observed_lock:
            client_input_count_before = sum(
                kind in (INPUT_SYNC, VIM_KEY_SYNC)
                for kind, _payload in RelayThread._frames(bytes(self.relay.client_bytes))
            )

        def action_reply():
            with self.relay.observed_lock:
                client = bytes(self.relay.client_bytes)
                server = bytes(self.relay.server_bytes)
                forwarded = bytes(self.relay.server_forwarded_bytes)
            input_frames = [
                payload
                for kind, payload in RelayThread._frames(client)
                if kind in (INPUT_SYNC, VIM_KEY_SYNC)
            ]
            if len(input_frames) <= client_input_count_before:
                return None
            sequence = int.from_bytes(
                input_frames[client_input_count_before][:8], "big"
            )

            def causal(data):
                frames = RelayThread._frames(data)
                return (
                    any(kind == INPUT_ACK and len(payload) == 16
                        and int.from_bytes(payload[:8], "big") == sequence
                        for kind, payload in frames)
                    and any(kind == STATE_EVENT_END and len(payload) == 16
                            and int.from_bytes(payload[8:], "big") == sequence
                            for kind, payload in frames)
                )

            return sequence, causal(server), causal(forwarded)

        self.set_gate(False)
        self.target_input(b"\x1b[6~l")
        self.wait_for(
            lambda: self.latest_state().get("scrollback")
            != state_before["scrollback"]
            and self.latest_state().get("cursor_col") != state_before["cursor_col"],
            "PageDown followed by a Normal binding did not change historical state",
        )
        self.wait_for(
            lambda: self.output_bytes > output_before
            and len(self.terminal.cursor_events) > cursor_events_before
            and b"OUTPUT-" in self.terminal.data[output_start:],
            "PageDown did not predict cached historical content before ACK",
        )

        self.assertEqual(self.latest_state().get("mode"), "normal",
                         "server left Normal mode before the gated PageDown reply")
        self.wait_for(
            lambda: (action_reply() or (None, False, False))[1],
            "PageDown's authoritative reply and causal fence did not reach the closed gate",
        )
        sequence, _, forwarded_causal = action_reply()
        self.assertFalse(forwarded_causal,
                         "PageDown's causal reply crossed the closed gate")
        with self.relay.observed_lock:
            gated_frames = RelayThread._frames(bytes(self.relay.client_bytes))
        gated_inputs = [
            payload for kind, payload in gated_frames
            if kind in (INPUT_SYNC, VIM_KEY_SYNC)
        ]
        self.assertEqual(len(gated_inputs), client_input_count_before + 1,
                         "PageDown and its binding were not sent in one input frame")
        self.assertEqual(gated_inputs[-1][8:], b"\x1b[6~l",
                         "input frame did not preserve the complete PageDown before its binding")
        self.assertEqual(int.from_bytes(gated_inputs[-1][:8], "big"), sequence)
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "PageDown or its Normal binding was duplicated to the PTY")

        self.set_gate(True)
        self.wait_for(
            lambda: (action_reply() or (None, False, False))[2]
            and self.terminal.column() == self.latest_state().get("cursor_col")
            and self.latest_state().get("mode") == "normal",
            "PageDown's causal reply did not reconcile after gate release",
        )
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "PageDown or its Normal binding was duplicated after ACK")

    def test_gated_visual_entry_on_cached_historical_row(self):
        self._prepare_complete_cached_viewport()
        state_before = dict(self.latest_state())
        fixture_text = b"OUTPUT-"
        self.assertIn(fixture_text, self.terminal.data,
                      "historical output was not present in the rendered fixture")
        output_start = len(self.terminal.data)
        output_before = self.output_bytes
        cursor_events_before = len(self.terminal.cursor_events)

        def visual_state_count(frames):
            return sum(
                kind == VIM_STATE and json.loads(payload).get("mode") == "visual"
                for kind, payload in frames
            )

        self.set_gate(False)
        with self.relay.observed_lock:
            server_baseline = len(
                RelayThread._frames(bytes(self.relay.server_bytes))
            )
            forwarded_baseline = len(
                RelayThread._frames(bytes(self.relay.server_forwarded_bytes))
            )
            client_input_baseline = len(
                RelayThread._frames(bytes(self.relay.client_bytes))
            )
        self.target_input(b"v")

        def target_input_frames():
            with self.relay.observed_lock:
                frames = RelayThread._frames(bytes(self.relay.client_bytes))
            return [
                (kind, payload)
                for kind, payload in frames[client_input_baseline:]
                if kind in (INPUT_SYNC, VIM_KEY_SYNC) and len(payload) >= 8
            ]

        self.wait_for(lambda: bool(target_input_frames()),
                      "Visual entry input did not reach the relay")
        target_frames = target_input_frames()
        self.assertEqual(len(target_frames), 1,
                         "Visual entry was not sent in exactly one input frame")
        _, target_payload = target_frames[0]
        sequence = int.from_bytes(target_payload[:8], "big")

        self.wait_for(
            lambda: self.latest_state().get("mode") == "visual"
            and self.latest_state().get("selection_anchor")
            == [state_before["cursor_row"], state_before["cursor_col"]],
            "server did not enter Visual at the historical cursor",
        )
        self.wait_for(
            lambda: self.output_bytes > output_before
            and len(self.terminal.data) > output_start
            and fixture_text in self.terminal.data[output_start:]
            and len(self.terminal.cursor_events) > cursor_events_before,
            "Visual entry did not redraw the historical viewport before ACK",
        )

        def terminal_cursor_is_styled():
            row, col = self.terminal.cursor_events[-1]
            cells = self.terminal.cells.get(row, {})
            selected = cells.get(col)
            adjacent = cells.get(col + 1)
            return (
                selected is not None
                and adjacent is not None
                and selected[1] != adjacent[1]
            )

        self.wait_for(
            terminal_cursor_is_styled,
            "Visual prediction did not style the actual terminal cursor cell "
            "before ACK",
        )

        def server_frames_after_baseline():
            with self.relay.observed_lock:
                frames = RelayThread._frames(bytes(self.relay.server_bytes))
            return frames[server_baseline:]

        def forwarded_frames_after_baseline():
            with self.relay.observed_lock:
                frames = RelayThread._frames(
                    bytes(self.relay.server_forwarded_bytes)
                )
            return frames[forwarded_baseline:]

        def visual_reply_arrived_at_relay():
            frames = server_frames_after_baseline()
            return (
                any(
                    kind == VIM_STATE and json.loads(payload).get("mode") == "visual"
                    for kind, payload in frames
                )
                and any(
                    kind == INPUT_ACK and len(payload) == 16
                    and int.from_bytes(payload[:8], "big") == sequence
                    for kind, payload in frames
                )
                and any(
                    kind == STATE_EVENT_END and len(payload) == 16
                    and int.from_bytes(payload[8:], "big") == sequence
                    for kind, payload in frames
                )
            )

        self.wait_for(
            visual_reply_arrived_at_relay,
            "Visual reply, causal ACK, and event fence did not reach the closed gate",
        )
        self.assertEqual(self.latest_state().get("cursor_row"), state_before["cursor_row"])
        self.assertEqual(self.latest_state().get("cursor_col"), state_before["cursor_col"])
        held_frames = forwarded_frames_after_baseline()
        self.assertEqual(
            visual_state_count(held_frames), 0,
            "Visual entry reply crossed the closed gate",
        )
        self.assertFalse(any(
            kind == INPUT_ACK and len(payload) == 16
            and int.from_bytes(payload[:8], "big") == sequence
            for kind, payload in held_frames
        ), "Visual entry's causal ACK crossed the closed gate")
        self.assertFalse(any(
            kind == STATE_EVENT_END and len(payload) == 16
            and int.from_bytes(payload[8:], "big") == sequence
            for kind, payload in held_frames
        ), "Visual entry's causal event fence crossed the closed gate")

        output_before_open = self.output_bytes
        cursor_events_before_open = len(self.terminal.cursor_events)
        terminal_data_before_open = len(self.terminal.data)
        self.set_gate(True)
        self.wait_for(
            lambda: (
                visual_state_count(forwarded_frames_after_baseline()) == 1
                and sum(
                    kind == INPUT_ACK and len(payload) == 16
                    and int.from_bytes(payload[:8], "big") == sequence
                    for kind, payload in forwarded_frames_after_baseline()
                ) == 1
                and sum(
                    kind == STATE_EVENT_END and len(payload) == 16
                    and int.from_bytes(payload[8:], "big") == sequence
                    for kind, payload in forwarded_frames_after_baseline()
                ) == 1
                and self.output_bytes > output_before_open
                and len(self.terminal.cursor_events) > cursor_events_before_open
                and fixture_text in self.terminal.data[terminal_data_before_open:]
                and terminal_cursor_is_styled()
                and self.latest_state().get("mode") == "visual"
                and self.latest_state().get("selection_anchor")
                == [state_before["cursor_row"], state_before["cursor_col"]]
            ),
            "Visual reply did not commit at its forwarded event fence and redraw",
        )

        self.assertIn(fixture_text, self.terminal.data,
                      "authoritative Visual redraw lost historical fixture output")
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "Visual entry was duplicated to the application's PTY")

 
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
        off_start = len(self.terminal.data)
        self.target_input(b"\x1bp")
        self.wait_for(lambda: b"Predict off" in self.terminal.data[off_start:],
                      "prediction did not turn off before gated history reset")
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
        self.wait_for(
            lambda: self.terminal.column() == self.latest_state()["cursor_col"],
            "clean Normal cursor baseline did not render",
        )
        off_start = len(self.terminal.data)
        self.target_input(b"\x1bp")
        self.wait_for(lambda: b"Predict off" in self.terminal.data[off_start:],
                      "prediction was not disabled before selection setup")
        toggle_terminal_start = len(self.terminal.data)
        self.target_input(b"\x1bp")
        self.wait_for(
            lambda: b"Predict active" in self.terminal.data[toggle_terminal_start:],
            "prediction was not enabled before selection setup",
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
        self.target_input(b"\x1b\x1b")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "Neovim did not return to Normal mode")
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "Normal cursor did not settle before Insert transition")
        self.set_gate(False)
        input_start = len(self.capture.read_bytes())
        toggle_off_start = len(self.terminal.data)
        self.target_input(b"i")
        self.target_input(b"\x1b=")
        self.target_input(b"\x1bp")
        self.wait_for(
            lambda: self.capture.exists()
            and self.capture.read_bytes()[input_start:].endswith(b"\x1bp"),
            "pending Insert Alt-P did not reach the application",
        )
        self.assertEqual(self.capture.read_bytes()[input_start:].count(b"\x1bp"), 1,
                         "Alt-P was duplicated at the application input fence")
        self.assertNotIn(
            b"Predict off",
            self.terminal.data[toggle_off_start:],
            "Alt-P was consumed as an rmux binding during the pending Insert transition",
        )
        self.wait_for(lambda: self.latest_state().get("mode") == "insert",
                      "Neovim did not accept the pending Insert transition")
        self.set_gate(True)
        self.target_input(b"\x1b\x1b")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "Neovim did not return to Normal mode")
        off_start = len(self.terminal.data)
        self.target_input(b"\x1bp")
        self.wait_for(lambda: b"Predict off" in self.terminal.data[off_start:],
                      "prediction did not turn off before gated mode transition")

        insert_render_start = self.output_bytes
        self.target_input(b"i")
        self.wait_for(lambda: self.latest_state().get("mode") == "insert",
                      "Neovim did not enter Insert before the gated escape")
        self.wait_for(lambda: self.output_bytes > insert_render_start,
                      "target client did not render Insert before the gated escape")
        self.set_gate(False)
        active_start = len(self.terminal.data)
        self.target_input(b"\x1b\x1b")
        self.target_input(b"\x1bp")
        self.wait_for(
            lambda: any(
                label in self.terminal.data[active_start:]
                for label in (b"Predict active", b"Predict unavailable")
            ),
            f"Alt-Escape then Alt-P did not enable prediction before replies; "
            f"state={self.latest_state()}, tail={self.terminal.data[-100:]!r}",
        )
        inverse_start = len(self.terminal.data)
        self.target_input(b"\x1bp")
        self.wait_for(lambda: b"Predict off" in self.terminal.data[inverse_start:],
                      "inverse Alt-P did not disable prediction before replies")
        self.set_gate(True)
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "gated Normal-mode transition did not reconcile")

        focus_active_start = len(self.terminal.data)
        self.target_input(b"\x1bp")
        self.wait_for(
            lambda: any(
                label in self.terminal.data[focus_active_start:]
                for label in (b"Predict active", b"Predict unavailable")
            ),
            "prediction was not enabled before the no-op focus command",
        )

        focus_noop_output_start = self.output_bytes

        with self.relay.observed_lock:
            client_frame_start = len(self.relay.client_bytes)
            server_frame_start = len(self.relay.server_bytes)
        self.target_input(b"\x0c")

        def focus_boundary_installed():
            with self.relay.observed_lock:
                client_frames = RelayThread._frames(
                    self.relay.client_bytes[client_frame_start:]
                )
                server_frames = RelayThread._frames(
                    self.relay.server_bytes[server_frame_start:]
                )
            sequences = [
                int.from_bytes(payload[:8], "big")
                for kind, payload in client_frames
                if kind == INPUT_SYNC and len(payload) == 8
            ]
            if not sequences:
                return False
            sequence = sequences[-1]
            acknowledged = any(
                kind == INPUT_ACK
                and len(payload) in (8, 16)
                and int.from_bytes(payload[:8], "big") >= sequence
                for kind, payload in server_frames
            )
            event_ended = any(
                kind == STATE_EVENT_END
                and len(payload) == 16
                and int.from_bytes(payload[8:], "big") == sequence
                for kind, payload in server_frames
            )
            resync_revisions = [
                int.from_bytes(payload, "big")
                for kind, payload in client_frames
                if kind == STATE_RESYNC and len(payload) == 8
            ]
            checkpoint_started = any(
                kind == STATE_CHECKPOINT_START
                and len(payload) == 8
                and int.from_bytes(payload, "big") in resync_revisions
                for kind, payload in server_frames
            )
            checkpoint_finished = any(
                kind == STATE_CHECKPOINT_END and len(payload) == 8
                for kind, payload in server_frames
            )
            checkpoint_complete = checkpoint_started and checkpoint_finished
            return acknowledged and (
                checkpoint_complete if resync_revisions else event_ended
            )

        try:
            self.wait_for(
                focus_boundary_installed,
                "no-op next-buffer state event did not complete its input fence",
            )
        except AssertionError:
            with self.relay.observed_lock:
                client_frames = RelayThread._frames(
                    self.relay.client_bytes[client_frame_start:]
                )
                server_frames = RelayThread._frames(
                    self.relay.server_bytes[server_frame_start:]
                )
            self.fail(
                "no-op next-buffer state event did not complete its input fence; "
                f"client_frames={[(kind, payload.hex()) for kind, payload in client_frames]}, "
                f"server_frames={[(kind, payload.hex()) for kind, payload in server_frames]}"
            )
        focus_noop_toggle_start = len(self.terminal.data)
        self.target_input(b"\x1bp")
        try:
            self.wait_for(
                lambda: b"Predict off" in self.terminal.data[focus_noop_toggle_start:],
                "no-op next-buffer command left prediction enabled",
            )
        except AssertionError:
            with self.relay.observed_lock:
                client_frames = RelayThread._frames(
                    self.relay.client_bytes[client_frame_start:]
                )
                server_frames = RelayThread._frames(
                    self.relay.server_bytes[server_frame_start:]
                )
            client_summary = [
                (kind, len(payload), payload.hex())
                for kind, payload in client_frames
            ]
            server_summary = [
                (
                    kind,
                    len(payload),
                    int.from_bytes(payload[:8], "big")
                    if kind == INPUT_ACK and len(payload) in (8, 16)
                    else None,
                )
                for kind, payload in server_frames
            ]
            self.fail(
                "no-op next-buffer command left prediction enabled; "
                f"state={self.latest_state()}, "
                f"output_delta={self.output_bytes - focus_noop_output_start}, "
                f"client_frames={client_summary}, "
                f"server_frames={server_summary}, "
                f"terminal_tail={self.terminal.data[-160:]!r}"
            )


        pending_g_off_start = len(self.terminal.data)
        capture_before_pending_g = self.capture.read_bytes() if self.capture.exists() else b""
        self.set_gate(False)
        pending_g_toggle_start = len(self.terminal.data)
        self.target_input(b"gi")
        self.target_input(b"\x1bp")
        self.wait_for(
            lambda: any(
                label in self.terminal.data[pending_g_toggle_start:]
                for label in (b"Predict active", b"Predict unavailable")
            ),
            "pending g+i incorrectly shadowed Normal mode before Alt-P",
        )
        self.assertEqual(
            self.capture.read_bytes() if self.capture.exists() else b"",
            capture_before_pending_g,
            "pending g+i or Alt-P leaked to the application PTY",
        )
        self.set_gate(True)
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "pending g+i did not reconcile to Normal mode")

        pending_g2_off_start = len(self.terminal.data)
        self.target_input(b"\x1bp")
        self.wait_for(lambda: b"Predict off" in self.terminal.data[pending_g2_off_start:],
                      "prediction did not turn off before gated g2i")
        capture_before_pending_g2 = self.capture.read_bytes() if self.capture.exists() else b""
        self.set_gate(False)
        pending_g2_toggle_start = len(self.terminal.data)
        self.target_input(b"g")
        self.target_input(b"2")
        self.target_input(b"i")
        self.target_input(b"\x1bp")
        self.wait_for(
            lambda: any(
                label in self.terminal.data[pending_g2_toggle_start:]
                for label in (b"Predict active", b"Predict unavailable")
            ),
            "pending g2i incorrectly shadowed Normal mode before Alt-P",
        )
        self.assertEqual(
            self.capture.read_bytes() if self.capture.exists() else b"",
            capture_before_pending_g2,
            "pending g2i or Alt-P leaked to the application PTY",
        )
        self.set_gate(True)
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "pending g2i did not reconcile to Normal mode")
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
        state_updates_before_normal_input = self.observer_state_update_count()
        self.direct_input(1, b"\x1b\x1b")
        self.wait_for(
            lambda: self.observer_state_update_count() > state_updates_before_normal_input
            and self.latest_state().get("mode") == "normal",
            "control input did not establish a fresh Normal-mode state before app control",
        )
        self.wait_for(
            lambda: len(self.terminal.cursor_events) > mode_render_start
            and self.terminal.column() == self.latest_state()["cursor_col"],
            "target client did not render the Normal-mode state",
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


    def _gated_cursor_prediction(self, keys, expected_col=None, state_check=None):
        self.set_gate(False)
        output_before = self.output_bytes
        state_updates_before = self.observer_state_update_count()
        self.target_input(keys)

        def authoritative_target_reached():
            state = self.latest_state()
            return (
                self.observer_state_update_count() > state_updates_before
                and state.get("cursor_col") is not None
                and (expected_col is None or state.get("cursor_col") == expected_col)
                and (state_check is None or state_check(state))
            )

        self.wait_for(
            authoritative_target_reached,
            f"server did not process gated input {keys!r} to its target state",
        )
        state = self.latest_state()
        self.assertGreater(state.get("cursor_col", -1), -1)
        if expected_col is not None:
            self.assertEqual(state["cursor_col"], expected_col)
        try:
            self.wait_for(
                lambda: self.output_bytes > output_before
                and self.terminal.column() == self.latest_state().get("cursor_col"),
                f"{keys!r} did not predict the authoritative cursor before ACK",
            )
        except AssertionError:
            self.fail(
                f"{keys!r} did not predict before ACK; "
                f"state={self.latest_state()}, rendered={self.terminal.cursor_events[-1:]}"
            )
        predicted_col = self.terminal.column()
        output_at_prediction = self.output_bytes
        self.set_gate(True)
        self.wait_for(
            lambda: self.output_bytes > output_at_prediction
            and self.terminal.column() == self.latest_state().get("cursor_col"),
            f"{keys!r} did not reconcile after ACK",
        )
        self.assertEqual(self.terminal.column(), predicted_col,
                         f"{keys!r} rewound during authoritative reconciliation")
        self.set_gate(False)

    def test_gated_motion_matrix_cursors_counts_words_and_line_boundaries(self):
        # This fixture has indentation, punctuation, a wide Unicode cell, and
        # a second underscore-delimited identifier row.

        self._gated_cursor_prediction(b"l", expected_col=1)
        self._gated_cursor_prediction(b"3l", expected_col=4)
        self._gated_cursor_prediction(b"0", expected_col=0)
        self._gated_cursor_prediction(b"^", expected_col=2)
        self._gated_cursor_prediction(b"$")
        self._gated_cursor_prediction(b"0")
        self._gated_cursor_prediction(b"w", expected_col=2)
        self._gated_cursor_prediction(b"2w", expected_col=10)
        self._gated_cursor_prediction(b"b", expected_col=8)
        self._gated_cursor_prediction(b"e", expected_col=9)
        self._gated_cursor_prediction(b"b", expected_col=8)
        self._gated_cursor_prediction(b"W", expected_col=14)
        self._gated_cursor_prediction(b"E", expected_col=17)
        self._gated_cursor_prediction(b"B", expected_col=14)
        self._gated_cursor_prediction(b"h", expected_col=13)
        self._gated_cursor_prediction(b"j", state_check=lambda s: s.get("cursor_row") == 1)
        self._gated_cursor_prediction(b"0", expected_col=0)
        self._gated_cursor_prediction(b"2w", expected_col=14)
        self._gated_cursor_prediction(
            b"2b", expected_col=14,
            state_check=lambda s: s.get("cursor_row") == 0,
        )
        self._gated_cursor_prediction(b"ggh", state_check=lambda s: s.get("cursor_row") == 0)
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "Normal-mode motions were duplicated to the application's PTY")

    def test_gated_motion_matrix_document_and_viewport_targets(self):
        self._gated_cursor_prediction(b"gl")
        self._gated_cursor_prediction(b"gh")
        self._gated_cursor_prediction(b"j", state_check=lambda s: s.get("cursor_row") == 1)
        self._gated_cursor_prediction(b"H")
        self._gated_cursor_prediction(b"M")
        self._gated_cursor_prediction(b"L")
        self._gated_cursor_prediction(b"gg", state_check=lambda s: s.get("cursor_row") == 0)
        self._gated_cursor_prediction(b"G")
        self._gated_cursor_prediction(b"2gg", state_check=lambda s: s.get("cursor_row") == 1)
        self._gated_cursor_prediction(b"3G", state_check=lambda s: s.get("cursor_row") == 2)
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "document/view motions were duplicated to the application's PTY")

    def test_gated_motion_matrix_visual_selection(self):

        # CursorTerminal is position-only; selection colors/cells are not
        # parsed here. The test gates the actual redraw and checks its
        # authoritative anchor/endpoint, while the existing visual-yank case
        # separately validates the confirmed clipboard payload.
        self._gated_cursor_prediction(
            b"v",
            state_check=lambda state: state.get("mode") == "visual"
            and state.get("selection_anchor") == [0, 0],
        )
        self._gated_cursor_prediction(b"3l", expected_col=3)
        self.assertEqual(self.latest_state().get("selection_anchor"), [0, 0])
        self._gated_cursor_prediction(
            b"o",
            state_check=lambda state: state.get("selection_anchor") == [0, 3]
            and state.get("cursor_col") == 0,
        )
        self._gated_cursor_prediction(
            b"V", state_check=lambda state: state.get("mode") == "visual-line"
        )
        self._gated_cursor_prediction(
            b"\x16", state_check=lambda state: state.get("mode") == "visual-block"
        )
        self._gated_cursor_prediction(
            b"t", state_check=lambda state: state.get("mode") == "visual"
        )
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "Visual selection keys were duplicated to the application's PTY")
        self.set_gate(True)
        self.target_input(b"\x1b")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "Escape did not leave the predicted Visual selection")
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "Visual Escape did not reconcile")

    def test_gated_motion_matrix_search(self):
        # Search is a prompt transition rather than a cursor-only action. The
        # preview and query must render while the server reply remains gated.
        search_start = len(self.terminal.data)
        self.target_input(b"/")
        self.wait_for(lambda: self.latest_state().get("mode") == "search",
                      "server did not enter forward search")
        self.wait_for(lambda: b"/" in self.terminal.data[search_start:],
                      "forward-search prompt was not predicted before ACK")
        self.target_input("界".encode())
        self.wait_for(lambda: self.latest_state().get("prompt") == "界",
                      "server did not accept the Unicode search query")
        self.wait_for(lambda: b"/\xe7\x95\x8c" in self.terminal.data[search_start:],
                      "Unicode search prompt was not predicted before ACK")
        self.target_input(b"\x7f")
        self.wait_for(lambda: self.latest_state().get("prompt") == "",
                      "search backspace did not remove the Unicode query")
        self.target_input(b"\x1b")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "search cancel did not restore Normal mode")
        self.set_gate(True)
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "cancelled search did not reconcile")

    def test_gated_motion_matrix_search_navigation(self):
        self.wait_for(lambda: self.latest_state().get("cursor_row") == 0
                      and self.latest_state().get("cursor_col") == 0,
                      "search-navigation fixture did not start at its first cell")

        self.set_gate(False)
        search_start = len(self.terminal.data)
        self.target_input(b"/")
        self.wait_for(lambda: self.latest_state().get("mode") == "search",
                      "server did not open forward search")
        self.wait_for(lambda: b"/" in self.terminal.data[search_start:],
                      "forward-search prompt was not predicted before query input")
        query_output = self.output_bytes
        self.target_input(b"a")
        self.wait_for(lambda: self.latest_state().get("prompt") == "a",
                      "server did not receive the repeated-match query")
        self.wait_for(lambda: self.output_bytes > query_output
                      and self.terminal.column() == self.latest_state().get("cursor_col"),
                      "repeated-match preview did not predict before ACK")
        self.target_input(b"\r")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal"
                      and self.latest_state().get("search") == "a",
                      "forward search did not commit")
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "committed search match was not predicted before ACK")
        self.set_gate(True)
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "committed search did not reconcile")
        for key in (b"n", b"N"):
            before = dict(self.latest_state())
            self._gated_cursor_prediction(
                key,
                state_check=lambda state, previous=before:
                state.get("cursor_row") != previous.get("cursor_row")
                or state.get("cursor_col") != previous.get("cursor_col"),
            )

        # With the reply gate open, wait for the authoritative gg0 redraw
        # before starting backward search. gg0 is now a supported motion and
        # does not request the recovery checkpoint this test used to expect.
        setup_output = self.output_bytes
        reset_updates = self.observer_state_update_count()
        self.target_input(b"gg0")
        self.wait_for(lambda: self.observer_state_update_count() > reset_updates
                      and self.latest_state().get("cursor_row") == 0
                      and self.latest_state().get("cursor_col") == 0,
                      "backward-search setup did not return to the first cell")
        self.wait_for(lambda: self.output_bytes > setup_output
                      and self.terminal.column() == 0,
                      "backward-search setup reply did not render the first cell")
        self.set_gate(False)
        backward_start = len(self.terminal.data)
        self.target_input(b"?")
        self.wait_for(lambda: self.latest_state().get("mode") == "search",
                      "server did not open backward search")
        self.wait_for(lambda: b"?" in self.terminal.data[backward_start:],
                      "backward-search prompt was not predicted before query input")
        self.target_input(b"a")
        self.wait_for(lambda: self.latest_state().get("prompt") == "a",
                      "server did not receive the backward-search query")
        self.target_input(b"\r")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal"
                      and self.latest_state().get("search") == "a",
                      "backward search did not commit")
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "backward match was not predicted before ACK")
        self.set_gate(True)
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "backward search did not reconcile")
        # Match aliases move independently of the committed search direction.
        for key in (b",", b";"):
            before = dict(self.latest_state())
            self._gated_cursor_prediction(
                key,
                state_check=lambda state, previous=before:
                state.get("cursor_row") != previous.get("cursor_row")
                or state.get("cursor_col") != previous.get("cursor_col"),
            )

    def test_gated_motion_matrix_cursors_counts_words_and_line_boundaries(self):
        # This fixture has indentation, punctuation, a wide Unicode cell, and
        # a second underscore-delimited identifier row.

        self._gated_cursor_prediction(b"l", expected_col=1)
        self._gated_cursor_prediction(b"3l", expected_col=4)
        self._gated_cursor_prediction(b"0", expected_col=0)
        self._gated_cursor_prediction(b"^", expected_col=2)
        self._gated_cursor_prediction(b"$")
        self._gated_cursor_prediction(b"0")
        self._gated_cursor_prediction(b"w", expected_col=2)
        self._gated_cursor_prediction(b"2w", expected_col=10)
        self._gated_cursor_prediction(b"b", expected_col=8)
        self._gated_cursor_prediction(b"e", expected_col=9)
        self._gated_cursor_prediction(b"b", expected_col=8)
        self._gated_cursor_prediction(b"W", expected_col=14)
        self._gated_cursor_prediction(b"E", expected_col=17)
        self._gated_cursor_prediction(b"B", expected_col=14)
        self._gated_cursor_prediction(b"h", expected_col=13)
        self._gated_cursor_prediction(b"j", state_check=lambda s: s.get("cursor_row") == 1)
        self._gated_cursor_prediction(b"0", expected_col=0)
        self._gated_cursor_prediction(b"2w", expected_col=14)
        self._gated_cursor_prediction(
            b"2b", expected_col=14,
            state_check=lambda s: s.get("cursor_row") == 0,
        )
        self._gated_cursor_prediction(b"ggh", state_check=lambda s: s.get("cursor_row") == 0)
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "Normal-mode motions were duplicated to the application's PTY")

    def test_gated_motion_matrix_document_and_viewport_targets(self):
        self._gated_cursor_prediction(b"gl")
        self._gated_cursor_prediction(b"gh")
        self._gated_cursor_prediction(b"j", state_check=lambda s: s.get("cursor_row") == 1)
        self._gated_cursor_prediction(b"H")
        self._gated_cursor_prediction(b"M")
        self._gated_cursor_prediction(b"L")
        self._gated_cursor_prediction(b"gg", state_check=lambda s: s.get("cursor_row") == 0)
        self._gated_cursor_prediction(b"G")
        self._gated_cursor_prediction(b"2gg", state_check=lambda s: s.get("cursor_row") == 1)
        self._gated_cursor_prediction(b"3G", state_check=lambda s: s.get("cursor_row") == 2)
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "document/view motions were duplicated to the application's PTY")

    def test_gated_motion_matrix_visual_selection(self):

        # CursorTerminal is position-only; selection colors/cells are not
        # parsed here. The test gates the actual redraw and checks its
        # authoritative anchor/endpoint, while the existing visual-yank case
        # separately validates the confirmed clipboard payload.
        self._gated_cursor_prediction(
            b"v",
            state_check=lambda state: state.get("mode") == "visual"
            and state.get("selection_anchor") == [0, 0],
        )
        self._gated_cursor_prediction(b"3l", expected_col=3)
        self.assertEqual(self.latest_state().get("selection_anchor"), [0, 0])
        self._gated_cursor_prediction(
            b"o",
            state_check=lambda state: state.get("selection_anchor") == [0, 3]
            and state.get("cursor_col") == 0,
        )
        self._gated_cursor_prediction(
            b"V", state_check=lambda state: state.get("mode") == "visual-line"
        )
        self._gated_cursor_prediction(
            b"\x16", state_check=lambda state: state.get("mode") == "visual-block"
        )
        self._gated_cursor_prediction(
            b"t", state_check=lambda state: state.get("mode") == "visual"
        )
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "Visual selection keys were duplicated to the application's PTY")
        self.set_gate(True)
        self.target_input(b"\x1b")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "Escape did not leave the predicted Visual selection")
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "Visual Escape did not reconcile")

    def test_gated_motion_matrix_search(self):
        # Search is a prompt transition rather than a cursor-only action. The
        # preview and query must render while the server reply remains gated.
        search_start = len(self.terminal.data)
        self.target_input(b"/")
        self.wait_for(lambda: self.latest_state().get("mode") == "search",
                      "server did not enter forward search")
        self.wait_for(lambda: b"/" in self.terminal.data[search_start:],
                      "forward-search prompt was not predicted before ACK")
        self.target_input("界".encode())
        self.wait_for(lambda: self.latest_state().get("prompt") == "界",
                      "server did not accept the Unicode search query")
        self.wait_for(lambda: b"/\xe7\x95\x8c" in self.terminal.data[search_start:],
                      "Unicode search prompt was not predicted before ACK")
        self.target_input(b"\x7f")
        self.wait_for(lambda: self.latest_state().get("prompt") == "",
                      "search backspace did not remove the Unicode query")
        self.target_input(b"\x1b")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "search cancel did not restore Normal mode")
        self.set_gate(True)
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "cancelled search did not reconcile")


    def test_gated_motion_matrix_search_navigation(self):
        self.wait_for(lambda: self.latest_state().get("cursor_row") == 0
                      and self.latest_state().get("cursor_col") == 0,
                      "search-navigation fixture did not start at its first cell")

        self.set_gate(False)
        search_start = len(self.terminal.data)
        self.target_input(b"/")
        self.wait_for(lambda: self.latest_state().get("mode") == "search",
                      "server did not open forward search")
        self.wait_for(lambda: b"/" in self.terminal.data[search_start:],
                      "forward-search prompt was not predicted before query input")
        query_output = self.output_bytes
        self.target_input(b"a")
        self.wait_for(lambda: self.latest_state().get("prompt") == "a",
                      "server did not receive the repeated-match query")
        self.wait_for(lambda: self.output_bytes > query_output
                      and self.terminal.column() == self.latest_state().get("cursor_col"),
                      "repeated-match preview did not predict before ACK")
        self.target_input(b"\r")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal"
                      and self.latest_state().get("search") == "a",
                      "forward search did not commit")
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "committed search match was not predicted before ACK")
        self.set_gate(True)
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "committed search did not reconcile")
        for key in (b"n", b"N"):
            before = dict(self.latest_state())
            self._gated_cursor_prediction(
                key,
                state_check=lambda state, previous=before:
                state.get("cursor_row") != previous.get("cursor_row")
                or state.get("cursor_col") != previous.get("cursor_col"),
            )

        self.set_gate(True)
        # Backward search reuses the query from a known cursor position.
        reset_updates = self.observer_state_update_count()
        setup_output = self.output_bytes
        cursor_events_before = len(self.terminal.cursor_events)
        with self.relay.observed_lock:
            target_frames_before = sum(
                kind in (INPUT_SYNC, VIM_KEY_SYNC)
                for kind, _payload in self.relay._frames(bytes(self.relay.client_bytes))
            )
        self.target_input(b"gg0")
        self.wait_for(lambda: self.observer_state_update_count() > reset_updates
                      and self.latest_state().get("cursor_row") == 0
                      and self.latest_state().get("cursor_col") == 0,
                      "backward-search setup did not return to the first cell")
        self.wait_for(lambda: self.output_bytes > setup_output
                      and len(self.terminal.cursor_events) > cursor_events_before
                      and self.terminal.column() == 0,
                      "backward-search setup reply did not render the first cell")
        def setup_input_sequences():
            with self.relay.observed_lock:
                frames = self.relay._frames(bytes(self.relay.client_bytes))
                input_frames = [
                    (kind, payload) for kind, payload in frames
                    if kind in (INPUT_SYNC, VIM_KEY_SYNC)
                ]
            return [
                int.from_bytes(payload[:8], "big")
                for kind, payload in input_frames[target_frames_before:]
                if len(payload) >= 8
            ]

        self.wait_for(lambda: bool(setup_input_sequences()),
                      "backward-search setup input did not reach the client relay")
        setup_sequences = setup_input_sequences()

        def setup_acknowledged():
            with self.relay.observed_lock:
                frames = self.relay._frames(bytes(self.relay.server_forwarded_bytes))
            acknowledged = {
                int.from_bytes(payload[:8], "big")
                for kind, payload in frames
                if kind == INPUT_ACK and len(payload) in (8, 16)
            }
            return all(sequence in acknowledged for sequence in setup_sequences)

        self.wait_for(setup_acknowledged,
                      "backward-search setup did not receive its forwarded input ACK")
        self.set_gate(False)
        backward_start = len(self.terminal.data)
        self.target_input(b"?")
        self.wait_for(lambda: self.latest_state().get("mode") == "search",
                      "server did not open backward search")
        self.wait_for(lambda: b"?" in self.terminal.data[backward_start:],
                      "backward-search prompt was not predicted before query input")
        self.target_input(b"a")
        self.wait_for(lambda: self.latest_state().get("prompt") == "a",
                      "server did not receive the backward-search query")
        self.target_input(b"\r")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal"
                      and self.latest_state().get("search") == "a",
                      "backward search did not commit")
        self.wait_for(
            lambda: self.terminal.column() == self.latest_state()["cursor_col"],
            "backward match did not predict before ACK: "
            f"terminal_col={self.terminal.column()}, "
            f"server_state={dict(self.latest_state())}",
        )
        self.set_gate(True)
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "backward search did not reconcile")
        # Match aliases move independently of the committed search direction.
        for key in (b",", b";"):
            before = dict(self.latest_state())
            self._gated_cursor_prediction(
                key,
                state_check=lambda state, previous=before:
                state.get("cursor_row") != previous.get("cursor_row")
                or state.get("cursor_col") != previous.get("cursor_col"),
            )

    def test_gated_motion_matrix_operator_prefix_and_yank_effect_once(self):
        # A y prefix has no clipboard effect. Completing yy sends exactly one
        # authoritative yank after its delayed confirmation reaches the client.
        self.set_gate(False)
        state_updates_before = self.observer_state_update_count()
        self.target_input(b"y")
        self.wait_for(lambda: self.observer_state_update_count() > state_updates_before
                      and self.latest_state().get("operator_pending"),
                      "server did not retain the yank operator prefix")
        self.assertFalse(self.yanks, "operator prefix produced a speculative yank")
        self.assertFalse(self.clipboard_log.exists(),
                         "operator prefix wrote to the clipboard before confirmation")
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "Vim operator input leaked to the application's PTY")
        self.set_gate(True)
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "pending operator state did not reconcile")

        self.set_gate(False)
        state_updates_before = self.observer_state_update_count()
        self.target_input(b"y")
        self.wait_for(lambda: self.observer_state_update_count() > state_updates_before
                      and self.latest_state().get("mode") == "normal"
                      and not self.latest_state().get("operator_pending"),
                      "yy did not complete and clear the linewise yank operator")
        self.assertFalse(self.clipboard_log.exists(),
                         "linewise yank reached the clipboard before its delayed frame")
        self.set_gate(True)
        self.wait_for(lambda: self.clipboard_log.exists()
                      and len(self.clipboard_log.read_text().splitlines()) == 2,
                      "confirmed yy did not write both clipboard selections")
        writes = [json.loads(line) for line in self.clipboard_log.read_text().splitlines()]
        self.assertEqual(len(writes), 2)
        self.assertEqual([write["args"] for write in writes],
                         [["-selection", "clipboard"], ["-selection", "primary"]])
        self.assertEqual(writes[0]["payload"], writes[1]["payload"])
        self.assertTrue(writes[0]["payload"], "yy produced an empty linewise yank")
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "operator/yank keys were duplicated to the application's PTY")

    def test_gated_motion_matrix_history_scrolling(self):
        # Establish client-side cache readiness at the exact starting viewport.
        self._prepare_complete_cached_viewport()

        # A complete history response reaching the relay is not evidence that
        # the target installed it; local redraw while the reply gate is closed is.
        self.relay.wait_for_server_drain()
        ready_before = dict(self.latest_state())
        ready_output = self.output_bytes
        self.set_gate(False)
        with self.relay.observed_lock:
            ready_forwarded = len(self.relay.server_forwarded_bytes)
        self.target_input(b"k")
        self.wait_for(
            lambda: self.latest_state().get("cursor_row") != ready_before.get("cursor_row")
            or self.latest_state().get("scrollback") != ready_before.get("scrollback"),
            "cache-readiness k did not change authoritative history state",
        )
        self.wait_for(
            lambda: self.output_bytes > ready_output
            and self.terminal.column() == self.latest_state().get("cursor_col"),
            "target did not locally predict cached k before its reply",
        )
        with self.relay.observed_lock:
            self.assertEqual(
                len(self.relay.server_forwarded_bytes), ready_forwarded,
                "cache-readiness k received its authoritative reply before local prediction",
            )
        self.set_gate(True)
        self.wait_for(
            lambda: self.output_bytes > ready_output
            and self.terminal.column() == self.latest_state().get("cursor_col"),
            "cache-readiness k did not reconcile after ACK",
        )
        ready_row = self.latest_state().get("cursor_row")
        self.target_input(b"j")
        self.wait_for(
            lambda: self.latest_state().get("cursor_row") == ready_before.get("cursor_row")
            and self.latest_state().get("scrollback") == ready_before.get("scrollback"),
            "cache-readiness j did not restore the test viewport",
        )
        self.wait_for(
            lambda: self.terminal.column() == self.latest_state().get("cursor_col"),
            "cache-readiness j did not render the restored viewport",
        )
        self.assertNotEqual(ready_row, ready_before.get("cursor_row"),
                            "cache-readiness probe did not exercise a history row")
        self.relay.wait_for_server_drain()
        self.set_gate(False)

        for key in (b"K", b"20K", b"\x04", b"\x15", b"\x02", b"J", b"2J"):
            state_before = dict(self.latest_state())
            self._gated_cursor_prediction(
                key,
                state_check=lambda state, previous=state_before:
                state.get("scrollback") != previous.get("scrollback")
                or state.get("cursor_row") != previous.get("cursor_row"),
            )

        # Ctrl-F opens Search without changing the cursor or scrollback, so
        # validate the search transition and its predicted prompt separately.
        self.set_gate(True)
        self.relay.wait_for_server_drain()
        self.set_gate(False)
        last_output = [None, time.monotonic()]

        def output_is_settled():
            with self.condition:
                current_output = self.output_bytes
            now = time.monotonic()
            if current_output != last_output[0]:
                last_output[:] = [current_output, now]
                return False
            return now - last_output[1] >= 0.2

        self.wait_for(output_is_settled,
                      "prior motion output did not settle before Ctrl-F")
        with self.relay.observed_lock:
            forwarded_before_search = len(self.relay.server_forwarded_bytes)
        search_start = len(self.terminal.data)
        self.target_input(b"\x06")
        self.wait_for(lambda: self.latest_state().get("mode") == "search",
                      "Ctrl-F did not open forward search")
        self.wait_for(lambda: b"/" in self.terminal.data[search_start:],
                      "Ctrl-F search prompt was not predicted before ACK")
        with self.relay.observed_lock:
            self.assertEqual(
                len(self.relay.server_forwarded_bytes),
                forwarded_before_search,
                "Ctrl-F received its authoritative reply before gate release",
            )
        self.set_gate(True)
        self.wait_for(
            lambda: len(self.relay.server_forwarded_bytes) > forwarded_before_search,
            "Ctrl-F search transition did not reconcile after ACK",
        )
        self.target_input(b"\x1b")
        self.wait_for(lambda: self.latest_state().get("mode") == "normal",
                      "Escape did not leave Ctrl-F search")
        self.wait_for(lambda: self.terminal.column() == self.latest_state()["cursor_col"],
                      "Ctrl-F cancellation did not reconcile")

        # Insert-mode Alt-D/F must draw the cached viewport before their
        # authoritative Insert-to-Normal transition is released. Track the
        # application PTY cursor from client-bound row frames; history cursor
        # state in VIM_STATE and redraw cursor escape sequences are distinct.
        self.relay.wait_for_server_drain()
        insert_updates_before = self.observer_state_update_count()
        with self.relay.observed_lock:
            insert_forwarded_before = len(self.relay.server_forwarded_bytes)
            insert_server_frame_start = len(self.relay.server_bytes)
            prior_row_cursors = RelayThread.row_frame_cursors(
                bytes(self.relay.server_bytes)
            )
        self.assertTrue(prior_row_cursors,
                        "no client-bound authoritative PTY cursor frame was observed")
        expected_pty_cursor = prior_row_cursors[-1]
        output_before_insert = self.output_bytes
        self.target_input(b"i")
        self.wait_for(lambda: self.observer_state_update_count() > insert_updates_before
                      and self.latest_state().get("mode") == "insert",
                      "i did not enter Insert before Alt-scroll")
        self.wait_for(
            lambda: len(self.relay.server_forwarded_bytes) > insert_forwarded_before,
            "Insert mode reply did not cross the settled server event fence",
        )

        def insert_authoritative_state_arrived():
            with self.relay.observed_lock:
                frames = RelayThread._frames(
                    bytes(self.relay.server_bytes[insert_server_frame_start:])
                )
            return any(kind == VIM_STATE
                       and json.loads(payload).get("mode") == "insert"
                       for kind, payload in frames)

        self.wait_for(insert_authoritative_state_arrived,
                      "Insert mode authoritative client-bound state did not arrive")
        self.wait_for(
            lambda: self.output_bytes > output_before_insert,
            "Insert mode did not redraw its authoritative state",
        )
        self.wait_for(output_is_settled,
                      "Insert mode output did not settle before Alt-scroll")
        for key in (b"\x1bd", b"\x1bf"):
            self.relay.wait_for_server_drain()
            before = dict(self.latest_state())
            terminal_start = len(self.terminal.data)
            with self.relay.observed_lock:
                forwarded_before = len(self.relay.server_forwarded_bytes)
            self.set_gate(False)
            with self.relay.observed_lock:
                input_count_before = sum(
                    kind in (INPUT_SYNC, VIM_KEY_SYNC)
                    for kind, _payload in RelayThread._frames(bytes(self.relay.client_bytes))
                )
            self.target_input(key)
            if key == b"\x1bf":
                self.wait_for(
                    lambda: self.latest_state().get("mode") == "normal",
                    "boundary Insert-mode Alt-F did not return to Normal",
                )
                self.assertEqual(self.latest_state().get("scrollback"),
                                 before.get("scrollback"),
                                 "boundary Insert-mode Alt-F changed scrollback")
            else:
                self.wait_for(lambda: self.latest_state().get("mode") == "normal"
                              and self.latest_state().get("scrollback")
                              != before.get("scrollback"),
                              f"{key!r} did not scroll from Insert and return to Normal; "
                              f"before={before!r}, latest={self.latest_state()!r}")
                self.wait_for(
                    lambda: len(self.terminal.data) > terminal_start
                    and b"OUTPUT-" in self.terminal.data[terminal_start:],
                    f"{key!r} did not predict cached viewport content before ACK",
                )
            with self.relay.observed_lock:
                self.assertEqual(
                    len(self.relay.server_forwarded_bytes),
                    forwarded_before,
                    f"{key!r} received its authoritative reply before gate release",
                )
            with self.relay.observed_lock:
                client_frames = RelayThread._frames(bytes(self.relay.client_bytes))
            inputs = [
                payload for kind, payload in client_frames
                if kind in (INPUT_SYNC, VIM_KEY_SYNC)
            ]
            self.assertEqual(len(inputs), input_count_before + 1,
                             f"{key!r} was not delivered exactly once")
            self.assertEqual(inputs[-1][8:], key,
                             f"{key!r} relay frame contained different input")
            input_sequence = int.from_bytes(inputs[-1][:8], "big")
            predicted_cursor_events = len(self.terminal.cursor_events)
            predicted_cursor = self.terminal.cursor_events[-1]
            self.set_gate(True)
            self.wait_for(
                lambda: len(self.relay.server_forwarded_bytes) > forwarded_before,
                f"{key!r} authoritative reply did not cross the relay after gate release",
            )
            def input_acked():
                with self.relay.observed_lock:
                    frames = RelayThread._frames(bytes(self.relay.server_forwarded_bytes))
                return any(
                    kind == INPUT_ACK and len(payload) in (8, 16)
                    and int.from_bytes(payload[:8], "big") == input_sequence
                    for kind, payload in frames
                )
            self.wait_for(input_acked, f"{key!r} input sequence was not acknowledged")
            self.wait_for(
                lambda: len(self.terminal.cursor_events) > predicted_cursor_events
                and self.terminal.cursor_events[-1] == predicted_cursor,
                f"{key!r} authoritative redraw did not preserve the predicted target cursor",
            )
            if key == b"\x1bd":
                self.target_input(b"i")
                self.wait_for(lambda: self.latest_state().get("mode") == "insert",
                              "i did not re-enter Insert before Alt-F")
        self.assertFalse(self.capture.exists() and self.capture.read_bytes(),
                         "history/Alt-scroll input was duplicated to the application's PTY")
if __name__ == "__main__":
    unittest.main()
