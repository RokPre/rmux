import importlib.util
import os
import shutil
import signal
import subprocess
import tempfile
import unittest
from pathlib import Path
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
