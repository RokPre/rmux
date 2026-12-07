#!/usr/bin/env python3
"""Opt-in real st -V + interactive Bash regression for retained history prediction.

Run with RMUX_TEST_ST=1 after building target/debug/rmux. Every session/runtime is
created under a private temporary directory; no existing rmux session is used.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RMUX = ROOT / "target" / "debug" / "rmux"
sys.path.insert(0, str(ROOT / "tests"))
from test_prediction_latency import (  # noqa: E402
    INPUT_ACK,
    INPUT_SYNC,
    VIM_KEY_SYNC,
    VIM_STATE,
    CursorTerminal,
    ROW_CHECKPOINT,
    ROW_FRAME_HEADER,
    ROW_UPDATE,
    RelayThread,
)

ROW_HISTORY_OBSERVED = 36



def wait_for(predicate, message, timeout=20):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.05)
    raise AssertionError(message)


def read_bytes(path):
    try:
        return path.read_bytes()
    except FileNotFoundError:
        return b""


def screen(path):
    terminal = CursorTerminal()
    terminal.feed(read_bytes(path))
    return terminal.cursor_events[-1] if terminal.cursor_events else None



def launch_st(st_path, env, output, *args):
    process = subprocess.Popen(
        [st_path, "-V", "-g", "100x30", "-t", "rmux-prediction-test",
         "-o", str(output), "-e", str(RMUX), *args],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        start_new_session=True,
    )

    def find_window():
        if process.poll() is not None:
            error = process.stderr.read().decode(errors="replace")
            raise RuntimeError(f"st -V exited ({process.returncode}): {error}")
        result = subprocess.run(
            ["xdotool", "search", "--pid", str(process.pid)],
            capture_output=True,
            text=True,
        )
        return result.stdout.splitlines()[0] if result.stdout.splitlines() else None

    window = wait_for(find_window, "st -V window did not appear")
    return process, window


def send_key(window, *keys):
    subprocess.run(
        ["xdotool", "key", "--window", window, "--clearmodifiers", *keys],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=5,
    )


def send_text(window, text):
    subprocess.run(
        ["xdotool", "type", "--window", window, "--clearmodifiers",
         "--delay", "2", "--", text],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=10,
    )


def latest_frames(relay, direction):
    with relay.observed_lock:
        data = bytes(getattr(relay, direction))
    return RelayThread._frames(data)


def latest_state(relay):
    states = []
    for kind, payload in latest_frames(relay, "server_bytes"):
        if kind == VIM_STATE:
            try:
                states.append(json.loads(payload))
            except (UnicodeDecodeError, json.JSONDecodeError):
                pass
    return states[-1] if states else {}


def latest_frame_rows(relay):
    pending = {}
    for kind, payload in latest_frames(relay, "server_bytes"):
        if kind not in (ROW_CHECKPOINT, ROW_UPDATE) or len(payload) <= ROW_FRAME_HEADER:
            continue
        buffer = int.from_bytes(payload[:8], "big")
        epoch = int.from_bytes(payload[8:16], "big")
        part = int.from_bytes(payload[16:20], "big")
        parts = int.from_bytes(payload[20:24], "big")
        chunks = pending.setdefault((kind, buffer, epoch), [None] * parts)
        if part < parts:
            chunks[part] = payload[ROW_FRAME_HEADER:]
        if all(chunk is not None for chunk in chunks):
            frame = b"".join(chunks)
            pending.clear()
            if frame.startswith(b"RW\x02") and len(frame) >= 29:
                return int.from_bytes(frame[27:29], "big")
    raise AssertionError("row checkpoint did not report PTY dimensions")

def input_frames(relay):
    return [
        (kind, payload)
        for kind, payload in latest_frames(relay, "client_bytes")
        if kind in (INPUT_SYNC, VIM_KEY_SYNC) and len(payload) >= 8
    ]


def wait_for_ack(relay, sequence, timeout=20):
    def acknowledged():
        return any(
            kind == INPUT_ACK and len(payload) in (8, 16)
            and int.from_bytes(payload[:8], "big") == sequence
            for kind, payload in latest_frames(relay, "server_forwarded_bytes")
        )

    wait_for(acknowledged, f"input sequence {sequence} ACK was not forwarded", timeout)

def expected_scrolled_row(state, new_scrollback, viewport_rows):
    top = max(0, state["history_len"] - new_scrollback)
    row = state["cursor_row"] + state["scrollback"] - new_scrollback
    return min(max(row, top), top + viewport_rows - 1)


def frame_has_ack(frames, sequence):
    return any(
        kind == INPUT_ACK and len(payload) in (8, 16)
        and int.from_bytes(payload[:8], "big") == sequence
        for kind, payload in frames
    )


def gated_action(relay, window, output, keys, payloads, expected_state, expected_screen):
    """Require one local prediction before releasing the action's server reply."""
    frames_before = input_frames(relay)
    relay.gate(False)
    for key in keys:
        send_key(window, key)
    wait_for(
        lambda: len(input_frames(relay)) == len(frames_before) + len(payloads),
        f"{keys!r} did not reach the relay exactly once per key",
    )
    frames_after = input_frames(relay)
    new_frames = frames_after[len(frames_before):]
    if [frame[1][8:] for frame in new_frames] != payloads:
        raise AssertionError(f"{keys!r} payloads were {[f[1][8:] for f in new_frames]!r}")
    sequences = [int.from_bytes(frame[1][:8], "big") for frame in new_frames]

    def predicted():
        state = latest_state(relay)
        return screen(output) == expected_screen and all(
            state.get(field) == value for field, value in expected_state.items()
        )

    try:
        wait_for(predicted, f"{keys!r} did not predict exact state and cursor before ACK", 5)
    except AssertionError as error:
        raise AssertionError(
            f"{error}; expected_state={expected_state!r}, expected_screen={expected_screen!r}, "
            f"actual_state={latest_state(relay)!r}, actual_screen={screen(output)!r}"
        ) from error
    forwarded = latest_frames(relay, "server_forwarded_bytes")
    if any(frame_has_ack(forwarded, sequence) for sequence in sequences):
        raise AssertionError(f"{keys!r} ACK crossed the closed gate before prediction")
    relay.gate(True)
    for sequence in sequences:
        wait_for_ack(relay, sequence)
    wait_for(
        predicted,
        f"{keys!r} did not reconcile to exact state and cursor",
        5,
    )
    relay.wait_for_server_drain()


def run():
    if os.environ.get("RMUX_TEST_ST") != "1":
        print("SKIP: set RMUX_TEST_ST=1 to run the real st -V integration")
        return 0
    missing = [name for name in ("st", "xdotool") if shutil.which(name) is None]
    if missing or not os.environ.get("DISPLAY"):
        print("SKIP: missing " + ", ".join(missing or ["DISPLAY"]))
        return 0
    if not RMUX.is_file() or not os.access(RMUX, os.X_OK):
        raise RuntimeError(f"build executable first: {RMUX}")

    st_path = shutil.which("st")
    with tempfile.TemporaryDirectory(prefix="rmux-prediction-st-") as temp:
        root = Path(temp)
        config = root / "config"
        config.mkdir(mode=0o700)
        server_runtime = root / "server-runtime"
        client_runtime = root / "client-runtime"
        (server_runtime / "rmux-v2" / "sessions").mkdir(parents=True, mode=0o700)
        (client_runtime / "rmux-v2" / "sessions").mkdir(parents=True, mode=0o700)
        session = f"prediction-{os.getpid()}"
        server_env = dict(
            os.environ,
            XDG_RUNTIME_DIR=str(server_runtime),
            XDG_CONFIG_HOME=str(config),
            HOME=str(root),
            TERM="xterm-256color",
        )
        client_env = dict(server_env, XDG_RUNTIME_DIR=str(client_runtime))
        server_socket = server_runtime / "rmux-v2" / "sessions" / f"{session}.sock"
        client_socket = client_runtime / "rmux-v2" / "sessions" / f"{session}.sock"
        processes = []
        relay = None
        try:
            bootstrap_log = root / "bootstrap.out"
            bootstrap, _ = launch_st(
                st_path, server_env, bootstrap_log,
                "new", session, "--", "/bin/bash", "--noprofile", "--norc", "-i",
            )
            processes.append(bootstrap)
            wait_for(server_socket.exists, "private rmux Bash session socket did not appear")
            wait_for(
                lambda: b"$" in read_bytes(bootstrap_log),
                "interactive Bash prompt did not appear in st -V",
            )
            bootstrap.terminate()
            bootstrap.wait(timeout=5)

            relay = RelayThread(client_socket, server_socket)
            output = root / "client.out"
            client, window = launch_st(
                st_path, client_env, output, "attach", session,
            )
            processes.append(client)
            wait_for(lambda: screen(output) is not None, "attached st -V had no cursor")
            wait_for(
                lambda: relay.attach_request_count() > 0,
                "real st client did not attach through the private relay",
            )

            send_text(
                window,
                "for n in $(seq 1 100); do printf 'HISTORY-%04d\\n' \"$n\"; done",
            )
            send_key(window, "Return")
            wait_for(
                lambda: b"HISTORY-0100" in read_bytes(output),
                "interactive Bash did not emit numbered history rows",
            )
            try:
                wait_for(
                    lambda: latest_state(relay).get("history_len", 0) > 0,
                    "rmux did not retain interactive Bash history",
                )
            except AssertionError as error:
                raise AssertionError(
                    f"{error}; state={latest_state(relay)!r}; "
                    f"terminal_tail={read_bytes(output)[-6000:]!r}"
                ) from error

            send_text(
                window,
                "printf '\\033]0;prediction-test\\007'; printf 'TITLE-%s\\n' COMPLETE",
            )
            send_key(window, "Return")
            wait_for(
                lambda: b"TITLE-COMPLETE" in read_bytes(output),
                "output marker after OSC title was not processed by st -V",
            )
            relay.wait_for_server_drain()
            wait_for(
                lambda: latest_state(relay).get("history_len", 0) > 0,
                "retained shell history disappeared after OSC title output",
            )

            failures = []
            requests_before, _ = relay.history_fetches()
            scroll_before = latest_state(relay).get("scrollback", 0)
            frames_before = input_frames(relay)
            send_key(window, "alt+d")
            wait_for(
                lambda: latest_state(relay).get("scrollback") != scroll_before,
                "Alt-D did not enter retained shell history",
            )
            frames_after = input_frames(relay)
            if len(frames_after) != len(frames_before) + 1:
                failures.append("post-title Alt-D was not delivered exactly once")
            elif frames_after[-1][1][8:] != b"\x1bd":
                failures.append("post-title Alt-D input payload changed")

            # Alt-D scrolls by a page but leaves the cursor on the live row.
            # Move the cursor into retained history before testing horizontal
            # prediction, whose row must stay fixed.
            for _ in range(128):
                current = latest_state(relay)
                if current["cursor_row"] < current["history_len"]:
                    break
                k_frames = input_frames(relay)
                send_key(window, "k")
                wait_for(
                    lambda: len(input_frames(relay)) == len(k_frames) + 1,
                    "history-navigation k did not reach the relay",
                    timeout=5,
                )
                k_after = input_frames(relay)
                if k_after[-1][1][8:] != b"k":
                    raise AssertionError(
                        f"history-navigation k payload was {k_after[-1][1][8:]!r}"
                    )
                try:
                    wait_for(
                        lambda: latest_state(relay).get("cursor_row")
                        == current["cursor_row"] - 1,
                        "delivered k did not move the cursor toward retained history",
                    )
                except AssertionError as error:
                    k_failure_frames = input_frames(relay)[len(k_frames):]
                    k_failure_acks = [
                        int.from_bytes(payload[:8], "big")
                        for kind, payload in latest_frames(relay, "server_forwarded_bytes")
                        if kind == INPUT_ACK and len(payload) in (8, 16)
                    ]
                    raise AssertionError(
                        f"{error}; before={current!r}, after={latest_state(relay)!r}, "
                        f"screen={screen(output)!r}, new_input_frames={k_failure_frames!r}, "
                        f"forwarded_ack_sequences={k_failure_acks!r}"
                    ) from error
                wait_for_ack(relay, int.from_bytes(k_after[-1][1][:8], "big"))
            else:
                raise AssertionError("cursor did not enter retained history after Alt-D")
            current = latest_state(relay)
            if current["cursor_row"] >= current["history_len"]:
                raise AssertionError(
                    f"cursor is still live: row={current['cursor_row']}, "
                    f"history_len={current['history_len']}"
                )

            
            before_h = latest_state(relay).get("cursor_col")
            h_frames = input_frames(relay)
            send_key(window, "h")
            wait_for(
                lambda: latest_state(relay).get("cursor_col") == before_h - 1,
                "preflight h did not move to a non-boundary shell cursor position",
            )
            after_h = input_frames(relay)
            if len(after_h) != len(h_frames) + 1 or after_h[-1][1][8:] != b"h":
                raise AssertionError("preflight h was not delivered exactly once")
            wait_for_ack(relay, int.from_bytes(after_h[-1][1][:8], "big"))
            relay.wait_for_server_drain()
            before_motion = latest_state(relay)
            if before_motion["cursor_row"] >= before_motion["history_len"]:
                raise AssertionError(
                    "cursor left retained history before l: "
                    f"row={before_motion['cursor_row']}, "
                    f"history_len={before_motion['history_len']}"
                )
            cursor_before = screen(output)
            expected_screen = (cursor_before[0], cursor_before[1] + 1)
            expected_state = (
                before_motion["cursor_row"],
                before_motion["cursor_col"] + 1,
            )
            frames_before = input_frames(relay)
            relay.gate(False)
            forwarded_frame_count = len(
                latest_frames(relay, "server_forwarded_bytes")
            )
            send_key(window, "l")


            def local_motion_observed():
                state = latest_state(relay)
                return (
                    screen(output) == expected_screen
                    and (state.get("cursor_row"), state.get("cursor_col")) == expected_state
                    and len(input_frames(relay)) == len(frames_before) + 1
                )

            try:
                wait_for(
                    local_motion_observed,
                    "historical l did not predict locally while its ACK was gated",
                    timeout=5,
                )
            except AssertionError as error:
                failures.append(str(error))

            frames_after = input_frames(relay)
            sequence = None
            if len(frames_after) != len(frames_before) + 1:
                failures.append("historical l was not delivered exactly once")
            else:
                sequence = int.from_bytes(frames_after[-1][1][:8], "big")
                payload = frames_after[-1][1][8:]
                if payload != b"l":
                    failures.append(f"gated motion payload was {payload!r}, expected b'l'")
                with relay.observed_lock:
                    forwarded_after = bytes(relay.server_forwarded_bytes)
                new_forwarded_frames = RelayThread._frames(forwarded_after)[
                    forwarded_frame_count:
                ]
                if any(
                    kind == INPUT_ACK and len(ack) in (8, 16)
                    and int.from_bytes(ack[:8], "big") == sequence
                    for kind, ack in new_forwarded_frames
                ):
                    failures.append("l ACK crossed the closed gate before local prediction")

            relay.gate(True)
            if sequence is not None:
                wait_for_ack(relay, sequence)
                try:
                    wait_for(
                        lambda: screen(output) == expected_screen
                        and (
                            latest_state(relay).get("cursor_row"),
                            latest_state(relay).get("cursor_col"),
                        ) == expected_state,
                        "historical l did not reconcile to exact row and col",
                        timeout=5,
                    )
                except AssertionError as error:
                    failures.append(
                        f"{error}: rendered={screen(output)!r}, "
                        f"authoritative={latest_state(relay)!r}"
                    )
            # The cold Alt-D above populated retained rows. Exercise motions,
            # cached viewport travel in both directions, then search while
            # server replies remain gated until each local prediction is seen.
            state = latest_state(relay)
            if state["scrollback"] <= 0:
                raise AssertionError("cold Alt-D did not leave a scrollback offset")

            for key, delta in (("j", 1), ("k", -1)):
                before = latest_state(relay)
                rendered = screen(output)
                gated_action(
                    relay, window, output, [key], [key.encode()],
                    {"cursor_row": before["cursor_row"] + delta,
                     "cursor_col": before["cursor_col"]},
                    (rendered[0] + delta, rendered[1]),
                )

            before = latest_state(relay)
            rendered = screen(output)
            gated_action(
                relay, window, output, ["g", "h"], [b"g", b"h"],
                {"cursor_row": before["cursor_row"], "cursor_col": 0},
                (rendered[0], 0),
            )
            before = latest_state(relay)
            rendered = screen(output)
            gated_action(
                relay, window, output, ["g", "l"], [b"g", b"l"],
                {"cursor_row": before["cursor_row"], "cursor_col": 11},
                (rendered[0], 11),
            )

            viewport_rows = latest_frame_rows(relay)
            before = latest_state(relay)
            rendered = screen(output)
            gated_action(
                relay, window, output, ["alt+f"], [b"\x1bf"],
                {"scrollback": 0,
                 "cursor_row": expected_scrolled_row(before, 0, viewport_rows),
                 "cursor_col": before["cursor_col"]},
                rendered,
            )
            before = latest_state(relay)
            rendered = screen(output)
            gated_action(
                relay, window, output, ["alt+d"], [b"\x1bd"],
                {"scrollback": state["scrollback"],
                 "cursor_row": expected_scrolled_row(before, state["scrollback"], viewport_rows),
                 "cursor_col": before["cursor_col"]},
                rendered,
            )

            def history_coverage():
                requests, responses = relay.history_fetches()
                matched = relay.matching_history_responses(requests, responses)
                fetched_rows = [
                    row
                    for response in matched.values()
                    for row in response.get("rows", [])
                ]
                observed_rows = []
                for kind, payload in latest_frames(relay, "server_bytes"):
                    if kind == ROW_HISTORY_OBSERVED:
                        try:
                            observed_rows.extend(json.loads(payload).get("rows", []))
                        except (UnicodeDecodeError, json.JSONDecodeError):
                            continue
                def row_text(row):
                    return "".join(cell.get("t", "") for cell in row.get("c", []))
                observed_text = "\n".join(row_text(row) for row in observed_rows)
                fetched_text = "\n".join(row_text(row) for row in fetched_rows)
                covered = {
                    number for number in range(1, 101)
                    if f"HISTORY-{number:04d}" in observed_text + fetched_text
                }
                history_markers = min(100, max(0, latest_state(relay).get("history_len", 0) - 1))
                return covered, observed_rows, fetched_rows, requests, history_markers

            def history_coverage_complete():
                covered, _, _, _, history_markers = history_coverage()
                return history_markers > 0 and all(
                    number in covered for number in range(1, history_markers + 1)
                )

            history_frames_before = input_frames(relay)
            send_key(window, "g")
            send_key(window, "g")
            wait_for(
                lambda: len(input_frames(relay)) == len(history_frames_before) + 2
                and latest_state(relay).get("cursor_row") == 0,
                "gg did not reach the oldest retained row",
            )
            history_frames = input_frames(relay)[len(history_frames_before):]
            if [payload[8:] for _, payload in history_frames] != [b"g", b"g"]:
                raise AssertionError("gg input was not delivered exactly once")
            for _, payload in history_frames:
                wait_for_ack(relay, int.from_bytes(payload[:8], "big"))
            relay.wait_for_server_drain()

            try:
                wait_for(
                    history_coverage_complete,
                    "observed and fetched history did not cover all 100 rows before search",
                    5,
                )
            except AssertionError as error:
                covered, observed_rows, fetched_rows, requests, history_markers = history_coverage()
                missing = [
                    number for number in range(1, history_markers + 1)
                    if number not in covered
                ]
                raise AssertionError(
                    f"{error}; history_markers={history_markers}, missing={missing!r}, "
                    f"observed_rows={len(observed_rows)}, fetched_rows={len(fetched_rows)}, "
                    f"requests={requests!r}, state={latest_state(relay)!r}"
                ) from error


            search_output_start = len(read_bytes(output))
            search_frames_before = input_frames(relay)
            relay.gate(False)
            send_key(window, "ctrl+f")
            wait_for(
                lambda: len(input_frames(relay)) == len(search_frames_before) + 1
                and latest_state(relay).get("mode") == "search"
                and b"/" in read_bytes(output)[search_output_start:],
                "Ctrl-F search prompt did not predict before its gated reply",
                5,
            )
            search_frame = input_frames(relay)[-1]
            if search_frame[1][8:] != b"\x06":
                raise AssertionError("Ctrl-F search input payload changed")
            search_sequence = int.from_bytes(search_frame[1][:8], "big")
            if frame_has_ack(latest_frames(relay, "server_forwarded_bytes"), search_sequence):
                raise AssertionError("search prompt ACK crossed the closed gate")
            relay.gate(True)
            wait_for_ack(relay, search_sequence)

            query_output_start = len(read_bytes(output))
            query_frames_before = input_frames(relay)
            relay.gate(False)
            send_text(window, "HISTORY-0002")
            wait_for(
                lambda: latest_state(relay).get("prompt") == "HISTORY-0002"
                and b"/HISTORY-0002" in read_bytes(output)[query_output_start:],
                "complete-history search query did not render immediately before ACK",
                5,
            )
            query_frames = input_frames(relay)[len(query_frames_before):]
            if b"".join(payload[8:] for _, payload in query_frames) != b"HISTORY-0002":
                raise AssertionError("search query was not delivered exactly once")
            query_sequences = [int.from_bytes(payload[:8], "big") for _, payload in query_frames]
            if any(frame_has_ack(latest_frames(relay, "server_forwarded_bytes"), seq)
                   for seq in query_sequences):
                raise AssertionError("search query ACK crossed the closed gate")
            relay.gate(True)
            for seq in query_sequences:
                wait_for_ack(relay, seq)
            relay.wait_for_server_drain()
            match_state = latest_state(relay)
            if match_state.get("cursor_row", 0) <= 0:
                raise AssertionError(
                    f"complete-history search did not preview HISTORY-0002: {match_state!r}"
                )
            # The search commit renders the match one terminal row below the
            # zero-based history cursor coordinate.
            match_screen = (match_state["cursor_row"] + 1, match_state["cursor_col"])
            gated_action(
                relay, window, output, ["Return"], [b"\r"],
                {"mode": "normal", "cursor_row": match_state["cursor_row"],
                 "cursor_col": match_state["cursor_col"]},
                match_screen,
            )

            requests, responses = relay.history_fetches()
            new_requests = set(requests) - set(requests_before)
            if new_requests:
                try:
                    wait_for(
                        lambda: bool(
                            set(relay.matching_history_responses(*relay.history_fetches()))
                            & new_requests
                        ),
                        "post-title history request had no matching response",
                        timeout=5,
                    )
                except AssertionError as error:
                    failures.append(str(error))
                requests, responses = relay.history_fetches()
                matched = relay.matching_history_responses(requests, responses)
                if not any(request_id in matched and matched[request_id].get("rows")
                           for request_id in new_requests):
                    failures.append("post-title matching history response had no rows")
            if failures:
                raise AssertionError("; ".join(failures))
            print(
                "PASS: retained history; historical hjkl/gh/gl, Alt-F/Alt-D, and "
                "search predicted before gated ACKs and reconciled exactly once"
            )
            return 0
        finally:
            if relay is not None:
                relay.close()
            for process in reversed(processes):
                if process.poll() is None:
                    process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
            subprocess.run(
                [str(RMUX), "kill", session],
                env=server_env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=10,
            )


if __name__ == "__main__":
    try:
        raise SystemExit(run())
    except Exception as error:
        print(f"FAIL: {error}", file=sys.stderr)
        raise
