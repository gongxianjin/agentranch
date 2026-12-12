"""Harness tests for tools/live_project_closure.py (project-work closure).

None of these fixtures are cross-host evidence. They pin the acceptance
checker's artifact contract, which is driven by the design document rather
than by one particular document's selector names (T4):

- A document that declares stable selectors as bracketed attribute
  selectors ("[data-search-input]") makes them required; each may be
  satisfied by the static index.html text or by a referenced JavaScript
  file, either as an HTML string literal ("data-card") or through the DOM
  dataset API (dataset.card, camelCase).
- A document that declares none requires a self-contained static page
  instead: index.html present, every href/src resolving to a local package
  file, at least one stylesheet and one script, and no external URL.

Regressions this file pins:

- the checker used to demand every marker in index.html text, so a
  compliant artifact whose renderer writes attributes via dataset.* was
  rejected with stable_selector_missing:data-card (run ea3aed16).
"""
from __future__ import annotations

import contextlib
import hashlib
import importlib.util
import io
import json
import sqlite3
import tempfile
import time
import types
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DRIVER = ROOT / "tools" / "live_project_closure.py"

# One design document that declares the four selectors of the 2026-11 run.
DECLARED = ("结果：[data-search-input]、[data-category-list]、[data-results-list]、"
            "[data-card][data-id=\"1\"]。")
# One that declares nothing: the page layout is described in prose only.
PLAIN = "# 设计文档\n成都遛娃小工具：输入关键词，按分类筛选，展示结果卡片。"


def load_driver():
    spec = importlib.util.spec_from_file_location("live_project_closure", DRIVER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _marker_page(body: str) -> tuple[bytes, str]:
    """Minimal artifact page satisfying the design contract outside markers."""
    html = (
        "<!doctype html><html><head><meta charset=\"utf-8\">"
        "<title>成都遛娃小工具</title></head><body>"
        "<input data-search-input><nav data-category-list></nav>"
        "<main data-results-list>" + body + "</main>"
        "<script src=\"js/app.js\"></script></body></html>"
    )
    return html.encode("utf-8"), "text/html"


def _seed_store(root: Path, files: dict, document: str = DECLARED) -> tuple[Path, str, str]:
    """Seed a passing project store (controller.sqlite) + artifact dir.

    Returns (database path, document sha256, run id). Mirrors the shape
    inspect_project_store requires: one done run, admitted owner,
    released assignment, model evidence, artifact package with sha256
    chain, artifact_dir annotation.
    """
    document = document.encode("utf-8")
    document_sha = hashlib.sha256(document).hexdigest()
    artifact_dir = root / "artifacts" / "run-1"
    artifact_dir.mkdir(parents=True)
    package_files = []
    for name, raw in files.items():
        target = artifact_dir / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(raw)
        package_files.append({"path": name, "size": len(raw),
                              "sha256": hashlib.sha256(raw).hexdigest(),
                              "content_hex": raw.hex()})
    report = {"schema": "native-project/1", "session": "s1",
              "document_sha256": document_sha,
              "model": {"model": "m", "request_sha256": "r" * 64,
                        "response_sha256": "p" * 64, "elapsed_ms": 1,
                        "status": 200}}
    run = {"id": "run-1", "attempt": 1, "template": "project-work-v1",
           "status": "done", "session": "s1",
           "detail": {"owner_admission": "admitted", "report": report,
                      "artifact": {"schema": "project-artifact-package/1",
                                   "document_sha256": document_sha,
                                   "files": package_files},
                      "artifact_dir": str(artifact_dir)}}
    database = root / "controller.sqlite"
    connection = sqlite3.connect(database)
    connection.executescript(
        "CREATE TABLE metadata(key TEXT PRIMARY KEY, value TEXT NOT NULL);"
        "CREATE TABLE runs(seq INTEGER PRIMARY KEY AUTOINCREMENT,id TEXT,body TEXT NOT NULL,status TEXT NOT NULL,attempt INTEGER NOT NULL);"
        "CREATE TABLE assignments(run TEXT NOT NULL,attempt INTEGER NOT NULL,node TEXT NOT NULL,address TEXT NOT NULL,released INTEGER NOT NULL);"
    )
    connection.execute("INSERT INTO metadata VALUES('deployment','deploy-1')")
    connection.execute("INSERT INTO runs(id,body,status,attempt) VALUES(?,?,?,?)",
                       (run["id"], json.dumps(run), "done", 1))
    connection.execute("INSERT INTO assignments VALUES('run-1',1,'B','addr',1)")
    connection.commit()
    connection.close()
    return database, document_sha, run["id"]


def _artifact_files(js_body: str, *, html_markers: bool = True) -> dict:
    html_raw, _ = _marker_page("" if html_markers else "")
    if not html_markers:
        # strip the mount markers to build the negative fixture
        html_raw = html_raw.replace(b"data-search-input", b"search-input")
        html_raw = html_raw.replace(b"data-category-list", b"category-list")
        html_raw = html_raw.replace(b"data-results-list", b"results-list")
    return {"index.html": html_raw, "js/app.js": js_body.encode("utf-8")}


def _generic_page() -> dict:
    """A self-contained static page that declares no selectors at all."""
    return {
        "index.html": (
            '<!doctype html><html><head><meta charset="utf-8">'
            '<link rel="stylesheet" href="css/site.css"></head><body>'
            '<main>成都遛娃小工具</main><script src="js/app.js"></script></body></html>'
        ).encode("utf-8"),
        "css/site.css": b"main{color:#333}",
        "js/app.js": b"document.title='ok';",
    }


class ArtifactContractTests(unittest.TestCase):
    def setUp(self):
        self.driver = load_driver()

    def admit(self, files: dict, document: str = DECLARED) -> dict:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            database, document_sha, _ = _seed_store(root, files, document=document)
            return self.driver.inspect_project_store(
                database, "deploy-1", "B", "a" * 64, document_sha, root,
                token=b"synthetic-token-not-in-fixtures", document_text=document)

    def test_plaintext_settings_match_without_allowing_secrets_in_other_state(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            path = root / "connection-settings.sqlite"
            password, token = b"fixture-password-value", b"fixture-token-value"
            session = {"state_root": root, "root_password": password, "model_token": token,
                       "host": "192.0.2.10", "root_user": "root",
                       "model_base_url": "https://example.invalid", "model": "fixture-model"}
            payload = {"schema": 2, "model": {"base_url": session["model_base_url"],
                       "model": session["model"], "api_key": token.decode()}, "workers": [{
                       "host": session["host"], "username": session["root_user"],
                       "password": password.decode()}]}
            with contextlib.closing(sqlite3.connect(path)) as db, db:
                db.execute("CREATE TABLE connection_settings (id INTEGER PRIMARY KEY, payload TEXT)")
                db.execute("INSERT INTO connection_settings VALUES (1, ?)", (json.dumps(payload),))
            self.driver.require_saved_connection_settings(session)
            self.assertEqual(self.driver.scan_state_for_token(root, token, exclude=path), [])
            unexpected = root / "controller.sqlite"
            unexpected.write_bytes(token)
            self.assertEqual(self.driver.scan_state_for_token(root, token, exclude=path), [str(unexpected)])
            session["root_password"] = b"incorrect-value"
            with self.assertRaisesRegex(self.driver.ClosureCheckError, "saved_worker_settings_mismatch"):
                self.driver.require_saved_connection_settings(session)

    # ---- declarations come from the document, not from hard-coded names ----

    def test_only_bracketed_attribute_selectors_are_declarations(self):
        text = "结果：[data-results-list]、[data-card][data-id=1]，另见 [data-id=\"x\"]"
        self.assertEqual(self.driver.declared_selectors(text), ["data-results-list", "data-card"])

    def test_dom_api_renderer_marker_is_accepted(self):
        """dataset.card (camelCase DOM API) satisfies [data-card]."""
        js = "var a=document.createElement('article');a.dataset.card='';a.dataset.id=x;"
        facts = self.admit(_artifact_files(js))
        self.assertEqual(facts.get("status"), "PASS_PROJECT_STORE_ADMISSION", facts)
        self.assertEqual(facts.get("artifact_contract"), "declared_selectors")
        self.assertEqual(facts.get("declared_selectors"),
                         ["data-search-input", "data-category-list", "data-results-list", "data-card"])

    def test_html_string_renderer_marker_is_accepted(self):
        """A literal 'data-card' string in the referenced js also satisfies it."""
        js = "list.innerHTML='<article data-card data-id=\"1\"></article>';"
        facts = self.admit(_artifact_files(js))
        self.assertEqual(facts.get("status"), "PASS_PROJECT_STORE_ADMISSION", facts)

    def test_missing_renderer_marker_is_still_rejected(self):
        """No marker anywhere (html or js) must stay NOT_ADMITTED."""
        js = "var a=document.createElement('article');a.className='card';"
        facts = self.admit(_artifact_files(js))
        self.assertEqual(facts.get("status"), "NOT_ADMITTED", facts)
        self.assertEqual(facts.get("reason"), "stable_selector_missing:data-card", facts)

    def test_a_declared_selector_absent_from_the_artifact_is_rejected(self):
        """Declared mount selectors still have to appear somewhere real."""
        js = "var a=document.createElement('article');a.dataset.card='';"
        facts = self.admit(_artifact_files(js, html_markers=False))
        self.assertEqual(facts.get("status"), "NOT_ADMITTED", facts)
        self.assertIn("stable_selector_missing:data-search-input", facts.get("reason", ""))

    def test_a_declared_selector_produced_only_by_the_renderer_is_accepted(self):
        """T4 replaced name hard-coding with the document's declaration; a
        selector the document declares is satisfied wherever the artifact
        really produces it (static html or referenced script)."""
        js = ("var i=document.createElement('input');i.dataset.searchInput='';"
              "var n=document.createElement('nav');n.dataset.categoryList='';"
              "var m=document.createElement('main');m.dataset.resultsList='';"
              "var a=document.createElement('article');a.dataset.card='';")
        facts = self.admit(_artifact_files(js, html_markers=False))
        self.assertEqual(facts.get("status"), "PASS_PROJECT_STORE_ADMISSION", facts)

    # ---- a document that declares nothing needs a real static page ---------

    def test_a_document_without_selectors_accepts_a_generic_static_page(self):
        facts = self.admit(_generic_page(), document=PLAIN)
        self.assertEqual(facts.get("status"), "PASS_PROJECT_STORE_ADMISSION", facts)
        self.assertEqual(facts.get("artifact_contract"), "generic_static_page")
        self.assertEqual(facts.get("declared_selectors"), [])

    def test_a_generic_page_without_a_stylesheet_is_rejected(self):
        page = _generic_page()
        page.pop("css/site.css")
        page["index.html"] = page["index.html"].replace(
            b'<link rel="stylesheet" href="css/site.css">', b"")
        facts = self.admit(page, document=PLAIN)
        self.assertEqual(facts.get("reason"), "static_stylesheet_missing", facts)

    def test_a_generic_page_referencing_an_external_url_is_rejected(self):
        page = _generic_page()
        page["index.html"] = page["index.html"].replace(
            b'src="js/app.js"', b'src="https://cdn.example.com/app.js"')
        facts = self.admit(page, document=PLAIN)
        self.assertEqual(facts.get("reason"), "external_dependency:https://cdn.example.com/app.js", facts)

    def test_a_generic_page_referencing_a_missing_local_file_is_rejected(self):
        page = _generic_page()
        page.pop("js/app.js")
        facts = self.admit(page, document=PLAIN)
        self.assertEqual(facts.get("reason"), "static_reference_missing:js/app.js", facts)


class DesignDocumentReadTests(unittest.TestCase):
    """T4: the contract needs the document, so an unreadable one is a named
    failure instead of a silent NOT_ADMITTED that would wait out the timeout."""

    def _session(self, root: Path, document: Path) -> dict:
        return {
            "database": None, "gateway": None, "state_root": root / "state",
            "before_outputs": set(), "document": str(document),
            "document_sha256": "d", "model_token": b"token",
            "process": type("P", (), {"pid": 1, "poll": lambda self: None})(),
            "ui": type("UI", (), {"capture": lambda *args: None})(),
            "hwnd": 1, "evidence": root,
        }

    def test_an_unreadable_design_document_is_a_named_failure(self):
        driver = load_driver()
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "state").mkdir()
            session = self._session(root, root / "missing-design.md")
            with self.assertRaises(driver.ClosureCheckError) as caught:
                driver.wait_for_admission(session, timeout=0.01)
        self.assertEqual(str(caught.exception), "design_document_unreadable")

    def test_a_document_that_is_not_utf8_is_the_same_named_failure(self):
        driver = load_driver()
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "state").mkdir()
            document = root / "design.md"
            document.write_bytes(b"\xff\xfe\x00broken")
            session = self._session(root, document)
            with self.assertRaises(driver.ClosureCheckError) as caught:
                driver.wait_for_admission(session, timeout=0.01)
        self.assertEqual(str(caught.exception), "design_document_unreadable")


class ManagerDiagSurvivalTests(unittest.TestCase):
    """Gate: append_diag fix must keep all three events alive in a session.

    Pins the -44 real-session contract (three lines) as a harness check so a
    regression fails the closure run instead of silently dropping lines.
    """

    def setUp(self):
        self.driver = load_driver()

    @staticmethod
    def _diag(*lines: str) -> str:
        return "".join(line + "\n" for line in lines)

    def test_all_three_events_pass(self):
        """gateway_configured + dispatch_result(done,run) + artifact_materialized(run)."""
        log = self._diag(
            "1794520391\tgateway_configured\tworker=B artifact=9138e82e",
            "1794520491\tdispatch_result\trun_id=run-1 status=done project=doc-project",
            "1794520491\tartifact_materialized\trun_id=run-1 files=4",
        )
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "manager-diag.log").write_text(log, encoding="utf-8")
            facts = self.driver.inspect_manager_diag(root, "run-1")
        self.assertEqual(facts.get("status"), "PASS_MANAGER_DIAG_SURVIVAL", facts)

    def test_missing_file_rejected(self):
        """No manager-diag.log at all → NOT_CONFIRMED (pre-fix sessions had none)."""
        with tempfile.TemporaryDirectory() as temp:
            facts = self.driver.inspect_manager_diag(Path(temp), "run-1")
        self.assertEqual(facts.get("status"), "NOT_CONFIRMED", facts)
        self.assertEqual(facts.get("reason"), "manager_diag_missing", facts)

    def test_partial_log_rejected(self):
        """Only artifact_materialized (the -41/-43 dropped-lines shape) fails."""
        log = self._diag("1794520491\tartifact_materialized\trun_id=run-1 files=4")
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "manager-diag.log").write_text(log, encoding="utf-8")
            facts = self.driver.inspect_manager_diag(root, "run-1")
        self.assertEqual(facts.get("status"), "NOT_CONFIRMED", facts)
        self.assertEqual(facts.get("reason"), "manager_diag_event_missing:gateway_configured", facts)

    def test_foreign_run_id_does_not_count(self):
        """dispatch_result for another run must not satisfy this run's gate."""
        log = self._diag(
            "1794520391\tgateway_configured\tworker=B artifact=9138e82e",
            "1794520491\tdispatch_result\trun_id=other-run status=done",
            "1794520491\tartifact_materialized\trun_id=run-1 files=4",
        )
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "manager-diag.log").write_text(log, encoding="utf-8")
            facts = self.driver.inspect_manager_diag(root, "run-1")
        self.assertEqual(facts.get("status"), "NOT_CONFIRMED", facts)
        self.assertEqual(facts.get("reason"), "manager_diag_event_missing:dispatch_result", facts)


class _FakeUser:
    """Minimal user32 stand-in for drive_manager's coordinate checks."""

    def __init__(self):
        self.foreground = 1

    def GetWindowRect(self, hwnd, ref):
        rect = ref._obj
        rect.left, rect.top, rect.right, rect.bottom = 0, 0, 800, 600
        return 1

    def GetForegroundWindow(self):
        return self.foreground

    def SetForegroundWindow(self, hwnd):
        return 1


class _FakeUI:
    def __init__(self):
        self.user = _FakeUser()
        self.ctypes = types.SimpleNamespace(byref=lambda value: types.SimpleNamespace(_obj=value))
        self.clicks, self.typed, self.scrolls, self.captures = [], [], [], []

    def RECT(self):
        return types.SimpleNamespace(left=0, top=0, right=800, bottom=600)

    def click(self, hwnd, pid, x, y):
        self.clicks.append((x, y))

    def hotkey_ctrl_a(self, hwnd, pid):
        pass

    def unicode_type(self, hwnd, pid, text):
        self.typed.append(text)

    def scroll(self, hwnd, pid, x, y, delta):
        self.scrolls.append((x, y, delta))

    def capture(self, hwnd, pid, destination):
        self.captures.append(Path(destination).name)
        return str(destination)


def _queue(root: Path, action: str, **fields) -> Path:
    controls = root / "controls"
    controls.mkdir(parents=True, exist_ok=True)
    # Count command files only; a "-result" file shares the numeric stem.
    used = [int(path.stem.split("-")[1]) for path in controls.glob("command-*.json")
            if path.stem[len("command-"):].isdigit()]
    path = controls / f"command-{max(used, default=0) + 1:04d}.json"
    path.write_text(json.dumps({"action": action, **fields}), encoding="utf-8")
    return path


def _database_with_runs(root: Path, count: int) -> Path:
    database = root / "controller.sqlite"
    connection = sqlite3.connect(database)
    connection.executescript(
        "CREATE TABLE runs(seq INTEGER PRIMARY KEY AUTOINCREMENT,id TEXT,body TEXT NOT NULL,"
        "status TEXT NOT NULL,attempt INTEGER NOT NULL);"
    )
    for index in range(count):
        connection.execute("INSERT INTO runs(id,body,status,attempt) VALUES(?,?,?,?)",
                           (f"run-{index}", "{}", "done", 1))
    connection.commit()
    connection.close()
    return database


class ActionQueueTests(unittest.TestCase):
    """T6: the queue gained type-text / scroll / click-at for the manual
    follow-up interactions (type a keyword, scroll the page, click a result)."""

    ROOT_SECRET = b"root-secret-value"
    MODEL_SECRET = b"model-token-value"

    def setUp(self):
        self.driver = load_driver()
        # Foreground ownership is exercised by the live harness, not here.
        self.driver.wait_for_owned_foreground_robust = lambda *args, **kwargs: True

    def _session(self, root: Path, *, database=None, resume=False) -> dict:
        (root / "controls").mkdir(parents=True, exist_ok=True)
        return {
            "evidence": root, "ui": _FakeUI(),
            "process": types.SimpleNamespace(pid=1, poll=lambda: None),
            "hwnd": 1, "state_root": root / "manager-state",
            "before_outputs": set(), "gateway": None, "database": database,
            "document": root / "design.md", "document_sha256": "d",
            "root_password": self.ROOT_SECRET, "model_token": self.MODEL_SECRET,
            "resume": resume,
        }

    def test_type_text_types_plain_text(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._session(root)
            _queue(root, "type-text", text="成都遛娃")
            with self.assertRaises(self.driver.ClosureCheckError):
                self.driver.drive_manager(session, control_timeout=0.05)
            self.assertEqual(session["ui"].typed, ["成都遛娃"])

    def test_type_text_refuses_text_that_contains_a_live_secret(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._session(root)
            _queue(root, "type-text", text="token=" + self.MODEL_SECRET.decode())
            with self.assertRaises(self.driver.ClosureCheckError) as caught:
                self.driver.drive_manager(session, control_timeout=0.05)
            self.assertEqual(str(caught.exception), "type_text_secret_forbidden")
            self.assertEqual(session["ui"].typed, [])

    def test_type_text_requires_bounded_text(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._session(root)
            _queue(root, "type-text", text="")
            with self.assertRaises(self.driver.ClosureCheckError) as caught:
                self.driver.drive_manager(session, control_timeout=0.05)
            self.assertEqual(str(caught.exception), "type_text_bound")

    def test_scroll_sends_a_wheel_delta_at_page_coordinates(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._session(root)
            _queue(root, "scroll", x=10, y=20, delta=-3)
            with self.assertRaises(self.driver.ClosureCheckError):
                self.driver.drive_manager(session, control_timeout=0.05)
            self.assertEqual(session["ui"].scrolls, [(10, 20, -3)])

    def test_scroll_outside_the_owned_window_is_rejected(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._session(root)
            _queue(root, "scroll", x=5000, y=20, delta=1)
            with self.assertRaises(self.driver.ClosureCheckError) as caught:
                self.driver.drive_manager(session, control_timeout=0.05)
            self.assertEqual(str(caught.exception), "click_outside_owned_window")
            self.assertEqual(session["ui"].scrolls, [])

    def test_scroll_delta_is_bounded(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._session(root)
            _queue(root, "scroll", x=10, y=20, delta=0)
            with self.assertRaises(self.driver.ClosureCheckError) as caught:
                self.driver.drive_manager(session, control_timeout=0.05)
            self.assertEqual(str(caught.exception), "scroll_delta_bound")
            self.assertEqual(session["ui"].scrolls, [])

    def test_click_at_clicks_page_coordinates(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._session(root)
            _queue(root, "click-at", x=30, y=40)
            with self.assertRaises(self.driver.ClosureCheckError):
                self.driver.drive_manager(session, control_timeout=0.05)
            self.assertEqual(session["ui"].clicks, [(30, 40)])

    def test_click_at_outside_the_owned_window_is_rejected(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._session(root)
            _queue(root, "click-at", x=30, y=-1)
            with self.assertRaises(self.driver.ClosureCheckError) as caught:
                self.driver.drive_manager(session, control_timeout=0.05)
            self.assertEqual(str(caught.exception), "click_outside_owned_window")
            self.assertEqual(session["ui"].clicks, [])

    # ---- after the dispatch: the page interactions are a second phase ------
    # Where this phase sits in the run (after admission, before the Manager
    # closes) is pinned in tests/test_project_closure_lifecycle.py.

    def _recorded_session(self, root: Path) -> dict:
        return self._session(root, database=_database_with_runs(root, 1))

    def test_page_actions_run_from_a_fresh_driver_process(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._recorded_session(root)
            self._page_phase(root, session)

    def test_page_actions_require_a_recorded_dispatch(self):
        """Without a recorded dispatch the same clicks would hit the
        onboarding form, so the page phase refuses to send anything."""
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._session(root)
            _queue(root, "click-at", x=5, y=6)
            with self.assertRaises(self.driver.ClosureCheckError) as caught:
                self.driver.drive_after_dispatch(session, control_timeout=0.05)
            self.assertEqual(str(caught.exception), "dispatch_not_recorded")
            self.assertEqual(session["ui"].clicks, [])

    def _page_phase(self, root: Path, session: dict):
        _queue(root, "type-text", text="公园")
        _queue(root, "scroll", x=3, y=4, delta=-2)
        _queue(root, "click-at", x=5, y=6)
        self.assertIsNone(self.driver.drive_after_dispatch(session, control_timeout=0.05))
        self.assertEqual(session["ui"].typed, ["公园"])
        self.assertEqual(session["ui"].scrolls, [(3, 4, -2)])
        self.assertEqual(session["ui"].clicks, [(5, 6)])

    def test_page_actions_never_replay_a_command_that_has_a_result(self):
        """A driver that already sent a command must not send it again."""
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._recorded_session(root)
            _queue(root, "type-text", text="公园")
            self.driver.drive_after_dispatch(session, control_timeout=0.05)
            self.assertEqual(session["ui"].typed, ["公园"])
            _queue(root, "click-at", x=5, y=6)
            self.driver.drive_after_dispatch(session, control_timeout=0.05)
            self.assertEqual(session["ui"].typed, ["公园"])
            self.assertEqual(session["ui"].clicks, [(5, 6)])

    def test_page_actions_stop_at_a_gap_in_the_queue(self):
        """A command not yet written is waited for, never skipped over."""
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._recorded_session(root)
            _queue(root, "type-text", text="a")
            (root / "controls" / "command-0003.json").write_text(
                json.dumps({"action": "click-at", "x": 7, "y": 8}), encoding="utf-8")
            self.driver.drive_after_dispatch(session, control_timeout=0.05)
            self.assertEqual(session["ui"].typed, ["a"])
            self.assertEqual(session["ui"].clicks, [])
            # The gap fills (the delayed command file lands): the driver
            # continues in order instead of dropping the waiting command.
            (root / "controls" / "command-0002.json").write_text(
                json.dumps({"action": "scroll", "x": 1, "y": 2, "delta": 1}), encoding="utf-8")
            self.driver.drive_after_dispatch(session, control_timeout=0.05)
            self.assertEqual(session["ui"].scrolls, [(1, 2, 1)])
            self.assertEqual(session["ui"].clicks, [(7, 8)])

    def test_page_actions_refuse_a_queue_that_is_no_longer_a_prefix(self):
        """A later command applied while an earlier one has no result: the
        queue's order can no longer be trusted, so nothing more is sent."""
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._recorded_session(root)
            _queue(root, "type-text", text="a")
            (root / "controls" / "command-0002.json").write_text(
                json.dumps({"action": "click-at", "x": 7, "y": 8}), encoding="utf-8")
            (root / "command-0002-result.json").write_text("{}", encoding="utf-8")
            with self.assertRaises(self.driver.ClosureCheckError) as caught:
                self.driver.drive_after_dispatch(session, control_timeout=0.05)
            self.assertEqual(str(caught.exception), "gui_queue_out_of_order")
            self.assertEqual(session["ui"].typed, [])

    def test_page_phase_ends_at_the_finish_command(self):
        """`finish` is the queue's end marker: once it is reached the phase
        returns without waiting for the control timeout."""
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._recorded_session(root)
            _queue(root, "type-text", text="a")
            _queue(root, "finish")
            started = time.monotonic()
            self.assertEqual(self.driver.drive_after_dispatch(session, control_timeout=30), "FINISHED")
            self.assertLess(time.monotonic() - started, 5)
            self.assertEqual(session["ui"].typed, ["a"])
            self.assertEqual(session["ui"].clicks, [])
            # The finish marker is applied like any other command, so a later
            # pass sees a completed queue and does not wait again.
            started = time.monotonic()
            self.assertEqual(self.driver.drive_after_dispatch(session, control_timeout=30), "FINISHED")
            self.assertLess(time.monotonic() - started, 5)

    def test_a_command_queued_after_finish_keeps_the_queue_open(self):
        """`finish` ends the queue only where it stands. A command written
        after it is applied on the next pass, and the queue is open again:
        the driver waits (bounded) for what may follow."""
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._recorded_session(root)
            _queue(root, "finish")
            self.assertEqual(self.driver.drive_after_dispatch(session, control_timeout=30), "FINISHED")
            _queue(root, "click-at", x=9, y=9)
            self.assertIsNone(self.driver.drive_after_dispatch(session, control_timeout=0.2))
            self.assertEqual(session["ui"].clicks, [(9, 9)])

    def test_page_phase_waits_for_more_commands_without_a_finish_command(self):
        """Without an end marker the queue may still grow, so the phase keeps
        waiting (bounded by the control timeout) instead of ending early."""
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._recorded_session(root)
            _queue(root, "type-text", text="a")
            self.assertIsNone(self.driver.drive_after_dispatch(session, control_timeout=0.3))
            self.assertEqual(session["ui"].typed, ["a"])

    def test_page_actions_refuse_a_second_dispatch(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._recorded_session(root)
            _queue(root, "dispatch", x=10, y=20)
            with self.assertRaises(self.driver.ClosureCheckError) as caught:
                self.driver.drive_after_dispatch(session, control_timeout=0.05)
            self.assertEqual(str(caught.exception), "dispatch_already_recorded")
            self.assertEqual(session["ui"].clicks, [])


class ResumeTests(unittest.TestCase):
    """T6: --resume continues after a recorded dispatch and never repeats input."""

    def setUp(self):
        self.driver = load_driver()
        self.driver.wait_for_owned_foreground_robust = lambda *args, **kwargs: True

    def _session(self, root: Path, *, database=None, resume=True) -> dict:
        (root / "controls").mkdir(parents=True, exist_ok=True)
        return {
            "evidence": root, "ui": _FakeUI(),
            "process": types.SimpleNamespace(pid=1, poll=lambda: None),
            "hwnd": 1, "state_root": root / "manager-state",
            "before_outputs": set(), "gateway": None, "database": database,
            "document": root / "design.md", "document_sha256": "d",
            "root_password": b"root-secret-value", "model_token": b"model-token-value",
            "resume": resume,
        }

    def test_resume_never_dispatches_again_when_the_store_has_a_run(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._session(root, database=_database_with_runs(root, 1))
            _queue(root, "dispatch", x=10, y=20)
            self.driver.drive_manager(session, control_timeout=0.05)
            self.assertEqual(session["ui"].clicks, [])
            self.assertEqual(session["dispatch_state"], "ALREADY_RECORDED")
            self.assertFalse((root / "command-0001-result.json").exists())

    def test_resume_refuses_when_the_store_records_no_run(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._session(root, database=_database_with_runs(root, 0))
            _queue(root, "dispatch", x=10, y=20)
            with self.assertRaises(self.driver.ClosureCheckError) as caught:
                self.driver.drive_manager(session, control_timeout=0.05)
            self.assertEqual(str(caught.exception), "resume_dispatch_not_recorded")
            self.assertEqual(session["ui"].clicks, [])

    def test_resume_refuses_when_no_store_is_reachable(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            session = self._session(root)
            _queue(root, "dispatch", x=10, y=20)
            with self.assertRaises(self.driver.ClosureCheckError) as caught:
                self.driver.drive_manager(session, control_timeout=0.05)
            self.assertEqual(str(caught.exception), "resume_dispatch_not_recorded")
            self.assertEqual(session["ui"].clicks, [])

class ResumePreflightTests(unittest.TestCase):
    """T6: a resume reuses the run's preflight only when its identity matches."""

    def _args(self, root: Path):
        package = root / "package"
        package.mkdir()
        manifest = package / "PACKAGE-MANIFEST.json"
        manifest.write_text(json.dumps({"package_dir": str(package)}), encoding="utf-8")
        document = root / "design.md"
        document.write_text("# design", encoding="utf-8")
        evidence = root / "evidence"
        evidence.mkdir()
        args = type("Args", (), {
            "host": "192.0.2.10", "root_user": "root",
            "model_base_url": "https://model.example", "model": "default",
            "package": str(package), "package_manifest": str(manifest),
            "document": str(document),
        })()
        return args, evidence

    def test_resume_accepts_a_matching_preflight_without_rewriting_it(self):
        driver = load_driver()
        with tempfile.TemporaryDirectory() as temp:
            args, evidence = self._args(Path(temp))
            driver.prepare_onboarding(args, (b"root-password", b"model-token"), evidence)
            preflight = evidence / "onboarding-preflight.json"
            before = preflight.read_bytes()
            prepared = driver.prepare_onboarding(
                args, (b"root-password", b"model-token"), evidence, resume=True)
            self.assertEqual(prepared["document"], Path(args.document).resolve())
            self.assertEqual(prepared["evidence"], evidence)
            self.assertEqual(preflight.read_bytes(), before)

    def test_resume_rejects_a_missing_preflight(self):
        driver = load_driver()
        with tempfile.TemporaryDirectory() as temp:
            args, evidence = self._args(Path(temp))
            with self.assertRaises(driver.ClosureCheckError) as caught:
                driver.prepare_onboarding(
                    args, (b"root-password", b"model-token"), evidence, resume=True)
            self.assertEqual(str(caught.exception), "resume_preflight_missing")

    def test_resume_rejects_a_changed_host(self):
        driver = load_driver()
        with tempfile.TemporaryDirectory() as temp:
            args, evidence = self._args(Path(temp))
            driver.prepare_onboarding(args, (b"root-password", b"model-token"), evidence)
            args.host = "192.0.2.11"
            with self.assertRaises(driver.ClosureCheckError) as caught:
                driver.prepare_onboarding(
                    args, (b"root-password", b"model-token"), evidence, resume=True)
            self.assertEqual(str(caught.exception), "resume_preflight_mismatch")

    def test_resume_rejects_a_changed_document(self):
        driver = load_driver()
        with tempfile.TemporaryDirectory() as temp:
            args, evidence = self._args(Path(temp))
            driver.prepare_onboarding(args, (b"root-password", b"model-token"), evidence)
            Path(args.document).write_text("# design v2", encoding="utf-8")
            with self.assertRaises(driver.ClosureCheckError) as caught:
                driver.prepare_onboarding(
                    args, (b"root-password", b"model-token"), evidence, resume=True)
            self.assertEqual(str(caught.exception), "resume_preflight_mismatch")

    def _ledger_fixture(self, root: Path, state: str):
        """An interrupted run whose provisioning ledger stopped in `state`.
        Every active ledger state records the same selected gateway
        (provision_ledger.rs:154 requires it), so resume must bind it in all
        of them: a run interrupted after provisioning has a ledger past
        `preflight`."""
        args, evidence = self._args(root)
        driver = load_driver()
        driver.prepare_onboarding(args, (b"root-password", b"model-token"), evidence)
        state_root = evidence / "manager-state"
        output = state_root / "provisioning" / "00000000-0000-4000-8000-000000000001"
        controller_state = output / "controller-state"
        controller_state.mkdir(parents=True)
        (controller_state / "controller.sqlite").write_bytes(b"")
        (output / "controller.json").write_text(
            json.dumps({"state_dir": str(controller_state)}), encoding="utf-8")
        gateway = output / "gateway.json"
        gateway.write_text(json.dumps({"controller_config": str(output / "controller.json"),
                                       "deployment": "deploy-1", "worker_id": "B",
                                       "artifact_sha256": "a" * 64}), encoding="utf-8")
        (state_root / "provisioning-ledger.json").write_text(json.dumps({
            "schema": "worker-provision-ledger/1", "state": state,
            "output_dir": str(output), "gateway_path": str(gateway)}), encoding="utf-8")
        return driver, args, evidence, gateway, controller_state

    def test_resume_binds_the_gateway_the_provisioning_ledger_recorded(self):
        driver = load_driver()
        with tempfile.TemporaryDirectory() as temp:
            args, evidence = self._args(Path(temp))
            driver.prepare_onboarding(args, (b"root-password", b"model-token"), evidence)
            state_root = evidence / "manager-state"
            output = state_root / "provisioning" / "00000000-0000-4000-8000-000000000001"
            controller_state = output / "controller-state"
            controller_state.mkdir(parents=True)
            (controller_state / "controller.sqlite").write_bytes(b"")
            (output / "controller.json").write_text(
                json.dumps({"state_dir": str(controller_state)}), encoding="utf-8")
            gateway = output / "gateway.json"
            gateway.write_text(json.dumps({"controller_config": str(output / "controller.json"),
                                           "deployment": "deploy-1", "worker_id": "B",
                                           "artifact_sha256": "a" * 64}), encoding="utf-8")
            (state_root / "provisioning-ledger.json").write_text(json.dumps({
                "schema": "worker-provision-ledger/1", "state": "preflight",
                "output_dir": str(output), "gateway_path": str(gateway)}), encoding="utf-8")

            prepared = driver.prepare_onboarding(
                args, (b"root-password", b"model-token"), evidence, resume=True)

            self.assertEqual(prepared["gateway_path"], gateway.resolve())
            self.assertEqual(prepared["database"], controller_state / "controller.sqlite")

    def test_resume_binds_the_recorded_gateway_in_every_active_ledger_state(self):
        for state in ("preflight", "connected", "executing", "admitted"):
            with self.subTest(state=state), tempfile.TemporaryDirectory() as temp:
                driver, args, evidence, gateway, controller_state = self._ledger_fixture(Path(temp), state)
                prepared = driver.prepare_onboarding(
                    args, (b"root-password", b"model-token"), evidence, resume=True)
                self.assertEqual(prepared.get("gateway_path"), gateway.resolve())
                self.assertEqual(prepared.get("database"), controller_state / "controller.sqlite")

    def test_resume_rejects_an_invalid_provisioning_ledger(self):
        driver = load_driver()
        with tempfile.TemporaryDirectory() as temp:
            args, evidence = self._args(Path(temp))
            driver.prepare_onboarding(args, (b"root-password", b"model-token"), evidence)
            state_root = evidence / "manager-state"
            state_root.mkdir()
            (state_root / "provisioning-ledger.json").write_text(
                json.dumps({"schema": "worker-provision-ledger/1", "state": "preflight"}),
                encoding="utf-8")
            with self.assertRaises(driver.ClosureCheckError) as caught:
                driver.prepare_onboarding(
                    args, (b"root-password", b"model-token"), evidence, resume=True)
            self.assertEqual(str(caught.exception), "resume_preflight_invalid")

    def test_action_sequence_ignores_result_files(self):
        driver = load_driver()
        with tempfile.TemporaryDirectory() as temp:
            controls = Path(temp) / "controls"
            controls.mkdir()
            (controls / "command-0001.json").write_text("{}", encoding="utf-8")
            # Result files live beside the queue in the evidence root (the
            # driver's durable "applied" marker), not inside controls/.
            (Path(temp) / "command-0001-result.json").write_text("{}", encoding="utf-8")
            (Path(temp) / "command-0002-result.json").write_text("{}", encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()) as output:
                code = driver.main(["action", "--evidence-dir", temp, "--action", "capture"])
            self.assertEqual(code, 0)
            self.assertTrue((controls / "command-0002.json").is_file())
            self.assertEqual(json.loads(output.getvalue())["sequence"], 2)


if __name__ == "__main__":
    unittest.main()
