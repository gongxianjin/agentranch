"""Task 5: helper protocol v2 — pure protocol unit tests, no SSH connection.

Covers frame schema v2 admission, the tmux wrap command, the exit-marker
parser and the query-report JSON shape. The helper module is loaded by path
following the established tools-helper test convention (no sys.path games).
"""

import importlib.util
import json
import pathlib
import struct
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


if __name__ == "__main__":
    unittest.main()
