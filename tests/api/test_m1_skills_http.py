"""Black-box skill routes against the real isolated ``agentranchd.exe``.

The in-process tests (``tests/rust_api_skills.rs``) drive the skill routes
through a fake backend on a test-owned listener. This file runs the same
contract against the real daemon process: a published process, its own
loopback port, its own state directory on disk.

Boundary rules are those of ``test_m1_http.py``: an explicit
``AGENTRANCHD_EXE``, a fresh case root under ``<repo>/target/task-9-api``,
``http.client`` against ``127.0.0.1`` only, no model, no SSH, nothing real.
"""
from __future__ import annotations

import hashlib
import io
import json
import uuid
import zipfile

import pytest

from .test_m1_http import PROJECT_KEYS, UUID_RE, daemon  # noqa: F401

SKILL_UPLOAD_LIMIT = 8 * 1024 * 1024
BINDING_SCHEMA = "project-skills/1"


def skill_bundle(name: str, extra: dict[str, str] | None = None, compression: int = zipfile.ZIP_STORED) -> bytes:
    """One skill directory ``<name>/`` holding ``SKILL.md`` plus optional files."""
    skill_md = f"---\nname: {name}\ndescription: {name} written by the black-box test\n---\n\n# {name}\n\nbody\n"
    entries = {f"{name}/SKILL.md": skill_md}
    for path, text in (extra or {}).items():
        entries[f"{name}/{path}"] = text
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", compression) as archive:
        for path, text in entries.items():
            archive.writestr(path, text)
    return buffer.getvalue()


def upload(child, payload: bytes, content_type: str = "application/zip"):
    """POST a bundle; the caller asserts status and body."""
    return child.request("POST", "/v1/skills", body=payload, headers={"Content-Type": content_type}, timeout=30.0)


def upload_ok(child, name: str, **kwargs) -> dict:
    response = upload(child, skill_bundle(name, **kwargs))
    assert response.status == 200, f"{response.status} {response.body[:300]!r}"
    return response.payload()["skill"]


def coded(response) -> tuple[int, str]:
    """Status plus the stable error code, so a failure message shows both."""
    assert response.media_type == "application/json", f"{response.status} {response.body[:200]!r}"
    return response.status, response.error_code()


def listed(child) -> list[dict]:
    response = child.request("GET", "/v1/skills")
    assert response.status == 200, f"{response.status} {response.body[:300]!r}"
    return response.payload()["skills"]


def create_project(child) -> dict:
    """Create one real project through the command channel and return its receipt.

    The stream is opened before the command is submitted: a new subscription
    replays from the published head, so a receipt published before the
    subscription would never arrive and the wait would time out.
    """
    stream = child.open_sse()
    request_id = child.accept("project_create", {"name": "skills binding case"})
    receipt = stream.wait_receipt(request_id)
    created = receipt["result"]
    assert set(created) == PROJECT_KEYS
    assert UUID_RE.fullmatch(created["id"])
    return created


def wait_for_project(child, project_id: str) -> None:
    """The skill routes read the published snapshot, so wait until the project is in it."""
    child.wait_snapshot(lambda snap: any(p["id"] == project_id for p in snap["projects"]), "project in snapshot")


# ---------------------------------------------------------------------------
# Store: upload, list, preview, idempotent re-import
# ---------------------------------------------------------------------------


def test_upload_list_preview_and_idempotent_reimport(daemon):
    child = daemon("real")
    assert listed(child) == []

    skill = upload_ok(child, "demo", extra={"EVIDENCE.md": "ran\n"})
    assert set(skill) >= {"id", "name", "sha256", "description", "class", "source", "imported_at", "files"}
    assert skill["name"] == "demo"
    assert skill["class"] == "public"
    assert skill["source"] == "zip-upload"
    skill_id = skill["id"]
    # The only identifier the API accepts: name@<first 12 hex of sha256>.
    assert skill_id == f"demo@{skill['sha256'][:12]}"
    assert {entry["path"] for entry in skill["files"]} == {"EVIDENCE.md", "SKILL.md"}

    # Listing and detail agree with the upload response.
    assert [entry["id"] for entry in listed(child)] == [skill_id]
    detail = child.request("GET", f"/v1/skills/{skill_id}")
    assert detail.status == 200, f"{detail.status} {detail.body[:300]!r}"
    shown = detail.payload()["skill"]
    assert shown["id"] == skill_id
    assert "# demo" in shown["skill_md"]

    # Independent readback: the store on disk holds what the API reported.
    version_dir = child.state / "demo" / skill["sha256"][:12]
    stored_md = (version_dir / "SKILL.md").read_bytes()
    indexed = next(entry for entry in skill["files"] if entry["path"] == "SKILL.md")
    assert len(stored_md) == indexed["size"]
    assert hashlib.sha256(stored_md).hexdigest() == indexed["sha256"]
    assert (version_dir / "EVIDENCE.md").read_text(encoding="utf-8") == "ran\n"
    index = json.loads((child.state / "skills.json").read_text(encoding="utf-8"))
    assert [record["sha256"] for record in index["skills"]] == [skill["sha256"]]

    # Re-importing the same bytes is idempotent: one entry, same id.
    again = upload_ok(child, "demo", extra={"EVIDENCE.md": "ran\n"})
    assert again["id"] == skill_id
    assert len(listed(child)) == 1


def test_upload_rejections_are_coded_and_leave_no_state(daemon):
    child = daemon("real")

    # The content type is checked before any body is read.
    assert coded(upload(child, b"{}", content_type="application/json")) == (415, "unsupported_media_type")
    # A declared length one byte over the 8 MiB cap is refused from the header alone.
    declared = b"PK\x03\x04junk"
    refused = child.request(
        "POST",
        "/v1/skills",
        body=declared,
        headers={"Content-Type": "application/zip", "Content-Length": str(SKILL_UPLOAD_LIMIT + 1)},
    )
    assert refused.status == 413, f"{refused.status} {refused.body[:200]!r}"

    # Not a ZIP, and a valid ZIP without SKILL.md.
    assert coded(upload(child, b"this is not a zip file at all")) == (422, "bad_zip")
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as archive:
        archive.writestr("demo/notes.txt", "hello")
    assert coded(upload(child, buffer.getvalue())) == (422, "missing_skill_md")

    # The rejection leaves no stored state behind.
    assert listed(child) == []
    assert not (child.state / "skills.json").exists()
    assert not (child.state / "demo").exists()


def test_a_deflated_bundle_from_a_normal_zip_tool_is_accepted(daemon):
    child = daemon("real")
    skill = upload_ok(child, "packed", extra={"scripts/run.sh": "echo ran\n"}, compression=zipfile.ZIP_DEFLATED)
    assert skill["id"] == f"packed@{skill['sha256'][:12]}"
    assert {entry["path"] for entry in skill["files"]} == {"SKILL.md", "scripts/run.sh"}
    assert (child.state / "packed" / skill["sha256"][:12] / "scripts" / "run.sh").read_text(encoding="utf-8") == "echo ran\n"


# ---------------------------------------------------------------------------
# Delete
# ---------------------------------------------------------------------------


def test_delete_removes_only_a_known_wellformed_id(daemon):
    child = daemon("real")
    skill_id = upload_ok(child, "demo")["id"]
    version_dir = child.state / "demo" / skill_id.split("@", 1)[1]

    gone = child.request("DELETE", f"/v1/skills/{skill_id}")
    assert gone.status == 200, f"{gone.status} {gone.body[:200]!r}"
    assert gone.payload() == {"deleted": True}
    assert listed(child) == []
    assert not version_dir.exists()
    # The index file stays and no longer names the version (delete rewrites it, it does not remove it).
    assert json.loads((child.state / "skills.json").read_text(encoding="utf-8"))["skills"] == []

    # Deleting again is a plain 404; an id without the version part is refused.
    assert child.request("GET", f"/v1/skills/{skill_id}").status == 404
    assert child.request("DELETE", f"/v1/skills/{skill_id}").status == 404
    assert coded(child.request("DELETE", "/v1/skills/demo")) == (422, "bad_id")


# ---------------------------------------------------------------------------
# Project binding
# ---------------------------------------------------------------------------


def test_project_binding_round_trips_and_blocks_deletion(daemon):
    child = daemon("real")
    project = create_project(child)
    wait_for_project(child, project["id"])
    skill_id = upload_ok(child, "demo")["id"]
    path = f"/v1/projects/{project['id']}/skills"

    # Empty by default.
    assert child.request("GET", path).payload() == {"skills": []}

    bound = child.request("PUT", path, {"skills": [{"id": skill_id, "confirm_private": False}]})
    assert bound.status == 200, f"{bound.status} {bound.body[:300]!r}"
    assert bound.payload() == {"skills": [{"id": skill_id, "confirm_private": False}]}
    assert child.request("GET", path).payload() == bound.payload()

    # Independent readback: the binding file the manager's dispatch resolver reads.
    stored = json.loads((child.state / "projects" / project["id"] / "skills.json").read_text(encoding="utf-8"))
    assert stored == {"schema": BINDING_SCHEMA, "skills": [{"id": skill_id, "confirm_private": False}]}

    # A bound version cannot be deleted while any project names it.
    assert coded(child.request("DELETE", f"/v1/skills/{skill_id}")) == (409, "skill_in_use")
    assert child.request("GET", f"/v1/skills/{skill_id}").status == 200

    # Unknown skill ids are refused and leave the binding untouched.
    assert coded(child.request("PUT", path, {"skills": [{"id": "ghost@0123456789ab"}]})) == (422, "unknown_skill")
    assert child.request("GET", path).payload() == bound.payload()


def test_binding_for_an_unknown_project_is_not_found(daemon):
    child = daemon("real")
    skill_id = upload_ok(child, "demo")["id"]
    unknown = str(uuid.uuid4())

    assert child.request("GET", f"/v1/projects/{unknown}/skills").status == 404
    assert child.request("PUT", f"/v1/projects/{unknown}/skills", {"skills": [{"id": skill_id}]}).status == 404
    assert not (child.state / "projects" / unknown).exists()


def test_a_private_skill_binds_only_with_explicit_confirmation(daemon):
    child = daemon("real")
    project = create_project(child)
    wait_for_project(child, project["id"])
    # A private address in the bundle marks the whole skill private.
    private = upload_ok(child, "insider", extra={"EVIDENCE.md": "host 192.168.1.20\n"})
    assert private["class"] == "private"
    public = upload_ok(child, "demo")["id"]
    path = f"/v1/projects/{project['id']}/skills"

    assert coded(child.request("PUT", path, {"skills": [{"id": private["id"]}]})) == (422, "private_unconfirmed")
    assert child.request("GET", path).payload() == {"skills": []}

    confirmed = child.request("PUT", path, {"skills": [{"id": private["id"], "confirm_private": True}, {"id": public}]})
    assert confirmed.status == 200, f"{confirmed.status} {confirmed.body[:300]!r}"
    assert confirmed.payload() == {
        "skills": [{"id": private["id"], "confirm_private": True}, {"id": public, "confirm_private": False}]
    }


def test_a_tampered_skill_file_is_refused_by_preview_and_binding(daemon):
    child = daemon("real")
    project = create_project(child)
    wait_for_project(child, project["id"])
    skill = upload_ok(child, "demo")
    version_dir = child.state / "demo" / skill["sha256"][:12]
    (version_dir / "SKILL.md").write_text("tampered\n", encoding="utf-8")

    assert coded(child.request("GET", f"/v1/skills/{skill['id']}")) == (409, "skill_file_changed")
    path = f"/v1/projects/{project['id']}/skills"
    assert coded(child.request("PUT", path, {"skills": [{"id": skill['id']}]})) == (422, "skill_file_changed")
    assert child.request("GET", path).payload() == {"skills": []}

    # Re-importing the same bytes repairs the tampered copy: the store keeps the
    # version id (same content) but rewrites the files, so preview works again
    # without a delete-and-reimport dance.
    again = upload_ok(child, "demo")
    assert again["id"] == skill["id"]
    assert (version_dir / "SKILL.md").read_text(encoding="utf-8") != "tampered\n"
    assert child.request("GET", f"/v1/skills/{skill['id']}").status == 200
    bound = child.request("PUT", path, {"skills": [{"id": skill["id"]}]})
    assert bound.status == 200, f"{bound.status} {bound.body[:300]!r}"


def test_a_corrupt_store_index_is_reported_as_a_server_error(daemon):
    """A broken `skills.json` is server state, not a bad bundle.

    A 422 here would tell the caller their ZIP was rejected and invite them to
    re-upload the same valid bundle forever. The envelope is the shared fixed
    one and never quotes the store path.
    """
    child = daemon("real")
    project = create_project(child)
    wait_for_project(child, project["id"])
    (child.state / "skills.json").write_text("{not json", encoding="utf-8")

    upload_response = upload(child, skill_bundle("demo"))
    assert coded(upload_response) == (500, "internal")
    assert b"skills.json" not in upload_response.body

    assert child.request("GET", "/v1/skills").status == 500
    put = child.request("PUT", f"/v1/projects/{project['id']}/skills", {"skills": [{"id": "demo@0123456789ab"}]})
    assert coded(put) == (500, "internal")


def test_binding_through_an_uppercase_uuid_lands_where_the_manager_reads(daemon):
    child = daemon("real")
    project = create_project(child)
    wait_for_project(child, project["id"])
    skill_id = upload_ok(child, "demo")["id"]

    put = child.request("PUT", f"/v1/projects/{project['id'].upper()}/skills", {"skills": [{"id": skill_id}]})
    assert put.status == 200, f"{put.status} {put.body[:300]!r}"

    # One canonical directory, in the lowercase form the manager dispatches with.
    assert [entry.name for entry in (child.state / "projects").iterdir() if entry.name != "skills.json"] == [project["id"]]
    assert (child.state / "projects" / project["id"] / "skills.json").is_file()
    assert child.request("GET", f"/v1/projects/{project['id']}/skills").payload() == {"skills": [{"id": skill_id, "confirm_private": False}]}
