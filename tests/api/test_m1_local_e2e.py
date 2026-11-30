"""Local-mode end-to-end dispatch through the real isolated ``agentranchd.exe``.

``tests/api/test_m1_http.py`` runs every case with ``--real``, where dispatch is
a deliberate 403: Real mode never falls back to a local fixture. That leaves the
one execution path this machine can complete end to end — the bundled native
subprocess behind ``--local`` — with no black-box coverage at all. The only other
evidence for it is in-process Rust (``tests/rust_service.rs``, ``rust_local.rs``).

This file closes that gap against the real process: a published daemon in Local
mode, driven over plain ``http.client`` on loopback, taking one run from
``start_local`` through ``dispatch`` and ``report`` to a terminal ``unknown``
with owner evidence, then read back independently from the SQLite ledger and the
on-disk fixture directory.

Boundary rules are ``test_m1_http.py``'s: explicit ``AGENTRANCHD_EXE``, a fresh
case root under ``<repo>/target/task-9-api``, no model, no SSH, no external
network. The fixture child is the bundled ``aw-cli`` sibling, not a live Worker.
"""
from __future__ import annotations

import hashlib
import json
import sqlite3
import time

import pytest

from .test_m1_http import daemon  # noqa: F401  (fixture)
from .test_m1_http import PROJECT_KEYS, UUID_RE

TEMPLATE = "sum-native-v1"
FIXTURE_DEP = "native-local-fixture"


def receipt_after(child, stream, request_id: int) -> dict:
    """The command receipt for ``request_id`` on ``stream``."""
    receipt = stream.wait_receipt(request_id)
    assert receipt["request_id"] == request_id
    return receipt


def wait_run(child, predicate, description: str, deadline: float = 30.0) -> dict:
    """Wait until the single published run satisfies ``predicate``."""
    end = time.monotonic() + deadline
    last = None
    while time.monotonic() < end:
        snapshot = child.snapshot()[2]
        if snapshot["runs"]:
            last = snapshot["runs"][0]["run"]
            if predicate(last):
                return last
        if child.proc.poll() is not None:
            raise AssertionError(f"daemon exited while waiting for {description}; stderr={child.stderr_text()!r}")
        time.sleep(0.05)
    raise AssertionError(f"{description} not reached within {deadline:.0f}s; last run={last!r}")


def test_local_mode_places_and_reports_one_run_end_to_end(daemon):
    child = daemon("local")

    # Health and the initial published frame agree on mode and identity, and the
    # Local dependency is advertised before any command is submitted.
    health = child.request("GET", "/v1/health").payload()
    assert health["mode"] == "local"
    assert health["profile"] == "isolated"
    stream = child.open_sse()
    checkpoint = stream.next_frame(15.0)
    assert checkpoint.event == "snapshot"
    assert checkpoint.instance_id == child.endpoint["instance_id"]

    # 1) Start the bundled local fixture. In Local mode this is not the 403 the
    # Real-mode test asserts — it opens the native subprocess and verifier.
    started = child.accept("start_local", {})
    assert receipt_after(child, stream, started)["result"] == {"state": "ready", "simulated": True}
    ready = child.wait_snapshot(lambda s: s["readiness"] == "ready", "local runtime ready")
    assert ready["actor"] is not None and ready["actor"]["kind"] == "local"
    assert [dep["id"] for dep in ready["dependencies"]] == [FIXTURE_DEP]

    # 2) A project exists so the receipt shape and the snapshot projection can be
    # cross-checked, even though the local dispatch below is not project-bound.
    created_id = child.accept("project_create", {"name": "local e2e"})
    created = receipt_after(child, stream, created_id)["result"]
    assert set(created) == PROJECT_KEYS
    assert UUID_RE.fullmatch(created["id"])

    # 3) Dispatch the native sum fixture. Acceptance is not completion.
    dispatched = child.accept("dispatch", {"template": TEMPLATE})
    dispatch_receipt = receipt_after(child, stream, dispatched)
    assert set(dispatch_receipt["result"]) >= {"id", "status", "attempt", "session", "template"}
    run_id = dispatch_receipt["result"]["id"]
    assert dispatch_receipt["result"]["status"] != "success"
    assert dispatch_receipt["result"]["template"] == TEMPLATE

    # The run reaches the fixed terminal state: the fixture child exited, but the
    # owner's evidence is still required before the slot may be released.
    run = wait_run(child, lambda r: r["status"] == "unknown", "run reached unknown")
    assert run["id"] == run_id
    assert run["attempt"] == 1

    # 4) Report collects the child's exit evidence without inventing a pass.
    reported = child.accept("report", {"run_id": run_id})
    receipt_after(child, stream, reported)
    run = wait_run(
        child,
        lambda r: r["detail"].get("verification", {}).get("state") == "owner_evidence_required",
        "owner evidence required",
    )
    verification = run["detail"]["verification"]
    assert verification["state"] == "owner_evidence_required"
    # The child really ran: exit 0, the sum is correct, but verification is not
    # claimed as passed — that would be the owner's call, not the transcript's.
    assert verification["child_exit_code"] == 0
    assert verification["passed"] is None
    assert verification["contract"] == TEMPLATE
    assert verification["expected_sum"] == 6
    # The report the child produced parses to the expected sum; the verification
    # does not yet claim a pass — that is the owner's call on exit evidence.
    assert run["detail"]["report"]["sum"] == 6

    # The slot is held: unknown is not an exit proof, so the run keeps its seat.
    snapshot = child.snapshot()[2]
    node = next(entry for entry in snapshot["nodes"] if entry["id"] == "local-B")
    assert node["used"] == 1

    # -- independent readback: the daemon's own SQLite, not the API echo --------
    database = child.state / "controller.sqlite"
    connection = sqlite3.connect(f"file:{database}?mode=ro", uri=True, timeout=5.0)
    try:
        row = connection.execute("SELECT status, attempt FROM runs WHERE id = ?", (run_id,)).fetchone()
        assignment = connection.execute(
            "SELECT node, released FROM assignments WHERE run = ? AND attempt = 1", (run_id,)
        ).fetchone()
    finally:
        connection.close()
    assert row == ("unknown", 1)
    assert assignment == ("local-B", 0), "the slot was released without owner evidence"

    # -- independent readback: the fixture directory the child actually wrote ---
    fixtures = list((child.state / "fixtures").iterdir())
    assert len(fixtures) == 1, f"expected one fixture session, found {len(fixtures)}"
    session_dir = fixtures[0]
    result_path = session_dir / "result.json"
    result = json.loads(result_path.read_text(encoding="utf-8"))
    assert result["sum"] == 6 and result["schema"] == "native-sum/1"
    status = json.loads((session_dir / "status.json").read_text(encoding="utf-8"))
    assert status["exit_code"] == 0
    assert status["run_id"] == run_id
    # `artifact_sha256` is the digest of the report file the child wrote, not of
    # its stdout; recomputed here from the bytes on disk.
    assert hashlib.sha256(result_path.read_bytes()).hexdigest() == verification["artifact_sha256"]
    # The stdout the verification quotes is the bytes the child actually wrote.
    assert (session_dir / "stdout.bin").read_bytes() == verification["child_stdout"].encode("utf-8")

    # Local mode leaves a clean, honest shutdown: Ctrl+Break drains and exits 0.
    assert child.stop() == 0
    assert not (child.state / "api-endpoint.json").exists()


def test_local_mode_keeps_the_disabled_commands_disabled(daemon):
    """Opening Local's execution commands must not open the manager-local or
    remote ones: provisioning, skills, and the project workflow steps that need
    a real Worker stay refused over HTTP."""
    child = daemon("local")
    child.accept("start_local", {})
    child.wait_snapshot(lambda s: s["readiness"] == "ready", "local runtime ready")

    for kind, args in (
        ("provision_worker", {"host": "192.0.2.10", "root_user": "root", "root_password": "p",
                              "model_base_url": "https://127.0.0.1:9", "model_token": "t", "model": "m"}),
        ("gateway_configure", {"config_path": "C:/x.json"}),
        ("project_split", {"project_id": "00000000-0000-0000-0000-000000000000"}),
        ("project_start", {"project_id": "00000000-0000-0000-0000-000000000000"}),
        ("project_test", {"project_id": "00000000-0000-0000-0000-000000000000"}),
        ("project_accept", {"project_id": "00000000-0000-0000-0000-000000000000"}),
        ("project_import", {"project_id": "00000000-0000-0000-0000-000000000000", "path": "x.md"}),
    ):
        response = child.command(kind, args)
        # project_import is import-gated when a state dir exists, but the path is
        # still never forwarded raw: a non-staged name is a client error, not a
        # 202 acceptance.
        if kind == "project_import":
            assert response.status in (403, 422), f"{kind} answered {response.status}"
            continue
        assert response.status == 403, f"{kind} answered {response.status}"
        assert response.error_code() == "command_disabled"
