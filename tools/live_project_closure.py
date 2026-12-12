"""Run one project-work-v1 dispatch after six-field Worker onboarding.

The novice flow supplies Worker IP, root account/password, HTTPS model origin,
API key, and model. Provisioning is performed by the Manager and its bundled
Helper; this harness drives the owned GUI and verifies the fresh Store.
"""
from __future__ import annotations

import argparse
import contextlib
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from live_manager_closure import (ClosureCheckError, load_module,
                                  read_channel, require, write_json_new,
                                  _require_owned_window_ready, find_manager_window)

ALT_VK = 0x12  # VK_MENU
KEYEVENTF_KEYUP = 0x0002


def wait_for_owned_foreground_robust(ui, hwnd, pid, timeout=15, poll_interval=0.1):
    """Foreground guard that survives an idle review gap.

    Same ownership invariants as live_manager_closure's guard (owned pid,
    visible, >=720x540, exact title, and foreground == hwnd before any
    input is sent). The only addition: when the OS denies the raise because
    this driver process lost foreground-eligibility during the gap (the
    2026-11-12 13:32 HUMAN_FOREGROUND_REQUIRED incident), restore
    eligibility the documented way — one synthetic ALT tap via SendInput
    makes the calling process the last input recipient — then re-issue
    SetForegroundWindow. Every input still requires GetForegroundWindow()
    == hwnd afterwards; nothing is bypassed.
    """
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        _require_owned_window_ready(ui, hwnd, pid)
        if int(ui.user.GetForegroundWindow() or 0) == int(hwnd):
            return True
        extra = ui.ctypes.pointer(ui.ctypes.c_ulong(0))
        try:
            ui.send_inputs([
                ui.INPUT(type=1, ki=ui.KEYBDINPUT(ALT_VK, 0, 0, 0, extra)),
                ui.INPUT(type=1, ki=ui.KEYBDINPUT(ALT_VK, 0, KEYEVENTF_KEYUP, 0, extra)),
            ])
        except AttributeError:
            pass  # stub without INPUT structures: raise-only fallback below
        ui.user.SetForegroundWindow(hwnd)
        time.sleep(poll_interval)
    raise ClosureCheckError("HUMAN_FOREGROUND_REQUIRED")


ONBOARDING_MAGIC = b"AW-WORKER-ONBOARDING/1\n"
SECRET_FIELD_MAX = 16 * 1024
# type-text drives page input, never a credential field; keep it short and
# refuse any text that contains a live secret from this run.
TYPE_TEXT_MAX = 4096
SCROLL_DELTA_MAX = 10
COMMAND_FILE = re.compile(r"command-(\d{4})\.json")
# Ledger states that record a selected gateway (provision_ledger.rs validates
# `gateway_path`/`output_dir` for every state outside `pending`/`failed`).
ACTIVE_LEDGER_STATES = ("preflight", "connected", "executing", "admitted")
# Actions the driver can send to the owned Manager window. `dispatch` is
# valid only in the first phase (before a run is recorded).
GUI_ACTIONS = ("click", "click-at", "type-field", "provision", "type-document",
               "type-text", "scroll", "capture", "dispatch", "abort", "finish")


def discover_generated_gateway(state_root, before_outputs=()):
    """Return the sole gateway generated during this onboarding run.

    Only the Manager-owned provisioning subtree is searched.  Existing output
    directories are supplied by the caller before the Manager starts, so an
    old gateway can never be selected as the new connection.
    """
    root = Path(state_root).resolve()
    provisioning = root / "provisioning"
    if not provisioning.is_dir():
        raise ClosureCheckError("generated_gateway_missing")
    before = {Path(path).resolve() for path in before_outputs}
    candidates = []
    for gateway in provisioning.glob("*/gateway.json"):
        if gateway.is_symlink() or not gateway.is_file():
            continue
        output = gateway.parent.resolve()
        if output in before:
            continue
        candidates.append(gateway.resolve())
    if not candidates:
        raise ClosureCheckError("generated_gateway_missing")
    if len(candidates) != 1:
        raise ClosureCheckError("generated_gateway_ambiguous")
    return candidates[0]


ONBOARDING_FIELDS = (
    "host", "root-user", "root-password", "model-base-url", "model-token", "model",
)


def _read_onboarding_field(field, session):
    values = {
        "host": session["host"],
        "root-user": session["root_user"],
        "root-password": session["root_password"],
        "model-base-url": session["model_base_url"],
        "model-token": session["model_token"],
        "model": session["model"],
    }
    require(field in values, "unknown_onboarding_field")
    value = values[field]
    if isinstance(value, bytes):
        return value.decode("utf-8")
    return value


def _require_matching_preflight(evidence, args, document_facts):
    """A resumed run must be the same run: same host, model, package inputs,
    and the same design document bytes the interrupted attempt pinned."""
    path = Path(evidence) / "onboarding-preflight.json"
    if path.is_symlink() or not path.is_file():
        raise ClosureCheckError("resume_preflight_missing")
    try:
        record = bounded_json(path)
    except (OSError, json.JSONDecodeError, TypeError, ValueError) as exc:
        raise ClosureCheckError("resume_preflight_invalid") from exc
    if not isinstance(record, dict) or record.get("schema") != "worker-onboarding-preflight/1":
        raise ClosureCheckError("resume_preflight_invalid")
    if (record.get("host") != args.host.strip()
            or record.get("root_user") != args.root_user.strip()
            or record.get("model_base_url") != args.model_base_url
            or record.get("model") != args.model
            or record.get("document") != document_facts):
        raise ClosureCheckError("resume_preflight_mismatch")


def _bind_recorded_gateway(session, state_root):
    """Reuse the gateway this run's own provisioning ledger recorded.

    The ledger lives in this evidence directory's state root, so it can only
    describe this run. A ledger that exists but cannot be read is not treated
    as "not provisioned": guessing would make the resumed inspection read a
    different gateway's store.
    """
    state_root = Path(state_root).resolve()
    ledger_path = state_root / "provisioning-ledger.json"
    if ledger_path.is_symlink() or not ledger_path.is_file():
        return False
    try:
        ledger = bounded_json(ledger_path)
    except (OSError, json.JSONDecodeError, TypeError, ValueError) as exc:
        raise ClosureCheckError("resume_preflight_invalid") from exc
    if not isinstance(ledger, dict) or ledger.get("schema") != "worker-provision-ledger/1":
        raise ClosureCheckError("resume_preflight_invalid")
    if ledger.get("state") not in ACTIVE_LEDGER_STATES:
        # `pending` has selected nothing yet and `failed` records no gateway
        # (provision_ledger.rs:267): nothing to bind.
        return False
    try:
        output = Path(ledger["output_dir"]).resolve()
        gateway_path = Path(ledger["gateway_path"]).resolve()
    except (KeyError, TypeError, ValueError, OSError) as exc:
        raise ClosureCheckError("resume_preflight_invalid") from exc
    if (gateway_path.name != "gateway.json" or gateway_path.parent != output
            or output.parent != state_root / "provisioning"):
        raise ClosureCheckError("resume_preflight_invalid")
    if gateway_path.is_symlink() or not gateway_path.is_file():
        raise ClosureCheckError("resume_gateway_missing")
    _bind_gateway(session, gateway_path)
    return True


def prepare_onboarding(args, secrets, evidence, resume=False):
    """Validate non-secret run inputs without requiring a Gateway path.

    With resume=True the run's recorded preflight is reused rather than
    rewritten, and the gateway its provisioning ledger recorded is bound so
    the resumed stages read the same store the interrupted attempt created.
    """
    root_password, model_token = secrets
    require(0 < len(root_password) <= SECRET_FIELD_MAX, "root_password_bound")
    require(0 < len(model_token) <= SECRET_FIELD_MAX, "model_token_bound")
    require(args.host.strip() and args.root_user.strip() and args.model.strip(),
            "onboarding_identity_required")
    require(args.model_base_url.startswith("https://") and
            "/" not in args.model_base_url[8:] and
            "?" not in args.model_base_url and "#" not in args.model_base_url,
            "onboarding_https_origin_required")
    package = Path(args.package).expanduser().resolve()
    require(package.is_dir(), "package_directory_missing")
    manifest = manifest_json(args.package_manifest)
    if "package_dir" in manifest:
        require(Path(manifest["package_dir"]).resolve() == package,
                "package_manifest_path_mismatch")
    document = Path(args.document).expanduser().resolve()
    require(document.is_file(), "design_document_missing")
    document_facts = file_identity(document)
    state_root = evidence / "manager-state"
    if resume:
        _require_matching_preflight(evidence, args, document_facts)
    else:
        write_json_new(evidence / "onboarding-preflight.json", {
            "schema": "worker-onboarding-preflight/1",
            "host": args.host.strip(),
            "root_user": args.root_user.strip(),
            "model_base_url": args.model_base_url,
            "model": args.model,
            "document": document_facts,
            "secret_fields": {"root_password": "plaintext_local_sqlite", "model_token": "plaintext_local_sqlite"},
        })
    before = set()
    provisioning = state_root / "provisioning"
    if provisioning.is_dir():
        before = {path.resolve() for path in provisioning.iterdir() if path.is_dir()}
    prepared = {
        "mode": "onboarding",
        "capture_windows": False,
        "host": args.host.strip(),
        "root_user": args.root_user.strip(),
        "model_base_url": args.model_base_url,
        "model": args.model,
        "package": package,
        "manifest": manifest,
        "document": document,
        "document_sha256": document_facts["sha256"],
        "evidence": evidence,
        "state_root": state_root,
        "before_outputs": before,
        "gateway": None,
        "database": None,
    }
    if resume:
        _bind_recorded_gateway(prepared, state_root)
    return prepared


@contextlib.contextmanager
def stdin_secrets_lease(stream):
    """Read root password + model token once, then zero the frame."""
    raw = bytearray(stream.read(2 * SECRET_FIELD_MAX + len(ONBOARDING_MAGIC) + 8 + 1))
    try:
        require(raw.startswith(ONBOARDING_MAGIC), "framed_onboarding_secrets_required")
        offset = len(ONBOARDING_MAGIC)

        def read_field(offset):
            require(offset + 4 <= len(raw), "truncated_secret_field")
            length = int.from_bytes(raw[offset:offset + 4], "big")
            require(0 < length <= SECRET_FIELD_MAX, "secret_field_bound")
            start, end = offset + 4, offset + 4 + length
            field = bytes(raw[start:end])
            require(len(field) == length, "truncated_secret_field")
            return field, end

        root_password, offset = read_field(offset)
        model_token, offset = read_field(offset)
        require(offset == len(raw), "trailing_bytes_in_secrets_frame")
        yield root_password, model_token
    finally:
        raw[:] = b"\x00" * len(raw)


def bounded_json(path):
    with Path(path).open("rb") as stream:
        raw = stream.read(65537)
    require(len(raw) <= 65536, "configuration_oversized")
    return json.loads(raw)


def manifest_json(path):
    """Package manifests list every bundled file (thousands of entries); the
    driver re-hashes each pinned file itself, so a wider read bound is safe."""
    with Path(path).open("rb") as stream:
        raw = stream.read(1 << 24)
    require(len(raw) <= (1 << 24) - 1, "package_manifest_oversized")
    return json.loads(raw)


def read_remote_endpoint(sftp, endpoint_path):
    """Read the endpoint config while hiding remote path details from evidence."""
    try:
        with sftp.open(endpoint_path, "rb") as stream:
            raw = stream.read(65537)
    except FileNotFoundError as exc:
        raise ClosureCheckError("remote_model_endpoint_missing") from exc
    require(len(raw) <= 65536, "remote_model_endpoint_oversized")
    try:
        return json.loads(raw)
    except json.JSONDecodeError as exc:
        raise ClosureCheckError("remote_model_endpoint_invalid_json") from exc


def file_identity(path):
    with Path(path).open("rb") as stream:
        return {"bytes": Path(path).stat().st_size,
                "sha256": hashlib.file_digest(stream, "sha256").hexdigest()}


def _bind_gateway(session, path):
    """Bind dispatch inspection to one gateway's own controller state."""
    path = Path(path).resolve()
    gateway = bounded_json(path)
    output_root = path.parent
    controller_path = Path(gateway["controller_config"]).resolve()
    require(controller_path.parent == output_root, "generated_controller_path_escape")
    controller = bounded_json(controller_path)
    state = Path(controller["state_dir"]).resolve()
    require(state.parent == output_root and state.name == "controller-state",
            "generated_state_path_escape")
    session.update(gateway_path=path, gateway=gateway, database=state / "controller.sqlite")


def _refresh_generated_gateway(session):
    """Bind dispatch inspection to the sole gateway made in this run."""
    if session.get("database") is not None:
        return True
    path = discover_generated_gateway(session["state_root"], session["before_outputs"])
    _bind_gateway(session, path)
    return True


def write_evidence(evidence, name, value):
    """Evidence is append-only: a resumed run never replaces an earlier file.

    The first write keeps the plain name; a later write of the same evidence
    lands beside it as `<stem>-resume-<N><suffix>` so the interrupted run's
    record stays readable.
    """
    path = Path(evidence) / name
    if path.exists():
        index = 1
        while True:
            candidate = path.with_name(f"{path.stem}-resume-{index}{path.suffix}")
            if not candidate.exists():
                path = candidate
                break
            index += 1
    write_json_new(path, value)
    return path


def require_current_preflight_admission(session):
    """Require the current run's preflight ledger before dispatch input."""
    state_root = Path(session["state_root"]).resolve()
    ledger_path = state_root / "provisioning-ledger.json"
    if ledger_path.is_symlink() or not ledger_path.is_file():
        raise ClosureCheckError("current_preflight_missing")
    try:
        ledger = bounded_json(ledger_path)
    except (OSError, json.JSONDecodeError, TypeError, ValueError) as exc:
        raise ClosureCheckError("current_preflight_invalid") from exc
    if not isinstance(ledger, dict) or ledger.get("schema") != "worker-provision-ledger/1":
        raise ClosureCheckError("current_preflight_invalid")
    if ledger.get("state") != "preflight":
        raise ClosureCheckError("current_preflight_missing")
    current_gateway = Path(session["gateway_path"]).resolve()
    current_output = current_gateway.parent
    try:
        selected_output = Path(ledger["output_dir"]).resolve()
        selected_gateway = Path(ledger["gateway_path"]).resolve()
    except (KeyError, TypeError, ValueError, OSError) as exc:
        raise ClosureCheckError("current_preflight_invalid") from exc
    if selected_output != current_output or selected_gateway != current_gateway:
        raise ClosureCheckError("current_preflight_mismatch")
    if selected_gateway.name != "gateway.json" or selected_output.parent != state_root / "provisioning":
        raise ClosureCheckError("current_preflight_invalid")
    return ledger


def read_manager_exit_status(state_root, pid):
    """Read the Manager's own close-path record from its `--state-dir`.

    Returns None for anything that is missing, unparsable, or not attributable
    to the process this run launched: a stale record from another pid is not
    evidence about this window's disappearance.
    """
    if state_root is None:
        return None
    path = Path(state_root) / "manager-exit-status.json"
    if path.is_symlink() or not path.is_file():
        return None
    try:
        record = bounded_json(path)
    except (OSError, json.JSONDecodeError, TypeError, ValueError):
        return None
    if not isinstance(record, dict) or record.get("schema") != "manager-exit-status/1":
        return None
    if record.get("pid") != pid:
        return None
    if record.get("state") not in ("OPEN", "CLOSE_CONFIRM_PENDING", "CLOSING", "CLOSED"):
        return None
    return record


def close_manager_owned(ui, process, hwnd, evidence, state_root=None, timeout=15):
    """Request owned WM_CLOSE, then observe a direct wait; never force exit.

    The Manager records its close-path state in `--state-dir`, so a timeout can
    name "the confirmation dialog was still waiting for an answer" instead of a
    blanket shutdown timeout. A missing or unattributable record is reported as
    UNRECORDED; the driver never guesses why the window is gone."""
    close_request = "ALREADY_EXITED"
    if process.poll() is None:
        close_request = "NO_OWNED_WINDOW"
        if hwnd is not None and ui.owned_pid(hwnd) == process.pid:
            close_request = (
                "POSTED" if ui.user.PostMessageW(hwnd, ui.WM_CLOSE, 0, 0)
                else "POST_FAILED"
            )
    code, completed = None, False
    try:
        code = process.wait(timeout=timeout)
        completed = True
    except subprocess.TimeoutExpired:
        pass
    status = read_manager_exit_status(state_root, process.pid)
    write_evidence(evidence, "manager-exit.json", {
        "pid": process.pid,
        "exit_code": code,
        "close_request": close_request,
        "forced_owned_child_terminate": False,
        "windows_manager_wait_completed": completed,
        "manager_exit_status": status if status is not None else "UNRECORDED",
        "close_observability": status["state"] if status is not None else "UNRECORDED",
        "process_disposition": "EXIT_CONFIRMED" if completed else "LEFT_OWNED_PROCESS_UNTERMINATED",
        "linux_owner_wait": "NOT_INFERRED_FROM_WINDOWS_PROCESS_EXIT",
    })
    if not completed and status is not None and status["state"] == "CLOSE_CONFIRM_PENDING":
        raise ClosureCheckError("manager_close_confirmation_pending")
    require(completed, "manager_shutdown_timeout")
    recorded = status.get("exit_code") if status is not None else None
    if recorded is not None and recorded != code:
        raise ClosureCheckError("manager_exit_status_mismatch")
    require(code == 0, "manager_shutdown_failed")


def _evidence_path(evidence, name):
    """The path write_evidence would use for `name`, without writing it: for
    streams and images that are created exclusively ("xb") by their writer."""
    path = Path(evidence) / name
    if not path.exists():
        return path
    index = 1
    while True:
        candidate = path.with_name(f"{path.stem}-resume-{index}{path.suffix}")
        if not candidate.exists():
            return candidate
        index += 1


@contextlib.contextmanager
def manager_session(secrets, prepared, evidence, resume=False):
    """Open the owned Manager with no credential-bearing argv/env/stdin.

    A resumed run appends: its logs and first screenshot land beside the
    interrupted attempt's instead of replacing them.
    """
    require(os.name == "nt", "windows_manager_required")
    root_password, model_token = secrets
    ui_path = Path(__file__).resolve().parents[1] / ".test-scripts/native-manager/config_only_direct_capture.py"
    ui = load_module(ui_path, "project_closure_owned_window")
    ui.user.SetProcessDpiAwarenessContext(ui.ctypes.c_void_p(-4))
    package = prepared["package"]
    system_root = os.environ.get("SystemRoot", "")
    env = {"SystemRoot": system_root, "PATH": str(package)}
    process, hwnd = None, None
    state_root = evidence / "manager-state"
    # The Manager never creates its state directory as a side effect (real mode
    # must stay able to fail without leaving local state); the harness owns
    # this evidence directory and creates it before launch so the Manager can
    # record its close-path state there.
    state_root.mkdir(exist_ok=True)
    stdout_path = _evidence_path(evidence, "manager.stdout.log") if resume else evidence / "manager.stdout.log"
    stderr_path = _evidence_path(evidence, "manager.stderr.log") if resume else evidence / "manager.stderr.log"
    with stdout_path.open("xb") as output, stderr_path.open("xb") as error:
        try:
            process = subprocess.Popen([str(package / "agentranch.exe"), "--real",
                "--state-dir", str(state_root)],
                cwd=str(package), env=env, stdin=subprocess.DEVNULL, stdout=output, stderr=error)
            hwnd = find_manager_window(ui, process.pid)
            initial_path = (_evidence_path(evidence, "window-initial.png") if resume
                            else evidence / "window-initial.png")
            initial = (ui.capture(hwnd, process.pid, initial_path)
                       if prepared.get("capture_windows", True) else None)
            write_evidence(evidence, "manager-window.json", {
                "pid": process.pid, "hwnd": hwnd, "initial": initial,
                "visual_review": "REQUIRED_BEFORE_COORDINATE_ACTIONS" if initial is not None else "USE_SYNTHETIC_LAYOUT_REFERENCE",
                "document_path": str(prepared["document"]),
                "control": "Type six fields from memory, provision once, then dispatch once.",
                "resumed": bool(resume),
            })
            # A resumed run keeps the queue it was interrupted with.
            (evidence / "controls").mkdir(parents=True, exist_ok=True)
            yield {**prepared, "process": process, "hwnd": hwnd, "ui": ui,
                   "root_password": root_password, "model_token": model_token,
                   "state_root": state_root, "gateway": prepared.get("gateway"),
                   "database": prepared.get("database")}
        finally:
            if process is not None:
                close_manager_owned(ui, process, hwnd, evidence, state_root)


def _store_run_count(session):
    database = session.get("database")
    if database is None or not Path(database).is_file():
        return 0
    with contextlib.closing(sqlite3.connect(Path(database).as_uri() + "?mode=ro", uri=True)) as db:
        return db.execute("SELECT count(*) FROM runs").fetchone()[0]


def _page_coordinates(ui, hwnd, command):
    """Window-relative coordinates must be integers inside the owned window."""
    x, y = command["x"], command["y"]
    rect = ui.RECT()
    require(ui.user.GetWindowRect(hwnd, ui.ctypes.byref(rect)), "window_rect_unavailable")
    require(type(x) is int and type(y) is int and 0 <= x < rect.right - rect.left
            and 0 <= y < rect.bottom - rect.top, "click_outside_owned_window")
    return x, y


def _apply_command(session, path, command):
    """Send one queued command to the owned Manager window.

    The result file is the durable "this command was applied" record: it is
    written only after the input was sent, and a later driver pass never
    sends a command that already has one.
    """
    evidence, ui = session["evidence"], session["ui"]
    process, hwnd = session["process"], session["hwnd"]
    action = command["action"]
    require(action in GUI_ACTIONS, "unsupported_gui_action")
    require(action != "abort", "operator_aborted")
    if action == "finish":
        # End of the queue: sends no input. Its result file is the durable
        # "this queue is complete" marker the page phase returns on.
        write_json_new(_command_result(path), {"action": "finish"})
        return
    foreground = lambda: wait_for_owned_foreground_robust(ui, hwnd, process.pid)
    if action in ("click", "click-at", "dispatch", "provision"):
        x, y = _page_coordinates(ui, hwnd, command)
        if action == "dispatch":
            _refresh_generated_gateway(session)
            require_current_preflight_admission(session)
            require(session["database"].is_file(), "provision_worker_before_dispatch")
            require(_store_run_count(session) == 0, "fresh_store_required_before_dispatch")
        foreground()
        ui.click(hwnd, process.pid, x, y)
    elif action == "scroll":
        x, y = _page_coordinates(ui, hwnd, command)
        delta = command.get("delta")
        require(type(delta) is int and 0 < abs(delta) <= SCROLL_DELTA_MAX, "scroll_delta_bound")
        foreground()
        ui.scroll(hwnd, process.pid, x, y, delta)
    elif action == "type-field":
        field = command.get("field")
        require(field in ONBOARDING_FIELDS, "unsupported_onboarding_field")
        foreground()
        ui.hotkey_ctrl_a(hwnd, process.pid)
        ui.unicode_type(hwnd, process.pid, _read_onboarding_field(field, session))
    elif action == "type-text":
        text = command.get("text")
        require(isinstance(text, str), "type_text_bound")
        encoded = text.encode("utf-8")
        require(0 < len(encoded) <= TYPE_TEXT_MAX, "type_text_bound")
        # Page input never carries a credential: refuse before anything is typed.
        for secret in (session.get("root_password"), session.get("model_token")):
            if secret and secret in encoded:
                raise ClosureCheckError("type_text_secret_forbidden")
        foreground()
        ui.hotkey_ctrl_a(hwnd, process.pid)
        ui.unicode_type(hwnd, process.pid, text)
    elif action == "type-document":
        foreground()
        ui.hotkey_ctrl_a(hwnd, process.pid)
        ui.unicode_type(hwnd, process.pid, str(session["document"]))
    image = (ui.capture(hwnd, process.pid, _command_result(path).with_suffix(".png"))
             if session.get("capture_windows", True) else None)
    write_json_new(_command_result(path), {"action": action, "screenshot": image})


def _command_result(path):
    """The durable "this command was applied" record, beside the queue in the
    evidence root. Written only after the input was sent; one source for both
    the skip check and the write, so the two can never disagree."""
    return Path(path).resolve().parent.parent / (Path(path).stem + "-result.json")


def _next_command(evidence):
    """The one command to apply next, or None when there is nothing to apply.

    Commands apply in strict sequence order. The next one is always
    (highest applied number + 1) and its command file must exist; a missing
    file at that number is an `action` call that may still be writing, so the
    driver waits rather than running past it and sending input out of order.
    """
    controls = Path(evidence) / "controls"
    applied = sorted(int(match.group(1)) for match in
                     (COMMAND_FILE.fullmatch(path.name) for path in controls.glob("command-*.json"))
                     if match and _command_result(controls / match.group(0)).exists())
    if applied and applied != list(range(1, applied[-1] + 1)):
        # An earlier command has no result while a later one does: the queue
        # is not a prefix, so its order can no longer be trusted.
        raise ClosureCheckError("gui_queue_out_of_order")
    following = controls / f"command-{(applied[-1] if applied else 0) + 1:04d}.json"
    return following if COMMAND_FILE.fullmatch(following.name) and following.is_file() else None


def drive_manager(session, control_timeout=900):
    """Phase one of the queue: fill onboarding, provision, then dispatch once.

    A resumed run never repeats GUI input. The driver cannot tell a click
    that never landed from one that did, and a second dispatch of the same
    run is unrecoverable, so resume continues only when the store itself
    records the run the interrupted attempt dispatched.
    """
    process = session["process"]
    if session.get("resume"):
        require(_store_run_count(session) > 0, "resume_dispatch_not_recorded")
        session["dispatch_state"] = "ALREADY_RECORDED"
        return
    deadline = time.monotonic() + control_timeout
    while True:
        require(process.poll() is None, "manager_exited_before_dispatch")
        path = _next_command(session["evidence"])
        if path is not None:
            command = bounded_json(path)
            _apply_command(session, path, command)
            if command["action"] == "dispatch":
                return
            continue
        if time.monotonic() >= deadline:
            break
        time.sleep(0.2)
    raise ClosureCheckError("gui_control_deadline_exceeded")


def _queue_is_finished(evidence):
    """True once the queue's `finish` marker has been applied.

    The marker only ends the queue when it is the last applied command: a
    command queued after it would otherwise be skipped silently.
    """
    controls = Path(evidence) / "controls"
    for path in sorted(controls.glob("command-*.json"), reverse=True):
        match = COMMAND_FILE.fullmatch(path.name)
        if match and _command_result(controls / match.group(0)).exists():
            try:
                return bounded_json(controls / match.group(0)).get("action") == "finish"
            except ClosureCheckError:
                return False
    return False


def drive_after_dispatch(session, control_timeout=900):
    """Phase two: the page interactions that follow a recorded dispatch
    (type a keyword, scroll, click a result). Same queue, same ownership
    checks; the dispatch itself is never sent again."""
    evidence, process = session["evidence"], session["process"]
    require(_store_run_count(session) > 0, "dispatch_not_recorded")
    deadline = time.monotonic() + control_timeout
    while True:
        require(process.poll() is None, "manager_exited_before_dispatch")
        path = _next_command(evidence)
        if path is not None:
            command = bounded_json(path)
            require(command["action"] != "dispatch", "dispatch_already_recorded")
            _apply_command(session, path, command)
            if command["action"] == "finish":
                return "FINISHED"
            continue
        if _queue_is_finished(evidence):
            # A finished queue stays finished: a resumed pass does not wait.
            return "FINISHED"
        if time.monotonic() >= deadline:
            return None
        time.sleep(0.2)


def inspect_manager_diag(state_root, run_id):
    """Gate: the append_diag fix must show all three events for this run.

    Real-mode managers never created --state-dir at startup, so the first
    diag lines (gateway_configured, dispatch_result) were silently dropped
    before the fix (sessions -41/-43 logged only artifact_materialized;
    session -44 with the fix logged all three). This check turns that
    regression class into a harness failure instead of silent line loss.

    Line format written by append_diag: "{ts}\\t{event}\\t{detail}\\n".
    """
    facts = {"status": "NOT_CONFIRMED", "reason": "manager_diag_missing"}
    path = Path(state_root) / "manager-diag.log"
    if not path.is_file():
        return facts
    events = set()
    try:
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            parts = line.split("\t")
            if len(parts) != 3:
                continue
            _ts, event, detail = parts
            if event == "gateway_configured":
                events.add("gateway_configured")
            elif event in ("dispatch_result", "artifact_materialized"):
                if f"run_id={run_id}" in detail:
                    events.add(event)
            elif event == "artifact_error":
                if f"run_id={run_id}" in detail:
                    facts["reason"] = f"manager_diag_artifact_error:{detail}"
    except OSError as exc:
        facts["reason"] = f"manager_diag_unreadable:{type(exc).__name__}"
        return facts
    for required in ("gateway_configured", "dispatch_result", "artifact_materialized"):
        if required not in events:
            facts["reason"] = f"manager_diag_event_missing:{required}"
            return facts
    facts.pop("reason", None)
    facts.update(status="PASS_MANAGER_DIAG_SURVIVAL", events=sorted(events))
    return facts


def require_saved_connection_settings(session):
    path = session["state_root"] / "connection-settings.sqlite"
    require(path.is_file() and not path.is_symlink(), "connection_settings_database_missing")
    try:
        with contextlib.closing(sqlite3.connect(path.resolve().as_uri() + "?mode=ro", uri=True)) as db:
            payload = json.loads(db.execute("SELECT payload FROM connection_settings WHERE id = 1").fetchone()[0])
        require(payload["schema"] == 2, "saved_settings_schema_mismatch")
        model = payload["model"]
        require((model["base_url"], model["model"], model["api_key"].encode("utf-8")) ==
                (session["model_base_url"], session["model"], session["model_token"]),
                "saved_model_settings_mismatch")
        worker, = payload["workers"]
        require((worker["host"], worker["username"], worker["password"].encode("utf-8")) ==
                (session["host"], session["root_user"], session["root_password"]),
                "saved_worker_settings_mismatch")
    except ClosureCheckError:
        raise
    except (AttributeError, KeyError, TypeError, ValueError, sqlite3.Error) as exc:
        raise ClosureCheckError("saved_settings_invalid") from exc
    return path


def scan_state_for_token(root, token, exclude=None):
    """Credential bytes may appear only in the one verified settings DB."""
    hits = []
    for path in Path(root).rglob("*"):
        if path != exclude and path.is_file() and not path.is_symlink():
            try:
                if token in path.read_bytes():
                    hits.append(str(path))
            except OSError:
                hits.append(f"unreadable:{path}")
    return hits


SELECTOR_DECLARATION = re.compile(r"\[(data-[A-Za-z0-9]+(?:-[A-Za-z0-9]+)*)\]")
HTML_REFERENCE = re.compile(r"""(?:href|src)\s*=\s*(?:"([^"]*)"|'([^']*)')""")


def declared_selectors(document_text):
    """Stable selectors are whatever the design document declares as a
    bracketed attribute selector ("[data-results-list]"). A value predicate
    such as "[data-id=1]" constrains an attribute and declares nothing, and
    no selector name is hard-coded here (T4: the checker follows the
    document, not one particular document's wording)."""
    selectors = []
    for name in SELECTOR_DECLARATION.findall(document_text or ""):
        if name not in selectors:
            selectors.append(name)
    return selectors


def selector_in_artifact(selector, html, js_text):
    """A declared selector is satisfied by static html or by a referenced
    script, either as an HTML string literal or through the DOM dataset API
    (data-card -> dataset.card, camelCase)."""
    if selector in html or selector in js_text:
        return True
    parts = selector.split("-")[1:]
    dom_api = "dataset." + parts[0] + "".join(part.capitalize() for part in parts[1:])
    return dom_api in js_text


def require_generic_static_page(seen, html):
    """A document that declares no selectors still has to yield a real,
    self-contained static page: index.html (already required), every
    href/src resolving to a packaged file, at least one stylesheet and one
    script, and no external URL."""
    references = [double or single for double, single in HTML_REFERENCE.findall(html)]
    external = [reference for reference in references if reference.startswith(("http://", "https://", "//"))]
    if external:
        raise ClosureCheckError("external_dependency:" + external[0])
    local = []
    for reference in references:
        reference = reference.split("#", 1)[0].split("?", 1)[0]
        if reference.startswith("./"):
            reference = reference[2:]
        if not reference or reference.startswith(("mailto:", "tel:", "javascript:", "data:")):
            continue
        require(reference in seen, f"static_reference_missing:{reference}")
        local.append(reference.lower())
    require(any(name.endswith(".css") for name in local), "static_stylesheet_missing")
    require(any(name.endswith(".js") for name in local), "static_script_missing")


def inspect_project_store(database, deployment, worker_id, artifact_sha256, document_sha256, state_root, token, document_text, *, settings_path=None):
    """Check the project-work-v1 evidence chain and the artifact materialization."""
    database = Path(database).resolve()
    if not database.is_file():
        return {"status": "NOT_ADMITTED", "reason": "controller_database_missing"}
    facts = {"status": "NOT_ADMITTED", "used_slots": None}
    connection = sqlite3.connect(database.as_uri() + "?mode=ro", uri=True, timeout=3)
    connection.row_factory = sqlite3.Row
    try:
        connection.execute("PRAGMA query_only=ON")
        connection.execute("BEGIN")
        identity = connection.execute("SELECT value FROM metadata WHERE key='deployment'").fetchone()
        require(identity is not None and identity[0] == deployment, "deployment_mismatch")
        facts["used_slots"] = connection.execute(
            "SELECT count(*) FROM assignments WHERE node=? AND released=0", (worker_id,)
        ).fetchone()[0]
        rows = connection.execute("SELECT id,body,status,attempt FROM runs").fetchall()
        require(len(rows) == 1, "expected_exactly_one_dispatched_run")
        row = rows[0]
        run = json.loads(row["body"])
        require(run["id"] == row["id"] and run["attempt"] == row["attempt"], "run_row_mismatch")
        facts.update(run_id=run["id"], template=run.get("template"), attempt=run["attempt"])
        require(run.get("template") == "project-work-v1", "project_run_template_mismatch")
        require(row["status"] == run["status"] == "done", "run_not_done")
        require(bool(run["session"]) and run["detail"].get("owner_admission") == "admitted", "owner_not_admitted")
        assignments = connection.execute("SELECT * FROM assignments").fetchall()
        require(len(assignments) == 1, "expected_exactly_one_assignment")
        assignment = assignments[0]
        require(assignment["run"] == run["id"] and assignment["attempt"] == run["attempt"]
                and assignment["node"] == worker_id and assignment["released"] == 1
                and facts["used_slots"] == 0, "assignment_not_released")
        report = run["detail"].get("report") or {}
        require(report.get("schema") == "native-project/1", "project_report_schema_mismatch")
        require(report.get("session") == run["session"], "project_report_session_mismatch")
        require(report.get("document_sha256") == document_sha256, "document_binding_mismatch")
        model = report.get("model", {})
        require(bool(model.get("model")) and bool(model.get("request_sha256"))
                and bool(model.get("response_sha256")) and int(model.get("elapsed_ms", -1)) >= 0
                and model.get("status") == 200, "model_call_evidence_missing")
        facts["model_evidence"] = {k: model[k] for k in ("model", "request_sha256", "response_sha256", "elapsed_ms", "status")}
        artifact = run["detail"].get("artifact") or report.get("artifact")
        require(isinstance(artifact, dict) and artifact.get("schema") == "project-artifact-package/1",
                "artifact_package_missing")
        require(artifact.get("document_sha256") == document_sha256, "package_document_binding_mismatch")
        files = artifact.get("files") or []
        require(len(files) >= 1, "artifact_files_empty")
        artifact_dir = Path(run["detail"].get("artifact_dir", "")) if run["detail"].get("artifact_dir") else None
        require(artifact_dir is not None and artifact_dir.is_dir(), "artifact_dir_missing")
        seen = set()
        for item in files:
            name = item.get("path", "")
            require(re.fullmatch(r"[A-Za-z0-9._/-]+", name) and ".." not in name and not name.startswith("/"),
                    "artifact_path_unsafe")
            require(name not in seen, "artifact_path_duplicate")
            seen.add(name)
            target = (artifact_dir / name).resolve()
            require(str(target).startswith(str(artifact_dir.resolve()) + os.sep), "artifact_escape")
            raw = target.read_bytes()
            require(len(raw) == item.get("size"), "artifact_size_mismatch")
            require(hashlib.sha256(raw).hexdigest() == item.get("sha256"), "artifact_digest_mismatch")
            require("content_hex" in item and bytes.fromhex(item["content_hex"]) == raw,
                    "artifact_content_hex_mismatch")
        require("index.html" in seen, "artifact_index_missing")
        html = (artifact_dir / "index.html").read_text(encoding="utf-8", errors="strict")
        # Static-text check only (run ea3aed16, session -41): no browser is
        # dragged into the acceptance harness. What is required comes from the
        # design document, never from selector names baked into this script.
        js_text = "\n".join((artifact_dir / n).read_text(encoding="utf-8", errors="strict")
                            for n in seen if n.endswith(".js"))
        selectors = declared_selectors(document_text)
        facts["declared_selectors"] = selectors
        if selectors:
            for selector in selectors:
                require(selector_in_artifact(selector, html, js_text),
                        f"stable_selector_missing:{selector}")
            facts["artifact_contract"] = "declared_selectors"
        else:
            require_generic_static_page(seen, html)
            facts["artifact_contract"] = "generic_static_page"
        facts["artifact_dir"] = str(artifact_dir)
        facts["artifact_files"] = sorted(seen)
        hits = scan_state_for_token(state_root, token, exclude=settings_path)
        require(not hits, "token_bytes_found_outside_settings")
        facts["token_absent_outside_settings"] = True
        facts.update(status="PASS_PROJECT_STORE_ADMISSION", artifact_sha256=artifact_sha256,
                     assignment_released=True, document_sha256=document_sha256)
    except ClosureCheckError as exc:
        facts["reason"] = str(exc)
    except (KeyError, TypeError, ValueError, sqlite3.Error, OSError) as exc:
        facts["reason"] = f"store_incomplete_or_malformed:{type(exc).__name__}"
    finally:
        connection.close()
    return facts


def _recover_unknown_run(session):
    """T6 resume-time auto-takeover: if the interrupted run is stuck `unknown`,
    ask the local `aw-cli recover-run` to drive the T5 query->fetch->replay chain
    so the run can reach `done`.

    Returns the run status after the attempt, or None when nothing was attempted
    (not unknown, no database, or no local aw-cli). The recover command needs the
    ordinary-user SSH key that the Worker's provisioning produced; that key is
    only available when the operator re-authenticated (the precondition the user
    accepted for T6). When it is missing, this leaves the run `unknown` and the
    normal admission poll reports the gap instead of inventing success.
    """
    database = session.get("database")
    if database is None or not Path(database).is_file():
        return None
    try:
        with contextlib.closing(sqlite3.connect(Path(database).as_uri() + "?mode=ro", uri=True)) as db:
            rows = db.execute(
                "SELECT id,status FROM runs WHERE json_extract(body,'$.template')='project-work-v1'"
            ).fetchall()
    except sqlite3.Error:
        return None
    if len(rows) != 1 or rows[0][1] != "unknown":
        return None
    run_id = rows[0][0]
    package = Path(session["package"])
    worker_cli = package / ("aw-cli.exe" if os.name == "nt" else "aw-cli")
    helper = package / "tools" / "paramiko_gateway.py"
    interpreter = package / "runtime" / "python" / "python.exe"
    gateway_path = Path(session["gateway_path"]).resolve()
    identity = json.loads(gateway_path.read_text(encoding="utf-8")).get("identity_file")
    if not (worker_cli.is_file() and helper.is_file() and identity and Path(identity).is_file()):
        # Precondition missing (no persisted SSH key). Do not fabricate success.
        return None
    require(worker_cli.is_file(), "recover_cli_missing")
    recovery = [str(worker_cli), "recover-run", "--config", str(gateway_path),
                "--run-id", run_id, "--identity-file", str(identity), "--helper", str(helper.resolve())]
    if interpreter.is_file():
        recovery += ["--python", str(interpreter)]
    completed = subprocess.run(recovery, cwd=str(package), env=environment, capture_output=True, timeout=200)
    if completed.returncode != 0:
        raise ClosureCheckError("recover_run_failed")
    try:
        status = json.loads(completed.stdout.decode("utf-8").strip().splitlines()[-1]).get("status")
    except (ValueError, IndexError):
        raise ClosureCheckError("recover_run_bad_output")
    return status


def append_recovery_note(evidence, status):
    """Best-effort record that resume attempted an auto-takeover and what the
    recover-run reported. Never authoritative on its own; the store admission is.
    """
    try:
        path = Path(evidence) / "recover-run.json"
        record = {"schema": "t6-recover-run/1", "status": status, "at": int(time.time())}
        write_json_new(path, record)
    except (OSError, ClosureCheckError):
        pass


def wait_for_admission(session, timeout=480):
    deadline = time.monotonic() + timeout
    facts = {"status": "NOT_ADMITTED", "reason": "controller_database_missing"}
    # The artifact contract is whatever this run's design document declares;
    # read it once instead of once per poll.
    try:
        document_text = Path(session["document"]).read_text(encoding="utf-8", errors="strict")
    except (OSError, UnicodeDecodeError) as exc:
        raise ClosureCheckError("design_document_unreadable") from exc
    settings_path = (require_saved_connection_settings(session)
                     if session.get("mode") == "onboarding" else None)
    recovered_once = False
    # Poll at least once even when the timeout has already elapsed: a timeout
    # bounds the waiting, it does not excuse skipping the only cheap attempt.
    while True:
        if session.get("database") is None:
            try:
                _refresh_generated_gateway(session)
            except ClosureCheckError as exc:
                if str(exc) != "generated_gateway_missing":
                    raise
        # T6 resume: an interrupted run may be stuck `unknown`; once, try the
        # local recover-run (T5 replay) to bring it to `done` before judging.
        if session.get("resume") and not recovered_once and session.get("database") is not None:
            recovered_once = True
            status = _recover_unknown_run(session)
            if status is not None:
                append_recovery_note(session["evidence"], status)
        if session.get("database") is not None and session["database"].is_file():
            gateway = session["gateway"]
            facts = inspect_project_store(session["database"], gateway["deployment"], gateway["worker_id"],
                                          gateway["artifact_sha256"], session["document_sha256"],
                                          session["evidence"] / "manager-state", session["model_token"],
                                          document_text, settings_path=settings_path)
            if facts["status"] == "PASS_PROJECT_STORE_ADMISSION":
                if settings_path is not None:
                    # Check outside the database against the complete private evidence tree.
                    for field in ("model_token", "root_password"):
                        require(not scan_state_for_token(session["evidence"], session[field], exclude=settings_path),
                                f"{field}_bytes_found_outside_settings")
                    facts["plaintext_connection_settings_verified"] = True
                break
        require(session["process"].poll() is None, "manager_exited_before_admission")
        if time.monotonic() >= deadline:
            break
        time.sleep(1.0)
    if session.get("capture_windows", True):
        session["ui"].capture(session["hwnd"], session["process"].pid, session["evidence"] / "window-terminal.png")
    write_evidence(session["evidence"], "store-acceptance.json", facts)
    return facts


def run_project_closure(evidence, secrets, prepare, manager, dispatch, verify, page=None, resume=False):
    evidence = Path(evidence)
    if resume:
        require(evidence.is_dir(), "resume_evidence_missing")
    else:
        evidence.mkdir(parents=True, exist_ok=False)
    result = {"schema": "manager-project-closure/1", "status": "BLOCKED_OR_FAILED",
              "dispatch": "NOT_RUN", "store": "NOT_RUN", "page": "NOT_RUN",
              "credential_cleanup": "NOT_CONFIRMED"}
    stage = "credential_acquire"
    try:
        with secrets() as (key, token):
            stage = "remote_prepare"
            prepared = prepare((key, token), evidence) if prepare.__code__.co_argcount == 2 else prepare(args_ref[0], (key, token), evidence)
            stage = "manager_open"
            with manager((key, token), prepared, evidence) as session:
                session["resume"] = resume
                stage = "manager_dispatch"
                dispatch(session)
                result["dispatch"] = session.get("dispatch_state", "GUI_INPUT_SENT")
                stage = "store_acceptance"
                result["store"] = verify(session)
                facts = result["store"]
                require(isinstance(facts, dict)
                        and facts.get("status") == "PASS_PROJECT_STORE_ADMISSION"
                        and bool(facts.get("run_id"))
                        and facts.get("used_slots") == 0,
                        "store_admission_missing")
                stage = "manager_diag"
                result["manager_diag"] = inspect_manager_diag(
                    session["evidence"] / "manager-state", facts["run_id"])
                require(result["manager_diag"]["status"] == "PASS_MANAGER_DIAG_SURVIVAL",
                        "manager_diag_survival_missing")
                if page is not None:
                    # The page interactions act on the run's produced page, so
                    # they follow the recorded admission. The same driver
                    # entry is safe to call again: applied commands are skipped.
                    stage = "manager_page"
                    require(page(session) == "FINISHED", "page_finish_receipt_missing")
                    result["page"] = "DONE"
                stage = "manager_close"
        result["credential_cleanup"] = "PASS"
        result["status"] = "PASS_MANAGER_PROJECT_CLOSURE"
    except Exception as exc:
        result["failed_stage"] = stage
        result["error_type"] = type(exc).__name__
        if isinstance(exc, ClosureCheckError):
            result["failure_reason"] = str(exc)
    finally:
        write_evidence(evidence, "result.json", result)
    return result


args_ref = []


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    run = commands.add_parser("run", help="Private stdin and local SQLite settings; one project dispatch")
    run.add_argument("--evidence-dir", required=True)
    run.add_argument("--host", required=True)
    run.add_argument("--root-user", required=True)
    run.add_argument("--model-base-url", required=True)
    run.add_argument("--model", required=True)
    run.add_argument("--package", required=True)
    run.add_argument("--package-manifest", required=True)
    run.add_argument("--document", required=True)
    run.add_argument("--secrets-stdin", action="store_true", required=True)
    run.add_argument("--resume", action="store_true",
                     help="Continue an interrupted run: no GUI input is repeated")
    action = commands.add_parser("action", help="Control the owned Manager window after visual review")
    action.add_argument("--evidence-dir", required=True)
    action.add_argument("--action", required=True, choices=("click", "click-at", "type-field", "provision",
                                                            "type-document", "type-text", "scroll", "capture",
                                                            "dispatch", "abort", "finish"))
    action.add_argument("--field", choices=("host", "root-user", "root-password", "model-base-url", "model-token", "model"))
    action.add_argument("--x", type=int)
    action.add_argument("--y", type=int)
    action.add_argument("--text", help="Text for type-text (never a credential)")
    action.add_argument("--delta", type=int, help="Wheel notches for scroll (negative = down)")
    args = parser.parse_args(argv)
    try:
        if args.command == "action":
            control = Path(args.evidence_dir).resolve() / "controls"
            require(control.is_dir(), "live_manager_controls_missing")
            used = [int(match.group(1)) for match in
                    (COMMAND_FILE.fullmatch(path.name) for path in control.iterdir()) if match]
            index = max(used, default=0) + 1
            require(args.action != "type-field" or args.field is not None, "onboarding_field_required")
            require(args.action != "type-text" or (args.text is not None and args.text.strip()),
                    "type_text_required")
            require(args.action != "scroll" or (args.x is not None and args.y is not None
                                                and args.delta is not None
                                                and 0 < abs(args.delta) <= SCROLL_DELTA_MAX),
                    "scroll_coordinates_required")
            write_json_new(control / f"command-{index:04d}.json", {"action": args.action, "field": args.field,
                                                                   "x": args.x, "y": args.y,
                                                                   "text": args.text, "delta": args.delta})
            print(json.dumps({"status": "GUI_COMMAND_QUEUED", "sequence": index}))
            return 0
        args_ref.append(args)
        evidence = Path(args.evidence_dir).resolve()
        result = run_project_closure(evidence,
            lambda: stdin_secrets_lease(sys.stdin.buffer),
            lambda secrets, ev: prepare_onboarding(args_ref[0], secrets, ev, resume=bool(args.resume)),
        lambda secrets, prepared, ev: manager_session(secrets, prepared, ev, resume=bool(args.resume)),
        drive_manager,
            wait_for_admission,
            page=drive_after_dispatch,
            resume=bool(args.resume))
        print(json.dumps(result, ensure_ascii=True))
        return 0 if result["status"] == "PASS_MANAGER_PROJECT_CLOSURE" else 2
    except Exception as exc:
        print(json.dumps({"status": "BLOCKED_OR_FAILED", "error_type": type(exc).__name__}), file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
