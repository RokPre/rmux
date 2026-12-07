import importlib.util
import json
import os
import shutil
import signal
import subprocess
import tempfile
import unittest
from pathlib import Path
from contextlib import nullcontext
from unittest.mock import Mock, patch


SCRIPTS = Path(__file__).resolve().parents[1] / "scripts"
spec = importlib.util.spec_from_file_location("demo_rmux", SCRIPTS / "demo-rmux.py")
demo = importlib.util.module_from_spec(spec)
spec.loader.exec_module(demo)
delay_spec = importlib.util.spec_from_file_location("demo_ssh_delay", SCRIPTS / "demo-ssh-delay.py")
delay = importlib.util.module_from_spec(delay_spec)
delay_spec.loader.exec_module(delay)


class DemoLatencyTests(unittest.TestCase):
    def test_existing_stream_observes_control_changes(self):
        written = []
        with (
            patch.object(delay.os, "read", side_effect=[b"one", b"two", b"three", b""]),
            patch.object(delay.os.path, "exists", side_effect=[False, True, False]),
            patch.object(delay.os, "write", side_effect=lambda fd, data: written.append(bytes(data)) or len(data)),
            patch.object(delay.time, "sleep") as sleep,
        ):
            delay.forward(1, 2, 0.15, "/tmp/test-control")
        self.assertEqual(written, [b"one", b"two", b"three"])
        sleep.assert_called_once_with(0.15)

    def test_disclosure_follows_delay_activation(self):
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            disclosure = directory / "disclosure.txt"
            disclosure.write_text("", encoding="utf-8")
            original_replace = Path.replace

            def publish(source, target):
                self.assertTrue((directory / "latency-enabled").exists())
                self.assertEqual(disclosure.read_text(encoding="utf-8"), "")
                return original_replace(source, target)

            with patch.object(Path, "replace", publish):
                demo.enable_remote_delay(directory)
            text = disclosure.read_text(encoding="utf-8")
            self.assertIn("Left: server-confirmed state", text)
            self.assertIn("Right: local prediction", text)
            self.assertIn("150 ms each direction", text)

    @unittest.skipUnless(shutil.which("ffmpeg"), "ffmpeg is required")
    def test_capture_filter_displays_disclosure_only_after_publication(self):
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            disclosure = directory / "disclosure.txt"
            disclosure.write_text("", encoding="utf-8")
            with patch.dict(os.environ, {"DISPLAY": ":1"}), patch.object(demo.subprocess, "Popen") as popen:
                demo.start_recording(
                    {"x": 0, "y": 0}, 1200, 200, directory / "capture.mkv", disclosure
                )
            args = popen.call_args.args[0]
            self.assertEqual(popen.call_args.kwargs["cwd"], directory)
            video_filter = args[args.index("-vf") + 1]
            self.assertIn("reload=1", video_filter)

            def render():
                return subprocess.run(
                    ["ffmpeg", "-hide_banner", "-loglevel", "error", "-f", "lavfi",
                     "-i", "color=black:size=1200x200:rate=1", "-vf", video_filter,
                     "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"],
                    cwd=directory, check=True, capture_output=True,
                ).stdout

            self.assertFalse(any(render()))
            demo.enable_remote_delay(directory)
            self.assertTrue(any(render()))


class DemoKeyboardTests(unittest.TestCase):
    def test_slovenian_levels_include_shift_and_level_three(self):
        keyboard = demo.Keyboard.__new__(demo.Keyboard)
        keyboard.keycode = Mock(side_effect={"bar": 25, "dollar": 13, "F": 41}.get)
        keyboard.display = Mock()
        keyboard.display.get_keyboard_mapping.side_effect = lambda code, count: [{
            25: [ord("w"), ord("W"), ord("w"), ord("W"), ord("|"), 0x1a3],
            13: [ord("4"), ord("$"), ord("4"), ord("$"), 0, 0],
            41: [ord("f"), ord("F"), ord("f"), ord("F"), ord("["), 0],
        }[code]]
        keyboard.tap = Mock()

        keyboard.type_demo_text("|$F")

        self.assertEqual(keyboard.tap.call_args_list, [
            unittest.mock.call("bar", delay=0.06, modifiers=("ISO_Level3_Shift",)),
            unittest.mock.call("dollar", delay=0.06, modifiers=("Shift_L",)),
            unittest.mock.call("F", delay=0.06, modifiers=("Shift_L",)),
        ])


class DemoControlTests(unittest.TestCase):
    @staticmethod
    def layouts():
        def window(window_id, buffer_id):
            return {"kind": "window", "id": window_id, "buffer": buffer_id}

        def split(axis, first, second):
            return {"kind": "split", "axis": axis, "ratio": 50, "first": first, "second": second}

        def layout(tree, focused, active, buffers, names):
            return {
                "tree": tree, "focused_window": focused, "active_buffer": active,
                "buffers": buffers, "buffer_names": {str(key): value for key, value in names.items()},
            }

        original_names = {13: "api", 29: "worker"}
        logs_names = {**original_names, 71: "logs"}
        jobs_names = {**logs_names, 103: "jobs"}
        left, worker, logs, jobs = window(8, 13), window(17, 29), window(17, 71), window(56, 103)
        return [
            layout(split("vertical", left, worker), 17, 29, [13, 29], original_names),
            layout(split("vertical", left, logs), 17, 71, [13, 29, 71], logs_names),
            layout(split("vertical", left, split("horizontal", logs, window(56, 71))),
                   56, 71, [13, 29, 71], logs_names),
            layout(split("vertical", left, split("horizontal", logs, jobs)),
                   56, 103, [13, 29, 71, 103], jobs_names),
            layout(split("vertical", left, split("horizontal", jobs, logs)),
                   56, 103, [13, 29, 71, 103], jobs_names),
            layout(split("vertical", left, logs), 17, 71, [13, 29, 71, 103], jobs_names),
            layout(split("vertical", left, worker), 17, 29, [13, 29], original_names),
        ]

    def test_control_sequence_uses_observed_ids_without_attaching_second_terminal(self):
        keyboard = Mock()
        with (
            patch.object(demo, "execute_visible") as execute,
            patch.object(demo, "rename_buffer") as rename,
            patch.object(demo, "control_layout", side_effect=self.layouts()),
            patch.object(demo, "run_i3") as i3,
            patch.object(demo, "launch_prompt", return_value=42) as prompt,
            patch.object(demo, "launch_client") as attach,
            patch.object(demo, "zoom_st"),
            patch.object(demo.time, "sleep"),
        ):
            demo.record_ctl_demo(keyboard, "st", "/path/rmux", 19)

        self.assertEqual([call.args[1] for call in execute.call_args_list], [
            "echo api ready",
            "echo worker ready",
            "rmux ls",
            f"s={demo.SESSION}",
            "rmux ctl $s status",
            "rmux ctl $s new-buffer --name logs",
            "echo logs ready",
            "rmux ctl $s split-horizontal",
            "rmux ctl $s new-buffer --name jobs",
            "echo jobs ready",
            "rmux ctl $s move-window --window 56 up",
            "rmux ctl $s close-window --window 56",
            "rmux ctl $s close-buffer --buffer 103 71",
        ])
        self.assertEqual(rename.call_args_list, [
            unittest.mock.call(keyboard, "api"), unittest.mock.call(keyboard, "worker"),
        ])
        keyboard.chord.assert_any_call(("Alt_L",), "v")
        keyboard.chord.assert_any_call(("Control_L",), "t")
        prompt.assert_called_once_with("st", "/path/rmux")
        attach.assert_not_called()
        self.assertEqual(i3.call_args_list, [
            unittest.mock.call("split h"),
            unittest.mock.call("[id=19] resize set width 52 ppt"),
            unittest.mock.call("[id=42] focus"),
            unittest.mock.call("[id=19] focus"),
            unittest.mock.call("[id=42] focus"),
            unittest.mock.call("[id=19] focus"),
            unittest.mock.call("[id=42] focus"),
        ])

    def test_control_sequence_stops_if_creation_did_not_apply(self):
        initial = self.layouts()[0]
        with (
            patch.object(demo, "execute_visible") as execute,
            patch.object(demo, "rename_buffer"),
            patch.object(demo, "control_layout", side_effect=[initial, initial]),
            patch.object(demo, "run_i3"),
            patch.object(demo, "launch_prompt", return_value=42),
            patch.object(demo, "zoom_st"),
            patch.object(demo.time, "sleep"),
        ):
            with self.assertRaisesRegex(RuntimeError, "exactly one buffer"):
                demo.record_ctl_demo(Mock(), "st", "/path/rmux", 19)
        self.assertEqual(execute.call_args.args[1], "rmux ctl $s new-buffer --name logs")

    def test_status_uses_selected_binary_and_rejects_extra_attachments(self):
        result = subprocess.CompletedProcess([], 0, stdout=json.dumps({
            "attached_clients": 1, "layout": {"focused_window": 17},
        }))
        with patch.object(demo.subprocess, "run", return_value=result) as run:
            self.assertEqual(demo.control_layout("/path/rmux"), {"focused_window": 17})
        run.assert_called_once_with(
            ["/path/rmux", "ctl", demo.SESSION, "status", "--json"],
            check=True, capture_output=True, text=True,
        )
        result.stdout = json.dumps({"attached_clients": 2, "layout": {}})
        with patch.object(demo.subprocess, "run", return_value=result):
            with self.assertRaisesRegex(RuntimeError, "exactly one attached client"):
                demo.control_layout("/path/rmux")

    def test_ctl_cli_records_before_creating_session(self):
        events = []
        keyboard = Mock()
        output_info = {"name": "screen", "rect": {}}
        rect = {"x": 0, "y": 0, "width": 1920, "height": 1080}
        with tempfile.TemporaryDirectory() as directory:
            with (
                patch.object(demo.sys, "argv", ["demo-rmux.py", "--demo", "ctl", str(Path(directory) / "ctl.gif")]),
                patch.dict(os.environ, {"DISPLAY": ":1"}),
                patch.object(demo, "executable", side_effect=str),
                patch.object(demo, "focused_workspace", return_value="old"),
                patch.object(demo, "preferred_output", return_value=output_info),
                patch.object(demo, "visible_workspace", return_value="old"),
                patch.object(demo, "Keyboard", return_value=keyboard),
                patch.object(demo, "capture_rect", return_value=rect),
                patch.object(demo, "suppress_notifications", return_value=nullcontext()),
                patch.object(demo, "run_i3"),
                patch.object(demo, "start_recording", side_effect=lambda *args: events.append("record") or Mock()),
                patch.object(demo, "stop_recording"),
                patch.object(demo, "export_gif"),
                patch.object(demo, "launch_prompt", side_effect=lambda *args: events.append("prompt") or 19),
                patch.object(demo, "launch_client") as launch_client,
                patch.object(demo, "zoom_st"),
                patch.object(demo, "execute_visible", side_effect=lambda keyboard, command: events.append(command)),
                patch.object(demo, "record_ctl_demo", side_effect=lambda *args: events.append("ctl")) as record_ctl,
                patch.object(demo.time, "sleep"),
            ):
                self.assertEqual(demo.main(), 0)
        self.assertEqual(events, ["record", "prompt", f"rmux new {demo.SESSION}", "ctl"])
        record_ctl.assert_called_once_with(keyboard, "st", str(demo.RMUX), 19)
        launch_client.assert_not_called()


class DemoPrivacyTests(unittest.TestCase):
    def test_remote_sequence_uses_unfiltered_listing_and_real_clients(self):
        commands = []
        keyboard = Mock()
        with tempfile.TemporaryDirectory() as directory:
            control = Path(directory) / "latency-enabled"
            states = []
            def execute(keyboard, command):
                commands.append(command)
                states.append((command, control.exists()))
            def attached(window):
                self.assertFalse(control.exists())
            with (
                patch.object(demo, "execute_visible", side_effect=execute),
                patch.object(demo, "run_i3"),
                patch.object(demo, "launch_prompt", return_value=42),
                patch.object(demo, "zoom_st"),
                patch.object(demo, "wait_for_remote_listing") as listing_ready,
                patch.object(demo, "wait_for_remote_client", side_effect=attached) as client_ready,
                patch.object(demo.time, "sleep"),
            ):
                demo.record_remote_demo(keyboard, "st", "rmux", Path(directory), "/tmp/rmux-demo-test")
            self.assertTrue(control.exists())
            self.assertEqual(states[:2], [("rmux ls pcdc", False), (f"rmux attach pcdc:{demo.SESSION}", False)])
            self.assertEqual(states[2:], [("cat /tmp/rmux-demo-test", True)] * 2)
        self.assertIn("rmux ls pcdc", commands)
        self.assertIn(f"rmux attach pcdc:{demo.SESSION}", commands)
        listing_ready.assert_called_once_with(42)
        client_ready.assert_called_once_with(42)
        keyboard.tap.assert_any_call("v")
        keyboard.chord.assert_any_call(("Control_L",), "f")

    def test_notification_state_restored_on_error(self):
        for initial in ("true", "false"):
            with self.subTest(initial=initial):
                calls = []
                def run(args, **kwargs):
                    calls.append(args[1:])
                    return subprocess.CompletedProcess(args, 0, stdout=initial + "\n")
                previous = signal.getsignal(signal.SIGTERM)
                with patch.object(demo, "executable", return_value="dunstctl"), patch.object(demo.subprocess, "run", side_effect=run):
                    with self.assertRaisesRegex(ValueError, "capture failed"):
                        with demo.suppress_notifications():
                            raise ValueError("capture failed")
                expected = [["is-paused"]]
                if initial == "false":
                    expected += [["set-paused", "true"], ["set-paused", "false"]]
                self.assertEqual(calls, expected)
                self.assertEqual(signal.getsignal(signal.SIGTERM), previous)

    def test_pause_failure_still_attempts_restoration(self):
        calls = []
        def run(args, **kwargs):
            calls.append(args[1:])
            if args[1:] == ["set-paused", "true"]:
                raise subprocess.CalledProcessError(1, args)
            return subprocess.CompletedProcess(args, 0, stdout="false\n")
        with patch.object(demo, "executable", return_value="dunstctl"), patch.object(demo.subprocess, "run", side_effect=run):
            with self.assertRaises(subprocess.CalledProcessError):
                with demo.suppress_notifications():
                    self.fail("capture started despite pause failure")
        self.assertEqual(calls[-1], ["set-paused", "false"])

    def test_sigterm_restores_notifications(self):
        calls = []
        def run(args, **kwargs):
            calls.append(args[1:])
            return subprocess.CompletedProcess(args, 0, stdout="false\n")
        with patch.object(demo, "executable", return_value="dunstctl"), patch.object(demo.subprocess, "run", side_effect=run):
            with self.assertRaises(SystemExit):
                with demo.suppress_notifications():
                    signal.getsignal(signal.SIGTERM)(signal.SIGTERM, None)
        self.assertEqual(calls[-1], ["set-paused", "false"])


if __name__ == "__main__":
    unittest.main()
