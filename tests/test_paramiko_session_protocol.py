"""Task 5: helper protocol v2 — pure protocol unit tests, no SSH connection.

Covers frame schema v2 admission, the tmux wrap command, the exit-marker
parser and the query-report JSON shape. The helper module is loaded by path
following the established tools-helper test convention (no sys.path games).
"""

import importlib.util
import io
import json
import pathlib
import struct
import threading
import time
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
HELPER = ROOT / "tools" / "paramiko_session.py"


def load_helper():
    if not HELPER.is_file():
        raise AssertionError(f"Paramiko session helper is missing: {HELPER}")
    spec = importlib.util.spec_from_file_location("paramiko_session", HELPER)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


def frame(helper, meta: dict, password: bytes = b"secret") -> bytes:
    raw = json.dumps(meta).encode("utf-8")
    return (
        helper.MAGIC
        + struct.pack(">I", len(raw))
        + raw
        + struct.pack(">I", len(password))
        + password
    )


class ReadFrameTests(unittest.TestCase):
    def test_read_frame_accepts_v2_and_rejects_v1_schema(self):
        helper = load_helper()
        meta = {
            "schema": "ao-paramiko-session/2",
            "host": "10.0.0.5",
            "port": 22,
            "user": "dev",
            "command": "cd /repo && claude",
            "session_id": "ao-1234abcd",
            "resume": "new",
        }
        import io

        stream = io.BytesIO(frame(helper, meta))
        parsed, password = helper.read_frame(stream)
        self.assertEqual(parsed["session_id"], "ao-1234abcd")
        self.assertEqual(parsed["resume"], "new")
        self.assertEqual(password, b"secret")

        meta["schema"] = "ao-paramiko-session/1"
        with self.assertRaises(ValueError):
            helper.read_frame(io.BytesIO(frame(helper, meta)))

        # Malformed session identity is refused, not silently accepted.
        meta = dict(meta, schema="ao-paramiko-session/2", session_id="not-an-id")
        with self.assertRaises(ValueError):
            helper.read_frame(io.BytesIO(frame(helper, meta)))
        meta["session_id"] = "ao-1234abcd"
        meta["resume"] = "resume"
        with self.assertRaises(ValueError):
            helper.read_frame(io.BytesIO(frame(helper, meta)))


class StdinRelayTests(unittest.TestCase):
    """The interactive input relay must forward keystrokes as they arrive.

    A live session pipe never EOFs and keystrokes trickle in tens of bytes;
    BufferedReader.read(n) blocks until n bytes or EOF, so a read(n)-based
    relay strands the user's input in the helper's buffer while output keeps
    streaming — exactly the "session alive, input never arrives" failure.
    """

    class BlockingPipe(io.RawIOBase):
        """Mimics a blocking OS pipe: readinto blocks until bytes arrive;
        closing the writer side means EOF."""

        def __init__(self):
            self.chunks = []
            self.lock = threading.Lock()
            self.avail = threading.Semaphore(0)
            self.eof = False

        def readable(self):
            return True

        def push(self, data):
            with self.lock:
                self.chunks.append(data)
            self.avail.release()

        def close_writer(self):
            self.eof = True
            self.avail.release()

        def readinto(self, buffer):
            self.avail.acquire()  # blocks like a real pipe read
            if self.eof and not self.chunks:
                return 0
            with self.lock:
                data = self.chunks.pop(0)
            view = memoryview(buffer)[: len(data)]
            view[:] = data
            return len(data)

    class RecordingChannel:
        def __init__(self):
            self.sent = []
            self.shutdown = False

        def sendall(self, data):
            self.sent.append(bytes(data))

        def shutdown_write(self):
            self.shutdown = True

    def test_interactive_keystrokes_forward_promptly_without_full_chunk(self):
        helper = load_helper()
        raw = self.BlockingPipe()
        channel = self.RecordingChannel()
        relay = threading.Thread(
            target=helper.relay_stdin_to_channel,
            args=(io.BufferedReader(raw), channel),
            daemon=True,
        )
        relay.start()

        # One keystroke-sized write on a pipe that never EOFs. The relay has
        # ~2s to forward it; a read(n)-based relay cannot do this in principle.
        raw.push(b"echo ok-MARK-17b\n")
        deadline = time.monotonic() + 2.0
        while time.monotonic() < deadline and not channel.sent:
            time.sleep(0.02)
        self.assertEqual(
            channel.sent, [b"echo ok-MARK-17b\n"],
            "keystroke-sized input must be forwarded without waiting for a "
            f"full chunk; forwarded so far: {channel.sent!r}",
        )

        # EOF (helper stdin closed by the manager) ends the input side with
        # the write half of the channel shut down, mirroring the old contract.
        raw.close_writer()
        relay.join(2.0)
        self.assertFalse(relay.is_alive(), "relay must end at stdin EOF")
        self.assertTrue(channel.shutdown, "stdin EOF must shutdown_write the channel")

    def test_second_keystroke_forwards_without_waiting_either(self):
        helper = load_helper()
        raw = self.BlockingPipe()
        channel = self.RecordingChannel()
        relay = threading.Thread(
            target=helper.relay_stdin_to_channel,
            args=(io.BufferedReader(raw), channel),
            daemon=True,
        )
        relay.start()
        raw.push(b"echo one\n")
        deadline = time.monotonic() + 2.0
        while time.monotonic() < deadline and not channel.sent:
            time.sleep(0.02)
        self.assertEqual(channel.sent, [b"echo one\n"])
        raw.push(b"echo two\n")
        deadline = time.monotonic() + 2.0
        while time.monotonic() < deadline and len(channel.sent) < 2:
            time.sleep(0.02)
        self.assertEqual(channel.sent, [b"echo one\n", b"echo two\n"])
        raw.close_writer()
        relay.join(2.0)
        self.assertFalse(relay.is_alive())

    def test_wrap_mode_input_held_until_first_channel_output(self):
        """Wrap-mode input typed during the startup window must be held.

        The tmux wrap (`new-session -d ... ; attach`) leaves a sub-second
        window where the channel's tty is a bare shell: keystrokes sent then
        are echoed by the line discipline and then discarded when the attach
        client takes over — real-worker evidence: the ledger recorded the
        echoed bytes but the pane never saw them. The wrap-mode relay
        therefore holds input until the channel's first output (the attach's
        initial screen draw), then forwards; the bytes wait in the local
        pipe and nothing is lost.
        """
        helper = load_helper()
        raw = self.BlockingPipe()
        channel = self.RecordingChannel()
        gate = threading.Event()
        relay = threading.Thread(
            target=helper.relay_stdin_to_channel,
            args=(io.BufferedReader(raw), channel),
            kwargs={"gate": gate},
            daemon=True,
        )
        relay.start()

        # Input arrives before the remote side is ready (gate still closed).
        raw.push(b"echo fast-MARK\n")
        time.sleep(0.4)
        self.assertEqual(
            channel.sent, [],
            "wrap-mode input must be held until the first channel output; "
            f"forwarded too early: {channel.sent!r}",
        )

        # The attach's initial screen draw arrives: the gate opens and the
        # held keystrokes must go out promptly.
        gate.set()
        deadline = time.monotonic() + 2.0
        while time.monotonic() < deadline and not channel.sent:
            time.sleep(0.02)
        self.assertEqual(
            channel.sent, [b"echo fast-MARK\n"],
            f"held input must be forwarded once the gate opens; sent: {channel.sent!r}",
        )

        raw.close_writer()
        relay.join(2.0)
        self.assertFalse(relay.is_alive(), "relay must end at stdin EOF")
        self.assertTrue(channel.shutdown, "stdin EOF must shutdown_write the channel")

    def test_direct_mode_input_forwards_without_gate_or_output(self):
        """attach/direct-exec mode has no pre-attach window: with no gate the
        relay must forward immediately even though the channel has produced
        no output — a quiet remote command must not deadlock input."""
        helper = load_helper()
        raw = self.BlockingPipe()
        channel = self.RecordingChannel()
        relay = threading.Thread(
            target=helper.relay_stdin_to_channel,
            args=(io.BufferedReader(raw), channel),
            daemon=True,
        )
        relay.start()
        raw.push(b"echo direct-quiet-MARK\n")
        deadline = time.monotonic() + 2.0
        while time.monotonic() < deadline and not channel.sent:
            time.sleep(0.02)
        self.assertEqual(
            channel.sent, [b"echo direct-quiet-MARK\n"],
            f"input must forward with no gate even without remote output; sent: {channel.sent!r}",
        )
        raw.close_writer()
        relay.join(2.0)
        self.assertFalse(relay.is_alive())


class TmuxWrapTests(unittest.TestCase):
    def test_build_tmux_wrap_executes_original_once(self):
        helper = load_helper()
        wrap = helper.build_tmux_wrap("ao-1234abcd", "cd /repo && claude --with it's")
        self.assertTrue(wrap.startswith("tmux new-session -d -s ao-1234abcd"))
        self.assertIn("__AO_EXIT__", wrap)
        self.assertIn("tmux attach-session -t ao-1234abcd", wrap)
        # The original command runs exactly once, inside the detached session.
        self.assertEqual(wrap.count("claude"), 1)
        self.assertIn("sh -c", wrap)
        self.assertIn('printf', wrap)
        self.assertIn('"$?"', wrap)
        # The pane survives command exit so a later `query` can still read the
        # exit marker from the pane tail (otherwise the window is destroyed and
        # every post-exit query reports not_found).
        self.assertIn("\\; set-option -w remain-on-exit on", wrap)
        # The command body reaches the wrap verbatim; apostrophe safety is
        # pinned on shell_quote itself (the outer quoting re-escapes the inner
        # quotes, so the once-escaped form cannot appear literally).
        self.assertIn("cd /repo && claude --with it", wrap)
        self.assertEqual(helper.shell_quote("it's"), "'it'\\''s'")

    def test_parse_exit_marker(self):
        helper = load_helper()
        self.assertEqual(helper.parse_exit_marker("x\n__AO_EXIT__0__"), 0)
        self.assertEqual(helper.parse_exit_marker("step\n__AO_EXIT__137__\nmore"), 137)
        self.assertIsNone(helper.parse_exit_marker("no marker here"))
        self.assertIsNone(helper.parse_exit_marker(""))


class QueryReportTests(unittest.TestCase):
    def test_query_report_json_shape(self):
        helper = load_helper()
        report = json.loads(helper.build_query_report("exited", 3, "tail text"))
        self.assertEqual(report["schema"], "ao-session-query/1")
        self.assertEqual(report["state"], "exited")
        self.assertEqual(report["exit_code"], 3)
        self.assertEqual(report["tail"], "tail text")

        report = json.loads(helper.build_query_report("running", None, "still going"))
        self.assertEqual(report["state"], "running")
        self.assertIsNone(report["exit_code"])

        report = json.loads(helper.build_query_report("not_found", None, ""))
        self.assertEqual(report["state"], "not_found")
        self.assertIsNone(report["exit_code"])

        report = json.loads(helper.build_query_report("unknown", None, "", "no reattach capability"))
        self.assertEqual(report["state"], "unknown")
        self.assertEqual(report["reason"], "no reattach capability")


class CommandGateTests(unittest.TestCase):
    """Task 6: attach/query frames carry no command text (the ledger stores a
    digest only, so restored entries cannot reconstruct it); only `new` runs
    one."""

    def test_command_required_only_for_new(self):
        helper = load_helper()
        self.assertEqual(helper.resolve_command({"command": "cd /repo && claude"}, "new"), "cd /repo && claude")
        self.assertEqual(helper.resolve_command({}, "attach"), "")
        self.assertEqual(helper.resolve_command({}, "query"), "")
        self.assertEqual(helper.resolve_command({"command": "cd /repo"}, "attach"), "cd /repo")
        with self.assertRaises(ValueError):
            helper.resolve_command({}, "new")
        with self.assertRaises(ValueError):
            helper.resolve_command({"command": "a\nb"}, "new")


class TmuxWrapDrainTests(unittest.TestCase):
    """Real-Worker finding (2026-12-24, phase A 1/10): a tmux pane exiting
    immediately after its final output can race the server's PTY drain — the
    diff tail and `__AO_EXIT__` marker never reached the attached client nor
    the pane content, so the manager's done gate parked the run `unknown`
    though the command exited 0. The wrap must keep the pane alive a beat
    after the marker so the tail is flushed before pane death."""

    def test_wrap_drains_after_exit_marker(self):
        helper = load_helper()
        wrap = helper.build_tmux_wrap("ao-1234abcd", "cd /repo && task")
        marker_printf = 'printf "\\n__AO_EXIT__%s__" "$?"'
        self.assertIn(marker_printf, wrap)
        marker_at = wrap.index(marker_printf)
        after = wrap[marker_at + len(marker_printf):]
        # The drain beat follows the marker inside the pane command; the pane
        # may not die before the tail reached the attached client.
        self.assertTrue(after.lstrip().startswith("; sleep 0.3"), f"no drain beat after marker: {after[:40]!r}")

    def test_wrap_drain_beats_user_command_once(self):
        helper = load_helper()
        wrap = helper.build_tmux_wrap("ao-1234abcd", "task && sleep 4")
        self.assertEqual(wrap.count("sleep 0.3"), 1)


class ProbePaneStatusTests(unittest.TestCase):
    """Real-Worker finding (2026-12-24): `remain-on-exit` keeps the dead pane's
    attach client alive, so the relay channel never reports an exit status and
    the manager holds the session in `running` forever (10/10 acceptance
    sessions hung after the command finished in ~4s). The helper must watch
    the pane itself: `tmux list-panes -F '#{pane_dead} #{pane_dead_status}'`
    is tmux's ground truth for command completion and carries the real exit
    status, so the watcher is immune to a marker-looking diff body.
    """

    def setUp(self):
        self.helper = load_helper()
        self._orig_exec_output = self.helper._exec_output

    def tearDown(self):
        self.helper._exec_output = self._orig_exec_output

    def patch_exec(self, responder):
        self.helper._exec_output = responder

    def test_dead_pane_reports_tmux_exit_status(self):
        seen = []

        def responder(client, command):
            seen.append(command)
            return "1 0\n"

        self.patch_exec(responder)
        self.assertEqual(self.helper.probe_pane_status(None, "ao-1234abcd"), 0)
        self.assertTrue(any("list-panes" in c and "ao-1234abcd" in c for c in seen))
        self.assertTrue(any("pane_dead_status" in c for c in seen))

    def test_dead_pane_reports_nonzero_exit_status(self):
        self.patch_exec(lambda client, command: "1 137\n")
        self.assertEqual(self.helper.probe_pane_status(None, "ao-1234abcd"), 137)

    def test_alive_pane_returns_none(self):
        self.patch_exec(lambda client, command: "0 \n")
        self.assertIsNone(self.helper.probe_pane_status(None, "ao-1234abcd"))

    def test_probe_failure_returns_none(self):
        def responder(client, command):
            raise OSError("transport gone")

        self.patch_exec(responder)
        self.assertIsNone(self.helper.probe_pane_status(None, "ao-1234abcd"))

    def test_dead_pane_without_status_falls_back_to_marker(self):
        def responder(client, command):
            if "list-panes" in command:
                return "1 \n"
            return "step output\n__AO_EXIT__3__\n"

        self.patch_exec(responder)
        self.assertEqual(self.helper.probe_pane_status(None, "ao-1234abcd"), 3)

    def test_dead_pane_unknown_status_without_marker_maps_to_one(self):
        def responder(client, command):
            if "list-panes" in command:
                return "1 \n"
            return "tail without marker"

        self.patch_exec(responder)
        self.assertEqual(self.helper.probe_pane_status(None, "ao-1234abcd"), 1)


class WatchPaneDeathTests(unittest.TestCase):
    """The watcher polls the pane and exits the process with the pane's exit
    status once the command dies; while the pane is alive it keeps polling,
    and probe errors never kill the watch.
    """

    def setUp(self):
        self.helper = load_helper()
        self._orig_probe = self.helper.probe_pane_status
        self._orig_sleep = self.helper.time.sleep

    def tearDown(self):
        self.helper.probe_pane_status = self._orig_probe
        self.helper.time.sleep = self._orig_sleep

    def bounded_sleep(self, limit):
        calls = []

        def fake_sleep(interval):
            calls.append(interval)
            if len(calls) >= limit:
                raise KeyboardInterrupt()

        self.helper.time.sleep = fake_sleep
        return calls

    def test_watcher_exits_with_pane_status_once_dead(self):
        answers = [None, None, 7]
        self.helper.probe_pane_status = lambda client, sid: answers.pop(0)
        exits = []
        self.bounded_sleep(10)
        self.helper.watch_pane_death(None, "ao-1234abcd", interval=0.01, exit_fn=exits.append)
        self.assertEqual(exits, [7])

    def test_watcher_keeps_polling_while_alive(self):
        self.helper.probe_pane_status = lambda client, sid: None
        exits = []
        calls = self.bounded_sleep(6)
        with self.assertRaises(KeyboardInterrupt):
            self.helper.watch_pane_death(None, "ao-1234abcd", interval=0.02, exit_fn=exits.append)
        self.assertEqual(exits, [])
        self.assertEqual(len(calls), 6)
        self.assertTrue(all(value == 0.02 for value in calls))

    def test_watcher_survives_probe_errors(self):
        failures = []

        def failing_probe(client, sid):
            failures.append(sid)
            raise OSError("probe failed")

        self.helper.probe_pane_status = failing_probe
        exits = []
        self.bounded_sleep(3)
        with self.assertRaises(KeyboardInterrupt):
            self.helper.watch_pane_death(None, "ao-1234abcd", interval=0.01, exit_fn=exits.append)
        self.assertEqual(exits, [])
        self.assertEqual(len(failures), 3)


class PaneWatcherWiringTests(unittest.TestCase):
    """`_relay_pty` arms the watcher only for tmux-backed relays (the wrap in
    `new` mode and the attach command in `attach` mode); the direct-PTY
    fallback needs none because its channel ends with the command.
    """

    def setUp(self):
        self.helper = load_helper()
        self._orig_probe = self.helper.probe_pane_status

    def tearDown(self):
        self.helper.probe_pane_status = self._orig_probe

    def test_arm_starts_daemon_watcher_for_session(self):
        seen = []

        def probe(client, sid):
            seen.append(sid)
            return None

        self.helper.probe_pane_status = probe
        thread = self.helper._arm_pane_watcher(None, "ao-abcd1234", interval=3600.0)
        self.assertIsNotNone(thread)
        self.assertTrue(thread.daemon)
        self.assertTrue(thread.is_alive())
        deadline = time.monotonic() + 2.0
        while not seen and time.monotonic() < deadline:
            time.sleep(0.01)
        self.assertEqual(seen, ["ao-abcd1234"])

    def test_arm_without_session_returns_none(self):
        self.assertIsNone(self.helper._arm_pane_watcher(None, None))


if __name__ == "__main__":
    unittest.main()
