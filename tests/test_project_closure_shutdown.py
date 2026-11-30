"""Real Manager context/evidence; only Win32 and child process boundaries simulated."""
import importlib.util
import json
from pathlib import Path
import subprocess
from types import SimpleNamespace

import pytest

ROOT = Path(__file__).resolve().parents[1]


class Child:
    pid = 4242

    def __init__(self, *, exited=None, wait_code=0, timeout=False):
        self.exited = exited
        self.wait_code = wait_code
        self.timeout = timeout
        self.forces = []
        self.waits = []

    def poll(self):
        return self.exited

    def wait(self, timeout):
        self.waits.append(timeout)
        if self.timeout and not self.forces:
            raise subprocess.TimeoutExpired("synthetic-manager", timeout)
        self.exited = -15 if self.forces else self.wait_code
        return self.exited

    def terminate(self):
        self.forces.append("terminate")

    def kill(self):
        self.forces.append("kill")


def write_status(root, **fields):
    """Write the Manager's own close-path record where it really lives."""
    state = root / "manager-state"
    state.mkdir(parents=True, exist_ok=True)
    record = {"schema": "manager-exit-status/1", "state": "OPEN", "reason": None,
              "exit_code": None, "unfinished": 0, "pending": 0, "pid": 4242,
              "updated_at": 1_700_000_000}
    record.update(fields)
    (state / "manager-exit-status.json").write_text(json.dumps(record))


def exercise(monkeypatch, tmp_path, child, *, owner=4242, post=1, missing=False, status=None, raw_status=None):
    if status is not None:
        write_status(tmp_path, **status)
    if raw_status is not None:
        (tmp_path / "manager-state").mkdir(parents=True, exist_ok=True)
        (tmp_path / "manager-state" / "manager-exit-status.json").write_text(raw_status)
    spec = importlib.util.spec_from_file_location("shutdown_driver", ROOT / "tools/live_project_closure.py")
    driver = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(driver)
    messages = []
    monkeypatch.setattr(driver, "os", SimpleNamespace(name="nt", environ=driver.os.environ))

    def post_message(*args):
        messages.append(args)
        return post

    ui = SimpleNamespace(
        ctypes=SimpleNamespace(c_void_p=lambda n: n),
        user=SimpleNamespace(SetProcessDpiAwarenessContext=lambda _: None, PostMessageW=post_message),
        WM_CLOSE=16, owned_pid=lambda _: owner, capture=lambda *args: {"owned": True},
    )
    monkeypatch.setattr(driver, "load_module", lambda *args: ui)
    monkeypatch.setattr(driver.subprocess, "Popen", lambda *args, **kw: child)
    monkeypatch.setattr(driver, "find_manager_window", lambda *args: None if missing else 1234)
    caught = None
    try:
        with driver.manager_session((b"synthetic-root", b"synthetic-token"),
                {"package": tmp_path, "document": tmp_path / "design.md"}, tmp_path):
            pass
    except driver.ClosureCheckError as exc:
        caught = exc
    record = json.loads((tmp_path / "manager-exit.json").read_text())
    return record, caught, messages


def test_owned_normal_close_records_direct_wait_zero(monkeypatch, tmp_path):
    child = Child()
    record, error, messages = exercise(monkeypatch, tmp_path, child)
    assert error is None
    assert messages == [(1234, 16, 0, 0)]
    assert child.forces == []
    assert child.waits == [15]
    assert record["exit_code"] == 0
    assert record["windows_manager_wait_completed"] is True
    assert record["forced_owned_child_terminate"] is False


def test_already_exited_child_never_receives_close(monkeypatch, tmp_path):
    child = Child(exited=0)
    record, error, messages = exercise(monkeypatch, tmp_path, child)
    assert error is None
    assert messages == []
    assert child.waits == [15]
    assert record["exit_code"] == 0
    assert record["windows_manager_wait_completed"] is True


@pytest.mark.parametrize("owner,post,missing,expected_messages", [
    (4242, 1, False, [(1234, 16, 0, 0)]),
    (9999, 1, False, []),
    (4242, 0, False, [(1234, 16, 0, 0)]),
    (4242, 1, True, []),
])
def test_timeout_never_forces_or_invents_exit(monkeypatch, tmp_path, owner, post, missing, expected_messages):
    child = Child(timeout=True)
    record, error, messages = exercise(monkeypatch, tmp_path, child, owner=owner, post=post, missing=missing)
    assert child.forces == []
    assert child.waits == [15]
    assert messages == expected_messages
    assert error is not None
    assert str(error) == "manager_shutdown_timeout"
    assert record["exit_code"] is None
    assert record["windows_manager_wait_completed"] is False
    assert record["forced_owned_child_terminate"] is False
    assert record["process_disposition"] == "LEFT_OWNED_PROCESS_UNTERMINATED"


def test_failed_close_message_is_not_claimed_delivered(monkeypatch, tmp_path):
    record, error, _ = exercise(monkeypatch, tmp_path, Child(), post=0)
    # The child may exit independently; observed wait0 remains valid, delivery does not.
    assert error is None
    assert record.get("close_request") == "POST_FAILED"
    assert record["exit_code"] == 0
    assert record["windows_manager_wait_completed"] is True


def test_nonzero_exit_remains_failure_without_force(monkeypatch, tmp_path):
    child = Child(wait_code=7)
    record, error, _ = exercise(monkeypatch, tmp_path, child)
    assert str(error) == "manager_shutdown_failed"
    assert child.forces == []
    assert record["exit_code"] == 7
    assert record["windows_manager_wait_completed"] is True
    assert record["manager_exit_status"] == "UNRECORDED", "no record must not be invented"
    assert record["close_observability"] == "UNRECORDED"


def test_a_visible_confirmation_dialog_is_recorded_as_close_confirm_pending(monkeypatch, tmp_path):
    child = Child(timeout=True)
    record, error, _ = exercise(monkeypatch, tmp_path, child,
                                status={"state": "CLOSE_CONFIRM_PENDING", "pending": 1})
    assert child.forces == []
    assert str(error) == "manager_close_confirmation_pending", \
        "a waiting confirmation dialog is not a blanket shutdown timeout"
    assert record["close_observability"] == "CLOSE_CONFIRM_PENDING"
    assert record["manager_exit_status"]["state"] == "CLOSE_CONFIRM_PENDING"
    assert record["manager_exit_status"]["pending"] == 1
    assert record["exit_code"] is None, "a live process has no exit code to report"
    assert record["process_disposition"] == "LEFT_OWNED_PROCESS_UNTERMINATED"


def test_a_shutdown_that_hangs_still_reports_a_timeout(monkeypatch, tmp_path):
    # Closing was confirmed and started, but the process did not exit: this is
    # a real shutdown hang, not an unanswered confirmation.
    child = Child(timeout=True)
    record, error, _ = exercise(monkeypatch, tmp_path, child,
                                status={"state": "CLOSING", "reason": "NORMAL"})
    assert str(error) == "manager_shutdown_timeout"
    assert record["close_observability"] == "CLOSING"


def test_stale_or_unreadable_records_are_unrecorded(monkeypatch, tmp_path):
    stale = tmp_path / "stale"
    stale.mkdir()
    record, error, _ = exercise(monkeypatch, stale, Child(timeout=True),
                                status={"state": "CLOSE_CONFIRM_PENDING", "pid": 999})
    assert str(error) == "manager_shutdown_timeout", "another pid's record is not this window's evidence"
    assert record["manager_exit_status"] == "UNRECORDED"
    assert record["close_observability"] == "UNRECORDED"

    broken = tmp_path / "broken"
    broken.mkdir()
    record, error, _ = exercise(monkeypatch, broken, Child(timeout=True), raw_status="not json")
    assert str(error) == "manager_shutdown_timeout"
    assert record["manager_exit_status"] == "UNRECORDED"


def test_a_normal_close_reads_back_the_managers_own_record(monkeypatch, tmp_path):
    record, error, _ = exercise(monkeypatch, tmp_path, Child(),
                                status={"state": "CLOSED", "reason": "NORMAL", "exit_code": 0})
    assert error is None
    assert record["exit_code"] == 0
    assert record["close_observability"] == "CLOSED"
    assert record["manager_exit_status"]["reason"] == "NORMAL"


def test_a_record_contradicting_the_observed_zero_exit_is_refused(monkeypatch, tmp_path):
    record, error, _ = exercise(monkeypatch, tmp_path, Child(),
                                status={"state": "CLOSED", "exit_code": 3})
    assert str(error) == "manager_exit_status_mismatch", \
        "the OS wait is authoritative; a disagreeing record is a defect"
    assert record["exit_code"] == 0
    assert record["manager_exit_status"]["exit_code"] == 3
