import fcntl
import json
import os
import pty
import select
import signal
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

ROOT = Path(__file__).resolve().parents[1]
RMUX = ROOT / 'rmux'
ROW_CHECKPOINT = 31
ROW_UPDATE = 32
STATE_CHECKPOINT_START = 30
ROW_ATTACH_ERROR = 33
STATE_REVISION = 25
STATE_CHECKPOINT_END = 26
STATE_EVENT_END = 28
STATE_RESYNC = 29
def decode_row_frame(data):
    pos = 0

    def take(size):
        nonlocal pos
        value = data[pos:pos + size]
        if len(value) != size:
            raise AssertionError('truncated row frame')
        pos += size
        return value

    def uint(size):
        return int.from_bytes(take(size), 'big')

    if take(3) != b'RW\x02':
        raise AssertionError('invalid row frame header')
    frame = {
        'buffer': uint(8), 'epoch': uint(8), 'origin': uint(8),
        'rows': uint(2), 'cols': uint(2),
        'cursor_row': uint(2), 'cursor_col': uint(2),
    }
    flags = uint(1)
    frame.update(alternate=bool(flags & 1), cursor_visible=bool(flags & 2),
                 bracketed_paste=bool(flags & 4), checkpoint=bool(flags & 8))
    row_count = uint(4)
    frame['cells'] = [None] * frame['rows']
    for _ in range(row_count):
        row_id, index, start, wrapped = uint(8), uint(2), uint(2), bool(uint(1))
        cell_count, run_count = uint(2), uint(2)
        if index >= frame['rows'] or row_id != frame['origin'] + index:
            raise AssertionError('invalid row identity or index')
        cells = []
        for _ in range(run_count):
            repeat, cell_flags = uint(2), uint(1)

            def color():
                kind = uint(1)
                if kind == 0:
                    return ('default',)
                if kind == 1:
                    return ('indexed', uint(1))
                if kind == 2:
                    return ('rgb', uint(1), uint(1), uint(1))
                raise AssertionError('invalid row color')

            fg, bg = color(), color()
            content = take(uint(4)).decode('utf-8')
            cell = (content, cell_flags, fg, bg)
            cells.extend([cell] * repeat)
        if len(cells) != cell_count:
            raise AssertionError('invalid row cell count')
        previous = frame['cells'][index]
        if previous is None:
            frame['cells'][index] = (row_id, wrapped, start, cells)
        else:
            old_id, old_wrapped, old_start, old_cells = previous
            if old_id != row_id:
                raise AssertionError('duplicate row records have different identities')
            base = min(old_start, start)
            end = max(old_start + len(old_cells), start + len(cells))
            merged = [None] * (end - base)
            merged[old_start - base:old_start - base + len(old_cells)] = old_cells
            merged[start - base:start - base + len(cells)] = cells
            frame['cells'][index] = (row_id, wrapped or old_wrapped, base, merged)
    if pos != len(data):
        raise AssertionError('trailing row frame data')
    return frame




INPUT = 1
CLOSE = 2
WINDOW_STATE = 3
BUFFER_SNAPSHOT = 4
BUFFER_OUTPUT = 5
HISTORY_SNAPSHOT = 6
VIM_STATE = 7
BUFFER_OUTPUT = 5
CLIENT_RESIZE = 2
NEW_BUFFER = 4
CLOSE_BUFFER = 5
PREVIOUS_BUFFER = 6
NEXT_BUFFER = 7
SPLIT_VERTICAL = 8
SPLIT_HORIZONTAL = 9
CLOSE_WINDOW = 10
FOCUS_WINDOW = 11
MOVE_WINDOW = 12
RESIZE_WINDOW = 13
REORDER_BUFFER_LEFT = 14
REORDER_BUFFER_RIGHT = 15
RENAME_BUFFER = 16


class Sessions(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix='rmux-')
        self.config_dir = Path(self.tmp.name, 'config')
        self.config_dir.mkdir()
        self.env = dict(os.environ, XDG_RUNTIME_DIR=self.tmp.name,
                        XDG_CONFIG_HOME=str(self.config_dir), HOME=self.tmp.name,
                        TERM='xterm')
        self.clients = []
        self.vim_states = []
        self.state_revisions = []
        self.state_event_revisions = []

    def tearDown(self):
        for name in self.run_rmux('ls').stdout.splitlines():
            subprocess.run([str(RMUX), 'kill', name], env=self.env,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for process, fd in self.clients:
            if process.poll() is None:
                process.terminate()
            try:
                process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
            os.close(fd)
        self.tmp.cleanup()

    def run_rmux(self, *args):
        return subprocess.run([str(RMUX), *args], env=self.env, text=True,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=5)

    def run_headless(self, *args, cwd=None):
        return subprocess.run([str(RMUX), *args], env=self.env, cwd=cwd, text=True,
                              stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, start_new_session=True, timeout=5)

    def test_invalid_config_fails_before_session_start(self):
        config = self.config_dir / 'rmux' / 'config.toml'
        config.parent.mkdir()
        config.write_text('[resize]\nstep_percent = 0\n')
        result = self.run_rmux('new', 'invalid')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('resize.step_percent', result.stderr)
        self.assertEqual(self.run_rmux('ls').stdout, '')

    def test_terminal_vim_toggle_on_attach_and_detach_only(self):
        disable = b'\x1b_st-vim;0\x1b\\'
        enable = b'\x1b_st-vim;1\x1b\\'
        detached = self.run_headless('new', 'vim-toggle', '--detached',
                                    '--', '/bin/sleep', '30')
        self.assertEqual(detached.returncode, 0, detached.stderr)
        self.assertNotIn(disable.decode(), detached.stdout + detached.stderr)
        self.assertNotIn(enable.decode(), detached.stdout + detached.stderr)

        master, slave = pty.openpty()
        try:
            listing = subprocess.run([str(RMUX), 'ls'], env=self.env, stdin=slave,
                                     stdout=slave, stderr=slave, timeout=5)
            self.assertEqual(listing.returncode, 0)
            output = os.read(master, 65536)
            self.assertNotIn(disable, output)
            self.assertNotIn(enable, output)
            process = subprocess.Popen([str(RMUX), 'attach', 'vim-toggle'], env=self.env,
                                       stdin=slave, stdout=slave, stderr=slave,
                                       start_new_session=True)
            self.clients.append((process, master))
        finally:
            os.close(slave)

        output = bytearray()
        deadline = time.monotonic() + 5
        while disable not in output and time.monotonic() < deadline:
            if select.select([master], [], [], 0.1)[0]:
                output.extend(os.read(master, 65536))
        self.assertIn(disable, output)
        self.assertNotIn(enable, output)
        process.send_signal(signal.SIGINT)
        deadline = time.monotonic() + 5
        while enable not in output and time.monotonic() < deadline:
            if select.select([master], [], [], 0.1)[0]:
                try:
                    output.extend(os.read(master, 65536))
                except OSError:
                    break
        self.assertEqual(process.wait(timeout=5), 0)
        self.assertEqual(output.count(disable), 1)
        self.assertEqual(output.count(enable), 1)
        self.assertLess(output.index(disable), output.index(enable))
        self.assertEqual(self.run_rmux('ls').stdout, 'vim-toggle\n')

    def test_custom_binding_works_when_attaching_to_new_session(self):
        config = self.config_dir / 'rmux' / 'config.toml'
        config.parent.mkdir()
        config.write_text('[bindings]\nnew_buffer = "ctrl+g"\n')
        process, terminal = self.start('new', 'custom-binding', '--', '/bin/sh', '-c', 'sleep 30')
        self.addCleanup(lambda: os.write(terminal, b'\x03') if process.poll() is None else None)
        deadline = time.monotonic() + 5
        while process.poll() is None and time.monotonic() < deadline:
            try:
                os.write(terminal, b'\x07')
                time.sleep(0.1)
                control = self.attach_control('custom-binding')
                layout = self.read_layout(control)
                control.close()
                self.assertGreaterEqual(len(layout['buffers']), 2)
                return
            except (AssertionError, OSError, socket.timeout, EOFError):
                continue
        self.fail('custom Ctrl-G binding did not create a second buffer')

    def drain_terminal_output(self, fd):
        while True:
            try:
                os.read(fd, 4096)
            except OSError:
                return

    def start(self, *args, cwd=None, size=None):
        master, slave = pty.openpty()
        if size is not None:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', *size, 0, 0))
        process = subprocess.Popen([str(RMUX.resolve()), *args], env=self.env, cwd=cwd, stdin=slave,
                                   stdout=slave, stderr=slave, start_new_session=True)
        os.close(slave)
        self.clients.append((process, master))
        threading.Thread(
            target=self.drain_terminal_output,
            args=(master,),
            daemon=True,
        ).start()
        return process, master

    def test_opt_in_resize_diagnostics_record_lifecycle_without_input(self):
        log = Path(self.tmp.name, 'debug.log')
        self.env['RMUX_DEBUG_LOG'] = str(log)
        self.start('new', 'diagnostic', '--', 'sh', '-c', 'sleep 1; exit 7')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'diagnostic\n')
        control = self.attach_control('diagnostic')
        try:
            self.read_layout(control)
            self.send_frame(control, CLIENT_RESIZE, (20).to_bytes(2, 'big') + (70).to_bytes(2, 'big'))
            self.wait_for(lambda: log.exists() and 'size=70x20' in log.read_text())
        finally:
            control.close()
        self.wait_for(lambda: 'buffer exited session=diagnostic' in log.read_text())
        contents = log.read_text()
        self.assertIn('server started session=diagnostic', contents)
        self.assertIn('client attached session=diagnostic', contents)
        self.assertIn('status=', contents)
        self.assertNotIn('sleep 1; exit 7', contents)

    def test_slow_client_recovers_without_blocking_other_clients(self):
        log = Path(self.tmp.name, 'debug.log')
        trigger = Path(self.tmp.name, 'start-output')
        self.env['RMUX_DEBUG_LOG'] = str(log)
        command = (
            'import os,time\n'
            f'while not os.path.exists({str(trigger)!r}): time.sleep(0.01)\n'
            'os.write(1, b"x" * 8000000)\n'
            'os.write(1, b"\\x1b[2J\\x1b[H\\x1b[31")\n'
            'time.sleep(0.2)\n'
            'os.write(1, b"mRECOVEREDMARK\\x1b[0m")\n'
            'time.sleep(30)\n'
        )
        self.start('new', 'slow-client', '--', 'python3', '-c', command)
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'slow-client\n')
        slow = self.attach_control('slow-client')
        healthy = None
        try:
            self.read_layout(slow)
            healthy = self.attach_control('slow-client')
            self.read_layout(healthy)
            trigger.touch()
            deadline = time.monotonic() + 12
            while time.monotonic() < deadline:
                if 'client switched to snapshot-only client=2' in log.read_text():
                    break
                time.sleep(0.05)
            self.assertIn('client switched to snapshot-only client=2', log.read_text())
            self.send_frame(slow, CLIENT_RESIZE, (20).to_bytes(2, 'big') + (70).to_bytes(2, 'big'))
            self.wait_for(lambda: 'client resize client=2 size=70x20' in log.read_text())

            self.send_frame(healthy, RENAME_BUFFER, (1).to_bytes(8, 'big') + b'responsive')
            while self.read_layout(healthy)['buffer_names']['1'] != 'responsive':
                pass

            saw_resized_snapshot = False
            recovered = False
            incremental = bytearray()
            while not recovered:
                kind, payload = self.read_frame(slow)
                self.assertNotEqual(kind, CLOSE)
                self.assertIn(
                    kind,
                    (WINDOW_STATE, BUFFER_SNAPSHOT, BUFFER_OUTPUT, HISTORY_SNAPSHOT, VIM_STATE),
                )
                if kind == BUFFER_SNAPSHOT and len(payload) >= 12:
                    if int.from_bytes(payload[:8], 'big') == 1:
                        rows = int.from_bytes(payload[8:10], 'big')
                        cols = int.from_bytes(payload[10:12], 'big')
                        if (rows, cols) == (19, 70):
                            saw_resized_snapshot = True
                            incremental.clear()
                            incremental.extend(payload[12:])
                            recovered = b'RECOVEREDMARK' in incremental
                elif (
                    kind == BUFFER_OUTPUT
                    and saw_resized_snapshot
                    and len(payload) >= 8
                    and int.from_bytes(payload[:8], 'big') == 1
                ):
                    incremental.extend(payload[8:])
                    recovered = b'RECOVEREDMARK' in incremental
            self.send_frame(healthy, RENAME_BUFFER, (1).to_bytes(8, 'big') + b'after-recovery')
            while True:
                kind, payload = self.read_frame(slow)
                self.assertNotEqual(kind, CLOSE)
                self.assertIn(
                    kind,
                    (WINDOW_STATE, BUFFER_SNAPSHOT, BUFFER_OUTPUT, HISTORY_SNAPSHOT, VIM_STATE),
                )
                if kind == WINDOW_STATE and json.loads(payload)['buffer_names']['1'] == 'after-recovery':
                    break
        finally:
            slow.close()
            if healthy is not None:
                healthy.close()

    def test_bracketed_paste_reaches_application_unchanged(self):
        payload = b'\x1b[200~first line\nsecond\x14 line\n\x1b[201~'
        received = Path(self.tmp.name, 'paste')
        program = (
            'import os, tty, time\n'
            'tty.setraw(0)\n'
            'os.write(1, b"\\x1b[?2004h")\n'
            'data = b""\n'
            f'while len(data) < {len(payload)}: data += os.read(0, 4096)\n'
            f'open({str(received)!r}, "wb").write(data)\n'
            'time.sleep(30)\n'
        )
        master, slave = pty.openpty()
        process = subprocess.Popen(
            [str(RMUX), 'new', 'paste', '--', 'python3', '-u', '-c', program],
            env=self.env, stdin=slave, stdout=slave, stderr=slave, start_new_session=True,
        )
        os.close(slave)
        self.clients.append((process, master))
        output = bytearray()
        deadline = time.monotonic() + 5
        while b'\x1b[?2004h' not in output and time.monotonic() < deadline:
            if select.select([master], [], [], 0.1)[0]:
                output.extend(os.read(master, 65536))
        self.assertIn(b'\x1b[?2004h', output)
        control = self.attach_control('paste')
        try:
            while True:
                kind, snapshot = self.read_frame(control)
                if kind == BUFFER_SNAPSHOT:
                    self.assertIn(b'\x1b[?2004h', snapshot[12:])
                    break
                self.assertNotEqual(kind, CLOSE)
        finally:
            control.close()
        for chunk in (payload[:3], payload[3:13], payload[13:27], payload[27:]):
            os.write(master, chunk)
            time.sleep(0.03)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if received.exists() and received.read_bytes() == payload:
                break
            if select.select([master], [], [], 0.1)[0]:
                os.read(master, 65536)
        self.assertTrue(received.exists(), 'application did not receive the entire paste')
        self.assertEqual(received.read_bytes(), payload)

    def test_negotiated_row_v2_attach_updates_resync_resize_and_alternate_screen(self):
        command = (
            'import os,tty\n'
            'tty.setraw(0)\n'
            'while True:\n'
            ' c=os.read(0,1)\n'
            ' if not c: break\n'
            ' if c==b"1": os.write(1,b"\\x1b[1;31mHELLO\\x1b[0m")\n'
            ' elif c==b"2": os.write(1,b"\\x1b[2;32")\n'
            ' elif c==b"3": os.write(1,b"mSPLIT\\x1b[0m")\n'
            ' elif c==b"4": os.write(1,b"\\x1b[?1049h\\x1b[1;34mALT\\x1b[?2004h\\x1b[?25l")\n'
            ' elif c==b"5": os.write(1,b"\\x1b[?1049l")\n'
            ' elif c==b"6": os.write(1,b"".join((f"SCROLL-{i:02d}\\r\\n".encode() for i in range(30)))+b"\\x1b[33mHISTORY-END\\x1b[0m")\n'
            ' elif c==b"7": os.write(1,b"\\x1b[1;1HROW-A\\x1b[2;1HROW-B\\x1b[3;1HROW-C\\x1b[4;1HROW-D")\n'
            ' elif c==b"8": os.write(1,b"\\x1b[16;1HTAIL\\r\\n")\n'
            ' elif c==b"9": os.write(1,b"\\x1b[")\n'
            ' elif c==b"a": os.write(1,b"2;")\n'
            ' elif c==b"b": os.write(1,b"3")\n'
            ' elif c==b"c": os.write(1,b"r")\n'
            ' elif c==b"d": os.write(1,b"\\x1b[3;1H\\r\\n")\n'
            ' elif c==b"e": os.write(1,b"\\x1b[r")\n'
            ' elif c==b"f": os.write(1,b"\\x1b[2;3")\n'
            ' elif c==b"g": os.write(1,b"\\x18")\n'
            ' elif c==b"h": os.write(1,b"\\x1b[16;1H\\r\\n")\n'
            ' elif c==b"i": os.write(1,b"\\x1b[16;1H"+b"OVERFLOW\\r\\n"*2105+b"\\x1b[32mOVERFLOW-END\\x1b[0m")\n'
            ' elif c==b"j": os.write(1,b"\\x1b[16;50HXY")\n'
            ' elif c==b"k": os.write(1,b"RESUMED")\n'
        )
        self.start('new', 'row-v2', '--', 'python3', '-c', command)
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'row-v2\n')
        control = self.attach_control('row-v2', rows=12, cols=40, row_v2=True)
        try:
            state = self.read_row_checkpoint(control)
            self.assertEqual(state['buffer'], 1)
            self.assertGreater(state['rows'], 0)
            self.assertGreater(state['cols'], 0)

            def send_action(key):
                self.send_frame(control, INPUT, key)

            def apply_update(frame):
                self.assertEqual(frame['buffer'], state['buffer'])
                self.assertEqual(frame['epoch'], state['epoch'])
                self.assertGreaterEqual(frame['origin'], state['origin'])
                if frame['origin'] > state['origin']:
                    old_rows = {row[0]: row for row in state['cells']}
                    shifted = []
                    blank = ('', 0, ('default',), ('default',))
                    for index in range(frame['rows']):
                        row_id = frame['origin'] + index
                        old = old_rows.get(row_id)
                        if old is None:
                            shifted.append((row_id, False, 0,
                                            [blank] * frame['cols']))
                        else:
                            shifted.append((row_id, old[1], 0, old[3][:]))
                    state['cells'] = shifted
                    state['origin'] = frame['origin']
                for index, row in enumerate(frame['cells']):
                    if row is None:
                        continue
                    row_id, wrapped, start, cells = row
                    old = state['cells'][index]
                    self.assertEqual(row_id, old[0])
                    updated = old[3][:]
                    for offset, cell in enumerate(cells):
                        if cell is not None:
                            updated[start + offset] = cell
                    state['cells'][index] = (row_id, wrapped, 0, updated)
                for key in ('cursor_row', 'cursor_col', 'cursor_visible',
                            'bracketed_paste', 'alternate'):
                    state[key] = frame[key]

            def wait_for_cell(text, style_flag=None, foreground=None, frame_kinds=None):
                nonlocal state
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    kind, frame = self.read_row_frame(control)
                    if frame_kinds is not None:
                        frame_kinds.append(kind)
                    if kind == ROW_CHECKPOINT:
                        state = frame
                    else:
                        apply_update(frame)
                    for row in state['cells']:
                        for cell in row[3]:
                            if cell[0] != text:
                                continue
                            if foreground is not None and cell[2] != foreground:
                                continue
                            if style_flag is not None:
                                if style_flag:
                                    self.assertTrue(cell[1] & style_flag)
                                else:
                                    self.assertEqual(cell[1] & 0x7f, 0)
                            return
                self.fail(f'cell {text!r} did not arrive')
            def wait_for_alternate(value):
                nonlocal state
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    kind, frame = self.read_row_frame(control)
                    if kind == ROW_CHECKPOINT:
                        self.assertTrue(frame['checkpoint'])
                        self.assertGreater(frame['epoch'], state['epoch'])
                        state = frame
                    else:
                        apply_update(frame)
                    if state['alternate'] == value:
                        return
                self.fail(f'alternate-screen state did not become {value}')
            def assert_rebased_checkpoint(frame, previous_epoch, alternate=False):
                self.assertGreater(frame['epoch'], previous_epoch)
                expected_origin = (
                    0 if alternate else self.vim_states[-1]['history_len']
                )
                self.assertEqual(frame['origin'], expected_origin)
                self.assertEqual(
                    [row[0] for row in frame['cells']],
                    list(range(frame['origin'], frame['origin'] + frame['rows'])),
                )

            send_action(b'1')
            wait_for_cell('H', style_flag=4, foreground=('indexed', 1))
            send_action(b'2')
            _, prefix = self.read_row_frame(control)
            self.assertEqual(prefix['checkpoint'], False)
            apply_update(prefix)
            send_action(b'3')
            wait_for_cell('S', style_flag=8, foreground=('indexed', 2))

            previous_epoch = state['epoch']
            send_action(b'4')
            wait_for_alternate(True)
            assert_rebased_checkpoint(state, previous_epoch, alternate=True)
            self.assertGreater(state['epoch'], previous_epoch)
            self.assertTrue(state['alternate'])
            self.assertTrue(state['bracketed_paste'])
            self.assertFalse(state['cursor_visible'])
            self.assertTrue(any(cell[0] == 'A' and cell[2] == ('indexed', 4)
                                for row in state['cells'] for cell in row[3]))

            previous_epoch = state['epoch']
            send_action(b'5')
            wait_for_alternate(False)
            assert_rebased_checkpoint(state, previous_epoch)
            self.assertGreater(state['epoch'], previous_epoch)
            self.assertFalse(state['alternate'])
            self.assertTrue(any(cell[0] == 'H' for row in state['cells'] for cell in row[3]))

            self.send_frame(control, STATE_RESYNC)
            recovered = self.read_row_checkpoint(control)
            self.assertEqual(recovered['epoch'], state['epoch'])
            self.assertEqual(recovered['cells'], state['cells'])
            self.assertEqual((recovered['cursor_row'], recovered['cursor_col']),
                             (state['cursor_row'], state['cursor_col']))
            state = recovered
            checkpoint_revision = self.read_state_checkpoint_end(control)
            self.assertGreaterEqual(checkpoint_revision, self.state_revisions[-1])
            send_action(b'k')
            kind, resumed = self.read_row_frame(control)
            if kind == ROW_CHECKPOINT:
                self.assertTrue(resumed['checkpoint'])
                self.assertEqual(len(resumed['cells']), resumed['rows'])
                self.assertTrue(all(row is not None for row in resumed['cells']))
                state = resumed
            else:
                self.assertEqual(kind, ROW_UPDATE)
                self.assertFalse(resumed['checkpoint'])
                apply_update(resumed)
            self.assertTrue(any(
                'RESUMED' in ''.join(cell[0] for cell in row[3])
                for row in state['cells']
            ))

            previous_epoch = state['epoch']
            self.send_frame(control, CLIENT_RESIZE, (16).to_bytes(2, 'big') + (50).to_bytes(2, 'big'))
            resized = self.read_row_checkpoint(control)
            assert_rebased_checkpoint(resized, previous_epoch)
            self.assertNotEqual((resized['rows'], resized['cols']),
                                (state['rows'], state['cols']))
            state = resized

            send_action(b'7')
            wait_for_cell('D')
            before_scroll = state
            before_ids = [row[0] for row in before_scroll['cells']]
            send_action(b'8')
            kind, scrolled = self.read_row_frame(control)
            self.assertEqual(kind, ROW_UPDATE)
            self.assertFalse(scrolled['checkpoint'])
            self.assertEqual(scrolled['epoch'], before_scroll['epoch'])
            self.assertEqual(scrolled['origin'], before_scroll['origin'] + 1)
            self.assertLess(sum(row is not None for row in scrolled['cells']),
                            scrolled['rows'])
            apply_update(scrolled)
            after_ids = [row[0] for row in state['cells']]
            self.assertEqual(after_ids[:-1], before_ids[1:])
            self.assertEqual(after_ids[-1], before_ids[-1] + 1)
            self.assertTrue('ROW-B' in ''.join(cell[0] for cell in state['cells'][0][3]))
            self.assertTrue('TAIL' in ''.join(cell[0] for cell in state['cells'][-2][3]))

            for _ in range(2):
                before_wrap = state
                wrap_ids = [row[0] for row in before_wrap['cells']]
                send_action(b'j')
                kind, wrapped = self.read_row_frame(control)
                self.assertEqual(kind, ROW_UPDATE)
                self.assertFalse(wrapped['checkpoint'])
                self.assertEqual(wrapped['epoch'], before_wrap['epoch'])
                self.assertEqual(wrapped['origin'], before_wrap['origin'] + 1)
                self.assertLess(sum(row is not None for row in wrapped['cells']),
                                wrapped['rows'])
                apply_update(wrapped)
                wrapped_ids = [row[0] for row in state['cells']]
                self.assertEqual(wrapped_ids[:-1], wrap_ids[1:])
                self.assertEqual(wrapped_ids[-1], wrap_ids[-1] + 1)
                self.assertEqual(state['cells'][-1][3][0][0], 'Y')
            for key in (b'9', b'a', b'b'):
                send_action(key)
                kind, fragment = self.read_row_frame(control)
                self.assertEqual(kind, ROW_UPDATE)
                apply_update(fragment)
            partial_epoch = state['epoch']
            send_action(b'c')
            kind, partial_region = self.read_row_frame(control)
            self.assertEqual(kind, ROW_CHECKPOINT)
            assert_rebased_checkpoint(partial_region, partial_epoch)
            self.assertEqual(len(partial_region['cells']), partial_region['rows'])
            state = partial_region

            partial_epoch = state['epoch']
            send_action(b'd')
            kind, partial_scroll = self.read_row_frame(control)
            self.assertEqual(kind, ROW_CHECKPOINT)
            assert_rebased_checkpoint(partial_scroll, partial_epoch)
            state = partial_scroll

            send_action(b'e')
            kind, full_region = self.read_row_frame(control)
            self.assertEqual(kind, ROW_CHECKPOINT)
            assert_rebased_checkpoint(full_region, state['epoch'])
            state = full_region

            send_action(b'f')
            kind, incomplete_csi = self.read_row_frame(control)
            self.assertEqual(kind, ROW_UPDATE)
            apply_update(incomplete_csi)
            canceled_epoch = state['epoch']
            send_action(b'g')
            kind, canceled = self.read_row_frame(control)
            self.assertEqual(kind, ROW_CHECKPOINT)
            assert_rebased_checkpoint(canceled, canceled_epoch)
            state = canceled

            send_action(b'h')
            kind, recovered_scroll = self.read_row_frame(control)
            self.assertEqual(kind, ROW_UPDATE)
            self.assertEqual(recovered_scroll['epoch'], state['epoch'])
            self.assertEqual(recovered_scroll['origin'], state['origin'] + 1)
            apply_update(recovered_scroll)

            overflow_epoch = state['epoch']
            overflow_origin = state['origin']
            send_action(b'i')
            overflow_kinds = []
            wait_for_cell('E', style_flag=0, foreground=('indexed', 2),
                          frame_kinds=overflow_kinds)
            self.assertTrue(overflow_kinds)
            self.assertTrue(all(kind == ROW_UPDATE for kind in overflow_kinds))
            self.assertEqual(state['epoch'], overflow_epoch)
            self.assertEqual(state['origin'], overflow_origin + 2105)
            self.assertEqual(
                [row[0] for row in state['cells']],
                list(range(state['origin'], state['origin'] + state['rows'])),
            )
            self.assertTrue(any(
                'OVERFLOW-END' in ''.join(cell[0] for cell in row[3])
                for row in state['cells']
            ))

            send_action(b'6')
            wait_for_cell('H', style_flag=0, foreground=('indexed', 3))
            self.assertTrue(any(cell[0] == 'Y' for row in state['cells'] for cell in row[3]))
            completed_revision = self.read_state_event_end(control)
            self.assertTrue(self.vim_states)
            initial_history = min(view['history_len'] for view in self.vim_states)
            self.assertGreater(max(view['history_len'] for view in self.vim_states), initial_history)
            self.assertTrue(self.state_revisions)
            self.assertEqual(self.state_revisions, sorted(self.state_revisions))
            self.assertGreaterEqual(completed_revision, self.state_event_revisions[-1]
                                    if self.state_event_revisions else 0)
        finally:
            control.close()

    def attach_control(self, name, rows=24, cols=80, resize_step=5, row_v2=False):
        sock = socket.socket(socket.AF_UNIX)
        sock.settimeout(8)
        sock.connect(str(Path(self.tmp.name, 'rmux-v2', 'sessions', f'{name}.sock')))
        request = json.dumps({
            'op': 'attach', 'name': name, 'rows': rows, 'cols': cols,
            'resize_step': resize_step,
            **({'initial_attach_version': 2, 'state_revision_version': 2}
               if row_v2 else {}),
        }).encode() + b'\n'
        sock.sendall(request)
        response = bytearray()
        while not response.endswith(b'\n'):
            chunk = sock.recv(1)
            if not chunk:
                raise EOFError('session closed before attach response')
            response.extend(chunk)
        response = json.loads(response)
        self.assertTrue(response['ok'])
        if row_v2:
            self.assertEqual(response['initial_attach_version'], 2)
            self.assertEqual(response['state_revision_version'], 2)
        return sock


    def send_frame(self, sock, kind, payload=b''):
        sock.sendall(bytes([kind]) + len(payload).to_bytes(4, 'big') + payload)

    def read_exact(self, sock, length):
        data = bytearray()
        while len(data) < length:
            chunk = sock.recv(length - len(data))
            if not chunk:
                raise EOFError('session closed during frame')
            data.extend(chunk)
        return bytes(data)

    def read_frame(self, sock):
        header = self.read_exact(sock, 5)
        size = int.from_bytes(header[1:], 'big')
        kind, payload = header[0], self.read_exact(sock, size)
        if kind == VIM_STATE:
            self.vim_states.append(json.loads(payload))
        elif kind == STATE_REVISION and len(payload) == 8:
            self.state_revisions.append(int.from_bytes(payload, 'big'))
        elif kind == STATE_EVENT_END and len(payload) == 8:
            self.state_event_revisions.append(int.from_bytes(payload, 'big'))
        return kind, payload

    def read_row_frame(self, sock, wanted_kind=None):
        while True:
            kind, payload = self.read_frame(sock)
            if kind == ROW_ATTACH_ERROR:
                self.fail(payload.decode(errors='replace'))
            if kind in (ROW_CHECKPOINT, ROW_UPDATE) and (
                    wanted_kind is None or kind == wanted_kind):
                break
            if kind == CLOSE:
                self.fail('session closed before row frame')
        buffer, epoch = int.from_bytes(payload[:8], 'big'), int.from_bytes(payload[8:16], 'big')
        part, parts = int.from_bytes(payload[16:20], 'big'), int.from_bytes(payload[20:24], 'big')
        self.assertEqual(part, 0)
        data = bytearray(payload[24:])
        for next_part in range(1, parts):
            next_kind, next_payload = self.read_frame(sock)
            self.assertEqual(next_kind, kind)
            self.assertEqual(int.from_bytes(next_payload[:8], 'big'), buffer)
            self.assertEqual(int.from_bytes(next_payload[8:16], 'big'), epoch)
            self.assertEqual(int.from_bytes(next_payload[16:20], 'big'), next_part)
            self.assertEqual(int.from_bytes(next_payload[20:24], 'big'), parts)
            data.extend(next_payload[24:])
        frame = decode_row_frame(data)
        self.assertEqual((frame['buffer'], frame['epoch']), (buffer, epoch))
        return kind, frame
    def read_state_event_end(self, sock):
        while True:
            kind, payload = self.read_frame(sock)
            if kind == STATE_EVENT_END:
                return int.from_bytes(payload, 'big')
            if kind == CLOSE:
                self.fail('session closed before state event completion')

    def read_state_checkpoint_end(self, sock):
        while True:
            kind, payload = self.read_frame(sock)
            if kind == STATE_CHECKPOINT_END:
                self.assertEqual(len(payload), 8)
                return int.from_bytes(payload, 'big')
            if kind == CLOSE:
                self.fail('session closed before state checkpoint completion')

    def read_row_checkpoint(self, sock):
        _, frame = self.read_row_frame(sock, ROW_CHECKPOINT)
        self.assertTrue(frame['checkpoint'])
        self.assertEqual(len(frame['cells']), frame['rows'])
        self.assertTrue(all(row is not None for row in frame['cells']))
        return frame

    def read_row_update(self, sock):
        _, frame = self.read_row_frame(sock, ROW_UPDATE)
        self.assertFalse(frame['checkpoint'])
        return frame
    def read_layout(self, sock):
        while True:
            kind, payload = self.read_frame(sock)
            if kind == WINDOW_STATE:
                return json.loads(payload)
            if kind == CLOSE:
                self.fail('session closed while waiting for layout state')
            self.assertIn(kind, (BUFFER_SNAPSHOT, BUFFER_OUTPUT, HISTORY_SNAPSHOT, VIM_STATE))

    def read_buffer_size(self, sock, buffer):
        while True:
            kind, payload = self.read_frame(sock)
            if kind == CLOSE:
                self.fail('session closed while waiting for buffer snapshot')
            if kind == BUFFER_SNAPSHOT:
                self.assertGreaterEqual(len(payload), 12)
                if int.from_bytes(payload[:8], 'big') == buffer:
                    rows = int.from_bytes(payload[8:10], 'big')
                    cols = int.from_bytes(payload[10:12], 'big')
                    return rows, cols
            else:
                self.assertIn(kind, (WINDOW_STATE, BUFFER_OUTPUT, HISTORY_SNAPSHOT, VIM_STATE))

    def window_leaves(self, node):
        if node['kind'] == 'window':
            return [node]
        return (self.window_leaves(node['first']) +
                self.window_leaves(node['second']))

    def receive_until(self, sock, text):
        output = bytearray()
        while text not in output:
            kind, payload = self.read_frame(sock)
            if kind in (WINDOW_STATE, HISTORY_SNAPSHOT, VIM_STATE):
                continue
            if kind == CLOSE:
                self.fail('session closed while waiting for buffer output')
            if kind == BUFFER_SNAPSHOT:
                self.assertGreaterEqual(len(payload), 12)
                output.extend(payload[12:])
            elif kind == BUFFER_OUTPUT:
                self.assertGreaterEqual(len(payload), 8)
                output.extend(payload[8:])
            else:
                self.fail(f'unexpected server frame {kind}')
        return bytes(output)


    def wait_for(self, predicate):
        for _ in range(100):
            if predicate():
                return
            time.sleep(0.03)
        self.fail('timed out waiting for session state')

    def test_version_flags(self):
        import tomllib

        with (ROOT / 'Cargo.toml').open('rb') as file:
            version = tomllib.load(file)['package']['version']
        for flag in ('--version', '-v'):
            with self.subTest(flag=flag):
                result = self.run_rmux(flag)
                self.assertEqual(result.returncode, 0)
                self.assertEqual(result.stdout, f'rmux {version}\n')
                self.assertEqual(result.stderr, '')

    def test_remote_ctl_requires_ack_preserves_stdin_and_reports_launch_failure(self):
        self.start('new', 'remote-control', '--', '/bin/sh', '-c', 'sleep 30')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'remote-control\n')
        fake_bin = Path(self.tmp.name, 'fake-ssh')
        fake_bin.mkdir()
        log = Path(self.tmp.name, 'ssh-requests')
        ssh = fake_bin / 'ssh'
        ssh.write_text(
            '#!/usr/bin/env python3\n'
            'import os, pathlib, subprocess, sys, time\n'
            'args = sys.argv[1:]\n'
            'if "-M" in args:\n'
            '    pathlib.Path(args[args.index("-S") + 1]).touch()\n'
            '    while True: time.sleep(1)\n'
            'if "-O" in args: sys.exit(0)\n'
            'with open(os.environ["FAKE_SSH_LOG"], "ab") as log:\n'
            '    log.write(b"call:" + sys.stdin.buffer.read() + b"\\n")\n'
            'if os.environ["FAKE_SSH_MODE"] == "forced": sys.exit(0)\n'
            'if os.environ["FAKE_SSH_MODE"] == "linger":\n'
            '    result = subprocess.run(["/bin/sh", "-c", args[-1]], stdout=subprocess.PIPE)\n'
            '    sys.stdout.buffer.write(result.stdout)\n'
            '    sys.stdout.buffer.flush()\n'
            '    time.sleep(30)\n'
            'os.execv("/bin/sh", ["sh", "-c", args[-1]])\n'
        )
        ssh.chmod(0o755)
        env = dict(self.env, PATH=f'{fake_bin}:{RMUX.resolve().parent}:{self.env["PATH"]}',
                   FAKE_SSH_LOG=str(log))

        def remote_ctl(mode, *args):
            read_fd, write_fd = os.pipe()
            try:
                os.write(write_fd, b'next-session\n')
                os.close(write_fd)
                write_fd = None
                result = subprocess.run(
                    [str(RMUX), 'ctl', 'fixture:remote-control', *args],
                    env=dict(env, FAKE_SSH_MODE=mode), stdin=read_fd, text=True,
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=15)
                return result, os.read(read_fd, 1024)
            finally:
                os.close(read_fd)
                if write_fd is not None:
                    os.close(write_fd)

        before = json.loads(self.run_rmux('ctl', 'remote-control', 'status', '--json').stdout)
        forced, remaining = remote_ctl('forced', 'new-buffer', '--hidden')
        self.assertNotEqual(forced.returncode, 0)
        self.assertIn('outcome unknown', forced.stderr)
        self.assertEqual(forced.stdout, '')
        self.assertEqual(remaining, b'next-session\n')
        self.assertEqual(log.read_bytes(), b'call:\n')
        self.assertEqual(json.loads(self.run_rmux(
            'ctl', 'remote-control', 'status', '--json').stdout)['layout'], before['layout'])

        success, remaining = remote_ctl('run', 'new-buffer', '--hidden', '--',
                                        '/bin/sleep', '30')
        self.assertEqual((success.returncode, success.stdout), (0, '2\n'), success.stderr)
        self.assertEqual(remaining, b'next-session\n')
        self.assertEqual(log.read_bytes(), b'call:\ncall:\n')

        marker = Path(self.tmp.name, 'remote-control-linger-started')
        start = time.monotonic()
        lingered, remaining = remote_ctl(
            'linger', 'new-buffer', '--hidden', '--',
            '/bin/sh', '-c', 'echo started > "$1"; exec sleep 30', 'sh', str(marker))
        self.assertEqual((lingered.returncode, lingered.stdout), (0, '3\n'), lingered.stderr)
        self.assertLess(time.monotonic() - start, 5)
        self.assertEqual(remaining, b'next-session\n')
        self.wait_for(lambda: marker.exists() and marker.read_text() == 'started\n')
        layout = json.loads(self.run_rmux('ctl', 'remote-control', 'status', '--json').stdout)['layout']
        self.assertEqual(layout['buffers'], [1, 2, 3])
        self.assertEqual(log.read_bytes(), b'call:\ncall:\ncall:\n')

        failed, remaining = remote_ctl('run', 'new-buffer', '--hidden', '--',
                                       '/bin/true', 'x' * 80_000, 'y' * 80_000)
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn('could not send remote control request', failed.stderr)
        self.assertNotIn('outcome unknown', failed.stderr)
        self.assertEqual(remaining, b'next-session\n')
        self.assertEqual(log.read_bytes(), b'call:\ncall:\ncall:\n')

    def test_ctl_status_reports_shared_layout_and_attachments(self):
        self.env['SHELL'] = '/bin/sh'
        process, _ = self.start('new', 'status', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'status\n')
        control = self.attach_control('status')
        try:
            self.read_layout(control)
            for kind, payload in (
                (RENAME_BUFFER, (1).to_bytes(8, 'big') + 'α hidden'.encode()),
                (NEW_BUFFER, b''),
                (NEW_BUFFER, b''),
                (SPLIT_VERTICAL, b''),
                (PREVIOUS_BUFFER, b''),
                (RENAME_BUFFER, (2).to_bytes(8, 'big') + b'two'),
                (REORDER_BUFFER_LEFT, b''),
                (SPLIT_HORIZONTAL, b''),
            ):
                self.send_frame(control, kind, payload)
                layout = self.read_layout(control)

            result = self.run_rmux('ctl', 'status', 'status', '--json')
            self.assertEqual(result.returncode, 0, result.stderr)
            status = json.loads(result.stdout)
            self.assertEqual(status['session'], 'status')
            self.assertEqual(status['attached_clients'], 2)
            self.assertEqual(status['layout'], layout)
            self.assertEqual(layout['buffers'], [2, 1, 3])
            self.assertEqual(layout['buffer_names'], {'1': 'α hidden', '2': 'two', '3': '3'})
            self.assertEqual(layout['tree'], {
                'kind': 'split', 'axis': 'vertical', 'ratio': 50,
                'first': {'kind': 'window', 'id': 1, 'buffer': 3},
                'second': {
                    'kind': 'split', 'axis': 'horizontal', 'ratio': 50,
                    'first': {'kind': 'window', 'id': 2, 'buffer': 2},
                    'second': {'kind': 'window', 'id': 3, 'buffer': 2},
                },
            })
            self.assertEqual(layout['focused_window'], 3)
            self.assertEqual(layout['active_buffer'], 2)

            text = self.run_rmux('ctl', 'status', 'status')
            self.assertEqual(text.returncode, 0, text.stderr)
            self.assertEqual(text.stdout, (
                'Session: \"status\"\n'
                'Attached clients: 2\n'
                'Buffers (in order):\n'
                '  2: \"two\"\n'
                '  1: \"α hidden\"\n'
                '  3: \"3\"\n'
                'Layout:\n'
                '  split vertical: 50%\n'
                '    window 1: buffer 3\n'
                '    split horizontal: 50%\n'
                '      window 2: buffer 2\n'
                '      window 3: buffer 2\n'
                'Focused window: 3\n'
                'Active buffer: 2\n'
            ))

            process.terminate()
            process.wait(timeout=5)
            self.wait_for(lambda: json.loads(self.run_rmux(
                'ctl', 'status', 'status', '--json').stdout)['attached_clients'] == 1)
        finally:
            control.close()
        self.wait_for(lambda: json.loads(self.run_rmux(
            'ctl', 'status', 'status', '--json').stdout)['attached_clients'] == 0)
        detached = self.run_rmux('ctl', 'status', 'status', '--json')
        self.assertEqual(json.loads(detached.stdout)['layout'], layout)

    def test_ctl_new_buffer_creates_hidden_and_visible_buffers(self):
        self.env['SHELL'] = '/bin/sh'
        self.start('new', 'spawn', '--cwd', self.tmp.name, '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'spawn\n')
        control = self.attach_control('spawn')
        try:
            initial = self.read_layout(control)
            work = Path(self.tmp.name, 'work space')
            work.mkdir()
            marker = work / 'args.json'
            script = ('import json,os,sys,time; '
                      'open(sys.argv[1],\"w\").write(json.dumps([os.getcwd(),*sys.argv[2:]])); '
                      'time.sleep(30)')
            arguments = ['space ; $(ignored)', "quote'", os.fsdecode(b'byte-\xff'), 'x' * 5000]
            result = self.run_rmux('ctl', 'spawn', 'new-buffer', '--hidden',
                                   '--name', 'hidden 雪', '--cwd', 'work space', '--',
                                   'python3', '-c', script, str(marker), *arguments)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout, '2\n')
            hidden = self.read_layout(control)
            self.assertEqual(hidden['tree'], initial['tree'])
            self.assertEqual(hidden['focused_window'], initial['focused_window'])
            self.assertEqual(hidden['buffers'], [1, 2])
            self.assertEqual(hidden['buffer_names']['2'], 'hidden 雪')
            self.wait_for(lambda: marker.exists() and marker.stat().st_size > 5000)
            self.assertEqual(json.loads(marker.read_text()), [str(work), *arguments])

            visible = self.run_rmux('ctl', 'spawn', 'new-buffer', '--name', 'visible',
                                    '--', 'sh', '-c', 'sleep 30')
            self.assertEqual(visible.returncode, 0, visible.stderr)
            self.assertEqual(visible.stdout, '3\n')
            layout = self.read_layout(control)
            self.assertEqual(layout['tree']['buffer'], 3)
            self.assertEqual(layout['buffers'], [1, 2, 3])
            self.send_frame(control, SPLIT_VERTICAL)
            layout = self.read_layout(control)
            self.assertEqual(layout['focused_window'], 2)

            explicit = self.run_rmux('ctl', 'spawn', 'new-buffer', '--window', '1')
            self.assertEqual(explicit.returncode, 0, explicit.stderr)
            self.assertEqual(explicit.stdout, '4\n')
            layout = self.read_layout(control)
            self.assertEqual(layout['tree']['first']['buffer'], 4)
            self.assertEqual(layout['tree']['second']['buffer'], 3)
            self.assertEqual(layout['focused_window'], 2)
            self.assertEqual(layout['buffer_names']['4'], '4')

            focused = self.run_rmux('ctl', 'spawn', 'new-buffer', '--',
                                    'sh', '-c', 'sleep 30')
            self.assertEqual(focused.returncode, 0, focused.stderr)
            self.assertEqual(focused.stdout, '5\n')
            layout = self.read_layout(control)
            self.assertEqual(layout['tree']['first']['buffer'], 4)
            self.assertEqual(layout['tree']['second']['buffer'], 5)
            self.assertEqual(layout['focused_window'], 2)
            self.assertEqual(layout['buffers'], [1, 2, 3, 4, 5])

            default_marker = Path(self.tmp.name, 'default-cwd.json')
            default_cwd = self.run_rmux('ctl', 'spawn', 'new-buffer', '--hidden', '--name', '',
                                        '--', 'python3', '-c', script, str(default_marker))
            self.assertEqual(default_cwd.returncode, 0, default_cwd.stderr)
            self.assertEqual(default_cwd.stdout, '6\n')
            self.assertEqual(self.read_layout(control)['buffer_names']['6'], '6')
            self.wait_for(lambda: default_marker.exists() and default_marker.stat().st_size > 0)
            self.assertEqual(json.loads(default_marker.read_text()), [self.tmp.name])
        finally:
            control.close()

    def test_ctl_new_buffer_failures_leave_layout_and_buffers_unchanged(self):
        self.env['SHELL'] = '/bin/sh'
        self.start('new', 'spawn-errors', '--cwd', self.tmp.name, '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'spawn-errors\n')
        before = json.loads(self.run_rmux('ctl', 'spawn-errors', 'status', '--json').stdout)
        for extra in (
            ('--window', '999'),
            ('--cwd', 'does-not-exist'),
            ('--', '/not/a/real/program'),
            ('--hidden', '--window', '1'),
            ('--name', 'bad\nname'),
            ('--',),
        ):
            result = self.run_rmux('ctl', 'spawn-errors', 'new-buffer', *extra)
            self.assertNotEqual(result.returncode, 0, extra)
            self.assertEqual(result.stdout, '', extra)
            self.assertTrue(result.stderr, extra)
            after = json.loads(self.run_rmux('ctl', 'spawn-errors', 'status', '--json').stdout)
            self.assertEqual(after['layout'], before['layout'], extra)
        success = self.run_rmux('ctl', 'spawn-errors', 'new-buffer', '--hidden')
        self.assertEqual(success.returncode, 0, success.stderr)
        self.assertEqual(success.stdout, '2\n')

    def test_ctl_new_buffer_resolves_relative_session_cwd_before_exec(self):
        project = Path(self.tmp.name, 'project')
        project.mkdir()
        marker = project / 'ran'
        tool = project / 'tool'
        tool.write_text('#!/bin/sh\nprintf "%s\\n" "$PWD" > ran\nexec sleep 30\n')
        tool.chmod(0o755)
        self.start('new', 'relative-cwd', '--cwd', 'project', '--',
                   '/bin/sh', '-c', 'sleep 30', cwd=self.tmp.name)
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'relative-cwd\n')
        result = self.run_rmux('ctl', 'relative-cwd', 'new-buffer', '--hidden', '--', './tool')
        self.assertEqual((result.returncode, result.stdout), (0, '2\n'), result.stderr)
        self.wait_for(lambda: marker.exists() and marker.read_text().endswith('\n'))
        self.assertEqual(marker.read_text(), f'{project}\n')

    def test_ctl_show_buffer_changes_only_the_selected_window(self):
        self.start('new', 'show', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'show\n')
        control = self.attach_control('show')
        try:
            self.read_layout(control)
            marker = Path(self.tmp.name, 'show-pid')
            script = ('import os,sys,time; '
                      'open(sys.argv[1],\"a\").write(str(os.getpid())+\"\\n\"); time.sleep(30)')
            created = self.run_rmux('ctl', 'show', 'new-buffer', '--hidden', '--',
                                    'python3', '-c', script, str(marker))
            self.assertEqual(created.returncode, 0, created.stderr)
            self.assertEqual(created.stdout, '2\n')
            self.read_layout(control)
            self.wait_for(lambda: marker.exists() and marker.stat().st_size > 0)
            pid = int(marker.read_text())
            self.send_frame(control, SPLIT_VERTICAL)
            layout = self.read_layout(control)
            self.assertEqual(layout['focused_window'], 2)

            explicit = self.run_rmux('ctl', 'show', 'show-buffer', '--window', '1',
                                     '--buffer', '2')
            self.assertEqual((explicit.returncode, explicit.stdout), (0, ''), explicit.stderr)
            layout = self.read_layout(control)
            self.assertEqual([node['buffer'] for node in self.window_leaves(layout['tree'])], [2, 1])
            self.assertEqual(layout['focused_window'], 2)
            self.assertEqual(layout['buffers'], [1, 2])

            focused = self.run_rmux('ctl', 'show', 'show-buffer', '--buffer', '2')
            self.assertEqual((focused.returncode, focused.stdout), (0, ''), focused.stderr)
            layout = self.read_layout(control)
            self.assertEqual([node['buffer'] for node in self.window_leaves(layout['tree'])], [2, 2])
            self.assertEqual(layout['focused_window'], 2)
            same = self.run_rmux('ctl', 'show', 'show-buffer', '--buffer', '2')
            self.assertEqual((same.returncode, same.stdout), (0, ''), same.stderr)
            os.kill(pid, 0)
            self.assertEqual(marker.read_text().splitlines(), [str(pid)])

            before = json.loads(self.run_rmux('ctl', 'show', 'status', '--json').stdout)['layout']
            for args in (
                ('--buffer', '999'),
                ('--buffer', '1', '--window', '999'),
                ('--window', '1'),
                ('--buffer', '0'),
                ('--buffer', '1', '--buffer', '2'),
            ):
                failed = self.run_rmux('ctl', 'show', 'show-buffer', *args)
                self.assertNotEqual(failed.returncode, 0, args)
                self.assertEqual(failed.stdout, '', args)
                self.assertTrue(failed.stderr, args)
                after = json.loads(self.run_rmux('ctl', 'show', 'status', '--json').stdout)['layout']
                self.assertEqual(after, before, args)
        finally:
            control.close()

    def test_ctl_rename_buffer_preserves_ids_and_resets_empty_names(self):
        self.start('new', 'labels', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'labels\n')
        control = self.attach_control('labels')
        try:
            self.read_layout(control)
            created = self.run_rmux('ctl', 'labels', 'new-buffer', '--hidden', '--',
                                    'sh', '-c', 'sleep 30')
            self.assertEqual(created.returncode, 0, created.stderr)
            initial = self.read_layout(control)
            for buffer, name in ((1, "same 雪 '"), (2, "same 雪 '")):
                renamed = self.run_rmux('ctl', 'labels', 'rename-buffer', '--buffer',
                                        str(buffer), name)
                self.assertEqual((renamed.returncode, renamed.stdout), (0, ''), renamed.stderr)
                layout = self.read_layout(control)
                self.assertEqual(layout['buffer_names'][str(buffer)], name)
                self.assertEqual(layout['buffers'], initial['buffers'])
                self.assertEqual(layout['tree'], initial['tree'])
                self.assertEqual(layout['focused_window'], initial['focused_window'])

            other = self.attach_control('labels')
            try:
                self.assertEqual(self.read_layout(other), layout)
            finally:
                other.close()
            reset = self.run_rmux('ctl', 'labels', 'rename-buffer', '--buffer', '1', '')
            self.assertEqual((reset.returncode, reset.stdout), (0, ''), reset.stderr)
            before = self.read_layout(control)
            self.assertEqual(before['buffer_names'], {'1': '1', '2': "same 雪 '"})
            for args in (
                ('--buffer', '999', 'missing'),
                ('--buffer', '1', 'bad\nname'),
                ('--buffer', '0', 'invalid'),
                ('--buffer', '1'),
            ):
                failed = self.run_rmux('ctl', 'labels', 'rename-buffer', *args)
                self.assertNotEqual(failed.returncode, 0, args)
                self.assertEqual(failed.stdout, '', args)
                self.assertTrue(failed.stderr, args)
                after = json.loads(self.run_rmux('ctl', 'labels', 'status', '--json').stdout)['layout']
                self.assertEqual(after, before, args)
        finally:
            control.close()

    def test_ctl_move_buffer_counts_and_edges_preserve_views(self):
        self.start('new', 'order', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'order\n')
        for expected in (2, 3, 4):
            created = self.run_rmux('ctl', 'order', 'new-buffer', '--hidden', '--',
                                    'sh', '-c', 'sleep 30')
            self.assertEqual((created.returncode, created.stdout), (0, f'{expected}\n'),
                             created.stderr)
        initial = json.loads(self.run_rmux('ctl', 'order', 'status', '--json').stdout)['layout']
        self.assertEqual(initial['buffers'], [1, 2, 3, 4])
        for args, expected, succeeds in (
            (('3', 'left'), [1, 3, 2, 4], True),
            (('3', 'left', '99'), [3, 1, 2, 4], True),
            (('3', 'left'), [3, 1, 2, 4], False),
            (('3', 'left', '0'), [3, 1, 2, 4], True),
            (('3', 'right', '2'), [1, 2, 3, 4], True),
            (('3', 'right', '0'), [1, 2, 4, 3], True),
            (('3', 'right'), [1, 2, 4, 3], False),
            (('3', 'right', '0'), [1, 2, 4, 3], True),
            (('3', 'left', '0'), [3, 1, 2, 4], True),
            (('3', 'right', '18446744073709551615'), [1, 2, 4, 3], True),
            (('99', 'left'), [1, 2, 4, 3], False),
            (('3', 'left', '-1'), [1, 2, 4, 3], False),
        ):
            result = self.run_rmux('ctl', 'order', 'move-buffer', '--buffer', *args)
            self.assertEqual(result.returncode == 0, succeeds, (args, result.stderr))
            self.assertEqual(result.stdout, '')
            if not succeeds:
                self.assertTrue(result.stderr)
            layout = json.loads(self.run_rmux('ctl', 'order', 'status', '--json').stdout)['layout']
            self.assertEqual(layout['buffers'], expected)
            self.assertEqual(layout['tree'], initial['tree'])
            self.assertEqual(layout['focused_window'], initial['focused_window'])
            self.assertEqual(layout['buffer_names'], initial['buffer_names'])

    def test_ctl_split_vertical_targets_and_focus(self):
        self.start('new', 'split-v', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'split-v\n')
        hidden = self.run_rmux('ctl', 'split-v', 'new-buffer', '--hidden', '--',
                               'sh', '-c', 'sleep 30')
        self.assertEqual((hidden.returncode, hidden.stdout), (0, '2\n'), hidden.stderr)
        first = self.run_rmux('ctl', 'split-v', 'split-vertical')
        self.assertEqual((first.returncode, first.stdout), (0, '2\n'), first.stderr)
        layout = json.loads(self.run_rmux('ctl', 'split-v', 'status', '--json').stdout)['layout']
        self.assertEqual(layout['tree'], {
            'kind': 'split', 'axis': 'vertical', 'ratio': 50,
            'first': {'kind': 'window', 'id': 1, 'buffer': 1},
            'second': {'kind': 'window', 'id': 2, 'buffer': 1},
        })
        self.assertEqual(layout['focused_window'], 2)

        targeted = self.run_rmux('ctl', 'split-v', 'split-vertical', '--window', '1',
                                 '--buffer', '2')
        self.assertEqual((targeted.returncode, targeted.stdout), (0, '3\n'), targeted.stderr)
        layout = json.loads(self.run_rmux('ctl', 'split-v', 'status', '--json').stdout)['layout']
        self.assertEqual(layout['tree']['first'], {
            'kind': 'split', 'axis': 'vertical', 'ratio': 50,
            'first': {'kind': 'window', 'id': 1, 'buffer': 1},
            'second': {'kind': 'window', 'id': 3, 'buffer': 2},
        })
        self.assertEqual(layout['tree']['second'], {'kind': 'window', 'id': 2, 'buffer': 1})
        self.assertEqual(layout['focused_window'], 3)
        for args in (('--window', '999'), ('--buffer', '999'), ('--window', '0'),
                     ('--window', '1', '--window', '2')):
            failed = self.run_rmux('ctl', 'split-v', 'split-vertical', *args)
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual(failed.stdout, '')
            self.assertTrue(failed.stderr)
            after = json.loads(self.run_rmux('ctl', 'split-v', 'status', '--json').stdout)['layout']
            self.assertEqual(after, layout)
        next_split = self.run_rmux('ctl', 'split-v', 'split-vertical')
        self.assertEqual((next_split.returncode, next_split.stdout), (0, '4\n'), next_split.stderr)

    def test_ctl_split_horizontal_targets_and_focus(self):
        self.start('new', 'split-h', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'split-h\n')
        hidden = self.run_rmux('ctl', 'split-h', 'new-buffer', '--hidden', '--',
                               'sh', '-c', 'sleep 30')
        self.assertEqual((hidden.returncode, hidden.stdout), (0, '2\n'), hidden.stderr)
        vertical = self.run_rmux('ctl', 'split-h', 'split-vertical')
        self.assertEqual((vertical.returncode, vertical.stdout), (0, '2\n'), vertical.stderr)
        horizontal = self.run_rmux('ctl', 'split-h', 'split-horizontal', '--window', '1',
                                   '--buffer', '2')
        self.assertEqual((horizontal.returncode, horizontal.stdout), (0, '3\n'), horizontal.stderr)
        layout = json.loads(self.run_rmux('ctl', 'split-h', 'status', '--json').stdout)['layout']
        self.assertEqual(layout['tree']['first'], {
            'kind': 'split', 'axis': 'horizontal', 'ratio': 50,
            'first': {'kind': 'window', 'id': 1, 'buffer': 1},
            'second': {'kind': 'window', 'id': 3, 'buffer': 2},
        })
        self.assertEqual(layout['tree']['second'], {'kind': 'window', 'id': 2, 'buffer': 1})
        self.assertEqual(layout['focused_window'], 3)
        inherited = self.run_rmux('ctl', 'split-h', 'split-horizontal')
        self.assertEqual((inherited.returncode, inherited.stdout), (0, '4\n'), inherited.stderr)
        layout = json.loads(self.run_rmux('ctl', 'split-h', 'status', '--json').stdout)['layout']
        self.assertEqual(layout['tree']['first']['second']['second'],
                         {'kind': 'window', 'id': 4, 'buffer': 2})
        self.assertEqual(layout['focused_window'], 4)
        for args in (('--window', '999'), ('--buffer', '999'), ('--buffer', '0')):
            failed = self.run_rmux('ctl', 'split-h', 'split-horizontal', *args)
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual(failed.stdout, '')
            after = json.loads(self.run_rmux('ctl', 'split-h', 'status', '--json').stdout)['layout']
            self.assertEqual(after, layout)

    def test_ctl_focus_window_is_shared_with_present_and_later_clients(self):
        self.start('new', 'focus-ctl', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'focus-ctl\n')
        first = self.attach_control('focus-ctl')
        second = self.attach_control('focus-ctl')
        third = None
        try:
            self.read_layout(first)
            self.read_layout(second)
            split = self.run_rmux('ctl', 'focus-ctl', 'split-vertical')
            self.assertEqual((split.returncode, split.stdout), (0, '2\n'), split.stderr)
            initial = self.read_layout(first)
            self.assertEqual(self.read_layout(second), initial)
            focused = self.run_rmux('ctl', 'focus-ctl', 'focus-window', '--window', '1')
            self.assertEqual((focused.returncode, focused.stdout), (0, ''), focused.stderr)
            layout = self.read_layout(first)
            self.assertEqual(self.read_layout(second), layout)
            self.assertEqual(layout['focused_window'], 1)
            self.assertEqual(layout['tree'], initial['tree'])
            third = self.attach_control('focus-ctl')
            self.assertEqual(self.read_layout(third), layout)

            repeated = self.run_rmux('ctl', 'focus-ctl', 'focus-window', '--window', '1')
            self.assertEqual((repeated.returncode, repeated.stdout), (0, ''), repeated.stderr)
            for args in (('--window', '999'), ('--window', '0'), ('--window',), ()):
                failed = self.run_rmux('ctl', 'focus-ctl', 'focus-window', *args)
                self.assertNotEqual(failed.returncode, 0)
                self.assertEqual(failed.stdout, '')
                self.assertTrue(failed.stderr)
                after = json.loads(self.run_rmux(
                    'ctl', 'focus-ctl', 'status', '--json').stdout)['layout']
                self.assertEqual(after, layout)

            changed = self.run_rmux('ctl', 'focus-ctl', 'focus-window', '--window', '2')
            self.assertEqual((changed.returncode, changed.stdout), (0, ''), changed.stderr)
            latest = self.read_layout(first)
            self.assertEqual(latest['focused_window'], 2)
            self.assertEqual(self.read_layout(second), latest)
            self.assertEqual(self.read_layout(third), latest)
        finally:
            first.close()
            second.close()
            if third is not None:
                third.close()

    def test_ctl_move_window_swaps_neighbors_without_changing_focus(self):
        self.start('new', 'move-ctl', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'move-ctl\n')
        for expected in (2, 3):
            created = self.run_rmux('ctl', 'move-ctl', 'new-buffer', '--hidden', '--',
                                    'sh', '-c', 'sleep 30')
            self.assertEqual(created.stdout, f'{expected}\n', created.stderr)
        first = self.run_rmux('ctl', 'move-ctl', 'split-vertical', '--buffer', '2')
        second = self.run_rmux('ctl', 'move-ctl', 'split-horizontal', '--buffer', '3')
        self.assertEqual((first.stdout, second.stdout), ('2\n', '3\n'))
        initial = json.loads(self.run_rmux('ctl', 'move-ctl', 'status', '--json').stdout)['layout']
        self.assertEqual(initial['focused_window'], 3)

        moved = self.run_rmux('ctl', 'move-ctl', 'move-window', '--window', '1', 'right')
        self.assertEqual((moved.returncode, moved.stdout), (0, ''), moved.stderr)
        layout = json.loads(self.run_rmux('ctl', 'move-ctl', 'status', '--json').stdout)['layout']
        self.assertEqual(self.window_leaves(layout['tree']), [
            {'kind': 'window', 'id': 3, 'buffer': 3},
            {'kind': 'window', 'id': 2, 'buffer': 2},
            {'kind': 'window', 'id': 1, 'buffer': 1},
        ])
        self.assertEqual(layout['focused_window'], 3)
        self.assertEqual(layout['buffers'], initial['buffers'])

        focused = self.run_rmux('ctl', 'move-ctl', 'move-window', 'right')
        self.assertEqual((focused.returncode, focused.stdout), (0, ''), focused.stderr)
        layout = json.loads(self.run_rmux('ctl', 'move-ctl', 'status', '--json').stdout)['layout']
        self.assertEqual([leaf['id'] for leaf in self.window_leaves(layout['tree'])], [1, 2, 3])
        self.assertEqual(layout['focused_window'], 3)
        for args in (('--window', '1', 'left'), ('--window', '999', 'up'),
                     ('--window', '0', 'up'), ('up', 'right')):
            failed = self.run_rmux('ctl', 'move-ctl', 'move-window', *args)
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual(failed.stdout, '')
            self.assertTrue(failed.stderr)
            after = json.loads(self.run_rmux('ctl', 'move-ctl', 'status', '--json').stdout)['layout']
            self.assertEqual(after, layout)

    def test_ctl_resize_window_moves_nearest_divider_and_rejects_saturation(self):
        self.start('new', 'resize-ctl', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'resize-ctl\n')
        for action in ('split-vertical', 'split-horizontal'):
            result = self.run_rmux('ctl', 'resize-ctl', action)
            self.assertEqual(result.returncode, 0, result.stderr)
        initial = json.loads(self.run_rmux('ctl', 'resize-ctl', 'status', '--json').stdout)['layout']
        self.assertEqual(initial['focused_window'], 3)
        for args, outer_ratio, inner_ratio in (
            (('right',), 55, 50),
            (('--window', '2', 'down', '--step', '20'), 55, 70),
            (('--window', '1', 'left', '--step', '50'), 5, 70),
            (('--window', '1', 'left', '--step', '50'), 1, 70),
        ):
            result = self.run_rmux('ctl', 'resize-ctl', 'resize-window', *args)
            self.assertEqual((result.returncode, result.stdout), (0, ''), result.stderr)
            layout = json.loads(self.run_rmux('ctl', 'resize-ctl', 'status', '--json').stdout)['layout']
            self.assertEqual(layout['tree']['ratio'], outer_ratio)
            self.assertEqual(layout['tree']['second']['ratio'], inner_ratio)
            self.assertEqual(layout['focused_window'], initial['focused_window'])
            self.assertEqual(self.window_leaves(layout['tree']), self.window_leaves(initial['tree']))
        for args in (
            ('--window', '1', 'left'),
            ('--window', '1', 'up'),
            ('--window', '999', 'right'),
            ('right', '--step', '0'),
            ('right', '--step', '51'),
            ('right', '--step', '-1'),
        ):
            failed = self.run_rmux('ctl', 'resize-ctl', 'resize-window', *args)
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual(failed.stdout, '')
            self.assertTrue(failed.stderr)
            after = json.loads(self.run_rmux('ctl', 'resize-ctl', 'status', '--json').stdout)['layout']
            self.assertEqual(after, layout)

    def test_ctl_equalize_windows_preserves_views_and_focus(self):
        self.start('new', 'equalize-ctl', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'equalize-ctl\n')
        self.assertIn('equalize-windows', self.run_rmux('--help').stdout)
        single = self.run_rmux('ctl', 'equalize-ctl', 'equalize-windows')
        self.assertEqual((single.returncode, single.stdout), (0, ''), single.stderr)
        for expected in (2, 3):
            created = self.run_rmux('ctl', 'equalize-ctl', 'new-buffer', '--hidden', '--',
                                    'sh', '-c', 'sleep 30')
            self.assertEqual((created.returncode, created.stdout), (0, f'{expected}\n'),
                             created.stderr)
        for action, args in (
            ('split-vertical', ('--buffer', '2')),
            ('split-horizontal', ('--buffer', '3')),
            ('resize-window', ('--window', '1', 'right', '--step', '20')),
            ('resize-window', ('--window', '2', 'down', '--step', '20')),
        ):
            result = self.run_rmux('ctl', 'equalize-ctl', action, *args)
            self.assertEqual(result.returncode, 0, result.stderr)
        control = self.attach_control('equalize-ctl')
        try:
            before = self.read_layout(control)
            self.assertEqual((before['tree']['ratio'], before['tree']['second']['ratio']),
                             (70, 70))
            self.assertEqual(before['focused_window'], 3)
            for args in (('--window', '1'), ('unexpected',)):
                failed = self.run_rmux('ctl', 'equalize-ctl', 'equalize-windows', *args)
                self.assertNotEqual(failed.returncode, 0)
                self.assertEqual(failed.stdout, '')
                self.assertTrue(failed.stderr)
                after = json.loads(self.run_rmux(
                    'ctl', 'equalize-ctl', 'status', '--json').stdout)['layout']
                self.assertEqual(after, before)
            with socket.socket(socket.AF_UNIX) as sock:
                sock.settimeout(3)
                sock.connect(str(Path(self.tmp.name, 'rmux-v2', 'sessions', 'equalize-ctl.sock')))
                sock.sendall(json.dumps({'op': 'ctl', 'name': 'equalize-ctl',
                                         'action': 'equalize-windows', 'args': {}}).encode() + b'\n')
                with sock.makefile('rb') as reply:
                    response = json.loads(reply.readline())
            self.assertFalse(response['ok'])
            self.assertIn('no arguments', response['error'])
            result = self.run_rmux('ctl', 'equalize-ctl', 'equalize-windows')
            self.assertEqual((result.returncode, result.stdout), (0, ''), result.stderr)
            after = self.read_layout(control)
            self.assertEqual((after['tree']['ratio'], after['tree']['second']['ratio']),
                             (33, 50))
            self.assertEqual(self.window_leaves(after['tree']), self.window_leaves(before['tree']))
            for field in ('focused_window', 'active_buffer', 'buffers', 'buffer_names'):
                self.assertEqual(after[field], before[field])
            repeated = self.run_rmux('ctl', 'equalize-ctl', 'equalize-windows')
            self.assertEqual((repeated.returncode, repeated.stdout), (0, ''), repeated.stderr)
            self.assertEqual(json.loads(self.run_rmux(
                'ctl', 'equalize-ctl', 'status', '--json').stdout)['layout'], after)
        finally:
            control.close()

    def test_ctl_close_window_batches_are_atomic_and_preserve_buffers(self):
        self.start('new', 'close-windows', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'close-windows\n')
        self.assertIn('close-window --window ID [ID ...]', self.run_rmux('--help').stdout)
        pids = []
        for expected in (2, 3, 4):
            marker = Path(self.tmp.name, f'close-window-{expected}.pid')
            created = self.run_rmux('ctl', 'close-windows', 'new-buffer', '--hidden', '--',
                                    'sh', '-c', 'echo $$ > "$1"; exec sleep 30', 'sh', str(marker))
            self.assertEqual((created.returncode, created.stdout), (0, f'{expected}\n'),
                             created.stderr)
            self.wait_for(lambda: marker.exists() and marker.read_text().endswith('\n'))
            pids.append(int(marker.read_text().strip()))
        for action, args in (
            ('split-vertical', ('--buffer', '2')),
            ('split-horizontal', ('--buffer', '3')),
            ('split-horizontal', ('--buffer', '4')),
            ('split-vertical', ('--window', '2', '--buffer', '2')),
            ('focus-window', ('--window', '2')),
        ):
            result = self.run_rmux('ctl', 'close-windows', action, *args)
            self.assertEqual(result.returncode, 0, result.stderr)
        control = self.attach_control('close-windows')
        try:
            before = self.read_layout(control)
            self.assertEqual([leaf['id'] for leaf in self.window_leaves(before['tree'])],
                             [1, 2, 5, 3, 4])
            self.assertEqual(before['focused_window'], 2)
            for args in (
                (), ('--window',), ('--window', '0'),
                ('--window', '2', '999'), ('--window', '999', '2'),
                ('--window', '1', '2', '3', '4', '5', '2'),
                ('--window', '2', '--window'),
            ):
                failed = self.run_rmux('ctl', 'close-windows', 'close-window', *args)
                self.assertNotEqual(failed.returncode, 0, args)
                self.assertEqual(failed.stdout, '', args)
                self.assertTrue(failed.stderr, args)
                self.assertEqual(json.loads(self.run_rmux(
                    'ctl', 'close-windows', 'status', '--json').stdout)['layout'], before, args)
            for windows in ([], [2, 999], [2, 0]):
                with socket.socket(socket.AF_UNIX) as sock:
                    sock.settimeout(3)
                    sock.connect(str(Path(self.tmp.name, 'rmux-v2', 'sessions',
                                          'close-windows.sock')))
                    sock.sendall(json.dumps({'op': 'ctl', 'name': 'close-windows',
                                             'action': 'close-window',
                                             'args': {'windows': windows}}).encode() + b'\n')
                    with sock.makefile('rb') as reply:
                        self.assertFalse(json.loads(reply.readline())['ok'])
                self.assertEqual(json.loads(self.run_rmux(
                    'ctl', 'close-windows', 'status', '--json').stdout)['layout'], before)
            result = self.run_rmux('ctl', 'close-windows', 'close-window',
                                   '--window', '2', '5', '--window', '2')
            self.assertEqual((result.returncode, result.stdout), (0, ''), result.stderr)
            layout = self.read_layout(control)
            self.assertEqual([leaf['id'] for leaf in self.window_leaves(layout['tree'])], [1, 3, 4])
            self.assertEqual((layout['focused_window'], layout['active_buffer']), (3, 3))
            self.assertEqual((layout['buffers'], layout['buffer_names']),
                             (before['buffers'], before['buffer_names']))
            for pid in pids:
                os.kill(pid, 0)

            result = self.run_rmux('ctl', 'close-windows', 'close-window', '--window', '1')
            self.assertEqual((result.returncode, result.stdout), (0, ''), result.stderr)
            self.assertEqual(self.read_layout(control)['focused_window'], 3)
            focused = self.run_rmux('ctl', 'close-windows', 'focus-window', '--window', '4')
            self.assertEqual(focused.returncode, 0, focused.stderr)
            self.read_layout(control)
            result = self.run_rmux('ctl', 'close-windows', 'close-window', '--window', '4')
            self.assertEqual((result.returncode, result.stdout), (0, ''), result.stderr)
            final = self.read_layout(control)
            self.assertEqual((final['focused_window'], final['active_buffer']), (3, 3))
            self.assertEqual([leaf['id'] for leaf in self.window_leaves(final['tree'])], [3])
            failed = self.run_rmux('ctl', 'close-windows', 'close-window', '--window', '3', '3')
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual(failed.stdout, '')
            self.assertEqual(json.loads(self.run_rmux(
                'ctl', 'close-windows', 'status', '--json').stdout)['layout'], final)
            for pid in pids:
                os.kill(pid, 0)
        finally:
            control.close()

    def test_ctl_close_buffer_resolves_batches_before_replacing_views(self):
        first_marker = Path(self.tmp.name, 'close-buffer-1.pid')
        self.start('new', 'close-buffers', '--', 'sh', '-c',
                   'echo $$ > "$1"; exec sleep 30', 'sh', str(first_marker))
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'close-buffers\n')
        self.wait_for(lambda: first_marker.exists() and first_marker.read_text().endswith('\n'))
        pids = {1: int(first_marker.read_text().strip())}
        names = {
            2: 'repeat', 3: 'repeat', 4: "mid 雪 '", 5: '--buffer',
            6: 'survivor', 7: '--name', 8: '--name=literal',
            9: 'hidden 雪', 10: 'with spaces',
        }
        for expected, name in names.items():
            marker = Path(self.tmp.name, f'close-buffer-{expected}.pid')
            created = self.run_rmux('ctl', 'close-buffers', 'new-buffer', '--hidden',
                                    '--name', name, '--', 'sh', '-c',
                                    'echo $$ > "$1"; exec sleep 30', 'sh', str(marker))
            self.assertEqual((created.returncode, created.stdout), (0, f'{expected}\n'),
                             created.stderr)
            self.wait_for(lambda: marker.exists() and marker.read_text().endswith('\n'))
            pids[expected] = int(marker.read_text().strip())
        reordered = self.run_rmux('ctl', 'close-buffers', 'move-buffer',
                                  '--buffer', '6', 'left', '0')
        self.assertEqual(reordered.returncode, 0, reordered.stderr)
        for action, args in (
            ('split-vertical', ('--buffer', '2')),
            ('split-horizontal', ('--buffer', '3')),
            ('split-horizontal', ('--buffer', '5')),
            ('split-horizontal', ('--buffer', '4')),
            ('split-horizontal', ('--buffer', '2')),
        ):
            result = self.run_rmux('ctl', 'close-buffers', action, *args)
            self.assertEqual(result.returncode, 0, result.stderr)
        control = self.attach_control('close-buffers')
        try:
            before = self.read_layout(control)
            self.assertEqual(before['buffers'], [6, 1, 2, 3, 4, 5, 7, 8, 9, 10])
            self.assertEqual([leaf['buffer'] for leaf in self.window_leaves(before['tree'])],
                             [1, 2, 3, 5, 4, 2])
            self.assertIn('close-buffer', self.run_rmux('--help').stdout)
            for args in (
                (), ('--buffer',), ('--name',), ('--buffer', '0'),
                ('--buffer', '2', '999'), ('--buffer', '2', '--name', 'missing'),
                ('--buffer', '2', '--name', 'repeat'),
                ('--name', 'repeat', '--buffer', '999'),
                ('--name', '--buffer', '2'),
            ):
                failed = self.run_rmux('ctl', 'close-buffers', 'close-buffer', *args)
                self.assertNotEqual(failed.returncode, 0, args)
                self.assertEqual(failed.stdout, '', args)
                self.assertTrue(failed.stderr, args)
                if 'repeat' in args and '999' not in args:
                    self.assertIn('ambiguous', failed.stderr)
                    self.assertIn('2, 3', failed.stderr)
                self.assertEqual(json.loads(self.run_rmux(
                    'ctl', 'close-buffers', 'status', '--json').stdout)['layout'], before, args)
                for pid in pids.values():
                    os.kill(pid, 0)
            for args in (
                {'buffers': [], 'names': []},
                {'buffers': [2, 999], 'names': []},
                {'buffers': [2], 'names': ['repeat']},
            ):
                with socket.socket(socket.AF_UNIX) as sock:
                    sock.settimeout(3)
                    sock.connect(str(Path(self.tmp.name, 'rmux-v2', 'sessions',
                                          'close-buffers.sock')))
                    sock.sendall(json.dumps({'op': 'ctl', 'name': 'close-buffers',
                                             'action': 'close-buffer', 'args': args}).encode() + b'\n')
                    with sock.makefile('rb') as reply:
                        self.assertFalse(json.loads(reply.readline())['ok'])
                self.assertEqual(json.loads(self.run_rmux(
                    'ctl', 'close-buffers', 'status', '--json').stdout)['layout'], before)
            closed = self.run_rmux(
                'ctl', 'close-buffers', 'close-buffer', '--buffer', '2', '3', '2',
                '--name', 'hidden 雪', 'with spaces', '--name=--buffer',
                '--name=--name', '--name=--name=literal', '--buffer', '5')
            self.assertEqual((closed.returncode, closed.stdout), (0, ''), closed.stderr)
            layout = self.read_layout(control)
            self.assertEqual(layout['buffers'], [6, 1, 4])
            self.assertEqual([leaf['buffer'] for leaf in self.window_leaves(layout['tree'])],
                             [1, 4, 4, 6, 4, 4])
            self.assertEqual((layout['focused_window'], layout['active_buffer']), (6, 4))
            self.assertEqual(layout['buffer_names'], {'1': '1', '4': names[4], '6': names[6]})
            for id, pid in pids.items():
                if id in (1, 4, 6):
                    os.kill(pid, 0)
                else:
                    with self.assertRaises(ProcessLookupError):
                        os.kill(pid, 0)

            wrapped = self.run_rmux('ctl', 'close-buffers', 'close-buffer', '--name', 'survivor')
            self.assertEqual((wrapped.returncode, wrapped.stdout), (0, ''), wrapped.stderr)
            layout = self.read_layout(control)
            self.assertEqual(layout['buffers'], [1, 4])
            self.assertEqual([leaf['buffer'] for leaf in self.window_leaves(layout['tree'])],
                             [1, 4, 4, 1, 4, 4])
            named = self.run_rmux('ctl', 'close-buffers', 'close-buffer', '--name',
                                  names[4], names[4])
            self.assertEqual((named.returncode, named.stdout), (0, ''), named.stderr)
            layout = self.read_layout(control)
            self.assertEqual(layout['buffers'], [1])
            self.assertEqual([leaf['buffer'] for leaf in self.window_leaves(layout['tree'])],
                             [1, 1, 1, 1, 1, 1])
            self.assertEqual((layout['focused_window'], layout['active_buffer']), (6, 1))
            os.kill(pids[1], 0)
        finally:
            control.close()

    def test_ctl_close_last_buffers_replies_before_server_shutdown(self):
        self.start('new', 'last-raw', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'last-raw\n')
        created = self.run_rmux('ctl', 'last-raw', 'new-buffer', '--hidden',
                                '--name', 'last name', '--', 'sh', '-c', 'sleep 30')
        self.assertEqual((created.returncode, created.stdout), (0, '2\n'), created.stderr)
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(5)
            sock.connect(str(Path(self.tmp.name, 'rmux-v2', 'sessions', 'last-raw.sock')))
            sock.sendall(json.dumps({'op': 'ctl', 'name': 'last-raw', 'action': 'close-buffer',
                                     'args': {'buffers': [1, 1], 'names': ['last name']}})
                         .encode() + b'\n')
            with sock.makefile('rb') as reply:
                line = reply.readline()
                self.assertTrue(line.endswith(b'\n'))
                self.assertTrue(json.loads(line)['ok'])
            self.wait_for(lambda: self.run_rmux('ls').stdout == '')

        self.start('new', 'last-cli', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'last-cli\n')
        created = self.run_rmux('ctl', 'last-cli', 'new-buffer', '--hidden',
                                '--name', 'end', '--', 'sh', '-c', 'sleep 30')
        self.assertEqual((created.returncode, created.stdout), (0, '2\n'), created.stderr)
        closed = self.run_rmux('ctl', 'last-cli', 'close-buffer',
                               '--name', 'end', '--buffer', '1', '1')
        self.assertEqual((closed.returncode, closed.stdout), (0, ''), closed.stderr)
        self.wait_for(lambda: self.run_rmux('ls').stdout == '')

    def test_ctl_status_accepts_large_snapshots(self):
        self.start('new', 'large-status', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'large-status\n')
        control = self.attach_control('large-status')
        try:
            self.read_layout(control)
            name = '雪long ' * 1400
            self.send_frame(control, RENAME_BUFFER, (1).to_bytes(8, 'big') + name.encode())
            self.assertEqual(self.read_layout(control)['buffer_names']['1'], name)
            result = self.run_rmux('ctl', 'large-status', 'status', '--json')
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertGreater(len(result.stdout.encode()), 4096)
            self.assertEqual(json.loads(result.stdout)['layout']['buffer_names']['1'], name)
            text = self.run_rmux('ctl', 'large-status', 'status')
            self.assertEqual(text.returncode, 0, text.stderr)
            self.assertIn(name, text.stdout)
        finally:
            control.close()

    def test_ctl_status_accepts_deep_split_trees(self):
        self.start('new', 'deep-status', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'deep-status\n')
        control = self.attach_control('deep-status')
        try:
            self.read_layout(control)
            for _ in range(140):
                self.send_frame(control, SPLIT_VERTICAL)
                self.read_layout(control)
            result = self.run_rmux('ctl', 'deep-status', 'status', '--json')
            self.assertEqual(result.returncode, 0, result.stderr)
            layout = json.loads(result.stdout)['layout']
            node = layout['tree']
            for window_id in range(1, 141):
                self.assertEqual(node['kind'], 'split')
                self.assertEqual(node['axis'], 'vertical')
                self.assertEqual(node['first'],
                                 {'kind': 'window', 'id': window_id, 'buffer': 1})
                node = node['second']
            self.assertEqual(node, {'kind': 'window', 'id': 141, 'buffer': 1})
            self.assertEqual(layout['focused_window'], 141)
            text = self.run_rmux('ctl', 'deep-status', 'status')
            self.assertEqual(text.returncode, 0, text.stderr)
            self.assertEqual(text.stdout.count('split vertical: 50%'), 140)
            self.assertIn('window 141: buffer 1\n', text.stdout)
            attached, _ = self.start('attach', 'deep-status')
            self.wait_for(lambda: attached.poll() is not None or json.loads(
                self.run_rmux('ctl', 'deep-status', 'status', '--json').stdout
            )['attached_clients'] == 3)
            time.sleep(.2)
            self.assertIsNone(attached.poll(), 'real client rejected the deep layout')
        finally:
            control.close()

    def test_ctl_rejects_bad_requests_without_creating_sessions(self):
        help_text = self.run_rmux('--help')
        self.assertIn('rmux ctl SESSION|HOST:SESSION status [--json]', help_text.stdout)
        for args in (
            ('ctl', 'missing', 'status'),
            ('ctl', 'missing'),
            ('ctl', 'missing', 'unknown'),
            ('ctl', 'missing', 'status', '--bad'),
            ('ctl', 'missing', 'status', '--json', 'extra'),
        ):
            result = self.run_rmux(*args)
            self.assertNotEqual(result.returncode, 0, args)
            self.assertTrue(result.stderr, args)
            self.assertEqual(result.stdout, '', args)
        self.assertEqual(self.run_rmux('ls').stdout, '')

        self.start('new', 'real', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'real\n')
        for request, message in (
            ({'op': 'ctl', 'name': 'other', 'action': 'status'}, 'name does not match'),
            ({'op': 'ctl', 'name': 'real', 'action': 'unknown'}, 'unknown control action'),
        ):
            with socket.socket(socket.AF_UNIX) as sock:
                sock.settimeout(3)
                sock.connect(str(Path(self.tmp.name, 'rmux-v2', 'sessions', 'real.sock')))
                sock.sendall(json.dumps(request).encode() + b'\n')
                with sock.makefile('rb') as reply:
                    response = json.loads(reply.readline())
            self.assertFalse(response['ok'])
            self.assertIn(message, response['error'])
        self.assertEqual(self.run_rmux('ls').stdout, 'real\n')

    def test_ctl_lost_reply_is_unknown_and_never_retried(self):
        self.assertEqual(self.run_rmux('ls').returncode, 0)
        path = Path(self.tmp.name, 'rmux-v2', 'sessions', 'lost.sock')
        requests = []
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(str(path))
            listener.listen()
            listener.settimeout(1)

            def drop_reply():
                with listener.accept()[0] as connection:
                    with connection.makefile('rb') as request:
                        requests.append(json.loads(request.readline()))
                    connection.sendall(b'{\"ok\":true}')
                try:
                    connection, _ = listener.accept()
                except socket.timeout:
                    return
                with connection:
                    requests.append('retried')

            worker = threading.Thread(target=drop_reply)
            worker.start()
            result = self.run_rmux('ctl', 'lost', 'status', '--json')
            worker.join(timeout=3)
            self.assertFalse(worker.is_alive())
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, '')
        self.assertIn('outcome unknown', result.stderr)
        self.assertIn('not retried', result.stderr)
        self.assertEqual(requests, [{'op': 'ctl', 'name': 'lost', 'action': 'status'}])

    def test_ctl_new_buffer_lost_reply_is_not_retried(self):
        self.assertEqual(self.run_rmux('ls').returncode, 0)
        path = Path(self.tmp.name, 'rmux-v2', 'sessions', 'lost-create.sock')
        requests = []
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(str(path))
            listener.listen()
            listener.settimeout(1)

            def drop_reply():
                with listener.accept()[0] as connection:
                    with connection.makefile('rb') as request:
                        requests.append(json.loads(request.readline()))
                try:
                    connection, _ = listener.accept()
                except socket.timeout:
                    return
                with connection:
                    requests.append('retried')

            worker = threading.Thread(target=drop_reply)
            worker.start()
            result = self.run_rmux('ctl', 'lost-create', 'new-buffer', '--hidden')
            worker.join(timeout=3)
            self.assertFalse(worker.is_alive())
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, '')
        self.assertIn('outcome unknown', result.stderr)
        self.assertIn('not retried', result.stderr)
        self.assertEqual(len(requests), 1)
        self.assertEqual(requests[0]['action'], 'new-buffer')
        self.assertTrue(requests[0]['args']['hidden'])

    def test_ctl_reports_older_server_rejection(self):
        self.assertEqual(self.run_rmux('ls').returncode, 0)
        path = Path(self.tmp.name, 'rmux-v2', 'sessions', 'old.sock')
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(str(path))
            listener.listen()

            def reject():
                with listener.accept()[0] as connection:
                    with connection.makefile('rb') as request:
                        request.readline()
                    connection.sendall(b'{\"ok\":false,\"error\":\"unknown request\"}\n')

            worker = threading.Thread(target=reject)
            worker.start()
            result = self.run_rmux('ctl', 'old', 'status')
            worker.join(timeout=3)
            self.assertFalse(worker.is_alive())
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, '')
        self.assertIn('does not support control requests', result.stderr)
        self.assertIn('older rmux', result.stderr)
        self.assertNotIn('outcome unknown', result.stderr)

    def test_ctl_remote_routes_arguments_and_never_falls_back_or_retries(self):
        import shlex

        remote_runtime = Path(self.tmp.name, 'remote-runtime')
        remote_runtime.mkdir()
        remote_env = dict(self.env, XDG_RUNTIME_DIR=str(remote_runtime))
        name = "ctl 'quoted; $(echo nope)"
        master, slave = pty.openpty()
        process = subprocess.Popen([str(RMUX), 'new', name, '--', 'sh', '-i'],
                                   env=remote_env, stdin=slave, stdout=slave, stderr=slave,
                                   start_new_session=True)
        os.close(slave)
        self.clients.append((process, master))
        threading.Thread(target=self.drain_terminal_output, args=(master,), daemon=True).start()

        def remote_run(*args):
            return subprocess.run([str(RMUX), *args], env=remote_env, text=True,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=5)

        try:
            self.wait_for(lambda: remote_run('ls').stdout == name + '\n')
            process.terminate()
            process.wait(timeout=5)
            self.start('new', name, '--', 'sh', '-i')
            self.start('new', 'only-local', '--', 'sh', '-i')
            self.wait_for(lambda: len(self.run_rmux('ls').stdout.splitlines()) == 2)

            fake_bin = Path(self.tmp.name, 'fake-bin')
            fake_bin.mkdir()
            ssh = fake_bin / 'ssh'
            log = Path(self.tmp.name, 'ssh-commands')
            ssh.write_text(
                '#!/usr/bin/env python3\n'
                'import json, os, pathlib, sys, time\n'
                'args = sys.argv[1:]\n'
                'if \"-M\" in args:\n'
                '    if os.environ.get(\"RMUX_TEST_SSH_AUTH_FAIL\"):\n'
                '        print(\"permission denied\", file=sys.stderr)\n'
                '        raise SystemExit(255)\n'
                '    pathlib.Path(args[args.index(\"-S\") + 1]).touch()\n'
                '    while True: time.sleep(10)\n'
                'if \"-O\" in args: raise SystemExit(0)\n'
                'with open(os.environ[\"RMUX_TEST_SSH_LOG\"], \"a\") as log:\n'
                '    log.write(json.dumps(args[-1]) + \"\\n\")\n'
                'if os.environ.get(\"RMUX_TEST_SSH_LOST\"):\n'
                '    print(\"connection lost\", file=sys.stderr)\n'
                '    raise SystemExit(int(os.environ[\"RMUX_TEST_SSH_LOST\"]))\n'
                'os.environ[\"XDG_RUNTIME_DIR\"] = os.environ[\"RMUX_TEST_REMOTE_RUNTIME\"]\n'
                'os.environ[\"PATH\"] = os.environ[\"RMUX_TEST_REPO\"] + \":\" + os.environ[\"PATH\"]\n'
                'os.execv(\"/bin/sh\", [\"sh\", \"-c\", args[-1]])\n'
            )
            ssh.chmod(0o755)
            self.env.update(PATH=f'{fake_bin}:{self.env.get("PATH", "")}',
                            RMUX_TEST_REMOTE_RUNTIME=str(remote_runtime),
                            RMUX_TEST_SSH_LOG=str(log),
                            RMUX_TEST_REPO=str(RMUX.parent))
            destination = f'example:{name}'
            result = self.run_rmux('ctl', destination, 'status', '--json')
            self.assertEqual(result.returncode, 0, result.stderr)
            snapshot = json.loads(result.stdout)
            self.assertEqual(snapshot['session'], name)
            self.assertEqual(snapshot['attached_clients'], 0)
            local = json.loads(self.run_rmux('ctl', name, 'status', '--json').stdout)
            self.assertEqual(local['attached_clients'], 1)
            text = self.run_rmux('ctl', destination, 'status')
            self.assertEqual(text.returncode, 0, text.stderr)
            self.assertIn('Attached clients: 0\n', text.stdout)

            remote_name = "remote buffer ' literal"
            created = self.run_rmux('ctl', destination, 'new-buffer', '--hidden',
                                    '--name', remote_name, '--', 'sh', '-c', 'sleep 30')
            self.assertEqual(created.returncode, 0, created.stderr)
            self.assertEqual(created.stdout, '2\n')
            remote_layout = json.loads(remote_run('ctl', name, 'status', '--json').stdout)['layout']
            self.assertEqual(remote_layout['buffers'], [1, 2])
            self.assertEqual(remote_layout['buffer_names']['2'], remote_name)
            self.assertEqual(local['layout']['buffers'], [1])
            shown = self.run_rmux('ctl', destination, 'show-buffer', '--buffer', '2')
            self.assertEqual((shown.returncode, shown.stdout), (0, ''), shown.stderr)
            remote_layout = json.loads(remote_run('ctl', name, 'status', '--json').stdout)['layout']
            self.assertEqual(remote_layout['tree']['buffer'], 2)
            self.assertEqual(json.loads(self.run_rmux(
                'ctl', name, 'status', '--json').stdout)['layout']['tree']['buffer'], 1)
            remote_label = "renamed ' 雪"
            renamed = self.run_rmux('ctl', destination, 'rename-buffer', '--buffer', '2',
                                    remote_label)
            self.assertEqual((renamed.returncode, renamed.stdout), (0, ''), renamed.stderr)
            remote_layout = json.loads(remote_run('ctl', name, 'status', '--json').stdout)['layout']
            self.assertEqual(remote_layout['buffer_names']['2'], remote_label)
            moved = self.run_rmux('ctl', destination, 'move-buffer', '--buffer', '2', 'left', '0')
            self.assertEqual((moved.returncode, moved.stdout), (0, ''), moved.stderr)
            remote_layout = json.loads(remote_run('ctl', name, 'status', '--json').stdout)['layout']
            self.assertEqual(remote_layout['buffers'], [2, 1])
            split = self.run_rmux('ctl', destination, 'split-vertical', '--buffer', '1')
            self.assertEqual((split.returncode, split.stdout), (0, '2\n'), split.stderr)
            remote_layout = json.loads(remote_run('ctl', name, 'status', '--json').stdout)['layout']
            self.assertEqual(remote_layout['tree']['first']['buffer'], 2)
            self.assertEqual(remote_layout['tree']['second']['buffer'], 1)
            self.assertEqual(remote_layout['focused_window'], 2)
            split_h = self.run_rmux('ctl', destination, 'split-horizontal', '--window', '1',
                                    '--buffer', '2')
            self.assertEqual((split_h.returncode, split_h.stdout), (0, '3\n'), split_h.stderr)
            remote_layout = json.loads(remote_run('ctl', name, 'status', '--json').stdout)['layout']
            self.assertEqual(remote_layout['tree']['first']['axis'], 'horizontal')
            self.assertEqual(remote_layout['focused_window'], 3)
            focused = self.run_rmux('ctl', destination, 'focus-window', '--window', '2')
            self.assertEqual((focused.returncode, focused.stdout), (0, ''), focused.stderr)
            remote_layout = json.loads(remote_run('ctl', name, 'status', '--json').stdout)['layout']
            self.assertEqual(remote_layout['focused_window'], 2)
            swapped = self.run_rmux('ctl', destination, 'move-window', '--window', '2', 'left')
            self.assertEqual((swapped.returncode, swapped.stdout), (0, ''), swapped.stderr)
            remote_layout = json.loads(remote_run('ctl', name, 'status', '--json').stdout)['layout']
            self.assertEqual(remote_layout['focused_window'], 2)
            self.assertEqual(remote_layout['tree']['second']['id'], 3)
            resized = self.run_rmux('ctl', destination, 'resize-window', '--window', '2',
                                    'down', '--step', '12')
            self.assertEqual((resized.returncode, resized.stdout), (0, ''), resized.stderr)
            remote_layout = json.loads(remote_run('ctl', name, 'status', '--json').stdout)['layout']
            self.assertEqual(remote_layout['tree']['first']['ratio'], 62)

            missing = self.run_rmux('ctl', 'example:only-local', 'status', '--json')
            self.assertEqual(missing.returncode, 1)
            self.assertEqual(missing.stdout, '')
            self.assertIn('only-local', missing.stderr)
            self.assertIn('cannot reach', missing.stderr)
            self.assertEqual(remote_run('ls').stdout, name + '\n')
            missing_spawn = self.run_rmux('ctl', 'example:only-local', 'new-buffer', '--hidden')
            self.assertNotEqual(missing_spawn.returncode, 0)
            self.assertEqual(missing_spawn.stdout, '')
            self.assertIn('only-local', missing_spawn.stderr)


            for exit_status in (255, 42):
                self.env['RMUX_TEST_SSH_LOST'] = str(exit_status)
                lost = self.run_rmux('ctl', destination, 'status', '--json')
                self.assertEqual(lost.returncode, exit_status)
                self.assertEqual(lost.stdout, '')
                self.assertIn('outcome unknown', lost.stderr)
                self.assertIn('not retried', lost.stderr)
            self.env['RMUX_TEST_SSH_LOST'] = '255'
            lost_spawn = self.run_rmux('ctl', destination, 'new-buffer', '--hidden')
            self.assertEqual(lost_spawn.returncode, 255)
            self.assertIn('outcome unknown', lost_spawn.stderr)
            self.assertIn('not retried', lost_spawn.stderr)
            self.env.pop('RMUX_TEST_SSH_LOST')
            self.env['RMUX_TEST_SSH_AUTH_FAIL'] = '1'
            failed = self.run_rmux('ctl', destination, 'status', '--json')
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual(failed.stdout, '')
            self.assertIn('ssh authentication failed', failed.stderr)
            self.assertIn('permission denied', failed.stderr)
            commands = [shlex.split(json.loads(line)) for line in log.read_text().splitlines()]
            self.assertEqual(commands, [
                ['rmux', '__ctl', name, 'status', '--json'],
                ['rmux', '__ctl', name, 'status'],
                ['rmux', '__ctl', name, 'new-buffer', '--hidden', '--name', remote_name,
                 '--', 'sh', '-c', 'sleep 30'],
                ['rmux', '__ctl', name, 'show-buffer', '--buffer', '2'],
                ['rmux', '__ctl', name, 'rename-buffer', '--buffer', '2', remote_label],
                ['rmux', '__ctl', name, 'move-buffer', '--buffer', '2', 'left', '0'],
                ['rmux', '__ctl', name, 'split-vertical', '--buffer', '1'],
                ['rmux', '__ctl', name, 'split-horizontal', '--window', '1', '--buffer', '2'],
                ['rmux', '__ctl', name, 'focus-window', '--window', '2'],
                ['rmux', '__ctl', name, 'move-window', '--window', '2', 'left'],
                ['rmux', '__ctl', name, 'resize-window', '--window', '2', 'down', '--step', '12'],
                ['rmux', '__ctl', 'only-local', 'status', '--json'],
                ['rmux', '__ctl', 'only-local', 'new-buffer', '--hidden'],
                ['rmux', '__ctl', name, 'status', '--json'],
                ['rmux', '__ctl', name, 'status', '--json'],
                ['rmux', '__ctl', name, 'new-buffer', '--hidden'],
            ])
            local_only = json.loads(self.run_rmux(
                'ctl', 'only-local', 'status', '--json').stdout)
            self.assertEqual(local_only['attached_clients'], 1)
            self.assertEqual(local_only['layout']['buffers'], [1])
        finally:
            remote_run('kill', name)

    def test_interactive_new_rejects_unusable_terminals_before_creating(self):
        fake_bin = Path(self.tmp.name, 'preflight-bin')
        fake_bin.mkdir()
        ssh_marker = Path(self.tmp.name, 'ssh-started')
        ssh = fake_bin / 'ssh'
        ssh.write_text(f'#!/bin/sh\ntouch "{ssh_marker}"\nexit 1\n')
        ssh.chmod(0o755)
        self.env['PATH'] = f'{fake_bin}:{self.env["PATH"]}'
        marker = Path(self.tmp.name, 'program-started')
        command = [sys.executable, '-c',
                   'import pathlib,sys; pathlib.Path(sys.argv[1]).touch()', str(marker)]

        for destination in ('local-preflight', 'host:remote-preflight'):
            with self.subTest(destination=destination):
                result = self.run_headless('new', destination, '--', *command)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('terminal', result.stderr)
                self.assertIn('--detached', result.stderr)
                self.assertNotIn('may exist', result.stderr)
        self.assertFalse(ssh_marker.exists())

        master, slave = pty.openpty()
        write_only = os.open(os.ttyname(slave), os.O_WRONLY | os.O_NOCTTY)
        read_only = os.open(os.ttyname(slave), os.O_RDONLY | os.O_NOCTTY)
        try:
            for stdin, stdout in ((subprocess.DEVNULL, slave), (slave, subprocess.DEVNULL),
                                  (write_only, slave), (slave, read_only)):
                with self.subTest(stdin=stdin, stdout=stdout):
                    result = subprocess.run(
                        [str(RMUX), 'new', 'mixed-preflight', '--', *command], env=self.env,
                        stdin=stdin, stdout=stdout, stderr=subprocess.PIPE, text=True,
                        start_new_session=True, timeout=5)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('terminal', result.stderr)
                    self.assertNotIn('may exist', result.stderr)

            # A controlling tty cannot make redirected stdin usable by the client.
            result = subprocess.run(
                [str(RMUX), 'new', 'controlling-preflight', '--', *command], env=self.env,
                stdin=subprocess.DEVNULL, stdout=slave, stderr=subprocess.PIPE, text=True,
                start_new_session=True,
                preexec_fn=lambda: fcntl.ioctl(slave, termios.TIOCSCTTY, 0), timeout=5)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('terminal', result.stderr)
        finally:
            for fd in (master, slave, write_only, read_only):
                os.close(fd)

        self.assertFalse(marker.exists())
        self.assertEqual(self.run_rmux('ls').stdout, '')
        for args in (('attach', 'missing'), ('kill', 'missing')):
            result = self.run_headless(*args)
            self.assertNotEqual(result.returncode, 0)
            self.assertNotIn('may exist', result.stderr)
            self.assertNotIn('requires a readable terminal', result.stderr)
        invalid = self.run_headless('new', 'invalid-cwd', '--detached',
                                    '--cwd', str(Path(self.tmp.name, 'missing')))
        self.assertNotEqual(invalid.returncode, 0)
        self.assertIn('invalid working directory', invalid.stderr)
        self.assertNotIn('may exist', invalid.stderr)
        self.assertEqual(self.run_rmux('ls').stdout, '')

    def test_local_new_reports_terminal_failure_after_creation(self):
        trigger = Path(self.tmp.name, 'redraw')
        script = ('import os,sys,time\n'
                  'while not os.path.exists(sys.argv[1]): time.sleep(.01)\n'
                  'os.write(1, b"redraw requested\\n")\n'
                  'time.sleep(30)\n')
        input_master, input_slave = pty.openpty()
        output_master, output_slave = pty.openpty()
        process = subprocess.Popen(
            [str(RMUX), 'new', 'local-post-create', '--',
             sys.executable, '-c', script, str(trigger)],
            env=self.env, stdin=input_slave, stdout=output_slave, stderr=subprocess.PIPE,
            text=True, start_new_session=True)
        os.close(input_slave)
        os.close(output_slave)
        try:
            def attached():
                status = self.run_rmux('ctl', 'local-post-create', 'status', '--json')
                return status.returncode == 0 and json.loads(status.stdout)['attached_clients'] == 1

            self.wait_for(attached)
            os.close(output_master)
            output_master = None
            trigger.touch()
            _, stderr = process.communicate(timeout=5)
            self.assertNotEqual(process.returncode, 0)
            self.assertIn('may exist', stderr)
            self.assertIn('rmux ls', stderr)
            self.assertIn('local-post-create', self.run_rmux('ls').stdout.splitlines())
        finally:
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=5)
            os.close(input_master)
            if output_master is not None:
                os.close(output_master)

    def test_remote_prepare_reports_broken_socket_reply_after_creation(self):
        name = 'broken-reply'
        read_fd, write_fd = os.pipe()
        os.close(read_fd)
        try:
            result = subprocess.run(
                [str(RMUX), '__prepare_v1', 'new', name, '--', '/bin/sleep', '30'],
                env=self.env, stdin=subprocess.DEVNULL, stdout=write_fd,
                stderr=subprocess.PIPE, text=True, start_new_session=True, timeout=5)
        finally:
            os.close(write_fd)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('could not report remote socket path', result.stderr)
        self.assertIn('may exist', result.stderr)
        self.assertIn('rmux ls', result.stderr)
        self.assertIn(name, self.run_rmux('ls').stdout.splitlines())

    def test_remote_prepare_replies_preserve_socket_path_bytes(self):
        runtime = Path(os.fsdecode(os.fsencode(self.tmp.name) + b'/raw-\xff'))
        runtime.mkdir()
        env = dict(self.env, XDG_RUNTIME_DIR=str(runtime))
        name = 'raw-path'
        path = os.fsencode(runtime / 'rmux-v2' / 'sessions' / f'{name}.sock')
        try:
            for mode in ('new', 'attach'):
                with self.subTest(mode=mode):
                    command = ['--', '/bin/sleep', '30'] if mode == 'new' else []
                    result = subprocess.run(
                        [str(RMUX), '__prepare_v1', mode, name, *command],
                        env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE, start_new_session=True, timeout=5)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(result.stdout, b'rmux-prepare-v1 ok ' + path + b'\n')
        finally:
            subprocess.run([str(RMUX), 'kill', name], env=env,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5)

    def test_remote_prepare_rejects_unacknowledged_command(self):
        result = self.run_headless('__prepare', 'new', 'legacy', '--', '/bin/sleep', '30')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.run_rmux('ls').stdout, '')

    def test_remote_new_reports_creation_outcomes_without_retry(self):
        import shlex

        remote_runtime = Path(self.tmp.name, 'safety-remote-runtime')
        remote_runtime.mkdir()
        remote_env = dict(self.env, XDG_RUNTIME_DIR=str(remote_runtime))
        fake_bin = Path(self.tmp.name, 'safety-fake-bin')
        fake_bin.mkdir()
        log = Path(self.tmp.name, 'safety-ssh-commands')
        ssh = fake_bin / 'ssh'
        ssh.write_text(
            '#!/usr/bin/env python3\n'
            'import json, os, pathlib, shlex, socket, subprocess, sys, time\n'
            'args = sys.argv[1:]\n'
            'mode = os.environ.get("RMUX_TEST_SAFETY_MODE", "normal")\n'
            'if "-M" in args:\n'
            ' if mode == "auth":\n'
            '  print("authentication denied", file=sys.stderr); raise SystemExit(255)\n'
            ' pathlib.Path(args[args.index("-S") + 1]).touch()\n'
            ' while True: time.sleep(10)\n'
            'if "-O" in args:\n'
            ' if args[args.index("-O") + 1] == "forward":\n'
            '  if mode == "attach-fail":\n'
            '   listener = socket.socket(socket.AF_UNIX); listener.bind(os.environ["RMUX_LOCAL_SOCKET"])\n'
            '   listener.close(); raise SystemExit(0)\n'
            '  print("forward denied", file=sys.stderr); raise SystemExit(255)\n'
            ' raise SystemExit(0)\n'
            'with open(os.environ["RMUX_TEST_SAFETY_LOG"], "a") as out:\n'
            ' out.write(json.dumps(args[-1]) + "\\n")\n'
            'env = dict(os.environ, XDG_RUNTIME_DIR=os.environ["RMUX_TEST_SAFETY_RUNTIME"])\n'
            'env["PATH"] = os.environ["RMUX_TEST_SAFETY_REPO"] + ":" + env["PATH"]\n'
            'result = subprocess.run(["/bin/sh", "-c", args[-1]], env=env,\n'
            '                        stdout=subprocess.PIPE, stderr=subprocess.PIPE)\n'
            'if mode == "lost":\n'
            ' print("connection lost", file=sys.stderr); raise SystemExit(255)\n'
            'if mode == "incomplete":\n'
            ' sys.stdout.buffer.write(result.stdout.rstrip(b"\\n")); raise SystemExit(0)\n'
            'if mode == "reported-uncertain":\n'
            ' print(json.dumps({"protocol": 1, "error": "probe failed", "may_exist": True})); raise SystemExit(1)\n'
            'if mode == "unsupported":\n'
            ' print(json.dumps({"protocol": 2, "error": "unknown", "may_exist": False})); raise SystemExit(0)\n'
            'sys.stdout.buffer.write(result.stdout)\n'
            'sys.stderr.buffer.write(result.stderr)\n'
            'raise SystemExit(0 if mode == "masked" else result.returncode)\n'
        )
        ssh.chmod(0o755)
        self.env.update(PATH=f'{fake_bin}:{self.env["PATH"]}',
                        RMUX_TEST_SAFETY_LOG=str(log),
                        RMUX_TEST_SAFETY_RUNTIME=str(remote_runtime),
                        RMUX_TEST_SAFETY_REPO=str(RMUX.parent))

        def remote_run(*args):
            return subprocess.run([str(RMUX), *args], env=remote_env, text=True,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=5)

        def interactive(*args):
            master, slave = pty.openpty()
            try:
                return subprocess.run([str(RMUX), *args], env=self.env, stdin=slave, stdout=slave,
                                      stderr=subprocess.PIPE, text=True, start_new_session=True,
                                      timeout=8)
            finally:
                os.close(master)
                os.close(slave)

        names = ('ordinary', 'lost-detached', 'lost-interactive', 'quoted', 'incomplete',
                 'reported-uncertain', 'unsupported', 'forwarded', 'attach-failed')
        try:
            ordinary = self.run_headless('new', 'host:ordinary', '--detached',
                                         '--', '/bin/sleep', '30')
            self.assertEqual(ordinary.returncode, 0, ordinary.stderr)
            self.assertIn('ordinary', remote_run('ls').stdout.splitlines())
            duplicate = self.run_headless('new', 'host:ordinary', '--detached')
            self.assertNotEqual(duplicate.returncode, 0)
            self.assertIn('session already exists', duplicate.stderr)
            self.assertNotIn('may exist', duplicate.stderr)
            self.env['RMUX_TEST_SAFETY_MODE'] = 'masked'
            masked = self.run_headless('new', 'host:ordinary', '--detached')
            self.assertNotEqual(masked.returncode, 0)
            self.assertIn('session already exists', masked.stderr)
            self.assertNotIn('may exist', masked.stderr)
            missing = interactive('attach', 'host:missing')
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn('session does not exist: missing', missing.stderr)
            self.assertNotIn('may exist', missing.stderr)
            self.env['RMUX_TEST_SAFETY_MODE'] = 'normal'
            invalid = self.run_headless('new', 'host:invalid', '--detached',
                                        '--cwd', str(remote_runtime / 'missing'))
            self.assertNotEqual(invalid.returncode, 0)
            self.assertIn('invalid working directory', invalid.stderr)
            self.assertNotIn('may exist', invalid.stderr)

            self.env['RMUX_TEST_SAFETY_MODE'] = 'auth'
            auth = self.run_headless('new', 'host:auth', '--detached')
            self.assertNotEqual(auth.returncode, 0)
            self.assertIn('authentication', auth.stderr)
            self.assertNotIn('may exist', auth.stderr)

            self.env['RMUX_TEST_SAFETY_MODE'] = 'lost'
            lost = self.run_headless('new', 'host:lost-detached', '--detached',
                                     '--', '/bin/sleep', '30')
            self.assertNotEqual(lost.returncode, 0)
            self.assertIn('may exist', lost.stderr)
            self.assertIn('`rmux ctl host:lost-detached status`', lost.stderr)
            self.assertIn('lost-detached', remote_run('ls').stdout.splitlines())
            lost_interactive = interactive('new', 'host:lost-interactive',
                                           '--', '/bin/sleep', '30')
            self.assertNotEqual(lost_interactive.returncode, 0)
            self.assertIn('may exist', lost_interactive.stderr)
            self.assertIn('`rmux ctl host:lost-interactive status`', lost_interactive.stderr)
            self.assertIn('lost-interactive', remote_run('ls').stdout.splitlines())
            quoted = self.run_headless('new', 'host;danger:quoted', '--detached',
                                       '--', '/bin/sleep', '30')
            self.assertNotEqual(quoted.returncode, 0)
            self.assertIn('may exist', quoted.stderr)
            check = quoted.stderr.split('`')[1]
            self.assertEqual(shlex.split(check), ['rmux', 'ctl', 'host;danger:quoted', 'status'])
            self.assertIn('quoted', remote_run('ls').stdout.splitlines())

            self.env['RMUX_TEST_SAFETY_MODE'] = 'incomplete'
            incomplete = self.run_headless('new', 'host:incomplete', '--detached',
                                           '--', '/bin/sleep', '30')
            self.assertNotEqual(incomplete.returncode, 0)
            self.assertIn('incomplete socket path', incomplete.stderr)
            self.assertIn('may exist', incomplete.stderr)
            self.assertIn('`rmux ctl host:incomplete status`', incomplete.stderr)
            self.assertIn('incomplete', remote_run('ls').stdout.splitlines())

            self.env['RMUX_TEST_SAFETY_MODE'] = 'reported-uncertain'
            reported = self.run_headless('new', 'host:reported-uncertain', '--detached',
                                         '--', '/bin/sleep', '30')
            self.assertNotEqual(reported.returncode, 0)
            self.assertIn('probe failed', reported.stderr)
            self.assertIn('may exist', reported.stderr)
            self.assertIn('`rmux ctl host:reported-uncertain status`', reported.stderr)
            self.assertIn('reported-uncertain', remote_run('ls').stdout.splitlines())

            self.env['RMUX_TEST_SAFETY_MODE'] = 'unsupported'
            unsupported = self.run_headless('new', 'host:unsupported', '--detached',
                                            '--', '/bin/sleep', '30')
            self.assertNotEqual(unsupported.returncode, 0)
            self.assertIn('unsupported failure reply', unsupported.stderr)
            self.assertIn('may exist', unsupported.stderr)
            self.assertIn('`rmux ctl host:unsupported status`', unsupported.stderr)
            self.assertIn('unsupported', remote_run('ls').stdout.splitlines())

            self.env['RMUX_TEST_SAFETY_MODE'] = 'normal'
            forwarded = interactive('new', 'host:forwarded', '--', '/bin/sleep', '30')
            self.assertNotEqual(forwarded.returncode, 0)
            self.assertIn('forward', forwarded.stderr)
            self.assertIn('may exist', forwarded.stderr)
            self.assertIn('`rmux ctl host:forwarded status`', forwarded.stderr)
            self.assertIn('forwarded', remote_run('ls').stdout.splitlines())
            attached = interactive('attach', 'host:ordinary')
            self.assertNotEqual(attached.returncode, 0)
            self.assertIn('forward', attached.stderr)
            self.assertNotIn('may exist', attached.stderr)
            self.assertNotIn('check with', attached.stderr)

            self.env['RMUX_TEST_SAFETY_MODE'] = 'attach-fail'
            attach_failed = interactive('new', 'host:attach-failed', '--', '/bin/sleep', '30')
            self.assertNotEqual(attach_failed.returncode, 0)
            self.assertIn('may exist', attach_failed.stderr)
            self.assertIn('`rmux ctl host:attach-failed status`', attach_failed.stderr)
            self.assertIn('attach-failed', remote_run('ls').stdout.splitlines())
            existing_attach = interactive('attach', 'host:ordinary')
            self.assertNotEqual(existing_attach.returncode, 0)
            self.assertNotIn('may exist', existing_attach.stderr)
            self.assertNotIn('check with', existing_attach.stderr)

            calls = [shlex.split(json.loads(line)) for line in log.read_text().splitlines()]
            creations = [call[3] for call in calls if call[2] == 'new']
            self.assertEqual(creations, [
                'ordinary', 'ordinary', 'ordinary', 'invalid', 'lost-detached',
                'lost-interactive', 'quoted', 'incomplete', 'reported-uncertain',
                'unsupported', 'forwarded', 'attach-failed',
            ])
            attachments = [call for call in calls if call[2] == 'attach']
            self.assertEqual(len(attachments), 3)
            self.assertTrue(all(call[1] == '__prepare_v1' for call in calls))
        finally:
            for name in names:
                remote_run('kill', name)

    def test_interrupted_before_spawn_is_definite(self):
        self.run_rmux('ls')
        script = ('import pathlib,sys,time; '
                  'pathlib.Path(sys.argv[1]).touch(); time.sleep(30)')
        for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            for detached in (True, False):
                with self.subTest(signal=sig.name, detached=detached):
                    name = f'interrupted-{sig.name.lower()}-{detached}'
                    lock_path = Path(self.tmp.name, 'rmux-v2', 'locks', name)
                    socket_path = Path(self.tmp.name, 'rmux-v2', 'sessions', f'{name}.sock')
                    pid_path = Path(self.tmp.name, 'rmux-v2', 'pids', name)
                    marker = Path(self.tmp.name, f'{name}-started')
                    with lock_path.open('w') as lock:
                        fcntl.flock(lock, fcntl.LOCK_EX)
                        master = slave = None
                        process = None
                        try:
                            if detached:
                                stdin, stdout = subprocess.DEVNULL, subprocess.PIPE
                            else:
                                master, slave = pty.openpty()
                                stdin = stdout = slave
                            options = ['--detached'] if detached else []
                            process = subprocess.Popen(
                                [str(RMUX), 'new', name, *options, '--',
                                 sys.executable, '-c', script, str(marker)],
                                env=self.env, stdin=stdin, stdout=stdout, stderr=subprocess.PIPE,
                                text=True, start_new_session=True)
                            if slave is not None:
                                os.close(slave)
                                slave = None

                            def waiting_with_handler():
                                try:
                                    status = Path(f'/proc/{process.pid}/status').read_text()
                                    caught = next(line for line in status.splitlines()
                                                  if line.startswith('SigCgt:'))
                                    return (int(caught.split()[1], 16) & (1 << (sig - 1))
                                            and any(os.path.realpath(f'/proc/{process.pid}/fd/{fd}')
                                                    == str(lock_path)
                                                    for fd in os.listdir(f'/proc/{process.pid}/fd')))
                                except (FileNotFoundError, ProcessLookupError):
                                    return False

                            self.wait_for(waiting_with_handler)
                            process.send_signal(sig)
                            _, stderr = process.communicate(timeout=2)
                            self.assertNotEqual(process.returncode, 0)
                            self.assertIn('interrupted', stderr)
                            self.assertNotIn('may exist', stderr)
                            self.assertFalse(socket_path.exists())
                            self.assertFalse(pid_path.exists())
                            self.assertFalse(marker.exists())
                            self.assertEqual(self.run_rmux('ls').stdout, '')
                        finally:
                            if process is not None and process.poll() is None:
                                process.kill()
                                process.communicate()
                            if slave is not None:
                                os.close(slave)
                            if master is not None:
                                os.close(master)
                            fcntl.flock(lock, fcntl.LOCK_UN)

                    self.assertFalse(marker.exists())
                    self.assertEqual(self.run_rmux('ls').stdout, '')
                    with lock_path.open('r') as lock:
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        fcntl.flock(lock, fcntl.LOCK_UN)
                    replacement = self.run_headless(
                        'new', name, '--detached', '--', '/bin/sleep', '30')
                    self.assertEqual(replacement.returncode, 0, replacement.stderr)
                    self.assertEqual(self.run_rmux('kill', name).returncode, 0)

    def test_interrupted_just_after_lock_acquisition_releases_lock(self):
        source = Path(self.tmp.name, 'interrupt-flock.c')
        library = Path(self.tmp.name, 'interrupt-flock.so')
        source.write_text(r'''
#define _GNU_SOURCE
#include <dlfcn.h>
#include <signal.h>
#include <sys/file.h>
int flock(int fd, int operation) {
    int (*real_flock)(int, int) = dlsym(RTLD_NEXT, "flock");
    int result = real_flock(fd, operation);
    if (result == 0 && operation == (LOCK_EX | LOCK_NB)) raise(SIGTERM);
    return result;
}
''')
        subprocess.run(['cc', '-shared', '-fPIC', '-o', str(library), str(source), '-ldl'],
                       check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        name = 'interrupted-acquired'
        marker = Path(self.tmp.name, 'acquired-started')
        script = ('import pathlib,sys,time; '
                  'pathlib.Path(sys.argv[1]).touch(); time.sleep(30)')
        result = subprocess.run(
            [str(RMUX), 'new', name, '--detached', '--',
             sys.executable, '-c', script, str(marker)],
            env=dict(self.env, LD_PRELOAD=str(library)), stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            start_new_session=True, timeout=5)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('interrupted', result.stderr)
        self.assertNotIn('may exist', result.stderr)
        self.assertFalse(marker.exists())
        self.assertFalse(Path(self.tmp.name, 'rmux-v2', 'sessions', f'{name}.sock').exists())
        self.assertFalse(Path(self.tmp.name, 'rmux-v2', 'pids', name).exists())
        self.assertEqual(self.run_rmux('ls').stdout, '')
        with Path(self.tmp.name, 'rmux-v2', 'locks', name).open('r') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            fcntl.flock(lock, fcntl.LOCK_UN)
        replacement = self.run_headless('new', name, '--detached', '--', '/bin/sleep', '30')
        self.assertEqual(replacement.returncode, 0, replacement.stderr)
        self.assertEqual(self.run_rmux('kill', name).returncode, 0)

    def test_name_lock_serializes_startup_attach_and_kill(self):
        self.run_rmux('ls')
        name = 'serialized'
        lock_path = Path(self.tmp.name, 'rmux-v2', 'locks', name)

        def run_blocked(args, expected_sessions):
            process = None
            try:
                with lock_path.open('w') as lock:
                    fcntl.flock(lock, fcntl.LOCK_EX)
                    process = subprocess.Popen(
                        [str(RMUX), *args], env=self.env, stdin=subprocess.DEVNULL,
                        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                        start_new_session=True)

                    def has_lock_open():
                        try:
                            return any(os.path.realpath(f'/proc/{process.pid}/fd/{fd}')
                                       == str(lock_path)
                                       for fd in os.listdir(f'/proc/{process.pid}/fd'))
                        except (FileNotFoundError, ProcessLookupError):
                            return False

                    self.wait_for(has_lock_open)
                    self.assertIsNone(process.poll())
                    self.assertEqual(self.run_rmux('ls').stdout.splitlines(), expected_sessions)
                    self.assertIsNone(process.poll())
                stdout, stderr = process.communicate(timeout=5)
                self.assertEqual(process.returncode, 0, stderr)
                return stdout
            finally:
                if process is not None and process.poll() is None:
                    process.kill()
                    process.communicate()

        run_blocked(['new', name, '--detached', '--', '/bin/sleep', '30'], [])
        self.assertIn(name, self.run_rmux('ls').stdout.splitlines())
        reply = run_blocked(['__prepare_v1', 'attach', name], [name])
        self.assertTrue(reply.startswith('rmux-prepare-v1 ok '))
        run_blocked(['kill', name], [name])
        self.assertEqual(self.run_rmux('ls').stdout, '')

    def cleanup_owned_processes(self, owner):
        status = Path('/proc/self/status').read_text()
        namespaces = [line.split()[1:] for line in status.splitlines()
                      if line.startswith('NSpid:')]
        if namespaces != [[str(os.getpid())]]:
            self.fail('cannot safely clean test processes: procfs PID namespace differs')
        tag = os.fsencode(f'RMUX_TEST_PROCESS_OWNER={owner}')
        deadline = time.monotonic() + 5
        quiet_since = None
        while True:
            signalled = []
            for entry in Path('/proc').iterdir():
                if not entry.name.isdecimal():
                    continue
                try:
                    if tag not in (entry / 'environ').read_bytes().split(b'\0'):
                        continue
                    fd = os.pidfd_open(int(entry.name))
                except (FileNotFoundError, ProcessLookupError, PermissionError):
                    continue
                try:
                    # Check ownership again after opening the pidfd, so a
                    # recycled PID cannot make us signal an unrelated process.
                    try:
                        owned = tag in (entry / 'environ').read_bytes().split(b'\0')
                    except (FileNotFoundError, ProcessLookupError):
                        continue
                    if owned and not select.select([fd], [], [], 0)[0]:
                        try:
                            signal.pidfd_send_signal(fd, signal.SIGKILL)
                            signalled.append(entry.name)
                        except ProcessLookupError:
                            pass
                finally:
                    os.close(fd)
            now = time.monotonic()
            if signalled:
                quiet_since = None
            elif quiet_since is None:
                quiet_since = now
            elif now - quiet_since >= 0.1:
                return
            if now >= deadline:
                self.fail(f'test-owned processes survived fallback cleanup: {signalled}')
            time.sleep(0.01)

    def test_startup_fallback_cleans_unrecorded_descendant(self):
        owner = str(Path(self.tmp.name, 'fallback-owner'))
        script = (
            'import os,signal,time\n'
            'if os.fork() == 0:\n'
            '    os.setsid()\n'
            '    signal.signal(signal.SIGHUP, signal.SIG_IGN)\n'
            'while True: time.sleep(1)\n'
        )
        process = subprocess.Popen(
            [sys.executable, '-c', script],
            env=dict(self.env, RMUX_TEST_PROCESS_OWNER=owner),
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            start_new_session=True)
        child_fd = unrelated = None
        try:
            unrelated = subprocess.Popen(
                [sys.executable, '-c', 'import time; time.sleep(30)'],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                start_new_session=True)
            children = Path(f'/proc/{process.pid}/task/{process.pid}/children')
            self.wait_for(lambda: children.exists() and children.read_text().strip())
            child_pid = int(children.read_text())
            child_fd = os.pidfd_open(child_pid)
            self.wait_for(lambda: int(Path(f'/proc/{child_pid}/stat').read_text()
                                      .rsplit(') ', 1)[1].split()[3]) == child_pid)
            with self.assertRaises(subprocess.TimeoutExpired):
                try:
                    process.wait(timeout=0.01)
                finally:
                    self.cleanup_owned_processes(owner)
            self.assertIsNotNone(process.wait(timeout=3))
            self.assertTrue(select.select([child_fd], [], [], 3)[0])
            self.assertIsNone(unrelated.poll(), 'fallback killed an unrelated process')
        finally:
            try:
                self.cleanup_owned_processes(owner)
            finally:
                if process.poll() is None:
                    process.kill()
                process.wait(timeout=3)
                if unrelated is not None:
                    if unrelated.poll() is None:
                        unrelated.kill()
                    unrelated.wait(timeout=3)
                if child_fd is not None:
                    os.close(child_fd)

    def paused_bind_library(self):
        # A stopped orphaned process group receives SIGHUP when its creator exits;
        # hold bind without stopping the server.
        source = Path(self.tmp.name, 'pause-bind.c')
        library = Path(self.tmp.name, 'pause-bind.so')
        source.write_text(r'''
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <dlfcn.h>
#include <stdio.h>
#include <spawn.h>
#include <sched.h>
#include <stdlib.h>
#include <stdarg.h>
#include <string.h>
#include <signal.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <sys/socket.h>
#include <unistd.h>
extern char **environ;
static int denied_stat(const char *path) {
    if (getenv("RMUX_TEST_DENY_VFORK_PROBE") && strncmp(path, "/proc/", 6) == 0
        && strstr(path, "/syscall")) {
        errno = EACCES;
        return 1;
    }
    const char *pid = getenv("RMUX_TEST_UNREADABLE_PID");
    if (!pid) return 0;
    char denied[128];
    snprintf(denied, sizeof(denied), "/proc/%s/stat", pid);
    if (strcmp(path, denied) != 0) return 0;
    errno = EACCES;
    return 1;
}
int open(const char *path, int flags, ...) {
    mode_t mode = 0;
    if (flags & O_CREAT) {
        va_list args;
        va_start(args, flags);
        mode = va_arg(args, mode_t);
        va_end(args);
    }
    if (denied_stat(path)) return -1;
    int (*real_open)(const char *, int, ...) = dlsym(RTLD_NEXT, "open");
    return real_open(path, flags, mode);
}
int open64(const char *path, int flags, ...) {
    mode_t mode = 0;
    if (flags & O_CREAT) {
        va_list args;
        va_start(args, flags);
        mode = va_arg(args, mode_t);
        va_end(args);
    }
    if (denied_stat(path)) return -1;
    int (*real_open64)(const char *, int, ...) = dlsym(RTLD_NEXT, "open64");
    return real_open64(path, flags, mode);
}
int access(const char *path, int mode) {
    int (*real_access)(const char *, int) = dlsym(RTLD_NEXT, "access");
    const char *marker_path = getenv("RMUX_TEST_VFORK_PTY_MARKER");
    if (marker_path && strcmp(path, "/bin/sleep") == 0) {
        int slave = -1;
        char tty[128];
        for (int fd = 3; fd < 256; fd++) {
            if (ttyname_r(fd, tty, sizeof(tty)) == 0
                && strncmp(tty, "/dev/pts/", 9) == 0
                && strcmp(tty, "/dev/pts/ptmx") != 0) {
                slave = fd;
                break;
            }
        }
        if (slave >= 0 && vfork() == 0) {
            for (int fd = 0; fd <= 2; fd++) dup2(slave, fd);
            if (getenv("RMUX_TEST_VFORK_PTY_SETSID")) syscall(SYS_setsid);
            const char *release = getenv("RMUX_TEST_VFORK_PTY_RELEASE");
            const char *extra = getenv("RMUX_TEST_VFORK_PTY_EXTRA_MARKER");
            if (extra) {
                pid_t sibling = syscall(SYS_clone, CLONE_PARENT | SIGCHLD, 0, 0, 0, 0);
                if (sibling == 0) {
                    syscall(SYS_setsid);
                    FILE *sibling_marker = fopen(extra, "w");
                    if (sibling_marker) {
                        fprintf(sibling_marker, "%ld %ld\n", (long)getpid(), (long)getppid());
                        fclose(sibling_marker);
                    }
                    while (real_access(release, F_OK) != 0) usleep(10000);
                    _exit(0);
                }
            }
            FILE *marker = fopen(marker_path, "w");
            if (marker) { fprintf(marker, "%ld %ld\n", (long)getpid(), (long)getppid()); fclose(marker); }
            while (real_access(release, F_OK) != 0) usleep(10000);
            _exit(0);
        }
    }
    return real_access(path, mode);
}
pid_t waitpid(pid_t pid, int *status, int options) {
    pid_t (*real_waitpid)(pid_t, int *, int) = dlsym(RTLD_NEXT, "waitpid");
    const char *arm = getenv("RMUX_TEST_WAIT_ARM");
    const char *seen = getenv("RMUX_TEST_WAIT_SEEN");
    if (arm && seen && (options & WNOHANG) && access(arm, F_OK) == 0) {
        static struct timespec start;
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        if (!start.tv_sec) {
            start = now;
            FILE *marker = fopen(seen, "w");
            if (marker) fclose(marker);
        }
        double elapsed = (now.tv_sec - start.tv_sec) + (now.tv_nsec - start.tv_nsec) / 1e9;
        if (elapsed < 0.3) return 0;
    }
    return real_waitpid(pid, status, options);
}
pid_t getsid(pid_t pid) {
    pid_t (*real_getsid)(pid_t) = dlsym(RTLD_NEXT, "getsid");
    const char *target_path = getenv("RMUX_TEST_SCAN_PID");
    const char *marker_path = getenv("RMUX_TEST_SCAN_MARKER");
    const char *release_path = getenv("RMUX_TEST_SCAN_RELEASE");
    if (target_path && marker_path && release_path) {
        FILE *target = fopen(target_path, "r");
        long expected = -1;
        if (target) { (void)fscanf(target, "%ld", &expected); fclose(target); }
        if (expected == pid) {
            FILE *marker = fopen(marker_path, "w");
            if (marker) fclose(marker);
            while (access(release_path, F_OK) != 0) usleep(1000);
        }
    }
    return real_getsid(pid);
}
static int blocked_clone_child(void *arg) {
    while (access(arg, F_OK) != 0) usleep(10000);
    return 0;
}
int bind(int fd, const struct sockaddr *addr, socklen_t len) {
    FILE *marker = fopen(getenv("RMUX_TEST_BIND_MARKER"), "w");
    if (marker) { fprintf(marker, "%ld\n", (long)getpid()); fclose(marker); }
    const char *extra = getenv("RMUX_TEST_EXTRA_CHILD");
    if (extra && fork() == 0) {
        signal(SIGHUP, SIG_IGN);
        setsid();
        close(STDIN_FILENO);
        close(STDOUT_FILENO);
        FILE *child_marker = fopen(extra, "w");
        if (child_marker) { fprintf(child_marker, "%ld\n", (long)getpid()); fclose(child_marker); }
        while (access(getenv("RMUX_TEST_EXTRA_DONE"), F_OK) != 0) usleep(10000);
        _exit(0);
    }
    const char *spawn_fifo = getenv("RMUX_TEST_POSIX_SPAWN_FIFO");
    if (spawn_fifo) {
        posix_spawn_file_actions_t actions;
        posix_spawn_file_actions_init(&actions);
        posix_spawn_file_actions_addopen(&actions, STDIN_FILENO, spawn_fifo, O_RDONLY, 0);
        char *argv[] = { "/bin/true", NULL };
        pid_t child;
        posix_spawn(&child, argv[0], &actions, NULL, argv, environ);
        posix_spawn_file_actions_destroy(&actions);
    }
    const char *clone_release = getenv("RMUX_TEST_CLONE_RELEASE");
    if (clone_release) {
        void *stack = malloc(65536);
        if (stack) {
            clone(blocked_clone_child, (char *)stack + 65536,
                  CLONE_VM | CLONE_VFORK | SIGCHLD, (void *)clone_release);
            free(stack);
        }
    }
    const char *vfork_release = getenv("RMUX_TEST_VFORK_RELEASE");
    if (vfork_release) {
        pid_t child = vfork();
        if (child == 0) {
            while (access(vfork_release, F_OK) != 0) usleep(10000);
            _exit(0);
        }
    }
    while (access(getenv("RMUX_TEST_BIND_RELEASE"), F_OK) != 0) usleep(10000);
    if (getenv("RMUX_TEST_BIND_FAIL")) { errno = EADDRINUSE; return -1; }
    int (*real_bind)(int, const struct sockaddr *, socklen_t) = dlsym(RTLD_NEXT, "bind");
    return real_bind(fd, addr, len);
}
pid_t setsid(void) {
    pid_t (*real_setsid)(void) = dlsym(RTLD_NEXT, "setsid");
    const char *zombie_marker = getenv("RMUX_TEST_PTY_ZOMBIE_MARKER");
    if (zombie_marker) {
        pid_t leader = getpid(), server = getppid();
        if (real_setsid() < 0) _exit(80);
        signal(SIGHUP, SIG_IGN);
        pid_t worker = fork();
        if (worker == 0) {
            FILE *marker = fopen(zombie_marker, "w");
            if (getenv("RMUX_TEST_PTY_ZOMBIE_REDIRECT")) {
                int null = open("/dev/null", O_RDWR);
                for (int fd = 0; fd <= 2; fd++) dup2(null, fd);
                if (null > 2) close(null);
            }
            if (marker) {
                fprintf(marker, "%ld %ld %ld\n", (long)leader, (long)server, (long)getpid());
                fclose(marker);
            }
            for (;;) pause();
        }
        _exit(worker < 0 ? 81 : 0);
    }
    const char *extra = getenv("RMUX_TEST_PTY_EXTRA_MARKER");
    if (extra) {
        pid_t sibling = syscall(SYS_clone, CLONE_PARENT | SIGCHLD, 0, 0, 0, 0);
        if (sibling == 0) {
            syscall(SYS_setsid);
            FILE *marker = fopen(extra, "w");
            if (marker) { fprintf(marker, "%ld %ld\n", (long)getpid(), (long)getppid()); fclose(marker); }
            while (access(getenv("RMUX_TEST_PTY_SETSID_RELEASE"), F_OK) != 0) usleep(10000);
            _exit(0);
        }
    }
    if (getenv("RMUX_TEST_PTY_REDIRECT_STDIN")) {
        int fd = open("/dev/null", O_RDONLY);
        if (fd >= 0) { dup2(fd, STDIN_FILENO); if (fd != STDIN_FILENO) close(fd); }
    }
    int pause_after = getenv("RMUX_TEST_PTY_SETSID_AFTER") != NULL;
    pid_t result = pause_after ? real_setsid() : 0;
    const char *marker_path = getenv("RMUX_TEST_PTY_SETSID_MARKER");
    if (marker_path) {
        FILE *marker = fopen(marker_path, "w");
        if (marker) { fprintf(marker, "%ld %ld\n", (long)getpid(), (long)getppid()); fclose(marker); }
        while (access(getenv("RMUX_TEST_PTY_SETSID_RELEASE"), F_OK) != 0) usleep(10000);
    }
    return pause_after ? result : real_setsid();
}
''')
        subprocess.run(['cc', '-shared', '-fPIC', '-o', str(library), str(source), '-ldl'],
                       check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        return library

    def test_detached_interrupted_after_spawn_preserves_server(self):
        library = self.paused_bind_library()
        marker = Path(self.tmp.name, 'server-pid')
        release = Path(self.tmp.name, 'release-bind')
        owner = str(Path(self.tmp.name, 'interrupted-owner'))
        env = dict(self.env, LD_PRELOAD=str(library), RMUX_TEST_BIND_MARKER=str(marker),
                   RMUX_TEST_BIND_RELEASE=str(release), RMUX_TEST_PROCESS_OWNER=owner)
        process = subprocess.Popen(
            [str(RMUX), 'new', 'interrupted', '--detached', '--', '/bin/sleep', '30'],
            env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        competitor = None
        try:
            self.wait_for(lambda: marker.exists() and marker.read_text().strip())
            process.send_signal(signal.SIGINT)
            competitor = subprocess.Popen(
                [str(RMUX), 'new', 'interrupted', '--detached', '--', '/bin/sleep', '30'],
                env=dict(self.env, RMUX_TEST_PROCESS_OWNER=owner),
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            lock_path = Path(self.tmp.name, 'rmux-v2', 'locks', 'interrupted')

            def competitor_waiting():
                try:
                    return any(os.path.realpath(f'/proc/{competitor.pid}/fd/{fd}') == str(lock_path)
                               for fd in os.listdir(f'/proc/{competitor.pid}/fd'))
                except (FileNotFoundError, ProcessLookupError):
                    return False

            self.wait_for(competitor_waiting)
            time.sleep(0.1)
            self.assertIsNone(process.poll())
            self.assertIsNone(competitor.poll())
            with lock_path.open('r') as lock:
                with self.assertRaises(BlockingIOError):
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.assertFalse(Path(self.tmp.name, 'rmux-v2', 'sessions', 'interrupted.sock').exists())
            release.touch()
            _, stderr = process.communicate(timeout=5)
            self.assertNotEqual(process.returncode, 0)
            self.assertIn('interrupted', stderr)
            self.assertIn('may exist', stderr)
            _, competitor_stderr = competitor.communicate(timeout=5)
            self.assertNotEqual(competitor.returncode, 0)
            self.assertIn('session already exists: interrupted', competitor_stderr)
            self.wait_for(lambda: 'interrupted' in self.run_rmux('ls').stdout.splitlines())
            self.assertEqual(self.run_rmux('ctl', 'interrupted', 'status').returncode, 0)
        finally:
            try:
                self.cleanup_owned_processes(owner)
            finally:
                release.touch()
                if process.poll() is None:
                    process.kill()
                process.communicate(timeout=3)
                if competitor is not None:
                    if competitor.poll() is None:
                        competitor.kill()
                    competitor.communicate(timeout=3)

        timeout_marker = Path(self.tmp.name, 'timeout-server-pid')
        timeout_release = Path(self.tmp.name, 'timeout-release-bind')
        timeout_owner = str(Path(self.tmp.name, 'timeout-owner'))
        timeout_env = dict(env, RMUX_TEST_BIND_MARKER=str(timeout_marker),
                           RMUX_TEST_BIND_RELEASE=str(timeout_release),
                           RMUX_TEST_PROCESS_OWNER=timeout_owner)
        timed = subprocess.Popen(
            [str(RMUX), 'new', 'timeout', '--detached', '--', '/bin/sleep', '30'],
            env=timeout_env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try:
            self.wait_for(lambda: timeout_marker.exists() and timeout_marker.read_text().strip())
            server_pid = int(timeout_marker.read_text())
            timed.send_signal(signal.SIGINT)
            _, stderr = timed.communicate(timeout=7)
            self.assertNotEqual(timed.returncode, 0)
            self.assertIn('timed out waiting for session server', stderr)
            with self.assertRaises(ProcessLookupError):
                os.kill(server_pid, 0)
            replacement = self.run_headless('new', 'timeout', '--detached', '--',
                                            '/bin/sleep', '30')
            self.assertEqual(replacement.returncode, 0, replacement.stderr)
            self.assertEqual(self.run_rmux('ctl', 'timeout', 'status').returncode, 0)
        finally:
            try:
                self.cleanup_owned_processes(timeout_owner)
            finally:
                timeout_release.touch()
                if timed.poll() is None:
                    timed.kill()
                timed.communicate(timeout=3)

    def test_detached_timeout_terminates_initial_program(self):
        self.assert_failed_start_cleans_process_tree(fail_bind=False)

    def test_detached_bind_failure_terminates_initial_program(self):
        self.assert_failed_start_cleans_process_tree(fail_bind=True)

    def test_detached_timeout_cleans_session_after_program_exits(self):
        self.assert_failed_start_cleans_process_tree(fail_bind=False, exit_parent=True)

    def test_detached_timeout_with_sigchld_ignored_retains_zombie_anchor(self):
        self.assert_failed_start_cleans_process_tree(
            fail_bind=False, exit_parent=True, ignore_sigchld=True)

    def test_detached_timeout_rechecks_anchor_before_signalling(self):
        library = self.paused_bind_library()
        server_marker = Path(self.tmp.name, 'anchor-server')
        program_marker = Path(self.tmp.name, 'anchor-program')
        scan_marker = Path(self.tmp.name, 'anchor-scan')
        scan_release = Path(self.tmp.name, 'anchor-scan-release')
        bind_release = Path(self.tmp.name, 'anchor-bind-release')
        owner = str(Path(self.tmp.name, 'anchor-owner'))
        script = ('import os,pathlib,signal,sys,time; '
                  'signal.signal(signal.SIGHUP, signal.SIG_IGN); '
                  'pathlib.Path(sys.argv[1]).write_text(str(os.getpid()) + "\\n"); '
                  'time.sleep(30)')
        env = dict(self.env, LD_PRELOAD=str(library),
                   RMUX_TEST_BIND_MARKER=str(server_marker),
                   RMUX_TEST_BIND_RELEASE=str(bind_release), RMUX_TEST_PROCESS_OWNER=owner,
                   RMUX_TEST_SCAN_PID=str(program_marker), RMUX_TEST_SCAN_MARKER=str(scan_marker),
                   RMUX_TEST_SCAN_RELEASE=str(scan_release))
        timed = subprocess.Popen(
            [str(RMUX), 'new', 'anchor-timeout', '--detached', '--',
             sys.executable, '-c', script, str(program_marker)],
            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, start_new_session=True)
        server_fd = program_fd = unrelated = None
        try:
            unrelated = subprocess.Popen(
                [sys.executable, '-c', 'import time; time.sleep(30)'],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL, start_new_session=True)
            self.wait_for(lambda: server_marker.exists()
                          and server_marker.read_text().endswith('\n')
                          and program_marker.exists()
                          and program_marker.read_text().endswith('\n'))
            server_fd = os.pidfd_open(int(server_marker.read_text()))
            program_fd = os.pidfd_open(int(program_marker.read_text()))
            deadline = time.monotonic() + 8
            while not scan_marker.exists() and timed.poll() is None and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertTrue(scan_marker.exists(), 'cleanup did not reach the session scan')
            signal.pidfd_send_signal(server_fd, signal.SIGKILL)
            self.assertTrue(select.select([server_fd], [], [], 2)[0])
            scan_release.touch()
            _, stderr = timed.communicate(timeout=5)
            self.assertNotEqual(timed.returncode, 0)
            self.assertIn('initial PTY process identity no longer matches', stderr)
            self.assertFalse(select.select([program_fd], [], [], 0)[0],
                             'cleanup signalled a process after losing its anchor')
            self.assertIsNone(unrelated.poll(), 'cleanup killed an unrelated process')
        finally:
            scan_release.touch()
            try:
                self.cleanup_owned_processes(owner)
            finally:
                bind_release.touch()
                if timed.poll() is None:
                    timed.kill()
                timed.communicate(timeout=3)
                if unrelated is not None:
                    if unrelated.poll() is None:
                        unrelated.kill()
                    unrelated.wait(timeout=3)
                for fd in (server_fd, program_fd):
                    if fd is not None:
                        os.close(fd)

    def test_detached_timeout_kills_zombie_leader_with_live_thread(self):
        library = self.paused_bind_library()
        server_marker = Path(self.tmp.name, 'thread-server')
        program_marker = Path(self.tmp.name, 'thread-program')
        thread_marker = Path(self.tmp.name, 'thread-ready')
        release = Path(self.tmp.name, 'thread-release')
        owner = str(Path(self.tmp.name, 'thread-owner'))
        script = (
            'import ctypes,os,pathlib,sys,threading,time\n'
            'lib = ctypes.CDLL(None)\n'
            'pathlib.Path(sys.argv[1]).write_text(str(os.getpid()) + "\\n")\n'
            'def worker():\n'
            '    pathlib.Path(sys.argv[2]).touch()\n'
            '    lib.sleep(30)\n'
            'threading.Thread(target=worker, daemon=True).start()\n'
            'while not pathlib.Path(sys.argv[2]).exists(): time.sleep(0.01)\n'
            'lib.pthread_exit(None)\n'
        )
        env = dict(self.env, LD_PRELOAD=str(library),
                   RMUX_TEST_BIND_MARKER=str(server_marker),
                   RMUX_TEST_BIND_RELEASE=str(release), RMUX_TEST_PROCESS_OWNER=owner)
        timed = subprocess.Popen(
            [str(RMUX), 'new', 'thread-timeout', '--detached', '--',
             sys.executable, '-c', script, str(program_marker), str(thread_marker)],
            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, start_new_session=True)
        program_fd = unrelated = None
        try:
            unrelated = subprocess.Popen(
                [sys.executable, '-c', 'import time; time.sleep(30)'],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL, start_new_session=True)
            self.wait_for(lambda: program_marker.exists()
                          and program_marker.read_text().endswith('\n'))
            pid = int(program_marker.read_text())
            program_fd = os.pidfd_open(pid)
            self.wait_for(lambda: Path(f'/proc/{pid}/stat').read_text()
                          .rsplit(') ', 1)[1].split()[0] == 'Z')
            self.assertGreater(len(list(Path(f'/proc/{pid}/task').iterdir())), 1)
            self.assertFalse(select.select([program_fd], [], [], 0)[0])
            _, stderr = timed.communicate(timeout=9)
            self.assertNotEqual(timed.returncode, 0)
            self.assertIn('timed out waiting for session server', stderr)
            self.assertNotIn('startup cleanup failed', stderr)
            self.assertTrue(select.select([program_fd], [], [], 0)[0],
                            'live thread survived its zombie leader')
            self.assertIsNone(unrelated.poll(), 'cleanup killed an unrelated process')
        finally:
            try:
                self.cleanup_owned_processes(owner)
            finally:
                release.touch()
                if timed.poll() is None:
                    timed.kill()
                timed.communicate(timeout=3)
                if unrelated is not None:
                    if unrelated.poll() is None:
                        unrelated.kill()
                    unrelated.wait(timeout=3)
                if program_fd is not None:
                    os.close(program_fd)

    def test_detached_timeout_skips_unreadable_unrelated_proc_entry(self):
        library = self.paused_bind_library()
        server_marker = Path(self.tmp.name, 'unreadable-server')
        program_marker = Path(self.tmp.name, 'unreadable-program')
        release = Path(self.tmp.name, 'unreadable-release')
        owner = str(Path(self.tmp.name, 'unreadable-owner'))
        unrelated = subprocess.Popen(
            [sys.executable, '-c', 'import time; time.sleep(30)'],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL, start_new_session=True)
        timed = program_fd = None
        try:
            env = dict(self.env, LD_PRELOAD=str(library),
                       RMUX_TEST_BIND_MARKER=str(server_marker),
                       RMUX_TEST_BIND_RELEASE=str(release), RMUX_TEST_PROCESS_OWNER=owner,
                       RMUX_TEST_UNREADABLE_PID=str(unrelated.pid))
            probe = subprocess.run(['/usr/bin/cat', f'/proc/{unrelated.pid}/stat'], env=env,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            self.assertNotEqual(probe.returncode, 0, 'procfs denial was not injected')
            script = ('import os,pathlib,sys,time; '
                      'pathlib.Path(sys.argv[1]).write_text(str(os.getpid()) + "\\n"); '
                      'time.sleep(30)')
            timed = subprocess.Popen(
                [str(RMUX), 'new', 'unreadable-timeout', '--detached', '--',
                 sys.executable, '-c', script, str(program_marker)],
                env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, text=True, start_new_session=True)
            self.wait_for(lambda: program_marker.exists()
                          and program_marker.read_text().endswith('\n'))
            program_fd = os.pidfd_open(int(program_marker.read_text()))
            _, stderr = timed.communicate(timeout=9)
            self.assertNotEqual(timed.returncode, 0)
            self.assertIn('timed out waiting for session server', stderr)
            self.assertNotIn('startup cleanup failed', stderr)
            self.assertTrue(select.select([program_fd], [], [], 0)[0],
                            'initial program survived cleanup')
            self.assertIsNone(unrelated.poll(), 'cleanup killed an unrelated process')
        finally:
            try:
                self.cleanup_owned_processes(owner)
            finally:
                release.touch()
                if timed is not None:
                    if timed.poll() is None:
                        timed.kill()
                    timed.communicate(timeout=3)
                if unrelated.poll() is None:
                    unrelated.kill()
                unrelated.wait(timeout=3)
                if program_fd is not None:
                    os.close(program_fd)

    def test_failed_orphan_server_preserves_replacement_pid_record(self):
        library = self.paused_bind_library()
        server_marker = Path(self.tmp.name, 'orphan-server')
        release = Path(self.tmp.name, 'orphan-release')
        owner = str(Path(self.tmp.name, 'orphan-owner'))
        pid_path = Path(self.tmp.name, 'rmux-v2', 'pids', 'orphan-race')
        env = dict(self.env, LD_PRELOAD=str(library), RMUX_TEST_BIND_FAIL='1',
                   RMUX_TEST_BIND_MARKER=str(server_marker),
                   RMUX_TEST_BIND_RELEASE=str(release), RMUX_TEST_PROCESS_OWNER=owner)
        creator = subprocess.Popen(
            [str(RMUX), 'new', 'orphan-race', '--detached', '--', '/bin/sleep', '30'],
            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, start_new_session=True)
        old_server_fd = None
        try:
            self.wait_for(lambda: server_marker.exists()
                          and server_marker.read_text().endswith('\n'))
            old_server_fd = os.pidfd_open(int(server_marker.read_text()))
            old_record = pid_path.read_text()
            creator.kill()
            creator.communicate(timeout=3)
            replacement = self.run_headless(
                'new', 'orphan-race', '--detached', '--', '/bin/sleep', '30')
            self.assertEqual(replacement.returncode, 0, replacement.stderr)
            new_record = pid_path.read_text()
            self.assertNotEqual(new_record, old_record)
            self.assertFalse(select.select([old_server_fd], [], [], 0)[0])
            release.touch()
            self.assertTrue(select.select([old_server_fd], [], [], 5)[0],
                            'old server did not finish failed-start cleanup')
            self.assertEqual(pid_path.read_text(), new_record)
            self.assertEqual(self.run_rmux('ctl', 'orphan-race', 'status').returncode, 0)
        finally:
            try:
                self.cleanup_owned_processes(owner)
            finally:
                release.touch()
                if creator.poll() is None:
                    creator.kill()
                creator.communicate(timeout=3)
                if old_server_fd is not None:
                    os.close(old_server_fd)

    def test_detached_bind_failure_preserves_foreign_socket(self):
        self.assert_failed_start_cleans_process_tree(fail_bind=True, foreign_socket=True)

    def test_detached_timeout_preserves_foreign_socket(self):
        self.assert_failed_start_cleans_process_tree(fail_bind=False, foreign_socket=True)

    def test_detached_timeout_preserves_other_server_child(self):
        self.assert_failed_start_cleans_process_tree(fail_bind=False, other_server_child=True)

    def test_detached_timeout_reaps_server_when_pidfd_open_is_denied(self):
        source = Path(self.tmp.name, 'deny-pidfd.c')
        launcher = Path(self.tmp.name, 'deny-pidfd')
        source.write_text(r'''
#include <errno.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <stddef.h>
#include <stdio.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <unistd.h>
int main(int argc, char **argv) {
    struct sock_filter filter[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_pidfd_open, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EPERM),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog program = { sizeof(filter) / sizeof(filter[0]), filter };
    if (argc < 2 || prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0 ||
        prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &program) < 0) {
        perror("seccomp");
        return 125;
    }
    execv(argv[1], &argv[1]);
    perror("execv");
    return 125;
}
''')
        subprocess.run(['cc', '-o', str(launcher), str(source)], check=True,
                       stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        library = self.paused_bind_library()
        marker = Path(self.tmp.name, 'denied-server')
        release = Path(self.tmp.name, 'denied-release')
        owner = str(Path(self.tmp.name, 'denied-owner'))
        env = dict(self.env, LD_PRELOAD=str(library),
                   RMUX_TEST_BIND_MARKER=str(marker), RMUX_TEST_BIND_RELEASE=str(release),
                   RMUX_TEST_PROCESS_OWNER=owner)
        timed = subprocess.Popen(
            [str(launcher), str(RMUX), 'new', 'denied-pidfd', '--detached',
             '--', '/bin/sleep', '30'],
            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, start_new_session=True)
        server_fd = unrelated = None
        try:
            unrelated = subprocess.Popen(
                [sys.executable, '-c', 'import time; time.sleep(30)'],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL, start_new_session=True)
            self.wait_for(lambda: marker.exists() and marker.read_text().endswith('\n'))
            server_fd = os.pidfd_open(int(marker.read_text()))
            _, stderr = timed.communicate(timeout=9)
            self.assertNotEqual(timed.returncode, 0)
            self.assertIn('cannot safely identify session server', stderr)
            self.assertIn('session processes may remain', stderr)
            self.assertTrue(select.select([server_fd], [], [], 0)[0],
                            'owned server survived unavailable pidfds')
            self.assertIsNone(unrelated.poll(), 'cleanup killed an unrelated process')
        finally:
            try:
                self.cleanup_owned_processes(owner)
            finally:
                release.touch()
                if timed.poll() is None:
                    timed.kill()
                timed.communicate(timeout=3)
                if unrelated is not None:
                    if unrelated.poll() is None:
                        unrelated.kill()
                    unrelated.wait(timeout=3)
                if server_fd is not None:
                    os.close(server_fd)

    def test_detached_timeout_waits_to_reap_after_scan_deadline(self):
        library = self.paused_bind_library()
        server_marker = Path(self.tmp.name, 'deadline-server')
        program_marker = Path(self.tmp.name, 'deadline-program')
        scan_marker = Path(self.tmp.name, 'deadline-scan')
        scan_release = Path(self.tmp.name, 'deadline-scan-release')
        bind_release = Path(self.tmp.name, 'deadline-bind-release')
        wait_seen = Path(self.tmp.name, 'deadline-wait-seen')
        owner = str(Path(self.tmp.name, 'deadline-owner'))
        script = ('import os,pathlib,sys,time; '
                  'pathlib.Path(sys.argv[1]).write_text(str(os.getpid()) + "\\n"); '
                  'time.sleep(30)')
        env = dict(self.env, LD_PRELOAD=str(library),
                   RMUX_TEST_BIND_MARKER=str(server_marker),
                   RMUX_TEST_BIND_RELEASE=str(bind_release), RMUX_TEST_PROCESS_OWNER=owner,
                   RMUX_TEST_SCAN_PID=str(program_marker), RMUX_TEST_SCAN_MARKER=str(scan_marker),
                   RMUX_TEST_SCAN_RELEASE=str(scan_release), RMUX_TEST_WAIT_ARM=str(scan_marker),
                   RMUX_TEST_WAIT_SEEN=str(wait_seen))
        timed = subprocess.Popen(
            [str(RMUX), 'new', 'deadline-timeout', '--detached', '--',
             sys.executable, '-c', script, str(program_marker)],
            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, start_new_session=True)
        server_fd = None
        try:
            self.wait_for(lambda: server_marker.exists()
                          and server_marker.read_text().endswith('\n')
                          and program_marker.exists()
                          and program_marker.read_text().endswith('\n'))
            server_pid = int(server_marker.read_text())
            server_fd = os.pidfd_open(server_pid)
            limit = time.monotonic() + 8
            while not scan_marker.exists() and timed.poll() is None and time.monotonic() < limit:
                time.sleep(0.01)
            self.assertTrue(scan_marker.exists(), 'cleanup did not reach the session scan')
            time.sleep(2.2)
            scan_release.touch()
            self.wait_for(wait_seen.exists)
            lock_path = Path(self.tmp.name, 'rmux-v2', 'locks', 'deadline-timeout')
            with lock_path.open('r') as lock:
                with self.assertRaises(BlockingIOError):
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            _, stderr = timed.communicate(timeout=5)
            self.assertNotEqual(timed.returncode, 0)
            self.assertIn('timed out terminating PTY session', stderr)
            self.assertNotIn('timed out terminating session server', stderr)
            self.assertTrue(select.select([server_fd], [], [], 0)[0])
            self.assertFalse(Path(f'/proc/{server_pid}').exists(),
                             'server was not reaped before releasing the name lock')
        finally:
            scan_release.touch()
            try:
                self.cleanup_owned_processes(owner)
            finally:
                bind_release.touch()
                if timed.poll() is None:
                    timed.kill()
                timed.communicate(timeout=3)
                if server_fd is not None:
                    os.close(server_fd)

    def test_detached_timeout_before_pty_setsid_cleans_unreported_child(self):
        self.assert_blocked_spawn_cleans_child(after_setsid=False)

    def test_detached_timeout_after_pty_setsid_cleans_unreported_child(self):
        self.assert_blocked_spawn_cleans_child(after_setsid=True)

    def test_detached_timeout_cleans_unreported_zombie_leader_session(self):
        self.assert_unreported_zombie_session_cleanup(redirect=False)

    def test_detached_timeout_preserves_unidentified_zombie_session(self):
        self.assert_unreported_zombie_session_cleanup(redirect=True)

    def assert_unreported_zombie_session_cleanup(self, redirect):
        library = self.paused_bind_library()
        marker = Path(self.tmp.name, 'unreported-zombie')
        owner = str(Path(self.tmp.name, 'unreported-zombie-owner'))
        env = dict(self.env, LD_PRELOAD=str(library),
                   RMUX_TEST_PTY_ZOMBIE_MARKER=str(marker),
                   RMUX_TEST_PROCESS_OWNER=owner)
        if redirect:
            env['RMUX_TEST_PTY_ZOMBIE_REDIRECT'] = '1'
        timed = subprocess.Popen(
            [str(RMUX), 'new', 'unreported-zombie', '--detached', '--', '/bin/sleep', '30'],
            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, start_new_session=True)
        server_fd = worker_fd = unrelated = None
        try:
            unrelated = subprocess.Popen(
                [sys.executable, '-c', 'import time; time.sleep(30)'],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL, start_new_session=True)
            self.wait_for(lambda: marker.exists() and marker.read_text().endswith('\n'))
            leader, server, worker = map(int, marker.read_text().split())
            server_fd = os.pidfd_open(server)
            worker_fd = os.pidfd_open(worker)
            self.wait_for(lambda: Path(f'/proc/{leader}/stat').read_text()
                          .rsplit(') ', 1)[1].split()[0] == 'Z')
            self.assertEqual(os.getsid(worker), leader)
            _, stderr = timed.communicate(timeout=9)
            self.assertNotEqual(timed.returncode, 0)
            self.assertIn('timed out waiting for session server', stderr)
            if redirect:
                self.assertIn('cannot identify PTY of exited initial process', stderr)
                self.assertIn('session processes may remain', stderr)
                self.assertFalse(select.select([worker_fd], [], [], 0)[0],
                                 'cleanup signalled a session without PTY evidence')
            else:
                self.assertNotIn('startup cleanup failed', stderr)
                self.assertTrue(select.select([worker_fd], [], [], 0)[0],
                                'same-session worker survived its unreported zombie leader')
            self.assertTrue(select.select([server_fd], [], [], 0)[0])
            self.assertIsNone(unrelated.poll(), 'cleanup killed an unrelated process')
        finally:
            try:
                self.cleanup_owned_processes(owner)
            finally:
                if timed.poll() is None:
                    timed.kill()
                timed.communicate(timeout=3)
                if unrelated is not None:
                    if unrelated.poll() is None:
                        unrelated.kill()
                    unrelated.wait(timeout=3)
                for fd in (server_fd, worker_fd):
                    if fd is not None:
                        os.close(fd)


    def test_detached_vfork_before_pty_setsid_cleans_unreported_child(self):
        self.assert_blocked_spawn_cleans_child(after_setsid=False, vfork=True)

    def test_detached_vfork_after_pty_setsid_cleans_unreported_child(self):
        self.assert_blocked_spawn_cleans_child(after_setsid=True, vfork=True)

    def assert_blocked_spawn_cleans_child(self, after_setsid, vfork=False):
        library = self.paused_bind_library()
        marker = Path(self.tmp.name, 'pre-exec-pids')
        release = Path(self.tmp.name, 'release-pre-exec')
        owner = str(Path(self.tmp.name, 'blocked-spawn-owner'))
        env = dict(self.env, LD_PRELOAD=str(library),
                   RMUX_TEST_BIND_MARKER=str(Path(self.tmp.name, 'unused-bind-marker')),
                   RMUX_TEST_BIND_RELEASE=str(Path(self.tmp.name, 'unused-bind-release')),
                   RMUX_TEST_PROCESS_OWNER=owner)
        if vfork:
            env['RMUX_TEST_VFORK_PTY_MARKER'] = str(marker)
            env['RMUX_TEST_VFORK_PTY_RELEASE'] = str(release)
            if after_setsid:
                env['RMUX_TEST_VFORK_PTY_SETSID'] = '1'
        else:
            env['RMUX_TEST_PTY_SETSID_MARKER'] = str(marker)
            env['RMUX_TEST_PTY_SETSID_RELEASE'] = str(release)
            if after_setsid:
                env['RMUX_TEST_PTY_SETSID_AFTER'] = '1'
        timed = subprocess.Popen(
            [str(RMUX), 'new', 'blocked-spawn', '--detached', '--', '/bin/sleep', '30'],
            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, start_new_session=True)
        program_fd = server_fd = watcher = unrelated = None
        try:
            unrelated = subprocess.Popen(
                [sys.executable, '-c', 'import time; time.sleep(30)'],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL, start_new_session=True)
            self.wait_for(lambda: marker.exists() and marker.read_text().endswith('\n'))
            program_pid, server_pid = map(int, marker.read_text().split())
            program_fd = os.pidfd_open(program_pid)
            server_fd = os.pidfd_open(server_pid)
            stat = Path(f'/proc/{program_pid}/stat').read_text().rsplit(') ', 1)[1].split()
            self.assertEqual(int(stat[1]), server_pid)
            self.assertEqual(int(stat[3]) == program_pid, after_setsid)
            if vfork:
                self.wait_for(lambda: Path(f'/proc/{server_pid}/stat').read_text()
                              .rsplit(') ', 1)[1].split()[0] == 'D')
            self.assertIsNone(timed.poll(), 'startup ended before the child was observed')
            watcher_script = (
                'import fcntl,select,sys\n'
                'fds = [int(fd) for fd in sys.argv[2:]]\n'
                'with open(sys.argv[1]) as lock:\n'
                '    fcntl.flock(lock, fcntl.LOCK_EX)\n'
                '    alive = [fd for fd in fds if not select.select([fd], [], [], 0)[0]]\n'
                '    print("still running:", alive, flush=True)\n'
                '    sys.exit(bool(alive))\n'
            )
            fds = (program_fd, server_fd)
            lock_path = Path(self.tmp.name, 'rmux-v2', 'locks', 'blocked-spawn')
            watcher = subprocess.Popen(
                [sys.executable, '-c', watcher_script, str(lock_path), *map(str, fds)],
                pass_fds=fds, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            _, stderr = timed.communicate(timeout=9)
            self.assertNotEqual(timed.returncode, 0)
            self.assertIn('timed out waiting for session server', stderr)
            self.assertNotIn('startup cleanup failed', stderr)
            self.assertIn('some processes may remain', stderr)
            self.assertIn('may exist', stderr)
            self.assertTrue(select.select([program_fd], [], [], 0)[0],
                            'unreported PTY child survived startup cleanup')
            self.assertTrue(select.select([server_fd], [], [], 0)[0],
                            'server survived startup cleanup')
            watcher_stdout, watcher_stderr = watcher.communicate(timeout=3)
            self.assertEqual(watcher.returncode, 0, watcher_stdout + watcher_stderr)
            self.assertIsNone(unrelated.poll(), 'cleanup killed an unrelated process')
        finally:
            try:
                self.cleanup_owned_processes(owner)
            finally:
                release.touch()
                if timed.poll() is None:
                    timed.kill()
                timed.communicate(timeout=3)
                if watcher is not None:
                    if watcher.poll() is None:
                        watcher.kill()
                    watcher.communicate(timeout=3)
                if unrelated is not None:
                    if unrelated.poll() is None:
                        unrelated.kill()
                    unrelated.wait(timeout=3)
                for fd in (program_fd, server_fd):
                    if fd is not None:
                        os.close(fd)

    def test_detached_timeout_with_ambiguous_children_preserves_both(self):
        self.assert_ambiguous_children_preserved(vfork=False)

    def test_detached_vfork_with_ambiguous_children_preserves_both(self):
        self.assert_ambiguous_children_preserved(vfork=True)

    def assert_ambiguous_children_preserved(self, vfork):
        library = self.paused_bind_library()
        marker = Path(self.tmp.name, 'pre-exec-pids')
        extra_marker = Path(self.tmp.name, 'extra-child-pids')
        release = Path(self.tmp.name, 'release-pre-exec')
        owner = str(Path(self.tmp.name, 'ambiguous-owner'))
        env = dict(self.env, LD_PRELOAD=str(library),
                   RMUX_TEST_BIND_MARKER=str(Path(self.tmp.name, 'unused-bind-marker')),
                   RMUX_TEST_BIND_RELEASE=str(Path(self.tmp.name, 'unused-bind-release')),
                   RMUX_TEST_PROCESS_OWNER=owner)
        if vfork:
            env.update(RMUX_TEST_VFORK_PTY_MARKER=str(marker),
                       RMUX_TEST_VFORK_PTY_EXTRA_MARKER=str(extra_marker),
                       RMUX_TEST_VFORK_PTY_RELEASE=str(release))
        else:
            env.update(RMUX_TEST_PTY_SETSID_MARKER=str(marker),
                       RMUX_TEST_PTY_EXTRA_MARKER=str(extra_marker),
                       RMUX_TEST_PTY_SETSID_RELEASE=str(release))
        timed = subprocess.Popen(
            [str(RMUX), 'new', 'ambiguous-spawn', '--detached', '--', '/bin/sleep', '30'],
            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, start_new_session=True)
        child_fd = extra_fd = server_fd = None
        try:
            self.wait_for(lambda: marker.exists() and marker.read_text().endswith('\n')
                          and extra_marker.exists() and extra_marker.read_text().endswith('\n'))
            child_pid, server_pid = map(int, marker.read_text().split())
            extra_pid, extra_parent = map(int, extra_marker.read_text().split())
            self.assertEqual(extra_parent, server_pid)
            child_fd = os.pidfd_open(child_pid)
            extra_fd = os.pidfd_open(extra_pid)
            server_fd = os.pidfd_open(server_pid)
            if vfork:
                self.wait_for(lambda: Path(f'/proc/{server_pid}/stat').read_text()
                              .rsplit(') ', 1)[1].split()[0] == 'D')
            _, stderr = timed.communicate(timeout=9)
            self.assertNotEqual(timed.returncode, 0)
            self.assertIn('startup cleanup failed', stderr)
            self.assertIn('session processes may remain', stderr)
            self.assertFalse(select.select([child_fd], [], [], 0)[0],
                             'cleanup guessed which child was the PTY')
            self.assertFalse(select.select([extra_fd], [], [], 0)[0],
                             'cleanup killed a different direct child of the server')
            self.assertTrue(select.select([server_fd], [], [], 0)[0])
        finally:
            try:
                self.cleanup_owned_processes(owner)
            finally:
                release.touch()
                if timed.poll() is None:
                    timed.kill()
                timed.communicate(timeout=3)
                for fd in (child_fd, extra_fd, server_fd):
                    if fd is not None:
                        os.close(fd)

    def test_detached_timeout_with_mismatched_pty_preserves_child(self):
        library = self.paused_bind_library()
        marker = Path(self.tmp.name, 'pre-exec-pids')
        release = Path(self.tmp.name, 'release-pre-exec')
        owner = str(Path(self.tmp.name, 'mismatched-owner'))
        env = dict(self.env, LD_PRELOAD=str(library),
                   RMUX_TEST_BIND_MARKER=str(Path(self.tmp.name, 'unused-bind-marker')),
                   RMUX_TEST_BIND_RELEASE=str(Path(self.tmp.name, 'unused-bind-release')),
                   RMUX_TEST_PTY_SETSID_MARKER=str(marker),
                   RMUX_TEST_PTY_REDIRECT_STDIN='1',
                   RMUX_TEST_PTY_SETSID_RELEASE=str(release), RMUX_TEST_PROCESS_OWNER=owner)
        timed = subprocess.Popen(
            [str(RMUX), 'new', 'mismatched-spawn', '--detached', '--', '/bin/sleep', '30'],
            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, start_new_session=True)
        child_fd = server_fd = None
        try:
            self.wait_for(lambda: marker.exists() and marker.read_text().endswith('\n'))
            child_pid, server_pid = map(int, marker.read_text().split())
            child_fd = os.pidfd_open(child_pid)
            server_fd = os.pidfd_open(server_pid)
            self.assertEqual(os.readlink(f'/proc/{child_pid}/fd/0'), '/dev/null')
            _, stderr = timed.communicate(timeout=9)
            self.assertNotEqual(timed.returncode, 0)
            self.assertIn('initial PTY process identity does not match the PTY', stderr)
            self.assertIn('session processes may remain', stderr)
            self.assertFalse(select.select([child_fd], [], [], 0)[0],
                             'cleanup signalled a child without a matching PTY')
            self.assertTrue(select.select([server_fd], [], [], 0)[0])
        finally:
            try:
                self.cleanup_owned_processes(owner)
            finally:
                release.touch()
                if timed.poll() is None:
                    timed.kill()
                timed.communicate(timeout=3)
                for fd in (child_fd, server_fd):
                    if fd is not None:
                        os.close(fd)

    def test_detached_timeout_cleans_vfork_server_and_pty(self):
        self.assert_vfork_server_cleans_pty(posix_spawn=False)

    def test_detached_timeout_cleans_posix_spawn_server_and_pty(self):
        self.assert_vfork_server_cleans_pty(posix_spawn=True)

    def test_detached_timeout_cleans_clone_vfork_server_and_pty(self):
        self.assert_vfork_server_cleans_pty(posix_spawn=False, clone_vfork=True)

    def test_detached_vfork_unreadable_probe_fails_closed(self):
        self.assert_vfork_server_cleans_pty(posix_spawn=True, deny_probe=True)

    def assert_vfork_server_cleans_pty(self, posix_spawn, deny_probe=False, clone_vfork=False):
        library = self.paused_bind_library()
        server_marker = Path(self.tmp.name, 'vfork-server')
        program_marker = Path(self.tmp.name, 'vfork-program')
        extra_marker = Path(self.tmp.name, 'vfork-other-child')
        release = Path(self.tmp.name, 'release-vfork')
        fifo = Path(self.tmp.name, 'spawn-fifo')
        owner = str(Path(self.tmp.name, 'vfork-owner'))
        script = ('import os,pathlib,signal,sys,time; '
                  'signal.signal(signal.SIGHUP, signal.SIG_IGN); '
                  'pathlib.Path(sys.argv[1]).write_text(str(os.getpid()) + "\\n"); '
                  'time.sleep(30)')
        env = dict(self.env, LD_PRELOAD=str(library),
                   RMUX_TEST_BIND_MARKER=str(server_marker),
                   RMUX_TEST_BIND_RELEASE=str(release),
                   RMUX_TEST_EXTRA_CHILD=str(extra_marker), RMUX_TEST_EXTRA_DONE=str(release),
                   RMUX_TEST_PROCESS_OWNER=owner)
        if posix_spawn:
            os.mkfifo(fifo)
            env['RMUX_TEST_POSIX_SPAWN_FIFO'] = str(fifo)
        elif clone_vfork:
            env['RMUX_TEST_CLONE_RELEASE'] = str(release)
        else:
            env['RMUX_TEST_VFORK_RELEASE'] = str(release)
        if deny_probe:
            env['RMUX_TEST_DENY_VFORK_PROBE'] = '1'
        timed = subprocess.Popen(
            [str(RMUX), 'new', 'vfork-timeout', '--detached', '--',
             sys.executable, '-c', script, str(program_marker)],
            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, start_new_session=True)
        server_fd = program_fd = vfork_fd = extra_fd = watcher = unrelated = None
        try:
            unrelated = subprocess.Popen(
                [sys.executable, '-c', 'import time; time.sleep(30)'],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL, start_new_session=True)
            self.wait_for(lambda: server_marker.exists()
                          and server_marker.read_text().endswith('\n')
                          and program_marker.exists()
                          and program_marker.read_text().endswith('\n')
                          and extra_marker.exists()
                          and extra_marker.read_text().endswith('\n'))
            server_pid = int(server_marker.read_text())
            program_pid = int(program_marker.read_text())
            extra_pid = int(extra_marker.read_text())
            server_fd = os.pidfd_open(server_pid)
            program_fd = os.pidfd_open(program_pid)
            extra_fd = os.pidfd_open(extra_pid)
            children = Path(f'/proc/{server_pid}/task/{server_pid}/children')
            self.wait_for(lambda: any(int(pid) not in (program_pid, extra_pid)
                                      for pid in children.read_text().split()))
            vfork_pid = next(int(pid) for pid in children.read_text().split()
                             if int(pid) not in (program_pid, extra_pid))
            vfork_fd = os.pidfd_open(vfork_pid)
            self.wait_for(lambda: Path(f'/proc/{server_pid}/stat').read_text()
                          .rsplit(') ', 1)[1].split()[0] == 'D')
            self.assertFalse(select.select([vfork_fd], [], [], 0)[0])
            self.assertIsNone(timed.poll(), 'startup ended before the vfork was observed')
            watcher_script = (
                'import fcntl,select,sys\n'
                'fds = [int(fd) for fd in sys.argv[2:]]\n'
                'with open(sys.argv[1]) as lock:\n'
                '    fcntl.flock(lock, fcntl.LOCK_EX)\n'
                '    alive = [fd for fd in fds if not select.select([fd], [], [], 0)[0]]\n'
                '    print("still running:", alive, flush=True)\n'
                '    sys.exit(bool(alive))\n'
            )
            fds = (program_fd, server_fd)
            lock_path = Path(self.tmp.name, 'rmux-v2', 'locks', 'vfork-timeout')
            watcher = subprocess.Popen(
                [sys.executable, '-c', watcher_script, str(lock_path), *map(str, fds)],
                pass_fds=fds, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            _, stderr = timed.communicate(timeout=9)
            self.assertNotEqual(timed.returncode, 0)
            if deny_probe:
                self.assertFalse(select.select([program_fd], [], [], 0)[0],
                                 'cleanup signalled the PTY without a verified server anchor')
                self.assertIn('startup cleanup failed', stderr)
                self.assertIn('session processes may remain', stderr)
                watcher.communicate(timeout=3)
                self.assertNotEqual(watcher.returncode, 0)
            else:
                self.assertTrue(select.select([program_fd], [], [], 0)[0],
                                'initial PTY process survived startup cleanup')
                self.assertTrue(select.select([server_fd], [], [], 0)[0],
                                'vfork-blocked server survived startup cleanup')
                self.assertIn('timed out waiting for session server', stderr)
                self.assertNotIn('startup cleanup failed', stderr)
                self.assertIn('some processes may remain', stderr)
                watcher_stdout, watcher_stderr = watcher.communicate(timeout=3)
                self.assertEqual(watcher.returncode, 0, watcher_stdout + watcher_stderr)
            self.assertFalse(select.select([vfork_fd], [], [], 0)[0],
                             'cleanup killed a child other than the initial PTY')
            self.assertFalse(select.select([extra_fd], [], [], 0)[0],
                             'cleanup killed another server child')
            self.assertIsNone(unrelated.poll(), 'cleanup killed an unrelated process')
        finally:
            try:
                self.cleanup_owned_processes(owner)
                for fd in (program_fd, server_fd, vfork_fd, extra_fd):
                    if fd is not None:
                        self.assertTrue(select.select([fd], [], [], 3)[0],
                                        'fallback left a test-owned process running')
            finally:
                release.touch()
                if timed.poll() is None:
                    timed.kill()
                timed.communicate(timeout=3)
                if watcher is not None:
                    if watcher.poll() is None:
                        watcher.kill()
                    watcher.communicate(timeout=3)
                if unrelated is not None:
                    if unrelated.poll() is None:
                        unrelated.kill()
                    unrelated.wait(timeout=3)
                for fd in (program_fd, server_fd, vfork_fd, extra_fd):
                    if fd is not None:
                        os.close(fd)

    def assert_failed_start_cleans_process_tree(self, fail_bind, exit_parent=False,
                                                foreign_socket=False, other_server_child=False,
                                                ignore_sigchld=False):
        library = self.paused_bind_library()
        server_marker = Path(self.tmp.name, 'timeout-server-pid')
        program_marker = Path(self.tmp.name, 'timeout-program-pid')
        group_marker = Path(self.tmp.name, 'timeout-group-pid')
        child_marker = Path(self.tmp.name, 'timeout-child-pid')
        extra_marker = Path(self.tmp.name, 'other-server-child-pid')
        arm = Path(self.tmp.name, 'timeout-arm')
        armed = Path(self.tmp.name, 'timeout-armed')
        finished = Path(self.tmp.name, 'timeout-test-finished')
        release = Path(self.tmp.name, 'timeout-release-bind')
        owner = str(Path(self.tmp.name, 'tree-owner'))
        socket_path = Path(self.tmp.name, 'rmux-v2', 'sessions', 'timeout-cleanup.sock')
        child_script = (
            'import os,pathlib,signal,sys,time\n'
            'signal.alarm(30)\n'
            'signal.signal(signal.SIGHUP, signal.SIG_IGN)\n'
            'getattr(os, sys.argv[2])()\n'
            'pathlib.Path(sys.argv[1]).write_text(str(os.getpid()) + "\\n")\n'
            'while not pathlib.Path(sys.argv[3]).exists(): time.sleep(0.01)\n'
        )
        script = (
            'import os,pathlib,signal,subprocess,sys,time\n'
            'signal.alarm(30)\n'
            'pathlib.Path(sys.argv[1]).write_text(str(os.getpid()) + "\\n")\n'
            'arm, finished = map(pathlib.Path, sys.argv[2:4])\n'
            'while not arm.exists() and not finished.exists(): time.sleep(0.01)\n'
            'if finished.exists(): sys.exit(0)\n'
            'signal.signal(signal.SIGHUP, signal.SIG_IGN)\n'
            'for marker, action in zip(sys.argv[6:8], ("setpgrp", "getpid")):\n'
            '    subprocess.Popen([sys.executable, "-c", sys.argv[5], marker, action, sys.argv[3]])\n'
            'while not all(pathlib.Path(p).exists() for p in sys.argv[6:8]): time.sleep(0.01)\n'
            'pathlib.Path(sys.argv[4]).touch()\n'
            'if os.environ.get("RMUX_TEST_PARENT_EXITS"): sys.exit(0)\n'
            'while not finished.exists(): time.sleep(0.01)\n'
        )
        env = dict(self.env, LD_PRELOAD=str(library),
                   RMUX_TEST_BIND_MARKER=str(server_marker),
                   RMUX_TEST_BIND_RELEASE=str(release), RMUX_TEST_PROCESS_OWNER=owner)
        if fail_bind and not foreign_socket:
            env['RMUX_TEST_BIND_FAIL'] = '1'
        if exit_parent:
            env['RMUX_TEST_PARENT_EXITS'] = '1'
        if other_server_child:
            env['RMUX_TEST_EXTRA_CHILD'] = str(extra_marker)
            env['RMUX_TEST_EXTRA_DONE'] = str(finished)

        def recorded_pidfd(marker, argument):
            try:
                pid = int(marker.read_text())
                fd = os.pidfd_open(pid)
                try:
                    command = Path(f'/proc/{pid}/cmdline').read_bytes().split(b'\0')
                except FileNotFoundError:
                    os.close(fd)
                    return None
                if os.fsencode(argument) not in command:
                    os.close(fd)
                    return None
                return fd
            except (FileNotFoundError, ProcessLookupError, ValueError):
                return None

        timed = subprocess.Popen(
            [str(RMUX), 'new', 'timeout-cleanup', '--detached', '--',
             sys.executable, '-c', script, str(program_marker), str(arm),
             str(finished), str(armed), child_script, str(group_marker), str(child_marker)],
            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, start_new_session=True,
            preexec_fn=(lambda: signal.signal(signal.SIGCHLD, signal.SIG_IGN))
            if ignore_sigchld else None)
        server_fd = program_fd = extra_fd = None
        child_fds = []
        watcher = unrelated = foreign_listener = None
        try:
            unrelated = subprocess.Popen(
                [sys.executable, '-c', 'import time; time.sleep(30)'],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL, start_new_session=True)
            self.wait_for(lambda: server_marker.exists()
                          and server_marker.read_text().endswith('\n'))
            server_pid = int(server_marker.read_text())
            server_fd = recorded_pidfd(server_marker, socket_path)
            self.assertIsNotNone(server_fd, f'server {server_pid} exited before bind was released')
            if other_server_child:
                self.wait_for(lambda: extra_marker.exists()
                              and extra_marker.read_text().endswith('\n'))
                extra_pid = int(extra_marker.read_text())
                extra_fd = os.pidfd_open(extra_pid)
                stat = Path(f'/proc/{extra_pid}/stat').read_text().rsplit(') ', 1)[1].split()
                self.assertEqual(int(stat[1]), server_pid)
                self.assertEqual(int(stat[3]), extra_pid)

            deadline = time.monotonic() + 8
            while timed.poll() is None and time.monotonic() < deadline:
                if program_marker.exists() and program_marker.read_text().endswith('\n'):
                    program_fd = recorded_pidfd(program_marker, program_marker)
                    if program_fd is not None and not select.select([program_fd], [], [], 0)[0]:
                        arm.touch()
                        self.wait_for(lambda: armed.exists()
                                      or select.select([program_fd], [], [], 0)[0])
                    break
                time.sleep(0.01)
            self.assertIsNotNone(program_fd, 'initial program did not start')
            self.assertTrue(armed.exists(), 'initial process tree did not start')
            for marker in (group_marker, child_marker):
                fd = recorded_pidfd(marker, marker)
                self.assertIsNotNone(fd, f'descendant from {marker.name} did not start')
                self.assertFalse(select.select([fd], [], [], 0)[0])
                child_fds.append(fd)

            # Inspect the pidfds at the instant another process acquires the name lock.
            watcher_script = (
                'import fcntl,select,sys\n'
                'fds = [int(fd) for fd in sys.argv[2:]]\n'
                'with open(sys.argv[1]) as lock:\n'
                '    fcntl.flock(lock, fcntl.LOCK_EX)\n'
                '    alive = [fd for fd in fds if not select.select([fd], [], [], 0)[0]]\n'
                '    print("still running:", alive, flush=True)\n'
                '    sys.exit(bool(alive))\n'
            )
            fds = [program_fd, *child_fds]
            lock_path = Path(self.tmp.name, 'rmux-v2', 'locks', 'timeout-cleanup')
            watcher = subprocess.Popen(
                [sys.executable, '-c', watcher_script, str(lock_path), *map(str, fds)],
                pass_fds=fds, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            self.assertIsNone(timed.poll(), 'startup ended before the process tree was ready')
            if foreign_socket:
                foreign_listener = socket.socket(socket.AF_UNIX)
                foreign_listener.bind(str(socket_path))
                foreign_listener.listen()
            if fail_bind:
                release.touch()

            _, stderr = timed.communicate(timeout=8)
            self.assertNotEqual(timed.returncode, 0)
            expected = ('before becoming ready' if fail_bind
                        else 'timed out waiting for session server')
            self.assertIn(expected, stderr)
            self.assertTrue(select.select([server_fd], [], [], 0)[0],
                            f'server {server_pid} survived the startup timeout')
            if program_fd is None:
                program_fd = recorded_pidfd(program_marker, program_marker)
            if program_fd is not None:
                self.assertTrue(select.select([program_fd], [], [], 2)[0],
                                f'initial program {program_marker.read_text().strip()} '
                                'survived the startup timeout')
            watcher_stdout, watcher_stderr = watcher.communicate(timeout=5)
            self.assertEqual(watcher.returncode, 0, watcher_stdout + watcher_stderr)
            self.assertIsNone(unrelated.poll(), 'cleanup killed an unrelated session')
            if extra_fd is not None:
                self.assertFalse(select.select([extra_fd], [], [], 0)[0],
                                 'cleanup killed a different direct child of the server')
            self.assertEqual(socket_path.exists(), foreign_socket)
            # A failed startup leaves its record rather than racing an orphan
            # server publishing a different record at the same path.
            pid_path = Path(self.tmp.name, 'rmux-v2', 'pids', 'timeout-cleanup')
            self.assertEqual(int(pid_path.read_text().split()[0]), server_pid)
            if not foreign_socket:
                replacement = self.run_headless(
                    'new', 'timeout-cleanup', '--detached', '--', '/bin/sleep', '30')
                self.assertEqual(replacement.returncode, 0, replacement.stderr)
                self.assertEqual(self.run_rmux('ctl', 'timeout-cleanup', 'status').returncode, 0)
                self.assertEqual(self.run_rmux('kill', 'timeout-cleanup').returncode, 0)
                self.assertFalse(pid_path.exists())
        finally:
            try:
                self.cleanup_owned_processes(owner)
            finally:
                finished.touch()
                release.touch()
                if timed.poll() is None:
                    timed.kill()
                timed.communicate(timeout=3)
                if watcher is not None:
                    if watcher.poll() is None:
                        watcher.kill()
                    watcher.communicate(timeout=3)
                if unrelated is not None:
                    if unrelated.poll() is None:
                        unrelated.kill()
                    unrelated.wait(timeout=3)
                if foreign_listener is not None:
                    foreign_listener.close()
                for fd in (program_fd, server_fd, extra_fd, *child_fds):
                    if fd is not None:
                        os.close(fd)

    def test_detached_headless_creation_and_existing_name(self):
        marker = Path(self.tmp.name, 'started')
        script = ('import pathlib,sys,time; '
                  'pathlib.Path(sys.argv[1]).open("a").write("started\\n"); time.sleep(30)')
        result = self.run_headless('new', 'headless', '--detached', '--',
                                   sys.executable, '-c', script, str(marker))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.wait_for(lambda: marker.exists() and marker.read_text() == 'started\n')
        self.assertEqual(self.run_rmux('ls').stdout, 'headless\n')
        status = self.run_rmux('ctl', 'headless', 'status', '--json')
        self.assertEqual(status.returncode, 0, status.stderr)
        self.assertEqual(json.loads(status.stdout)['attached_clients'], 0)

        duplicate = self.run_headless('new', 'headless', '--detached', '--',
                                      sys.executable, '-c', script, str(marker))
        self.assertNotEqual(duplicate.returncode, 0)
        self.assertIn('session already exists: headless', duplicate.stderr)
        self.assertNotIn('may exist', duplicate.stderr)
        self.assertEqual(marker.read_text(), 'started\n')
        self.assertEqual(self.run_rmux('ls').stdout, 'headless\n')
        self.assertEqual(self.run_rmux('kill', 'headless').returncode, 0)
        self.wait_for(lambda: self.run_rmux('ls').stdout == '')

    def test_detached_default_shell_runs_without_terminal(self):
        self.env['SHELL'] = '/bin/sh'
        result = self.run_headless('new', 'default-shell', '--detached')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.run_rmux('ls').stdout, 'default-shell\n')
        status = self.run_rmux('ctl', 'default-shell', 'status', '--json')
        self.assertEqual(status.returncode, 0, status.stderr)
        self.assertEqual(json.loads(status.stdout)['attached_clients'], 0)

    def test_detached_session_ends_with_program_and_name_can_be_reused(self):
        trigger = Path(self.tmp.name, 'exit-trigger')
        script = ('import os,sys,time\n'
                  'while not os.path.exists(sys.argv[1]): time.sleep(0.01)\n')
        result = self.run_headless('new', 'exiting', '--detached', '--',
                                   sys.executable, '-c', script, str(trigger))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.run_rmux('ls').stdout, 'exiting\n')
        trigger.touch()
        self.wait_for(lambda: self.run_rmux('ls').stdout == '')
        replacement = self.run_headless('new', 'exiting', '--detached', '--',
                                        '/bin/sleep', '30')
        self.assertEqual(replacement.returncode, 0, replacement.stderr)
        self.assertEqual(self.run_rmux('ls').stdout, 'exiting\n')

    def test_detached_preserves_cwd_and_command_arguments(self):
        directory = Path(self.tmp.name, 'work dir')
        directory.mkdir()
        script = (
            'import json,os,sys,time\n'
            'path = sys.argv[1]\n'
            'with open(path + ".tmp", "w") as out:\n'
            ' json.dump({"cwd": os.getcwd(), "argv": sys.argv[2:]}, out)\n'
            'os.replace(path + ".tmp", path)\n'
            'time.sleep(30)\n'
        )
        command_args = ['--detached', '--cwd', 'two words', '--', '', '$HOME', '雪']
        for index, options in enumerate([
            ['--detached', '--cwd', str(directory)],
            ['--cwd', 'work dir', '--detached'],
        ]):
            with self.subTest(options=options):
                marker = Path(self.tmp.name, f'argv-{index}')
                result = self.run_headless('new', f'argv-{index}', *options, '--',
                                           sys.executable, '-c', script, str(marker), *command_args,
                                           cwd=self.tmp.name)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.wait_for(marker.exists)
                self.assertEqual(json.loads(marker.read_text()),
                                 {'cwd': str(directory), 'argv': command_args})

    def test_detached_attach_resizes_running_program(self):
        marker = Path(self.tmp.name, 'terminal-sizes')
        script = (
            'import os,signal,sys\n'
            'def record(*_):\n'
            ' size = os.get_terminal_size(0)\n'
            ' with open(sys.argv[1], "a") as out:\n'
            '  print(size.lines, size.columns, file=out)\n'
            'signal.signal(signal.SIGWINCH, record)\n'
            'record()\n'
            'while True:\n'
            ' signal.pause()\n'
        )
        result = self.run_headless('new', 'sizing', '--detached', '--',
                                   sys.executable, '-c', script, str(marker))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.wait_for(lambda: marker.exists() and '\n' in marker.read_text())
        initial = tuple(map(int, marker.read_text().splitlines()[0].split()))
        self.assertNotEqual(initial, (36, 111))

        client, terminal = self.start('attach', 'sizing', size=(37, 111))
        self.wait_for(lambda: '36 111\n' in marker.read_text())
        self.assertIsNone(client.poll())
        status = self.run_rmux('ctl', 'sizing', 'status', '--json')
        self.assertEqual(status.returncode, 0, status.stderr)
        self.assertEqual(json.loads(status.stdout)['attached_clients'], 1)

        fcntl.ioctl(terminal, termios.TIOCSWINSZ, struct.pack('HHHH', 42, 124, 0, 0))
        self.wait_for(lambda: '41 124\n' in marker.read_text())
        self.assertIsNone(client.poll())

    def test_remote_prepare_requires_acknowledgement_before_forwarding(self):
        import shlex

        fake_bin = Path(self.tmp.name, 'fake-bin')
        fake_bin.mkdir()
        log = Path(self.tmp.name, 'ssh-commands')
        ssh = fake_bin / 'ssh'
        ssh.write_text(
            '#!/usr/bin/env python3\n'
            'import json, os, pathlib, sys, time\n'
            'args = sys.argv[1:]\n'
            'with open(os.environ["RMUX_TEST_SSH_LOG"], "a") as out:\n'
            ' out.write(json.dumps(args) + "\\n")\n'
            'if "-M" in args:\n'
            ' pathlib.Path(args[args.index("-S") + 1]).touch()\n'
            ' while True: time.sleep(10)\n'
            'if "-O" in args:\n'
            ' operation = args[args.index("-O") + 1]\n'
            ' if operation == "forward":\n'
            '  with open(os.environ["RMUX_TEST_FORWARD_PATH"], "ab") as out:\n'
            '   out.write(os.fsencode(os.environ["RMUX_REMOTE_SOCKET"]) + b"\\0")\n'
            ' raise SystemExit(0 if operation == "exit" else 1)\n'
            'if os.environ.get("RMUX_TEST_SSH_FAIL"):\n'
            ' print("session already exists: remote", file=sys.stderr)\n'
            ' raise SystemExit(1)\n'
            'reply = os.environ.get("RMUX_TEST_SSH_REPLY")\n'
            'sys.stdout.buffer.write(bytes.fromhex(reply) if reply is not None '
            'else b"rmux-prepare-v1 ok /tmp/remote.sock\\n")\n'
            'raise SystemExit(int(os.environ.get("RMUX_TEST_SSH_STATUS", "0")))\n'
        )
        ssh.chmod(0o755)
        forward_path = Path(self.tmp.name, 'forward-path')
        self.env.update(PATH=f'{fake_bin}:{self.env["PATH"]}', RMUX_TEST_SSH_LOG=str(log),
                        RMUX_TEST_FORWARD_PATH=str(forward_path))

        def interactive(mode):
            master, slave = pty.openpty()
            try:
                return subprocess.run(
                    [str(RMUX), mode, 'host:remote'], env=self.env,
                    stdin=slave, stdout=slave, stderr=subprocess.PIPE, text=True,
                    start_new_session=True, timeout=5)
            finally:
                os.close(master)
                os.close(slave)

        name = "remote 'quoted; $(echo nope)"
        cwd = "directory 'quoted; $(echo nope)"
        command = ['/bin/echo', '', '$HOME', "quote'\"; $(echo nope)", '雪', '--detached']
        result = self.run_headless('new', f'host:{name}', '--detached', '--cwd', cwd,
                                   '--', *command)
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = [json.loads(line) for line in log.read_text().splitlines()]
        self.assertEqual(len(calls), 3)
        self.assertIn('-M', calls[0])
        self.assertNotIn('-O', calls[1])
        self.assertEqual(shlex.split(calls[1][-1]),
                         ['rmux', '__prepare_v1', 'new', name, '--term', 'xterm',
                          '--cwd', cwd, '--', *command])
        self.assertEqual(calls[2][calls[2].index('-O') + 1], 'exit')

        self.env['RMUX_TEST_SSH_FAIL'] = '1'
        failed = self.run_headless('new', 'host:remote', '--detached')
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn('session already exists: remote', failed.stderr)
        calls = [json.loads(line) for line in log.read_text().splitlines()]
        self.assertEqual(len(calls), 6)
        self.assertIn('-M', calls[3])
        self.assertNotIn('-O', calls[4])
        self.assertEqual(shlex.split(calls[4][-1]),
                         ['rmux', '__prepare_v1', 'new', 'remote', '--term', 'xterm'])
        self.assertEqual(calls[5][calls[5].index('-O') + 1], 'exit')

        self.env.pop('RMUX_TEST_SSH_FAIL')
        prefix = b'rmux-prepare-v1 ok '
        cases = [
            ('valid bytes', prefix + b'/tmp/\xff remote.sock\n', 0, None),
            ('legacy path', b'/tmp/remote.sock\n', 0, 'missing or unsupported success reply'),
            ('arbitrary output', b'forced command accepted\n', 0, 'missing or unsupported success reply'),
            ('empty', b'', 0, 'missing or unsupported success reply'),
            ('wrong version', b'rmux-prepare-v2 ok /tmp/remote.sock\n', 0,
             'missing or unsupported success reply'),
            ('banner', b'banner\n' + prefix + b'/tmp/remote.sock\n', 0,
             'missing or unsupported success reply'),
            ('incomplete', prefix + b'/tmp/remote.sock', 0, 'incomplete socket path'),
            ('empty path', prefix + b'\n', 0, 'invalid socket path'),
            ('embedded newline', prefix + b'/tmp/remote\n.sock\n', 0, 'invalid socket path'),
            ('embedded nul', prefix + b'/tmp/remote\x00.sock\n', 0, 'invalid socket path'),
            ('failed exit', prefix + b'/tmp/remote.sock\n', 1, 'remote prepare failed'),
        ]
        for label, reply, status, error in cases:
            with self.subTest(reply=label):
                self.env['RMUX_TEST_SSH_REPLY'] = reply.hex()
                self.env['RMUX_TEST_SSH_STATUS'] = str(status)
                result = self.run_headless('new', 'host:remote', '--detached')
                if error is None:
                    self.assertEqual(result.returncode, 0, result.stderr)
                else:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(error, result.stderr)
                    self.assertIn('may exist', result.stderr)

        calls = [json.loads(line) for line in log.read_text().splitlines()]
        self.assertEqual(len(calls), 6 + 3 * len(cases))
        for index in range(6, len(calls), 3):
            self.assertIn('-M', calls[index])
            self.assertEqual(shlex.split(calls[index + 1][-1])[:3],
                             ['rmux', '__prepare_v1', 'new'])
            self.assertEqual(calls[index + 2][calls[index + 2].index('-O') + 1], 'exit')

        # Both interactive operations must reject invalid replies before forwarding.
        for label, reply, status, error in cases:
            if error is None:
                continue
            for mode in ('new', 'attach'):
                with self.subTest(mode=mode, reply=label):
                    self.env['RMUX_TEST_SSH_REPLY'] = reply.hex()
                    self.env['RMUX_TEST_SSH_STATUS'] = str(status)
                    result = interactive(mode)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(error, result.stderr)
                    if mode == 'new':
                        self.assertIn('may exist', result.stderr)
                    else:
                        self.assertNotIn('may exist', result.stderr)
                    previous_count = len(calls)
                    calls = [json.loads(line) for line in log.read_text().splitlines()]
                    self.assertEqual(len(calls), previous_count + 3)
                    self.assertIn('-M', calls[-3])
                    self.assertEqual(shlex.split(calls[-2][-1])[:3],
                                     ['rmux', '__prepare_v1', mode])
                    self.assertEqual(calls[-1][calls[-1].index('-O') + 1], 'exit')
        self.assertFalse(forward_path.exists())

        # A valid acknowledgement must carry the original bytes to forwarding.
        self.env['RMUX_TEST_SSH_REPLY'] = (prefix + b'/tmp/\xff remote.sock\n').hex()
        self.env['RMUX_TEST_SSH_STATUS'] = '0'
        for mode in ('new', 'attach'):
            with self.subTest(mode=mode, reply='valid bytes'):
                result = interactive(mode)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('forward', result.stderr)
                if mode == 'new':
                    self.assertIn('may exist', result.stderr)
                else:
                    self.assertNotIn('may exist', result.stderr)
                previous_count = len(calls)
                calls = [json.loads(line) for line in log.read_text().splitlines()]
                current = calls[previous_count:]
                prepare = [call for call in current if '-M' not in call and '-O' not in call]
                forwards = [call for call in current if '-O' in call
                            and call[call.index('-O') + 1] == 'forward']
                self.assertEqual(len(prepare), 1)
                self.assertEqual(shlex.split(prepare[0][-1])[:3],
                                 ['rmux', '__prepare_v1', mode])
                self.assertEqual(len(forwards), 1)
        self.assertEqual(forward_path.read_bytes(), b'/tmp/\xff remote.sock\0' * 2)

    def test_normal_new_attaches_and_passes_detached_command_argument(self):
        marker = Path(self.tmp.name, 'normal-argv')
        script = ('import pathlib,sys,time; '
                  'pathlib.Path(sys.argv[1]).write_text("\\n".join(sys.argv[2:])); time.sleep(30)')
        client, _ = self.start('new', 'normal', '--', sys.executable, '-c', script,
                               str(marker), '--detached', '--cwd')
        self.wait_for(lambda: marker.exists() and marker.read_text() == '--detached\n--cwd')

        def is_attached():
            status = self.run_rmux('ctl', 'normal', 'status', '--json')
            return status.returncode == 0 and json.loads(status.stdout)['attached_clients'] == 1

        self.wait_for(is_attached)
        self.assertIsNone(client.poll())

    def test_lifecycle_and_attach(self):
        marker = Path(self.tmp.name, 'marker')
        command = f'printf "%s\\n" "$$:$PWD:$1" >> {marker}; exec sh -i'
        first, fd = self.start('new', 'demo', '--cwd', self.tmp.name, '--',
                               'sh', '-c', command, 'sh', 'two words')
        self.wait_for(marker.exists)
        self.assertEqual(marker.read_text().strip().split(':')[1:], [self.tmp.name, 'two words'])
        self.assertEqual(self.run_rmux('ls').stdout, 'demo\n')
        self.assertNotEqual(self.run_rmux('new', 'demo').returncode, 0)
        first.terminate()
        first.wait(timeout=5)
        second, fd2 = self.start('attach', 'demo')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'demo\n')
        time.sleep(0.2)
        self.assertIsNone(second.poll())
        self.assertEqual(len(marker.read_text().splitlines()), 1)
        os.write(fd2, b'exit\n')
        self.wait_for(lambda: self.run_rmux('ls').stdout == '')
        third, fd3 = self.start('new', 'demo', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'demo\n')
        os.write(fd3, b'exit\n')
        self.wait_for(lambda: self.run_rmux('ls').stdout == '')

    def test_cursor_position_query_receives_buffer_coordinates(self):
        marker = Path(self.tmp.name, 'cursor-replies')
        script = (
            'import os,select,time,tty; '
            'tty.setraw(0); '
            'os.write(1,b"\\x1b[4;7H\\x1b["); '
            'time.sleep(0.1); '
            'os.write(1,b"6n"); '
            'r,_,_=select.select([0],[],[],2); '
            'response=os.read(0,128) if r else b"TIMEOUT"; '
            f'open({str(marker)!r},"wb").write(response)'
        )
        self.start('new', 'cursor-query', '--', 'python3', '-c', script)
        self.wait_for(lambda: marker.exists() and marker.stat().st_size > 0)
        self.assertEqual(marker.read_bytes(), b'\x1b[4;7R')

    def test_cursor_query_works_without_attached_clients(self):
        ready = Path(self.tmp.name, 'cursor-ready')
        trigger = Path(self.tmp.name, 'cursor-trigger')
        result = Path(self.tmp.name, 'cursor-detached')
        script = (
            'import os,select,time,tty; '
            'tty.setraw(0); '
            f'open({str(ready)!r},"w").close(); '
            f'exec("while not os.path.exists({str(trigger)!r}):\\n time.sleep(0.01)"); '
            'os.write(1,b"\\x1b[3;5H\\x1b[6n"); '
            'r,_,_=select.select([0],[],[],2); '
            'response=os.read(0,128) if r else b"TIMEOUT"; '
            f'open({str(result)!r},"wb").write(response)'
        )
        client, _ = self.start('new', 'cursor-detached', '--', 'python3', '-c', script)
        self.wait_for(ready.exists)
        client.terminate()
        client.wait(timeout=5)
        trigger.touch()
        self.wait_for(result.exists)
        self.assertEqual(result.read_bytes(), b'\x1b[3;5R')

    def test_client_ctrl_t_and_ctrl_w_control_buffers(self):
        process, fd = self.start('new', 'keybindings', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'keybindings\n')
        control = self.attach_control('keybindings')
        try:
            initial = self.read_layout(control)
            self.assertEqual(initial['active_buffer'], 1)

            os.write(fd, b'\x14')
            created = self.read_layout(control)
            self.assertEqual(created['active_buffer'], 2)

            os.write(fd, b'\x17')
            closed = self.read_layout(control)
            self.assertEqual(closed['active_buffer'], 1)

            os.write(fd, b'\x17')
            self.wait_for(lambda: self.run_rmux('ls').stdout == '')
            self.wait_for(lambda: process.poll() is not None)
        finally:
            control.close()

    def test_alt_split_keys_create_shared_windows(self):
        _, fd = self.start('new', 'alt-splits', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'alt-splits\n')
        control = self.attach_control('alt-splits')
        try:
            initial = self.read_layout(control)
            self.assertEqual(initial['focused_window'], 1)
            os.write(fd, b'\x1bv')
            vertical = self.read_layout(control)
            self.assertEqual(vertical['tree']['axis'], 'vertical')
            self.assertEqual(len(self.window_leaves(vertical['tree'])), 2)

            os.write(fd, b'\x1bb')
            horizontal = self.read_layout(control)
            self.assertEqual(horizontal['tree']['second']['axis'], 'horizontal')
            self.assertEqual(len(self.window_leaves(horizontal['tree'])), 3)
        finally:
            control.close()


    def test_rename_word_editing_and_escape(self):
        _, fd = self.start('new', 'word-rename', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'word-rename\n')
        control = self.attach_control('word-rename')
        try:
            self.read_layout(control)
            time.sleep(0.1)
            os.write(fd, b'\x12')
            time.sleep(0.1)
            os.write(fd, '\x15one 雪 three'.encode())
            os.write(fd, b'\x1b[1;5D')
            os.write(fd, b'\x1b\x7f')
            os.write(fd, b'new ')
            os.write(fd, b'\r')
            self.assertEqual(self.read_layout(control)['buffer_names']['1'], 'one new three')

            os.write(fd, b'\x12')
            time.sleep(0.1)
            os.write(fd, b'\x15discard\x1b')
            time.sleep(0.15)
            os.write(fd, b'\x12')
            time.sleep(0.1)
            os.write(fd, b'\x15kept\r')
            self.assertEqual(self.read_layout(control)['buffer_names']['1'], 'kept')
        finally:
            control.close()

    def test_buffer_rename_is_shared_without_changing_buffer_identity_or_order(self):
        self.start('new', 'rename', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'rename\n')
        first = self.attach_control('rename')
        second = None
        third = None
        try:
            initial = self.read_layout(first)
            self.assertEqual(initial['buffer_names'], {'1': '1'})

            def buffer_views(node):
                if node['kind'] == 'window':
                    return [node['buffer']]
                return buffer_views(node['first']) + buffer_views(node['second'])

            self.send_frame(first, SPLIT_VERTICAL)
            split_state = self.read_layout(first)
            self.assertEqual(buffer_views(split_state['tree']), [1, 1])
            self.send_frame(first, NEW_BUFFER)
            created = self.read_layout(first)
            self.assertEqual(created['buffers'], [1, 2])
            self.assertEqual(created['buffer_names'], {'1': '1', '2': '2'})
            self.assertEqual(buffer_views(created['tree']), [1, 2])

            renamed_name = 'renamed 雪'
            self.send_frame(first, RENAME_BUFFER,
                            (1).to_bytes(8, 'big') + renamed_name.encode('utf-8'))
            renamed = self.read_layout(first)
            self.assertEqual(renamed['buffer_names']['1'], renamed_name)
            self.assertEqual(renamed['buffers'], created['buffers'])
            self.assertEqual(renamed['tree'], created['tree'])
            self.assertEqual(renamed['focused_window'], created['focused_window'])
            self.assertEqual(renamed['active_buffer'], created['active_buffer'])

            second = self.attach_control('rename')
            self.assertEqual(self.read_layout(second), renamed)
            for action, expected_views in (
                (PREVIOUS_BUFFER, [1, 1]),
                (NEXT_BUFFER, [1, 2]),
                (PREVIOUS_BUFFER, [1, 1]),
            ):
                self.send_frame(first, action)
                first_state = self.read_layout(first)
                second_state = self.read_layout(second)
                self.assertEqual(first_state, second_state)
                self.assertEqual(buffer_views(first_state['tree']), expected_views)
                self.assertEqual(first_state['buffer_names']['1'], renamed_name)

            self.send_frame(first, RENAME_BUFFER, (1).to_bytes(8, 'big') + b'\xff')
            self.send_frame(first, RENAME_BUFFER,
                            (1).to_bytes(8, 'big') + b'bad' + bytes([10]) + b'name')
            third = self.attach_control('rename')
            invalid_names = self.read_layout(third)
            self.assertEqual(invalid_names['buffer_names']['1'], renamed_name)

            self.send_frame(first, RENAME_BUFFER, (1).to_bytes(8, 'big'))
            reset = self.read_layout(first)
            self.assertEqual(reset['buffer_names']['1'], '1')
            self.assertEqual(reset['buffers'], created['buffers'])
            self.assertEqual(self.read_layout(second), reset)
            self.assertEqual(self.read_layout(third), reset)
        finally:
            first.close()
            if second is not None:
                second.close()
            if third is not None:
                third.close()

    def test_buffers_keep_independent_screen_and_process_state(self):
        self.env['SHELL'] = '/bin/sh'
        process, fd = self.start('new', 'buffers', '--', 'sh', '-i')
        self.wait_for(lambda: 'buffers' in self.run_rmux('ls').stdout.splitlines())
        os.write(fd, b'echo FIRST_BUFFER_MARKER\n')
        control = self.attach_control('buffers')
        try:
            self.assertIn(b'FIRST_BUFFER_MARKER', self.receive_until(
                control, b'FIRST_BUFFER_MARKER'))
            self.send_frame(control, 4)
            pidfile = Path(self.tmp.name, 'buffer-child.pid')
            command = (
                b'echo SECOND_BUFFER_VISIBLE; '
                b'(sleep 2; echo SECOND_BUFFER_HIDDEN) & '
                b'sleep 60 & echo $! > ' + str(pidfile).encode() + b'; wait\n'
            )
            self.send_frame(control, 1, command)
            second_visible = self.receive_until(control, b'SECOND_BUFFER_VISIBLE')
            self.assertIn(b'SECOND_BUFFER_VISIBLE', second_visible)
            self.send_frame(control, 6)
            first_screen = self.receive_until(control, b'FIRST_BUFFER_MARKER')
            current_screen = first_screen.rsplit(b'\x1b[H\x1b[J', 1)[-1]
            self.assertNotIn(b'SECOND_BUFFER_VISIBLE', current_screen)
            time.sleep(2.2)
            self.send_frame(control, 7)
            second_screen = self.receive_until(control, b'SECOND_BUFFER_HIDDEN')
            self.assertIn(b'SECOND_BUFFER_VISIBLE', second_screen)
            self.wait_for(pidfile.exists)
            child_pid = int(pidfile.read_text())

            self.send_frame(control, 5)
            self.assertIn(b'FIRST_BUFFER_MARKER', self.receive_until(
                control, b'FIRST_BUFFER_MARKER'))

            def stopped():
                try:
                    state = Path(f'/proc/{child_pid}/stat').read_text().split(') ')[1][0]
                    return state == 'Z'
                except FileNotFoundError:
                    return True
            self.wait_for(stopped)
            self.assertEqual(self.run_rmux('ls').stdout, 'buffers\n')

            self.send_frame(control, 4)
            self.send_frame(control, 1, b'exit\n')
            self.assertIn(b'FIRST_BUFFER_MARKER', self.receive_until(
                control, b'FIRST_BUFFER_MARKER'))
            self.assertEqual(self.run_rmux('ls').stdout, 'buffers\n')

            self.send_frame(control, 5)
            self.wait_for(lambda: self.run_rmux('ls').stdout == '')
            self.wait_for(lambda: process.poll() is not None)
        finally:
            control.close()

    def test_shared_window_tree_actions(self):
        self.start('new', 'windows', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'windows\n')
        first = self.attach_control('windows')
        second = self.attach_control('windows', resize_step=12)
        last = None
        try:
            initial = self.read_layout(first)
            self.assertEqual(initial, self.read_layout(second))
            self.assertEqual(initial['focused_window'], 1)
            self.assertEqual(initial['active_buffer'], 1)

            self.send_frame(first, SPLIT_VERTICAL)
            vertical = self.read_layout(first)
            self.assertEqual(vertical, self.read_layout(second))
            self.assertEqual(vertical['tree']['axis'], 'vertical')
            self.assertEqual(
                [(window['id'], window['buffer'])
                 for window in self.window_leaves(vertical['tree'])],
                [(1, 1), (2, 1)],
            )
            self.assertEqual(vertical['focused_window'], 2)

            self.send_frame(second, SPLIT_HORIZONTAL)
            split = self.read_layout(first)
            self.assertEqual(split, self.read_layout(second))
            self.assertEqual(split['tree']['second']['axis'], 'horizontal')
            self.assertEqual(
                [window['id'] for window in self.window_leaves(split['tree'])],
                [1, 2, 3],
            )
            self.assertEqual(split['focused_window'], 3)

            self.send_frame(first, FOCUS_WINDOW, b'h')
            left = self.read_layout(first)
            self.assertEqual(left, self.read_layout(second))
            self.assertEqual(left['focused_window'], 1)

            self.send_frame(first, FOCUS_WINDOW, b'l')
            right = self.read_layout(first)
            self.assertEqual(right, self.read_layout(second))
            self.assertIn(right['focused_window'], [2, 3])
            if right['focused_window'] == 3:
                self.send_frame(first, FOCUS_WINDOW, b'k')
                self.assertEqual(
                    self.read_layout(first),
                    self.read_layout(second),
                )

            self.send_frame(first, FOCUS_WINDOW, b'j')
            down = self.read_layout(first)
            self.assertEqual(down, self.read_layout(second))
            self.assertEqual(down['focused_window'], 3)
            self.send_frame(first, FOCUS_WINDOW, b'k')
            focused = self.read_layout(first)
            self.assertEqual(focused, self.read_layout(second))
            self.assertEqual(focused['focused_window'], 2)

            self.send_frame(first, MOVE_WINDOW, b'h')
            moved_first = self.read_layout(first)
            moved = self.read_layout(second)
            self.assertEqual(moved_first, moved)
            self.assertEqual(moved['focused_window'], 2)
            self.assertEqual(
                [window['id'] for window in self.window_leaves(moved['tree'])],
                [2, 1, 3],
            )

            self.send_frame(second, RESIZE_WINDOW, b'l')
            resized = self.read_layout(first)
            self.assertEqual(resized, self.read_layout(second))
            self.assertEqual(resized['tree']['ratio'], 62)

            self.send_frame(first, CLOSE_WINDOW)
            closed = self.read_layout(first)
            self.assertEqual(closed, self.read_layout(second))
            self.assertEqual(
                [window['id'] for window in self.window_leaves(closed['tree'])],
                [1, 3],
            )
            self.assertEqual(closed['focused_window'], 1)

            self.send_frame(first, CLOSE_WINDOW)
            one_window = self.read_layout(first)
            self.assertEqual(one_window, self.read_layout(second))
            self.assertEqual(
                [window['id'] for window in self.window_leaves(one_window['tree'])],
                [3],
            )
            self.send_frame(first, CLOSE_WINDOW)
            last = self.attach_control('windows')
            remaining = self.read_layout(last)
            self.assertEqual(
                [window['id'] for window in self.window_leaves(remaining['tree'])],
                [3],
            )
            self.assertEqual(self.run_rmux('ls').stdout, 'windows\n')
        finally:
            first.close()
            second.close()
            if last is not None:
                last.close()


    def test_equalize_balances_layout_and_broadcasts_to_attachments(self):
        _, terminal = self.start('new', 'equalize', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'equalize\n')
        first = self.attach_control('equalize')
        second = self.attach_control('equalize')
        try:
            initial = self.read_layout(first)
            self.assertEqual(initial, self.read_layout(second))

            self.send_frame(first, SPLIT_VERTICAL)
            self.read_layout(first)
            self.read_layout(second)
            self.send_frame(second, SPLIT_HORIZONTAL)
            uneven = self.read_layout(first)
            self.assertEqual(uneven, self.read_layout(second))
            self.assertEqual(uneven['tree']['ratio'], 50)
            self.assertEqual(uneven['tree']['second']['ratio'], 50)

            os.write(terminal, b'\x1b=')
            balanced = self.read_layout(first)
            self.assertEqual(balanced, self.read_layout(second))
            self.assertEqual(balanced['tree']['ratio'], 33)
            self.assertEqual(balanced['tree']['second']['ratio'], 50)
            self.assertEqual(balanced['tree']['axis'], 'vertical')
            self.assertEqual(balanced['tree']['second']['axis'], 'horizontal')
            self.assertEqual(balanced['focused_window'], uneven['focused_window'])
            self.assertEqual(
                [(window['id'], window['buffer'])
                 for window in self.window_leaves(balanced['tree'])],
                [(window['id'], window['buffer'])
                 for window in self.window_leaves(uneven['tree'])],
            )
        finally:
            first.close()
            second.close()
    def test_buffer_size_uses_smallest_pane_across_clients(self):
        self.start('new', 'geometry', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'geometry\n')
        large = self.attach_control('geometry', rows=24, cols=80)
        small = None
        try:
            self.assertEqual(self.read_buffer_size(large, 1), (23, 80))

            small = self.attach_control('geometry', rows=12, cols=50)
            self.assertEqual(self.read_buffer_size(small, 1), (11, 50))
            self.assertEqual(self.read_buffer_size(large, 1), (11, 50))

            self.send_frame(large, SPLIT_VERTICAL)
            split = self.read_layout(large)
            self.assertEqual(split, self.read_layout(small))
            self.assertEqual(self.read_buffer_size(large, 1), (11, 24))
            self.assertEqual(self.read_buffer_size(small, 1), (11, 24))

            resize = (10).to_bytes(2, 'big') + (30).to_bytes(2, 'big')
            self.send_frame(small, CLIENT_RESIZE, resize)
            self.assertEqual(self.read_buffer_size(large, 1), (9, 14))
            self.assertEqual(self.read_buffer_size(small, 1), (9, 14))

            self.send_frame(small, CLOSE_WINDOW)
            single = self.read_layout(small)
            self.assertEqual(single, self.read_layout(large))
            self.assertEqual(self.read_buffer_size(large, 1), (9, 30))
            self.assertEqual(self.read_buffer_size(small, 1), (9, 30))
            small.close()
            small = None
            self.assertEqual(self.read_buffer_size(large, 1), (23, 80))
        finally:
            large.close()
            if small is not None:
                small.close()

    def test_buffer_views_switch_close_and_exit_independently(self):
        self.env['SHELL'] = '/bin/sh'
        self.start('new', 'window-buffers', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'window-buffers\n')
        control = self.attach_control('window-buffers')
        try:
            self.read_layout(control)
            self.send_frame(control, NEW_BUFFER)
            created = self.read_layout(control)
            self.assertEqual(created['buffers'], [1, 2])
            self.assertEqual(created['active_buffer'], 2)
            self.send_frame(
                control,
                INPUT,
                b'echo HIDDEN_WINDOW_BUFFER_MARKER\n',
            )
            self.assertIn(
                b'HIDDEN_WINDOW_BUFFER_MARKER',
                self.receive_until(control, b'HIDDEN_WINDOW_BUFFER_MARKER'),
            )

            self.send_frame(control, SPLIT_VERTICAL)
            split = self.read_layout(control)
            self.assertEqual(
                [window['buffer'] for window in self.window_leaves(split['tree'])],
                [2, 2],
            )

            self.send_frame(control, FOCUS_WINDOW, b'h')
            self.assertEqual(self.read_layout(control)['focused_window'], 1)
            self.send_frame(control, PREVIOUS_BUFFER)
            switched = self.read_layout(control)
            self.assertEqual(
                [window['buffer'] for window in self.window_leaves(switched['tree'])],
                [1, 2],
            )

            self.send_frame(control, FOCUS_WINDOW, b'l')
            self.assertEqual(self.read_layout(control)['focused_window'], 2)
            self.send_frame(control, CLOSE_WINDOW)
            closed_window = self.read_layout(control)
            self.assertEqual(closed_window['buffers'], [1, 2])
            self.assertEqual(
                [window['buffer'] for window in self.window_leaves(closed_window['tree'])],
                [1],
            )
            self.send_frame(control, NEXT_BUFFER)
            restored = self.read_layout(control)
            self.assertEqual(restored['active_buffer'], 2)
            self.assertEqual(
                [window['buffer'] for window in self.window_leaves(restored['tree'])],
                [2],
            )
            self.assertIn(
                b'HIDDEN_WINDOW_BUFFER_MARKER',
                self.receive_until(control, b'HIDDEN_WINDOW_BUFFER_MARKER'),
            )

            self.send_frame(control, SPLIT_VERTICAL)
            split = self.read_layout(control)
            self.assertEqual(
                [window['buffer'] for window in self.window_leaves(split['tree'])],
                [2, 2],
            )
            self.send_frame(control, PREVIOUS_BUFFER)
            switched = self.read_layout(control)
            self.assertEqual(
                [window['buffer'] for window in self.window_leaves(switched['tree'])],
                [2, 1],
            )
            self.send_frame(control, REORDER_BUFFER_RIGHT)
            reordered = self.read_layout(control)
            self.assertEqual(reordered['buffers'], [2, 1])

            self.send_frame(control, NEXT_BUFFER)
            self.assertEqual(self.read_layout(control)['active_buffer'], 2)
            self.send_frame(control, CLOSE_BUFFER)
            closed = self.read_layout(control)
            self.assertEqual(closed['buffers'], [1])
            self.assertEqual(
                [window['buffer'] for window in self.window_leaves(closed['tree'])],
                [1, 1],
            )

            self.send_frame(control, NEW_BUFFER)
            self.assertEqual(self.read_layout(control)['active_buffer'], 3)
            self.send_frame(control, INPUT, b'exit\n')
            exited = self.read_layout(control)
            self.assertEqual(exited['buffers'], [1])
            self.assertEqual(
                [window['buffer'] for window in self.window_leaves(exited['tree'])],
                [1, 1],
            )
            self.assertEqual(self.run_rmux('ls').stdout, 'window-buffers\n')
        finally:
            control.close()

    def test_stale_hidden_and_invalid_names(self):
        self.run_rmux('ls')
        stale = Path(self.tmp.name, 'rmux-v2', 'sessions', '.hidden.sock')
        stale.parent.mkdir(parents=True, exist_ok=True)
        sock = socket.socket(socket.AF_UNIX)
        sock.bind(str(stale))
        sock.close()
        self.assertEqual(self.run_rmux('ls').stdout, '')
        process, fd = self.start('new', '.hidden', '--', 'sh', '-i')
        self.wait_for(lambda: self.run_rmux('ls').stdout == '.hidden\n')
        self.assertNotEqual(self.run_rmux('attach', '../bad').returncode, 0)
        self.assertNotEqual(self.run_rmux('attach', 'missing').returncode, 0)
        os.write(fd, b'exit\n')
        self.wait_for(lambda: self.run_rmux('ls').stdout == '')

    def test_default_shell_and_creation_errors(self):
        process, fd = self.start('new', 'shell')
        self.wait_for(lambda: self.run_rmux('ls').stdout == 'shell\n')
        os.write(fd, b'exit\n')
        self.wait_for(lambda: self.run_rmux('ls').stdout == '')
        process, fd = self.start('new', 'bad-cwd', '--cwd', '/does-not-exist')
        self.assertNotEqual(process.wait(timeout=5), 0)
        self.assertEqual(self.run_rmux('ls').stdout, '')
        self.assertNotEqual(self.run_rmux('new', 'x/y').returncode, 0)

    def test_concurrent_new_creates_one_process(self):
        marker = Path(self.tmp.name, 'count')
        command = f'echo started >> {marker}; exec sh -i'
        first, fd1 = self.start('new', 'race', '--', 'sh', '-c', command)
        second, fd2 = self.start('new', 'race', '--', 'sh', '-c', command)
        self.wait_for(marker.exists)
        self.wait_for(lambda: first.poll() is not None or second.poll() is not None)
        self.assertEqual(marker.read_text().splitlines(), ['started'])
        winner, winner_fd, loser = (first, fd1, second) if first.poll() is None else (second, fd2, first)
        self.assertIsNone(winner.poll())
        self.assertNotEqual(loser.returncode, 0)
        os.write(winner_fd, b'exit\n')
        self.wait_for(lambda: self.run_rmux('ls').stdout == '')

    def test_up_is_rejected(self):
        result = self.run_rmux('up', 'removed')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.run_rmux('ls').stdout, '')


    def test_kill_stops_process_tree_and_attached_clients(self):
        marker = Path(self.tmp.name, 'pids')
        script = ('import os,signal,subprocess,time; '
                  'signal.signal(signal.SIGHUP, signal.SIG_IGN); '
                  'child=subprocess.Popen(["sleep","60"]); '
                  f'open({str(marker)!r},"w").write(str(os.getpid())+" "+str(child.pid)); '
                  'time.sleep(60)')
        first, fd1 = self.start('new', 'target', '--', 'python3', '-c', script)
        other, fd2 = self.start('new', 'other', '--', 'sh', '-i')
        self.wait_for(marker.exists)
        self.wait_for(lambda: 'other' in self.run_rmux('ls').stdout.splitlines())
        attached, fd3 = self.start('attach', 'target')
        time.sleep(0.1)
        self.assertIsNone(attached.poll())
        pids = [int(pid) for pid in marker.read_text().split()]
        result = self.run_rmux('kill', 'target')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.wait_for(lambda: first.poll() is not None and attached.poll() is not None)
        def stopped(pid):
            try:
                return Path(f'/proc/{pid}/stat').read_text().split(') ')[1][0] == 'Z'
            except FileNotFoundError:
                return True
        self.wait_for(lambda: all(stopped(pid) for pid in pids))
        self.assertEqual(self.run_rmux('ls').stdout, 'other\n')
        self.assertIsNone(other.poll())
        replacement, fd4 = self.start('new', 'target', '--', 'sh', '-i')
        self.wait_for(lambda: 'target' in self.run_rmux('ls').stdout.splitlines())
        os.write(fd4, b'exit\n')

    def test_kill_rejects_untracked_and_bad_identity(self):
        self.run_rmux('ls')
        socket_path = Path(self.tmp.name, 'rmux-v2', 'sessions', 'old.sock')
        listener = socket.socket(socket.AF_UNIX)
        listener.bind(str(socket_path))
        listener.listen()
        listener.settimeout(0.1)
        stopping = threading.Event()

        def answer_probes():
            while not stopping.is_set():
                try:
                    connection, _ = listener.accept()
                except TimeoutError:
                    continue
                except OSError:
                    return
                with connection:
                    request = b''
                    while not request.endswith(b'\n'):
                        chunk = connection.recv(4096)
                        if not chunk:
                            break
                        request += chunk
                    response = {
                        'ok': True, 'name': 'old',
                        'pid': os.getpid(), 'start_time': 1,
                    }
                    connection.sendall(json.dumps(response).encode() + b'\n')

        probe_server = threading.Thread(target=answer_probes)
        probe_server.start()
        try:
            result = self.run_rmux('kill', 'old')
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('old', self.run_rmux('ls').stdout.splitlines())
        finally:
            stopping.set()
            listener.close()
            probe_server.join(timeout=2)
            socket_path.unlink(missing_ok=True)
        process, fd = self.start('new', 'tracked', '--', 'sh', '-i')
        self.wait_for(lambda: 'tracked' in self.run_rmux('ls').stdout.splitlines())
        pidfile = Path(self.tmp.name, 'rmux-v2', 'pids', 'tracked')
        pidfile.write_text(f'{os.getpid()} 0\n')
        self.assertNotEqual(self.run_rmux('kill', 'tracked').returncode, 0)
        self.assertIsNone(process.poll())
        self.assertNotEqual(self.run_rmux('kill', 'missing').returncode, 0)
        self.assertNotEqual(self.run_rmux('kill', '../bad').returncode, 0)
        self.assertIn('kill', self.run_rmux('--help').stdout)
        self.assertIn('kill', self.run_rmux().stderr)
        os.write(fd, b'exit\n')

    def test_kill_rejects_other_sessions_identity(self):
        first, fd1 = self.start('new', 'first', '--', 'sh', '-i')
        second, fd2 = self.start('new', 'second', '--', 'sh', '-i')
        first_id = Path(self.tmp.name, 'rmux-v2', 'pids', 'first')
        second_id = Path(self.tmp.name, 'rmux-v2', 'pids', 'second')
        self.wait_for(lambda: first_id.exists() and second_id.exists())
        first_id.write_text(second_id.read_text())
        result = self.run_rmux('kill', 'first')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('session identity no longer matches', result.stderr)
        self.assertIsNone(first.poll())
        self.assertIsNone(second.poll())
        os.write(fd1, b'exit\n')
        os.write(fd2, b'exit\n')

    def test_kill_and_new_do_not_kill_replacement(self):
        first, fd = self.start('new', 'race', '--', 'sh', '-i')
        self.wait_for(lambda: 'race' in self.run_rmux('ls').stdout.splitlines())
        lock_path = Path(self.tmp.name, 'rmux-v2', 'locks', 'race')
        with lock_path.open('r') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            killer = subprocess.Popen([str(RMUX), 'kill', 'race'], env=self.env,
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            time.sleep(0.1)
            replacement, fd2 = self.start('new', 'race', '--', 'sh', '-i')
            time.sleep(0.1)
            fcntl.flock(lock, fcntl.LOCK_UN)
        stdout, stderr = killer.communicate(timeout=5)
        self.assertEqual(killer.returncode, 0, stderr.decode())
        self.wait_for(lambda: first.poll() is not None)
        self.wait_for(lambda: 'race' in self.run_rmux('ls').stdout.splitlines())
        self.assertIsNone(replacement.poll())
        os.write(fd2, b'exit\n')

if __name__ == '__main__':
    unittest.main()
