#!/usr/bin/env python3
"""Record rmux demos in dedicated i3 workspaces.
Usage: python3 scripts/demo-rmux.py [--demo full|sessions|vim|remote|ctl] [output.gif]

Requires i3, st, ffmpeg, xclip, dunstctl, and python-xlib with XTEST support.
The sessions, Vim, remote, and ctl demos use real terminal output without narration.
The remote demo connects to pcdc through an SSH-only latency proxy. Output
files are never overwritten. The script leaves its session and workspace open.
"""

from __future__ import annotations

import argparse
import json
import os
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import termios
import time
from contextlib import ExitStack, contextmanager
from datetime import datetime
from pathlib import Path

try:
    from Xlib import X, XK, display
    from Xlib.ext import xtest
except ImportError as exc:
    print("demo needs python-xlib with XTEST support", file=sys.stderr)
    raise SystemExit(1) from exc

XK.load_keysym_group("xkb")


ROOT = Path(__file__).resolve().parents[1]
RMUX = Path(os.environ.get("RMUX_BIN", ROOT / "target/release/rmux")).expanduser()
ST = os.environ.get("ST_BIN", "st")
SESSION = f"rmux-demo-{datetime.now():%Y%m%d-%H%M%S}-{os.getpid()}"
WORKSPACE = SESSION


def executable(value: str | Path) -> str:
    text = str(value)
    found = shutil.which(text) if "/" not in text else text
    if not found or not Path(found).is_file():
        raise RuntimeError(f"required executable not found: {text}")
    return str(Path(found).resolve())


def run_i3(command: str) -> None:
    result = subprocess.run(
        ["i3-msg", "-t", "command", command], capture_output=True, text=True
    )
    if result.returncode:
        detail = result.stderr.strip() or result.stdout.strip()
        raise RuntimeError(f"i3 failed for {command!r}: {detail}")
    replies = json.loads(result.stdout)
    if isinstance(replies, dict):
        replies = [replies]
    failures = [reply for reply in replies if not reply.get("success", False)]
    if failures:
        raise RuntimeError(f"i3 rejected {command!r}: {failures}")


def i3_tree() -> dict:
    result = subprocess.run(
        ["i3-msg", "-t", "get_tree"], check=True, capture_output=True, text=True
    )
    return json.loads(result.stdout)


def window_ids() -> set[int]:
    found: set[int] = set()

    def visit(node: dict) -> None:
        window = node.get("window")
        if isinstance(window, int):
            found.add(window)
        for key in ("nodes", "floating_nodes"):
            for child in node.get(key, []):
                visit(child)

    visit(i3_tree())
    return found


def workspaces() -> list[dict]:
    result = subprocess.run(
        ["i3-msg", "-t", "get_workspaces"], check=True, capture_output=True, text=True
    )
    return json.loads(result.stdout)


def active_outputs() -> list[dict]:
    result = subprocess.run(
        ["i3-msg", "-t", "get_outputs"], check=True, capture_output=True, text=True
    )
    return [output for output in json.loads(result.stdout) if output["active"]]


def preferred_output() -> dict:
    outputs = active_outputs()
    if not outputs:
        raise RuntimeError("i3 reports no active outputs")
    return max(
        outputs,
        key=lambda item: (
            item["rect"]["width"] >= item["rect"]["height"],
            item["rect"]["width"] * item["rect"]["height"],
        ),
    )


def visible_workspace(output_name: str) -> str:
    return next(
        workspace["name"]
        for workspace in workspaces()
        if workspace["output"] == output_name and workspace["visible"]
    )


def focused_workspace() -> str:
    return next(workspace["name"] for workspace in workspaces() if workspace["focused"])


def capture_rect(rect: dict, root_width: int, root_height: int) -> dict[str, int]:
    x = rect["x"] - (1 << 32) if rect["x"] >= (1 << 31) else rect["x"]
    y = rect["y"] - (1 << 32) if rect["y"] >= (1 << 31) else rect["y"]
    left, top = max(0, x), max(0, y)
    right = min(root_width, x + rect["width"])
    bottom = min(root_height, y + rect["height"])
    if right <= left or bottom <= top:
        raise RuntimeError(f"demo output is outside the X11 screen: {rect}")
    return {"x": left, "y": top, "width": right - left, "height": bottom - top}


def wait_for_window(previous: set[int], description: str) -> int:
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        added = window_ids() - previous
        if added:
            return max(added)
        time.sleep(0.1)
    raise RuntimeError(f"timed out waiting for {description}")


def launch_client(st: str, rmux: str, args: list[str]) -> int:
    previous = window_ids()
    command = shlex.join(
        [
            st,
            "-V",
            "-c",
            "demo-terminal",
            "-e",
            "env",
            "SHELL=/bin/sh",
            "ENV=/dev/null",
            "PS1=demo$ ",
            rmux,
            *args,
        ]
    )
    run_i3(f"exec --no-startup-id {command}")
    window = wait_for_window(previous, "st window")
    run_i3(f"[id={window}] move container to workspace {WORKSPACE}")
    run_i3(f"[id={window}] focus")
    time.sleep(0.8)
    return window


def launch_prompt(st: str, rmux: str, ssh_dir: Path | None = None) -> int:
    previous = window_ids()
    search_path = ([str(ssh_dir)] if ssh_dir else []) + [str(Path(rmux).parent), os.environ["PATH"]]
    command = shlex.join(
        [
            st,
            "-V",
            "-c",
            "demo-terminal",
            "-e",
            "env",
            *([] if ssh_dir else ["SHELL=/bin/sh", "ENV=/dev/null", "PS1=demo$ "]),
            f"PATH={os.pathsep.join(search_path)}",
            os.environ.get("SHELL", "/bin/sh") if ssh_dir else "/bin/sh",
            "-i",
        ]
    )
    run_i3(f"exec --no-startup-id {command}")
    window = wait_for_window(previous, "interactive shell terminal")
    run_i3(f"[id={window}] move container to workspace {WORKSPACE}")
    run_i3(f"[id={window}] focus")
    time.sleep(0.8)
    return window


def execute_visible(keyboard: Keyboard, command: str) -> None:
    keyboard.type_demo_text(command)
    keyboard.tap("Return")
    time.sleep(1.0)


def record_vim_demo(keyboard: Keyboard) -> None:
    """Show Vim navigation, scrolling, selection, and search on real shell output."""
    keyboard.chord(("Alt_L",), "Escape")
    time.sleep(0.8)

    for key in ("k", "k", "k", "l", "l", "l", "h", "h", "h"):
        keyboard.tap(key)
        time.sleep(0.35)

    for _ in range(3):
        keyboard.chord(("Alt_L",), "d")
        time.sleep(0.65)
    for _ in range(3):
        keyboard.chord(("Alt_L",), "f")
        time.sleep(0.65)

    for _ in range(5):
        keyboard.tap("k")
        time.sleep(0.35)

    keyboard.tap("v")
    for key in ("l", "l", "j", "l", "j"):
        keyboard.tap(key)
        time.sleep(0.35)
    time.sleep(0.8)
    keyboard.chord(("Shift_L",), "v")
    time.sleep(1.2)
    for key in ("k", "k", "j"):
        keyboard.tap(key)
        time.sleep(0.5)
    time.sleep(1.2)
    keyboard.chord(("Control_L",), "v")
    for key in ("l", "l", "k", "k", "j"):
        keyboard.tap(key)
        time.sleep(0.5)
    time.sleep(1.2)
    keyboard.tap("Escape")
    time.sleep(0.5)

    keyboard.chord(("Control_L",), "f")
    keyboard.type_demo_text("needle")
    time.sleep(0.8)
    keyboard.tap("Return")
    time.sleep(1.0)
    for key in ("comma", "semicolon"):
        keyboard.tap(key)
        time.sleep(0.9)

    keyboard.tap("Escape")
    time.sleep(0.7)


def record_sessions_demo(keyboard: Keyboard, st: str, rmux: str) -> None:
    execute_visible(keyboard, "ls")
    rename_buffer(keyboard, "home")

    keyboard.chord(("Control_L",), "t")
    time.sleep(0.8)
    execute_visible(keyboard, "cd /tmp")
    execute_visible(keyboard, "pwd")
    rename_buffer(keyboard, "tmp")

    keyboard.chord(("Control_L",), "t")
    time.sleep(0.8)
    execute_visible(keyboard, "cd /var/tmp")
    execute_visible(keyboard, "pwd")
    rename_buffer(keyboard, "var-tmp")

    keyboard.chord(("Alt_L",), "v")
    time.sleep(0.8)
    keyboard.chord(("Alt_L",), "b")
    time.sleep(0.8)
    run_i3("split h")
    launch_prompt(st, rmux)
    execute_visible(keyboard, "rmux ls")
    execute_visible(keyboard, f"rmux attach {SESSION}")
    zoom_st(keyboard)
    time.sleep(1.5)

    for modifiers, key in (
        (("Control_L",), "h"),
        (("Alt_L",), "k"),
        (("Control_L",), "h"),
        (("Control_L",), "h"),
        (("Alt_L",), "h"),
        (("Control_L",), "h"),
    ):
        keyboard.chord(modifiers, key)
        time.sleep(1.2)

    for modifiers, key in (
        (("Alt_L",), "l"),
        (("Alt_L",), "w"),
        (("Alt_L",), "l"),
        (("Alt_L",), "w"),
        (("Control_L",), "l"),
        (("Control_L",), "l"),
        (("Control_L",), "h"),
    ):
        keyboard.chord(modifiers, key)
        time.sleep(1.2)


def control_layout(rmux: str) -> dict:
    result = subprocess.run(
        [rmux, "ctl", SESSION, "status", "--json"],
        check=True, capture_output=True, text=True,
    )
    status = json.loads(result.stdout)
    if status["attached_clients"] != 1:
        raise RuntimeError("ctl demo requires exactly one attached client")
    return status["layout"]


def window_buffers(tree: dict) -> dict[int, int]:
    if tree["kind"] == "window":
        return {tree["id"]: tree["buffer"]}
    return {**window_buffers(tree["first"]), **window_buffers(tree["second"])}


def new_id(before, after, description: str) -> int:
    added = set(after) - set(before)
    if len(added) != 1:
        raise RuntimeError(f"ctl demo did not create exactly one {description}")
    return added.pop()


def record_ctl_demo(keyboard: Keyboard, st: str, rmux: str, first: int) -> None:
    execute_visible(keyboard, "echo api ready")
    rename_buffer(keyboard, "api")
    keyboard.chord(("Alt_L",), "v")
    time.sleep(0.8)
    keyboard.chord(("Control_L",), "t")
    time.sleep(0.8)
    execute_visible(keyboard, "echo worker ready")
    rename_buffer(keyboard, "worker")

    layout = control_layout(rmux)
    windows = window_buffers(layout["tree"])
    if (
        len(windows) != 2
        or len(set(windows.values())) != 2
        or set(layout["buffer_names"].values()) != {"api", "worker"}
    ):
        raise RuntimeError("ctl demo could not prepare the two visible buffers")

    run_i3("split h")
    second = launch_prompt(st, rmux)
    zoom_st(keyboard)
    run_i3(f"[id={first}] resize set width 52 ppt")
    run_i3(f"[id={second}] focus")
    time.sleep(1.0)
    execute_visible(keyboard, "rmux ls")
    time.sleep(1.0)
    execute_visible(keyboard, f"s={SESSION}")
    execute_visible(keyboard, "rmux ctl $s status")
    time.sleep(1.0)

    execute_visible(keyboard, "rmux ctl $s new-buffer --name logs")
    updated = control_layout(rmux)
    logs = new_id(layout["buffers"], updated["buffers"], "buffer")
    if updated["buffer_names"].get(str(logs)) != "logs" or updated["active_buffer"] != logs:
        raise RuntimeError("ctl demo did not display the logs buffer")
    layout = updated
    run_i3(f"[id={first}] focus")
    execute_visible(keyboard, "echo logs ready")
    run_i3(f"[id={second}] focus")
    time.sleep(1.0)

    execute_visible(keyboard, "rmux ctl $s split-horizontal")
    updated = control_layout(rmux)
    windows = window_buffers(updated["tree"])
    window = new_id(window_buffers(layout["tree"]), windows, "window")
    if updated["focused_window"] != window or windows[window] != logs:
        raise RuntimeError("ctl demo did not display the new window")
    layout = updated
    time.sleep(1.0)

    execute_visible(keyboard, "rmux ctl $s new-buffer --name jobs")
    updated = control_layout(rmux)
    jobs = new_id(layout["buffers"], updated["buffers"], "buffer")
    if (
        updated["buffer_names"].get(str(jobs)) != "jobs"
        or updated["focused_window"] != window
        or window_buffers(updated["tree"])[window] != jobs
    ):
        raise RuntimeError("ctl demo did not display the jobs buffer")
    layout = updated
    run_i3(f"[id={first}] focus")
    execute_visible(keyboard, "echo jobs ready")
    run_i3(f"[id={second}] focus")
    time.sleep(1.0)

    execute_visible(keyboard, f"rmux ctl $s move-window --window {window} up")
    updated = control_layout(rmux)
    before = window_buffers(layout["tree"])
    after = window_buffers(updated["tree"])
    if before != after or list(after).index(window) >= list(before).index(window):
        raise RuntimeError("ctl demo did not move the jobs window up")
    layout = updated
    time.sleep(1.0)

    execute_visible(keyboard, f"rmux ctl $s close-window --window {window}")
    updated = control_layout(rmux)
    if set(window_buffers(updated["tree"])) != set(after) - {window}:
        raise RuntimeError("ctl demo did not close the jobs window")
    layout = updated
    time.sleep(1.0)

    execute_visible(keyboard, f"rmux ctl $s close-buffer --buffer {jobs} {logs}")
    updated = control_layout(rmux)
    if set(updated["buffers"]) != set(layout["buffers"]) - {jobs, logs}:
        raise RuntimeError("ctl demo did not close the jobs and logs buffers")
    time.sleep(1.5)


def write_delayed_ssh(directory: Path) -> None:
    ssh = executable("ssh")
    proxy = shlex.join(
        [sys.executable, str(ROOT / "scripts/demo-ssh-delay.py"), "%h", "%p",
         "--delay-ms", "150", "--control", str(directory / "latency-enabled")]
    )
    wrapper = directory / "ssh"
    wrapper.write_text(
        "#!/bin/sh\nexec " + shlex.quote(ssh) + " -o "
        + shlex.quote("ProxyCommand=" + proxy) + ' "$@"\n',
        encoding="utf-8",
    )
    wrapper.chmod(0o700)


def enable_remote_delay(directory: Path) -> None:
    # Publish the disclosure only after the proxy's control file exists.
    (directory / "latency-enabled").touch()
    disclosure = directory / "disclosure-next.txt"
    disclosure.write_text(
        "Left: server-confirmed state          Right: local prediction\n"
        "Delay increased: 150 ms each direction",
        encoding="utf-8",
    )
    disclosure.replace(directory / "disclosure.txt")


@contextmanager
def remote_demo_file():
    """Create and remove only this demo's remote file."""
    ssh = executable("ssh")
    result = subprocess.run(
        [ssh, "-o", "BatchMode=yes", "pcdc", "mktemp /tmp/rmux-demo-XXXXXXXX"],
        check=True, capture_output=True, text=True,
    )
    path = result.stdout.strip()
    if not path.startswith("/tmp/rmux-demo-") or "/" in path[len("/tmp/rmux-demo-"):]:
        raise RuntimeError(f"unexpected remote temporary file path: {path!r}")
    try:
        lines = [
            f"Station {i:03d}  sensor reading normal  "
            + ("pressure alert requires inspection" if i % 10 == 0 else "telemetry received")
            for i in range(1, 81)
        ]
        subprocess.run(
            [ssh, "-o", "BatchMode=yes", "pcdc", "cat > " + shlex.quote(path)],
            input="\n".join(lines) + "\n", text=True, check=True,
        )
        yield path
    finally:
        subprocess.run(
            [ssh, "-o", "BatchMode=yes", "pcdc", "rm -f -- " + shlex.quote(path)],
            check=True,
        )

def window_processes(window: int) -> list[tuple[int, str]]:
    """Return processes below an i3 terminal window."""
    connection = display.Display()
    try:
        terminal = connection.create_resource_object("window", window)
        pid_property = terminal.get_full_property(
            connection.intern_atom("_NET_WM_PID"), X.AnyPropertyType
        )
        if pid_property is None or not len(pid_property.value):
            raise RuntimeError(f"terminal window {window} has no process ID")
        root = int(pid_property.value[0])
    finally:
        connection.close()
    result = subprocess.run(
        ["ps", "-eo", "pid=,ppid=,comm="], check=True, capture_output=True, text=True
    )
    processes = []
    for line in result.stdout.splitlines():
        pid, parent, command = line.split(None, 2)
        processes.append((int(pid), int(parent), command))
    descendants = {root}
    while True:
        children = {pid for pid, parent, _ in processes if parent in descendants}
        if children <= descendants:
            break
        descendants.update(children)
    return [(pid, command) for pid, _, command in processes if pid in descendants]


def wait_for_remote_client(window: int) -> None:
    """Wait for rmux to connect and put its terminal into raw mode."""
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        for pid, command in window_processes(window):
            if command != "rmux":
                continue
            try:
                fd = os.open(f"/proc/{pid}/fd/0", os.O_RDONLY | os.O_NOCTTY | os.O_NONBLOCK)
                try:
                    flags = termios.tcgetattr(fd)[3]
                finally:
                    os.close(fd)
                if not flags & (termios.ICANON | termios.ECHO):
                    return
            except (OSError, termios.error):
                pass
        time.sleep(0.1)
    raise RuntimeError("timed out waiting for the remote rmux client to attach")


def wait_for_remote_listing(window: int) -> None:
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if not any(command == "rmux" for _, command in window_processes(window)):
            return
        time.sleep(0.1)
    raise RuntimeError("timed out waiting for rmux ls pcdc")



def record_remote_demo(
    keyboard: Keyboard, st: str, rmux: str, ssh_dir: Path, remote_file: str
) -> None:
    # Both SSH streams start without delay; enable it only after the second attaches.
    run_i3("split h")
    second = launch_prompt(st, rmux, ssh_dir)
    zoom_st(keyboard)
    execute_visible(keyboard, "rmux ls pcdc")
    wait_for_remote_listing(second)
    execute_visible(keyboard, f"rmux attach pcdc:{SESSION}")
    wait_for_remote_client(second)
    time.sleep(1.0)
    enable_remote_delay(ssh_dir)
    time.sleep(0.8)
    execute_visible(keyboard, f"cat {remote_file}")
    time.sleep(1.5)
    rename_buffer(keyboard, "telemetry")
    keyboard.chord(("Control_L",), "t")
    time.sleep(0.8)
    execute_visible(keyboard, f"cat {remote_file}")
    rename_buffer(keyboard, "stations")
    time.sleep(1.0)
    keyboard.chord(("Alt_L",), "Escape")
    time.sleep(1.0)
    for _ in range(3):
        keyboard.chord(("Alt_L",), "d")
        time.sleep(0.8)
    for _ in range(2):
        keyboard.chord(("Alt_L",), "f")
        time.sleep(0.8)
    for key in ("k", "k", "k", "l", "l", "l"):
        keyboard.tap(key)
        time.sleep(0.35)
    keyboard.tap("v")
    for key in ("l", "l", "l", "j", "j", "l"):
        keyboard.tap(key)
        time.sleep(0.35)
    time.sleep(1.2)
    keyboard.tap("Escape")
    keyboard.chord(("Control_L",), "f")
    keyboard.type_demo_text("pressure")
    keyboard.tap("Return")
    time.sleep(1.5)
    keyboard.tap("Escape")



def write_demo_shell(path: Path) -> None:
    path.write_text(
        "#!/bin/sh\n"
        "i=1\n"
        "while [ \"$i\" -le 140 ]; do\n"
        "  case \"$i\" in\n"
        "    60|70|80|90) printf 'build %03d: request needle accepted\\n' \"$i\" ;;\n"
        "    *) printf 'build %03d: compiling module and checking tests\\n' \"$i\" ;;\n"
        "  esac\n"
        "  i=$((i + 1))\n"
        "done\n"
        "printf '\\nBuild complete: 140 jobs, 4 matching requests\\n'\n"
        "unset ENV\n"
        "PS1='demo$ '\n"
        "export PS1\n"
        "exec /bin/sh -i\n",
        encoding="utf-8",
    )




def export_gif(capture: Path, output: Path) -> None:
    subprocess.run(
        [
            "ffmpeg",
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-n",
            "-i",
            str(capture),
            "-filter_complex",
            "fps=8,setpts=PTS/1.5,scale=1200:-1:flags=lanczos,split[a][b];"
            "[a]palettegen=max_colors=64[p];[b][p]paletteuse=dither=bayer",
            "-fps_mode",
            "passthrough",
            "-loop",
            "0",
            str(output),
        ],
        check=True,
    )

def start_recording(
    rect: dict[str, int], width: int, height: int, capture: Path,
    disclosure: Path | None = None,
) -> subprocess.Popen:
    filters = []
    if disclosure is not None:
        # Reload at capture time, so the annotation follows the actual switch
        # and is accelerated together with the video during GIF export.
        filters = [
            "-vf",
            "drawtext=textfile=disclosure.txt:reload=1:expansion=none:"
            "fontcolor=white:borderw=3:bordercolor=black:fontsize=w/65:"
            "x=(w-text_w)/2:y=8:line_spacing=4",
        ]
    return subprocess.Popen(
        [
            "ffmpeg",
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "x11grab",
            "-framerate",
            "12",
            "-video_size",
            f"{width}x{height}",
            "-i",
            f"{os.environ['DISPLAY']}+{rect['x']},{rect['y']}",
            *filters,
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "28",
            "-pix_fmt",
            "yuv420p",
            str(capture),
        ],
        cwd=disclosure.parent if disclosure is not None else None,
        stdin=subprocess.DEVNULL,
    )



class Keyboard:
    def __init__(self) -> None:
        self.display = display.Display()
        if not self.display.has_extension("XTEST"):
            raise RuntimeError("the X server does not provide the XTEST extension")

    def keycode(self, name: str) -> int:
        keysym = XK.string_to_keysym(name)
        keycode = self.display.keysym_to_keycode(keysym) if keysym else 0
        if not keycode:
            raise RuntimeError(f"no X11 keycode for {name!r}")
        return keycode

    def tap(
        self, name: str, delay: float = 0.12, modifiers: tuple[str, ...] = ()
    ) -> None:
        modifier_codes = [self.keycode(modifier) for modifier in modifiers]
        code = self.keycode(name)
        for modifier_code in modifier_codes:
            xtest.fake_input(self.display, X.KeyPress, modifier_code)
        xtest.fake_input(self.display, X.KeyPress, code)
        xtest.fake_input(self.display, X.KeyRelease, code)
        for modifier_code in reversed(modifier_codes):
            xtest.fake_input(self.display, X.KeyRelease, modifier_code)
        self.display.sync()
        time.sleep(delay)

    def chord(self, modifiers: tuple[str, ...], key: str) -> None:
        # Send the Escape-prefixed form rmux expects, independent of st's Meta mapping.
        if "Alt_L" in modifiers:
            escape_code = self.keycode("Escape")
            other_modifiers = [
                self.keycode(name) for name in modifiers if name != "Alt_L"
            ]
            key_code = self.keycode(key)
            xtest.fake_input(self.display, X.KeyPress, escape_code)
            xtest.fake_input(self.display, X.KeyRelease, escape_code)
            for code in other_modifiers:
                xtest.fake_input(self.display, X.KeyPress, code)
            xtest.fake_input(self.display, X.KeyPress, key_code)
            xtest.fake_input(self.display, X.KeyRelease, key_code)
            for code in reversed(other_modifiers):
                xtest.fake_input(self.display, X.KeyRelease, code)
        else:
            modifier_codes = [self.keycode(name) for name in modifiers]
            key_code = self.keycode(key)
            for code in modifier_codes:
                xtest.fake_input(self.display, X.KeyPress, code)
            xtest.fake_input(self.display, X.KeyPress, key_code)
            xtest.fake_input(self.display, X.KeyRelease, key_code)
            for code in reversed(modifier_codes):
                xtest.fake_input(self.display, X.KeyRelease, code)
        self.display.sync()
        time.sleep(0.16)

    def type_demo_text(self, text: str) -> None:
        key_names = {
            " ": "space",
            "'": "apostrophe",
            "$": "dollar",
            "-": "minus",
            ".": "period",
            "/": "slash",
            ":": "colon",
            "|": "bar",
            "=": "equal",
        }
        for character in text:
            if character in key_names:
                name = key_names[character]
            elif character.isascii() and (
                "a" <= character <= "z" or "A" <= character <= "Z"
                or "0" <= character <= "9"
            ):
                name = character
            else:
                raise ValueError(f"unsupported demo character: {character!r}")

            code = self.keycode(name)
            keysym = XK.string_to_keysym(name)
            keysyms = self.display.get_keyboard_mapping(code, 1)[0]
            try:
                level = keysyms.index(keysym)
            except ValueError as exc:
                raise RuntimeError(
                    f"no keysym mapping for {name!r} at keycode {code}"
                ) from exc
            # X11 core mapping exposes group 1 levels 3/4 at indices 4/5.
            if level not in (0, 1, 4, 5):
                raise RuntimeError(f"unsupported keyboard group for {name!r}")
            modifiers = (
                (("ISO_Level3_Shift",) if level >= 4 else ())
                + (("Shift_L",) if level % 2 else ())
            )
            self.tap(name, delay=0.06, modifiers=modifiers)

    def close(self) -> None:
        self.display.close()


def narrate(keyboard: Keyboard, text: str) -> None:
    keyboard.chord(("Control_L",), "u")
    keyboard.type_demo_text(f"echo {text}")
    keyboard.tap("Return")
    time.sleep(1.0)


def rename_buffer(keyboard: Keyboard, name: str) -> None:
    keyboard.chord(("Control_L",), "r")
    keyboard.chord(("Control_L",), "u")
    keyboard.type_demo_text(name)
    keyboard.tap("Return")
    time.sleep(0.8)

def zoom_st(keyboard: Keyboard) -> None:
    for _ in range(12):
        keyboard.chord(("Control_L",), "plus")


def focus_upper_right(keyboard: Keyboard) -> None:
    """From the full-height left pane, resolve the two right-side choices."""
    for direction in ("l", "j", "k"):
        keyboard.chord(("Alt_L",), direction)


def stop_recording(process: subprocess.Popen | None) -> None:
    if process is None or process.poll() is not None:
        return
    process.send_signal(signal.SIGINT)
    try:
        status = process.wait(timeout=15)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()
        raise RuntimeError("ffmpeg did not stop after the recording was interrupted")
    if status not in (0, 255):
        raise RuntimeError(f"ffmpeg recording failed with exit status {status}")

@contextmanager
def suppress_notifications():
    dunstctl = executable("dunstctl")
    result = subprocess.run(
        [dunstctl, "is-paused"], check=True, capture_output=True, text=True
    ).stdout.strip()
    if result not in ("true", "false"):
        raise RuntimeError(f"unexpected dunst pause state: {result!r}")
    was_paused = result == "true"
    previous_sigterm = signal.getsignal(signal.SIGTERM)

    def interrupt(signum, frame):
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, interrupt)
    try:
        if not was_paused:
            subprocess.run([dunstctl, "set-paused", "true"], check=True)
        yield
    finally:
        try:
            if not was_paused:
                subprocess.run([dunstctl, "set-paused", "false"], check=True)
        finally:
            signal.signal(signal.SIGTERM, previous_sigterm)



def main() -> int:
    parser = argparse.ArgumentParser(description="Record an rmux terminal demo")
    parser.add_argument("--demo", choices=("full", "sessions", "vim", "remote", "ctl"), default="full")
    parser.add_argument("output", nargs="?", help="GIF output path")
    args = parser.parse_args()
    if not os.environ.get("DISPLAY"):
        raise RuntimeError("DISPLAY is not set; run this from the active X11 session")

    rmux = executable(RMUX)
    st = executable(ST)
    for command in ("i3-msg", "ffmpeg", "xclip"):
        executable(command)

    output = (
        Path(args.output).expanduser()
        if args.output
        else Path.cwd() / f"rmux-demo-{datetime.now():%Y%m%d-%H%M%S}.gif"
    )
    output = output.resolve()
    if output.exists():
        raise RuntimeError(f"refusing to overwrite existing file: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)

    old_workspace = focused_workspace()
    demo_output = preferred_output()
    demo_output_name = demo_output["name"]
    previous_output_workspace = visible_workspace(demo_output_name)
    keyboard = Keyboard()
    screen = keyboard.display.screen()
    temporary = tempfile.TemporaryDirectory(prefix="rmux-demo-")
    shell_script = Path(temporary.name) / "demo-shell"
    capture = Path(temporary.name) / "capture.mkv"

    recorder: subprocess.Popen | None = None
    output_focused = False
    notifications = suppress_notifications()
    notifications_entered = False
    resources = ExitStack()
    try:
        remote_file = resources.enter_context(remote_demo_file()) if args.demo == "remote" else ""
        notifications.__enter__()
        notifications_entered = True
        run_i3(f"focus output {demo_output_name}")
        output_focused = True
        run_i3(f"workspace {WORKSPACE}")
        time.sleep(0.7)
        rect = capture_rect(demo_output["rect"], screen.width_in_pixels, screen.height_in_pixels)
        width, height = rect["width"], rect["height"]
        if args.demo in ("sessions", "remote", "ctl"):
            disclosure = None
            if args.demo == "remote":
                directory = Path(temporary.name)
                write_delayed_ssh(directory)
                disclosure = directory / "disclosure.txt"
                disclosure.write_text("", encoding="utf-8")
            recorder = start_recording(rect, width, height, capture, disclosure)
            time.sleep(0.7)
            first = launch_prompt(st, rmux, Path(temporary.name) if args.demo == "remote" else None)
            zoom_st(keyboard)
            target = f"pcdc:{SESSION}" if args.demo == "remote" else SESSION
            command = f"rmux new {target}"
            execute_visible(keyboard, command)
            if args.demo == "remote":
                wait_for_remote_client(first)
        else:
            write_demo_shell(shell_script)
            first = launch_client(
                st, rmux, ["new", SESSION, "--", "/bin/sh", str(shell_script)]
            )
            zoom_st(keyboard)
            recorder = start_recording(rect, width, height, capture)
        time.sleep(1.0)
        if args.demo == "remote":
            record_remote_demo(keyboard, st, rmux, Path(temporary.name), remote_file)
            stop_recording(recorder)
            recorder = None
            export_gif(capture, output)
            print(f"GIF: {output}")
            print(f"Remote session: pcdc:{SESSION}")
            print(f"Demo workspace: {WORKSPACE}")
            print(f"Reattach with: {rmux} attach pcdc:{SESSION}")
            print("The demo clients and remote session are left open for inspection.")
            return 0
        if args.demo == "sessions":
            record_sessions_demo(keyboard, st, rmux)
            stop_recording(recorder)
            recorder = None
            export_gif(capture, output)
            print(f"GIF: {output}")
            print(f"Demo session: {SESSION}")
            print(f"Demo workspace: {WORKSPACE}")
            print(f"Reattach with: {rmux} attach {SESSION}")
            print("The demo client and session are left open for inspection.")
            return 0
        if args.demo == "ctl":
            record_ctl_demo(keyboard, st, rmux, first)
            stop_recording(recorder)
            recorder = None
            export_gif(capture, output)
            print(f"GIF: {output}")
            print(f"Demo session: {SESSION}")
            print(f"Demo workspace: {WORKSPACE}")
            print(f"Reattach with: {rmux} attach {SESSION}")
            print("The demo client and session are left open for inspection.")
            return 0
        if args.demo == "vim":
            record_vim_demo(keyboard)
            stop_recording(recorder)
            recorder = None
            export_gif(capture, output)
            print(f"GIF: {output}")
            print(f"Demo session: {SESSION}")
            print(f"Demo workspace: {WORKSPACE}")
            print(f"Reattach with: {rmux} attach {SESSION}")
            print("The demo client and session are left open for inspection.")
            return 0



        narrate(keyboard, "next name history")
        rename_buffer(keyboard, "history")

        narrate(keyboard, "next scroll terminal history")
        for _ in range(3):
            keyboard.chord(("Alt_L",), "d")
            time.sleep(0.7)
        for _ in range(3):
            keyboard.chord(("Alt_L",), "f")
            time.sleep(0.7)
        keyboard.tap("i")
        time.sleep(0.5)


        run_i3(f"[id={first}] focus")
        narrate(keyboard, "next split rmux left and right")
        keyboard.chord(("Alt_L",), "v")
        time.sleep(0.8)
        narrate(keyboard, "next split the right side top and bottom")
        keyboard.chord(("Alt_L",), "b")
        time.sleep(0.8)
        narrate(keyboard, "next focus upper right")
        keyboard.chord(("Alt_L",), "k")
        time.sleep(0.6)

        narrate(keyboard, "next create guide buffer")
        keyboard.chord(("Control_L",), "t")
        time.sleep(0.9)
        narrate(keyboard, "next rename it guide")
        rename_buffer(keyboard, "guide")

        narrate(keyboard, "next move guide tab left")
        keyboard.chord(("Control_L", "Shift_L"), "h")
        time.sleep(0.7)
        narrate(keyboard, "next move guide tab right")
        keyboard.chord(("Control_L", "Shift_L"), "l")
        time.sleep(0.7)

        narrate(keyboard, "next focus lower right")
        keyboard.chord(("Alt_L",), "j")
        time.sleep(0.6)
        narrate(keyboard, "next create notes buffer")
        keyboard.chord(("Control_L",), "t")
        time.sleep(0.9)
        narrate(keyboard, "next rename it notes")
        rename_buffer(keyboard, "notes")
        narrate(keyboard, "three panes show three buffers")

        narrate(keyboard, "next create fourth buffer")
        keyboard.chord(("Control_L",), "t")
        time.sleep(0.9)
        narrate(keyboard, "next name and park scratch")
        rename_buffer(keyboard, "scratch")
        narrate(keyboard, "next restore history below")
        for _ in range(3):
            keyboard.chord(("Control_L",), "h")
            time.sleep(0.55)

        narrate(keyboard, "history in left and lower right")
        narrate(keyboard, "next resize shared history")
        for _ in range(2):
            keyboard.chord(("Alt_L", "Control_L"), "l")
            time.sleep(0.5)

        narrate(keyboard, "next navigate between rmux panes")
        keyboard.chord(("Alt_L",), "k")
        time.sleep(0.6)
        keyboard.chord(("Alt_L",), "j")
        time.sleep(0.6)
        keyboard.chord(("Alt_L",), "h")
        time.sleep(0.6)
        narrate(keyboard, "vim keys and colors are configurable")

        narrate(keyboard, "next search printed history for needle")
        keyboard.chord(("Control_L",), "f")
        keyboard.type_demo_text("needle")
        time.sleep(1.0)
        keyboard.tap("Return")
        time.sleep(1.4)

        focus_upper_right(keyboard)
        narrate(keyboard, "next step through matching results")
        keyboard.chord(("Alt_L",), "h")
        keyboard.tap("comma")
        time.sleep(0.9)
        keyboard.tap("semicolon")
        time.sleep(0.9)

        focus_upper_right(keyboard)
        narrate(keyboard, "next select the match characterwise")
        keyboard.chord(("Alt_L",), "h")
        keyboard.tap("v")
        for _ in range(5):
            keyboard.tap("l")
        time.sleep(0.8)

        focus_upper_right(keyboard)
        narrate(keyboard, "next switch to whole line selection")
        keyboard.chord(("Alt_L",), "h")
        keyboard.chord(("Shift_L",), "v")
        time.sleep(0.8)

        focus_upper_right(keyboard)
        narrate(keyboard, "next switch to block selection")
        keyboard.chord(("Alt_L",), "h")
        keyboard.chord(("Control_L",), "v")
        keyboard.tap("j")
        for _ in range(6):
            keyboard.tap("l")
        time.sleep(0.8)

        focus_upper_right(keyboard)
        narrate(keyboard, "next yank the selected block")
        keyboard.chord(("Alt_L",), "h")
        keyboard.tap("y")
        time.sleep(1.0)
        narrate(keyboard, "next attach second st client")
        run_i3("split h")
        second = launch_client(st, rmux, ["attach", SESSION])
        zoom_st(keyboard)
        narrate(keyboard, "next resize the st clients")
        run_i3(f"[id={second}] resize set width 38 ppt")
        time.sleep(1.0)
        run_i3(f"[id={first}] focus")

        focus_upper_right(keyboard)
        narrate(keyboard, "next close the first st client")
        run_i3(f"[id={first}] kill")
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline and first in window_ids():
            time.sleep(0.1)
        if first in window_ids():
            raise RuntimeError("the first st client did not close")
        time.sleep(0.7)

        narrate(keyboard, "next attach a third client to this session")
        run_i3("split h")
        third = launch_client(st, rmux, ["attach", SESSION])
        zoom_st(keyboard)
        run_i3(f"[id={third}] resize set width 42 ppt")
        time.sleep(1.0)
        narrate(keyboard, "the same rmux session is still live")
        time.sleep(1.2)

        stop_recording(recorder)
        recorder = None
        export_gif(capture, output)
    finally:
        try:
            stop_recording(recorder)
        finally:
            try:
                if output_focused:
                    if previous_output_workspace != old_workspace:
                        run_i3(f"workspace {previous_output_workspace}")
                    run_i3(f"workspace {old_workspace}")
            finally:
                try:
                    resources.close()
                finally:
                    try:
                        keyboard.close()
                        temporary.cleanup()
                    finally:
                        if notifications_entered:
                            notifications.__exit__(None, None, None)

    print(f"GIF: {output}")
    print(f"Demo session: {SESSION}")
    print(f"Demo workspace: {WORKSPACE}")
    print(f"Reattach with: {rmux} attach {SESSION}")
    print(f"Demo output: {demo_output_name}")
    print("The demo clients and session are left open for inspection.")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError, subprocess.CalledProcessError, StopIteration) as exc:
        print(f"demo failed: {exc}", file=sys.stderr)
        raise SystemExit(1) from exc
