"""Regression tests for project-closure startup failures."""
from __future__ import annotations

import contextlib
import importlib.util
import json
import types
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
DRIVER = ROOT / "tools" / "live_project_closure.py"


def load_driver():
    spec = importlib.util.spec_from_file_location("live_project_closure_lifecycle", DRIVER)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_missing_secret_frame_writes_diagnostic_result_in_fresh_evidence(tmp_path):
    driver = load_driver()
    evidence = tmp_path / "project-closure"

    @contextlib.contextmanager
    def missing_secrets():
        raise driver.ClosureCheckError("framed_gateway_secrets_required")
        yield  # pragma: no cover

    result = driver.run_project_closure(
        evidence,
        missing_secrets,
        lambda *_args: None,
        lambda *_args: None,
        lambda *_args: None,
        lambda *_args: None,
    )

    assert result["status"] == "BLOCKED_OR_FAILED"
    assert result["failed_stage"] == "credential_acquire"
    assert result["error_type"] == "ClosureCheckError"
    assert result["failure_reason"] == "framed_gateway_secrets_required"
    assert (evidence / "result.json").is_file()


def test_remote_endpoint_missing_is_converted_to_safe_reason_code():
    driver = load_driver()

    class MissingSftp:
        def open(self, _path, _mode):
            raise FileNotFoundError("private remote path detail")

    try:
        driver.read_remote_endpoint(MissingSftp(), "/remote/model-endpoint.json")
    except driver.ClosureCheckError as exc:
        assert str(exc) == "remote_model_endpoint_missing"
    else:
        raise AssertionError("missing remote endpoint must be a safe closure reason")


def test_remote_prepare_missing_endpoint_reason_is_preserved_without_secret_text(tmp_path):
    driver = load_driver()
    evidence = tmp_path / "project-closure"

    @contextlib.contextmanager
    def secrets():
        yield b"root-password", b"token-bytes"

    def missing_endpoint(_secrets, _evidence):
        raise driver.ClosureCheckError("remote_model_endpoint_missing")

    result = driver.run_project_closure(
        evidence,
        secrets,
        missing_endpoint,
        lambda *_args: None,
        lambda *_args: None,
        lambda *_args: None,
    )

    assert result["failed_stage"] == "remote_prepare"
    assert result["error_type"] == "ClosureCheckError"
    assert result["failure_reason"] == "remote_model_endpoint_missing"
    assert "key-bytes" not in json.dumps(result)
    assert "token-bytes" not in json.dumps(result)


def test_resume_requires_an_existing_evidence_directory(tmp_path):
    """--resume continues an interrupted run; it never invents one."""
    driver = load_driver()
    missing = tmp_path / "absent"

    @contextlib.contextmanager
    def secrets():
        raise AssertionError("resume must fail before credentials are read")
        yield  # pragma: no cover

    try:
        driver.run_project_closure(
            missing, secrets, lambda *_args: None, lambda *_args: None,
            lambda *_args: None, lambda *_args: None, resume=True)
    except driver.ClosureCheckError as exc:
        assert str(exc) == "resume_evidence_missing"
    else:
        raise AssertionError("resume without an evidence directory must be refused")
    assert not missing.exists()


def test_resume_after_dispatch_continues_without_new_gui_input_and_keeps_prior_evidence(tmp_path):
    """Interrupt after the dispatch is recorded, then resume: no GUI input is
    repeated, the remaining stages run, and the interrupted run's result file
    stays byte-identical next to the resumed one."""
    driver = load_driver()
    root = tmp_path / "project-closure"
    root.mkdir()
    state_root = root / "manager-state"
    state_root.mkdir()
    (root / "result.json").write_text('{"status": "BLOCKED_OR_FAILED"}', encoding="utf-8")
    (state_root / "manager-diag.log").write_text(
        "1794520391\tgateway_configured\tworker=B artifact=9138e82e\n"
        "1794520491\tdispatch_result\trun_id=run-1 status=done project=doc-project\n"
        "1794520491\tartifact_materialized\trun_id=run-1 files=4\n",
        encoding="utf-8")
    seen = {}

    @contextlib.contextmanager
    def secrets():
        yield (b"root-secret-value", b"model-token-value")

    @contextlib.contextmanager
    def manager(_secrets, _prepared, evidence):
        yield {"evidence": evidence, "state_root": state_root}

    def dispatch(session):
        seen["resume"] = session.get("resume")
        session["dispatch_state"] = "ALREADY_RECORDED"

    result = driver.run_project_closure(
        root, secrets, lambda _secrets, _evidence: {}, manager, dispatch,
        lambda _session: {"status": "PASS_PROJECT_STORE_ADMISSION", "run_id": "run-1", "used_slots": 0},
        resume=True)

    assert result["status"] == "PASS_MANAGER_PROJECT_CLOSURE", result
    assert result["dispatch"] == "ALREADY_RECORDED"
    assert seen["resume"] is True
    assert json.loads((root / "result.json").read_text(encoding="utf-8"))["status"] == "BLOCKED_OR_FAILED"
    resumed = json.loads((root / "result-resume-1.json").read_text(encoding="utf-8"))
    assert resumed["status"] == "PASS_MANAGER_PROJECT_CLOSURE"


DIAG = (
    "1794520391\tgateway_configured\tworker=B artifact=9138e82e\n"
    "1794520491\tdispatch_result\trun_id=run-1 status=done project=doc-project\n"
    "1794520491\tartifact_materialized\trun_id=run-1 files=4\n")


def _page_phase_driver(root, on_close=None):
    """Collaborators for a fresh (non-resume) run. A fresh run refuses an
    evidence directory that already exists, so everything the Manager
    produces (its state dir and diag log) is written while it "runs"."""
    @contextlib.contextmanager
    def secrets():
        yield (b"root-secret-value", b"model-token-value")

    @contextlib.contextmanager
    def manager(_secrets, _prepared, evidence):
        state_root = evidence / "manager-state"
        state_root.mkdir()
        (state_root / "manager-diag.log").write_text(DIAG, encoding="utf-8")
        yield {"evidence": evidence, "state_root": state_root}
        if on_close is not None:
            on_close()

    admitted = {"status": "PASS_PROJECT_STORE_ADMISSION", "run_id": "run-1", "used_slots": 0}
    return (root, secrets, lambda _secrets, _evidence: {}, manager,
            lambda _s: admitted)


def test_page_actions_run_after_admission_and_before_the_manager_closes(tmp_path):
    """The type/scroll/click follow-ups belong to the page the run produced,
    so they run after the store admission and before the Manager is closed.
    Their order in the stage log is the contract."""
    driver = load_driver()
    stages = []
    collaborators = _page_phase_driver(tmp_path / "project-closure", on_close=lambda: stages.append("manager_close"))

    def dispatch(_session):
        stages.append("dispatch")

    def page(_session):
        stages.append("page")
        return "FINISHED"

    def verify(_session):
        stages.append("verify")
        return {"status": "PASS_PROJECT_STORE_ADMISSION", "run_id": "run-1", "used_slots": 0}

    root, secrets, prepare, manager, _admitted = collaborators
    result = driver.run_project_closure(root, secrets, prepare, manager, dispatch, verify, page=page)

    assert result["status"] == "PASS_MANAGER_PROJECT_CLOSURE", result
    assert stages == ["dispatch", "verify", "page", "manager_close"]
    assert result["page"] == "DONE"


def test_incomplete_page_is_not_reported_done(tmp_path):
    driver = load_driver()
    root, secrets, prepare, manager, admitted = _page_phase_driver(tmp_path / "project-closure")
    result = driver.run_project_closure(
        root, secrets, prepare, manager, lambda _s: None, admitted, page=lambda _s: None)
    assert result["status"] == "BLOCKED_OR_FAILED"
    assert result["failed_stage"] == "manager_page"
    assert result["page"] == "NOT_RUN"


def test_a_failed_page_action_is_a_named_stage_failure(tmp_path):
    driver = load_driver()
    root, secrets, prepare, manager, admitted = _page_phase_driver(tmp_path / "project-closure")

    def page(_session):
        raise driver.ClosureCheckError("type_text_secret_forbidden")

    result = driver.run_project_closure(
        root, secrets, prepare, manager, lambda _s: None, admitted, page=page)

    assert result["status"] == "BLOCKED_OR_FAILED"
    assert result["failed_stage"] == "manager_page"
    assert result["failure_reason"] == "type_text_secret_forbidden"
    # The dispatch itself is already recorded; a failure later never rewrites it.
    assert result["dispatch"] == "GUI_INPUT_SENT"


def test_resume_after_a_page_failure_finishes_without_repeating_applied_input(tmp_path):
    """Acceptance for --resume: the run is interrupted in the page phase
    (after the dispatch and the admission are recorded). Resuming sends only
    the commands that have no result, never the dispatch again, and keeps the
    interrupted attempt's result file untouched."""
    driver = load_driver()
    root = tmp_path / "project-closure"
    root.mkdir()
    controls = root / "controls"
    controls.mkdir()
    (controls / "command-0001.json").write_text(json.dumps({"action": "dispatch", "x": 10, "y": 20}), encoding="utf-8")
    (root / "command-0001-result.json").write_text(json.dumps({"action": "dispatch"}), encoding="utf-8")
    (controls / "command-0002.json").write_text(json.dumps({"action": "type-text", "text": "applied-before"}), encoding="utf-8")
    (root / "command-0002-result.json").write_text(json.dumps({"action": "type-text"}), encoding="utf-8")
    (controls / "command-0003.json").write_text(json.dumps({"action": "click-at", "x": 7, "y": 8}), encoding="utf-8")
    (controls / "command-0004.json").write_text(json.dumps({"action": "finish"}), encoding="utf-8")
    (root / "result.json").write_text('{"status": "BLOCKED_OR_FAILED"}', encoding="utf-8")
    state_root = root / "manager-state"
    state_root.mkdir()
    (state_root / "manager-diag.log").write_text(DIAG, encoding="utf-8")
    sent = []

    @contextlib.contextmanager
    def secrets():
        yield (b"root-secret-value", b"model-token-value")

    @contextlib.contextmanager
    def manager(_secrets, _prepared, evidence):
        # The store already records the dispatch, as it would after the
        # interrupted attempt.
        import sqlite3
        database = evidence / "manager-state" / "controller.sqlite"
        connection = sqlite3.connect(database)
        connection.execute("CREATE TABLE runs(seq INTEGER PRIMARY KEY AUTOINCREMENT,id TEXT,body TEXT NOT NULL,"
                           "status TEXT NOT NULL,attempt INTEGER NOT NULL)")
        connection.execute("INSERT INTO runs(id,body,status,attempt) VALUES('run-1','{}','done',1)")
        connection.commit()
        connection.close()
        yield {
            "evidence": evidence, "state_root": state_root,
            "before_outputs": set(), "gateway": None, "database": database,
            "document": tmp_path / "design.md", "document_sha256": "d",
            "root_password": b"root", "model_token": b"token",
            "process": type("Process", (), {"pid": 1, "poll": lambda self: None})(),
            "hwnd": 1,
            "ui": type("UI", (), {
                "RECT": lambda self: type("Rect", (), {"left": 0, "top": 0, "right": 800, "bottom": 600})(),
                "user": type("User", (), {"GetWindowRect": lambda self, hwnd, rect: 1})(),
                "ctypes": __import__("types").SimpleNamespace(byref=lambda value: None),
                "click": lambda self, hwnd, pid, x, y: sent.append(("click", x, y)),
                "unicode_type": lambda self, hwnd, pid, text: sent.append(("type", text)),
                "hotkey_ctrl_a": lambda self, hwnd, pid: None,
                "capture": lambda self, hwnd, pid, destination: str(destination),
            })(),
        }

    driver.wait_for_owned_foreground_robust = lambda *args, **kwargs: True
    result = driver.run_project_closure(
        root, secrets, lambda _secrets, _evidence: {}, manager, driver.drive_manager,
        lambda _session: {"status": "PASS_PROJECT_STORE_ADMISSION", "run_id": "run-1", "used_slots": 0},
        page=lambda session: driver.drive_after_dispatch(session, control_timeout=0.05),
        resume=True)

    assert result["status"] == "PASS_MANAGER_PROJECT_CLOSURE", result
    assert result["dispatch"] == "ALREADY_RECORDED"
    assert result["page"] == "DONE"
    # Only the unapplied command was sent; neither the dispatch nor the
    # already-applied page input was repeated.
    assert sent == [("click", 7, 8)]
    assert json.loads((root / "result.json").read_text(encoding="utf-8"))["status"] == "BLOCKED_OR_FAILED"
    assert json.loads((root / "result-resume-1.json").read_text(encoding="utf-8"))["status"] == "PASS_MANAGER_PROJECT_CLOSURE"


class TestManagerSessionResume:
    """T6: --resume reopens the owned Manager inside an evidence directory
    that already holds the interrupted attempt's files."""

    def _driver(self, tmp_path, monkeypatch, evidence):
        driver = load_driver()
        monkeypatch.setattr(driver.os, "name", "nt")
        captures = []

        ui = types.SimpleNamespace(
            user=types.SimpleNamespace(SetProcessDpiAwarenessContext=lambda value: None),
            ctypes=types.SimpleNamespace(c_void_p=lambda value: value),
            capture=lambda hwnd, pid, destination: (
                captures.append(Path(destination).name), Path(destination).write_bytes(b"png")),
            click=lambda *args: None)
        monkeypatch.setattr(driver, "load_module", lambda path, name: ui)
        monkeypatch.setattr(driver, "find_manager_window", lambda ui, pid: 77)
        monkeypatch.setattr(driver, "close_manager_owned", lambda ui, process, hwnd, evidence, state_root: None)

        class Process:
            pid = 4242

            def poll(self):
                return None

        monkeypatch.setattr(driver.subprocess, "Popen", lambda *args, **kwargs: Process())
        return driver, captures

    def test_resume_reopens_the_manager_without_overwriting_earlier_evidence(self, tmp_path, monkeypatch):
        driver, captures = self._driver(tmp_path, monkeypatch, tmp_path)
        (tmp_path / "manager.stdout.log").write_bytes(b"first-attempt-stdout")
        (tmp_path / "manager.stderr.log").write_bytes(b"first-attempt-stderr")
        (tmp_path / "window-initial.png").write_bytes(b"first-attempt-image")
        (tmp_path / "manager-window.json").write_text('{"pid": 1}', encoding="utf-8")
        prepared = {"package": tmp_path, "document": tmp_path / "design.md"}

        with driver.manager_session((b"root", b"token"), prepared, tmp_path, resume=True) as session:
            assert session["process"].pid == 4242

        assert (tmp_path / "manager.stdout.log").read_bytes() == b"first-attempt-stdout"
        assert (tmp_path / "manager.stderr.log").read_bytes() == b"first-attempt-stderr"
        assert (tmp_path / "window-initial.png").read_bytes() == b"first-attempt-image"
        assert (tmp_path / "manager-window.json").read_text(encoding="utf-8") == '{"pid": 1}'
        window = json.loads((tmp_path / "manager-window-resume-1.json").read_text(encoding="utf-8"))
        assert window["resumed"] is True
        assert window["pid"] == 4242
        assert any(name.startswith("window-initial") and name != "window-initial.png" for name in captures)

    def test_a_fresh_run_still_refuses_an_evidence_directory_in_use(self, tmp_path, monkeypatch):
        driver, _captures = self._driver(tmp_path, monkeypatch, tmp_path)
        (tmp_path / "manager.stdout.log").write_bytes(b"earlier")
        prepared = {"package": tmp_path, "document": tmp_path / "design.md"}

        try:
            with driver.manager_session((b"root", b"token"), prepared, tmp_path):
                raise AssertionError("a fresh session must not open over existing logs")
        except FileExistsError:
            pass
        assert (tmp_path / "manager.stdout.log").read_bytes() == b"earlier"


def _make_project_db(path, template, status):
    import sqlite3
    conn = sqlite3.connect(path)
    conn.execute("CREATE TABLE runs (id TEXT PRIMARY KEY, body TEXT NOT NULL, status TEXT NOT NULL)")
    body = json.dumps({"id": "run-t6", "template": template, "status": status, "attempt": 1, "epoch": "e", "session": None, "detail": {}})
    conn.execute("INSERT INTO runs VALUES (?,?,?)", ("run-t6", body, status))
    conn.commit()
    conn.close()


def test_recover_unknown_run_ignores_a_done_run(tmp_path):
    """T6 auto-takeover only fires for an `unknown` project run; a `done` run is
    left alone (returns None, attempts nothing)."""
    driver = load_driver()
    db = tmp_path / "controller.sqlite"
    _make_project_db(db, "project-work-v1", "done")
    session = {"database": db, "evidence": tmp_path, "package": tmp_path, "gateway_path": tmp_path / "gateway.json"}
    assert driver._recover_unknown_run(session) is None


def test_recover_unknown_run_does_not_fabricate_without_the_ssh_key(tmp_path):
    """T6: when the run is `unknown` but the generated gateway has no persisted
    SSH key (i.e. the operator did not re-authenticate), recovery must NOT invent
    success -- it returns None and leaves the run unknown for the admission poll
    to report."""
    driver = load_driver()
    db = tmp_path / "controller.sqlite"
    _make_project_db(db, "project-work-v1", "unknown")
    gateway = tmp_path / "gateway.json"
    gateway.write_text(json.dumps({"identity_file": str(tmp_path / "absent-key")}), encoding="utf-8")
    session = {"database": db, "evidence": tmp_path, "package": tmp_path, "gateway_path": gateway}
    result = driver._recover_unknown_run(session)
    assert result is None
    # And the run is still unknown: nothing was changed behind the operator's back.
    import sqlite3
    status = sqlite3.connect(db).execute("SELECT status FROM runs WHERE id='run-t6'").fetchone()[0]
    assert status == "unknown"
