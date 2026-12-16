import importlib.util
import json
import tempfile
import unittest
import hashlib
import errno
import re
import socket
import stat
import subprocess
import sys
import threading
import types
from unittest.mock import patch
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
HELPER = ROOT / "tools" / "paramiko_provision.py"


def load_helper():
    spec = importlib.util.spec_from_file_location("paramiko_provision", HELPER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class ProvisionContractTests(unittest.TestCase):
    def setUp(self):
        self.helper = load_helper()

    def test_frame_round_trip_keeps_secrets_out_of_metadata(self):
        metadata = {
            "schema": "worker-provision/1",
            "host": "172.28.8.221",
            "root_user": "root",
            "model_base_url": "https://172.28.8.128:18317",
            "model": "gpt-6.1-sol",
            "output_dir": str(Path(tempfile.gettempdir()) / "manager-provisioning" / "worker-test"),
        }
        frame = self.helper.encode_frame(metadata, b"root-password", b"api-key")
        decoded, root_password, token = self.helper.decode_frame(frame)
        self.assertEqual(decoded, metadata)
        self.assertEqual(root_password, b"root-password")
        self.assertEqual(token, b"api-key")
        self.assertNotIn(b"root-password", json.dumps(metadata).encode())
        self.assertNotIn(b"api-key", json.dumps(metadata).encode())

    def test_invalid_user_input_is_rejected_without_network(self):
        with self.assertRaisesRegex(ValueError, "HTTPS"):
            self.helper.validate_request({
                "schema": "worker-provision/1",
                "host": "172.28.8.221",
                "root_user": "root",
                "model_base_url": "http://model.example",
                "model": "gpt-6.1-sol",
            }, b"password", b"token")

    def test_result_redaction_never_contains_secret_bytes(self):
        result = self.helper.redacted_result(
            "BLOCKED_OR_FAILED", failed_stage="endpoint", error_type="certificate_error",
            next_step="检查第三方服务地址和证书",
            root_password=b"root-password", model_token=b"api-key",
        )
        encoded = json.dumps(result, ensure_ascii=False).encode()
        self.assertNotIn(b"root-password", encoded)
        self.assertNotIn(b"api-key", encoded)
        self.assertEqual(result["schema"], "worker-provision/1")

    def test_missing_paramiko_is_reported_as_helper_runtime_unavailable(self):
        with patch.dict(sys.modules, {"paramiko": None}):
            with self.assertRaises(self.helper.LocalPrerequisiteError) as caught:
                self.helper._verify_helper_runtime()
        self.assertEqual(caught.exception.error_type, "helper_runtime_unavailable")
        self.assertIn("paramiko", caught.exception.next_step)
        self.assertIn("260", caught.exception.next_step)

    def test_connect_ssh_runtime_import_failure_does_not_blame_credentials(self):
        with tempfile.TemporaryDirectory() as temp:
            known = Path(temp) / "known_hosts"
            known.write_text("", encoding="ascii")
            with patch.dict(sys.modules, {"paramiko": None}):
                with self.assertRaises(self.helper.ProvisionStageError) as caught:
                    self.helper.connect_ssh(
                        "192.0.2.10", "root", known, password=b"root-password", port=22)
        self.assertEqual(caught.exception.error_type, "helper_runtime_unavailable")

    def test_main_reports_runtime_failure_with_attempt_identity(self):
        import io
        with tempfile.TemporaryDirectory() as temp:
            metadata = dict(request_metadata(), output_dir=str(Path(temp) / "output"))
            stdin = types.SimpleNamespace(buffer=io.BytesIO(
                self.helper.encode_frame(metadata, b"root-password", b"api-secret")))
            stdout = types.SimpleNamespace(buffer=io.BytesIO())
            with patch.dict(sys.modules, {"paramiko": None}), \
                 patch.object(sys, "stdin", stdin), patch.object(sys, "stdout", stdout):
                code = self.helper.main()
        self.assertEqual(code, 2)
        result, private_key = self.helper.decode_result_frame(stdout.buffer.getvalue())
        self.assertEqual(result["status"], "BLOCKED_OR_FAILED")
        self.assertEqual(result["error_type"], "helper_runtime_unavailable")
        self.assertEqual(result["attempt_id"], metadata["attempt_id"])
        self.assertEqual(result["failed_stage"], "local_prerequisites")
        self.assertIn("paramiko", result["next_step"])
        self.assertEqual(private_key, b"")

    def test_unique_staging_directory_never_overwrites(self):
        with tempfile.TemporaryDirectory() as temp:
            first = self.helper.create_unique_staging(Path(temp), "worker")
            second = self.helper.create_unique_staging(Path(temp), "worker")
            self.assertNotEqual(first, second)
            self.assertTrue(first.is_dir())
            self.assertTrue(second.is_dir())

    def test_endpoint_config_does_not_accept_token_field(self):
        with self.assertRaisesRegex(ValueError, "token"):
            self.helper.build_endpoint_config(
                "https://172.28.8.128:18317", "gpt-6.1-sol", "CERT", token="api-key"
            )


PROJECT_CAPABILITIES = (b'{"schema":"worker-capabilities/1","binary":"aw-cli","platform":"linux",'
                        b'"owner_exec_templates":["sum-v1","project-work-v1"],'
                        b'"model_token_frame":"u32be-utf8/1","live_output":"AO-LIVE/1"}\n')


class _FakeChannel:
    """Minimal paramiko channel: bounded stream reads plus an exit status."""

    def __init__(self, out=b"", err=b"", status=0):
        self._out = bytearray(out)
        self._err = bytearray(err)
        self._status = status

    def recv_ready(self):
        return bool(self._out)

    def recv(self, size):
        chunk = bytes(self._out[:size])
        del self._out[:size]
        return chunk

    def recv_stderr_ready(self):
        return bool(self._err)

    def recv_stderr(self, size):
        chunk = bytes(self._err[:size])
        del self._err[:size]
        return chunk

    def exit_status_ready(self):
        return True

    def recv_exit_status(self):
        return self._status

    def close(self):
        pass


class _FakeSide:
    def __init__(self, channel):
        self.channel = channel
        self.closed = False

    def read(self, _size=-1):
        return b""

    def recv_exit_status(self):
        return self.channel.recv_exit_status()

    def close(self):
        self.closed = True


def chan_streams(out=b"", err=b"", status=0):
    channel = _FakeChannel(out, err, status)
    return _FakeSide(channel), _FakeSide(channel), _FakeSide(channel)


class _FakeHandle:
    def __init__(self, entry, append):
        self.entry = entry
        self.pos = len(entry["data"]) if append else 0

    def write(self, chunk):
        data = bytearray(self.entry["data"])
        if self.pos > len(data):
            data.extend(b"\x00" * (self.pos - len(data)))
        data[self.pos:self.pos + len(chunk)] = chunk
        self.pos += len(chunk)
        self.entry["data"] = bytes(data)
        return len(chunk)

    def read(self, size=-1):
        data = self.entry["data"][self.pos:] if size < 0 else self.entry["data"][self.pos:self.pos + size]
        self.pos += len(data)
        return data

    def seek(self, pos):
        self.pos = pos

    def tell(self):
        return self.pos

    def flush(self):
        pass

    def close(self):
        pass

    def __enter__(self):
        return self

    def __exit__(self, *_args):
        return False


class _FakeFileSystem:
    def __init__(self, identity, home="/home/operator"):
        self.identity = identity
        self.files = {}
        self.dirs = {home: {"mode": 0o700, "uid": identity["uid"], "gid": identity["gid"]}}
        for sub in ("lib",):
            self.dirs[f"{home}/{sub}"] = {"mode": 0o700, "uid": identity["uid"], "gid": identity["gid"]}

    def _attrs(self, path, is_dir, entry):
        mode = entry["mode"] | (stat.S_IFDIR if is_dir else stat.S_IFREG)
        size = 0 if is_dir else len(entry["data"])
        return types.SimpleNamespace(st_mode=mode, st_size=size, st_uid=entry["uid"], st_gid=entry["gid"])

    def stat(self, path):
        if path in self.dirs:
            return self._attrs(path, True, self.dirs[path])
        if path in self.files:
            return self._attrs(path, False, self.files[path])
        raise FileNotFoundError(errno.ENOENT, path)

    def open_file(self, path, mode):
        if "w" in mode or "a" in mode or "x" in mode:
            if path not in self.files:
                self.files[path] = {"data": b"", "mode": 0o600,
                                    "uid": self.identity["uid"], "gid": self.identity["gid"]}
            elif "w" in mode and "a" not in mode:
                self.files[path]["data"] = b""
            return _FakeHandle(self.files[path], "a" in mode)
        if path not in self.files:
            raise FileNotFoundError(errno.ENOENT, path)
        return _FakeHandle(self.files[path], False)

    def put_bytes(self, path, data, mode=0o600):
        self.files[path] = {"data": bytes(data), "mode": mode,
                            "uid": self.identity["uid"], "gid": self.identity["gid"]}

    def mkdir(self, path, mode=0o700):
        self.dirs.setdefault(path, {"mode": mode, "uid": self.identity["uid"], "gid": self.identity["gid"]})


class _FakeSftp:
    def __init__(self, filesystem):
        self.fs = filesystem
        self.closed = False

    def stat(self, path):
        return self.fs.stat(path)

    def open(self, path, mode):
        return self.fs.open_file(path, mode)

    def remove(self, path):
        if path not in self.fs.files:
            raise FileNotFoundError(errno.ENOENT, path)
        del self.fs.files[path]

    def chmod(self, path, mode):
        if path in self.fs.files:
            self.fs.files[path]["mode"] = mode
        elif path in self.fs.dirs:
            self.fs.dirs[path]["mode"] = mode
        else:
            raise FileNotFoundError(errno.ENOENT, path)

    def close(self):
        self.closed = True


class FakeRemote:
    """In-memory SFTP tree plus the exact remote shell commands we emit."""

    def __init__(self, identity, home="/home/operator", preflight=False):
        self.identity = identity
        self.fs = _FakeFileSystem(identity, home)
        self.preflight = preflight
        self.commands = []
        self.closed = False

    def open_sftp(self):
        return _FakeSftp(self.fs)

    def close(self):
        self.closed = True

    def exec_command(self, command, timeout=None):
        self.commands.append(command)
        status = 0
        out, err = b"", b""
        try:
            out, err, status = self._run(command)
        except Exception as exc:  # pragma: no cover - surfaces as command failure
            err, status = str(exc).encode(), 1
        return chan_streams(out, err, status)

    def _run(self, command):
        fs = self.fs
        identity = self.identity
        if command.startswith("set -eu; umask 077; mkdir -p"):
            for match in re.finditer(r"mkdir -p ([^;\s]+)", command):
                fs.mkdir(match.group(1), 0o700)
            chmod = re.search(r"chmod 700 ([^;\s]+)(?: ([^;\s]+))?", command)
            if chmod:
                for path in chmod.groups():
                    if path and path in fs.dirs:
                        fs.dirs[path]["mode"] = 0o700
            return b"", b"", 0
        if command.startswith("set -eu; umask 077; printf"):
            match = re.search(r"printf '%s\\n' ([^;\s]+) > ([^;\s]+)", command)
            version, path = match.group(1), match.group(2)
            fs.put_bytes(path, (version + "\n").encode(), 0o600)
            return b"", b"", 0
        if "ln --" in command:
            link = re.search(r"ln -- ([^;\s]+) ([^;\s]+)", command)
            src, dest = link.group(1), link.group(2)
            if src in fs.files:
                fs.files[dest] = dict(fs.files[src])
                return b"", b"", 0
            copy = re.search(r"cp -f -- ([^;\s]+) ([^;\s]+)", command)
            fs.files[dest] = dict(fs.files[copy.group(1)])
            return b"", b"", 0
        if command.startswith("set -eu; umask 077; cp -f --"):
            copy = re.search(r"cp -f -- ([^;\s]+) ([^;\s]+)", command)
            fs.files[copy.group(2)] = dict(fs.files[copy.group(1)])
            return b"", b"", 0
        if command.startswith('set -eu; test "$(id -u)"'):
            if self.preflight:
                return (b'{"binary":"aw-cli"}\nusage: owner-exec --config FILE\n'
                        + PROJECT_CAPABILITIES), b"", 0
            return b"", b"", 0
        if "rm -rf --" in command:
            target = re.search(r"rm -rf -- ([^;\s]+)", command).group(1)
            for path in [p for p in fs.files if p == target or p.startswith(target + "/")]:
                del fs.files[path]
            for path in [p for p in fs.dirs if p == target or p.startswith(target + "/")]:
                del fs.dirs[path]
            return b"", b"", 0
        if command.startswith("set -eu; stat -c") or command.startswith("stat -c") \
                or command.startswith("sha256sum"):
            return self._identity_output(command), b"", 0
        if "for d in" in command and "stat -c %Y" in command:
            base = re.search(r"for d in ([^;\s]+)/\*/;", command).group(1)
            lines = []
            for path, entry in fs.dirs.items():
                if path == base or not path.startswith(base + "/"):
                    continue
                name = path[len(base) + 1:]
                if "/" in name:
                    continue
                lines.append(f"{entry.get('mtime', 0)}\t{name}")
            return ("\n".join(lines) + ("\n" if lines else "")).encode(), b"", 0
        if "cross-runtime-*" in command and ".asset-version" in command:
            lines = []
            for path, entry in fs.files.items():
                if path.endswith("/.asset-version") and "/cross-runtime-" in path:
                    lines.append(entry["data"].decode().strip())
            return ("\n".join(lines) + ("\n" if lines else "")).encode(), b"", 0
        raise AssertionError("unexpected synthetic SSH command")

    def _identity_output(self, command):
        fs = self.fs
        pattern = re.compile(r"stat -c '%u %g %a %s %n' ([^;\s]+)|sha256sum ([^;\s]+)|cat -- ([^;\s]+)")
        lines = []
        for match in pattern.finditer(command):
            if match.group(1):
                path = match.group(1)
                attrs = fs.stat(path)
                lines.append(f"{attrs.st_uid} {attrs.st_gid} {stat.S_IMODE(attrs.st_mode):o} "
                             f"{attrs.st_size} {path}")
            elif match.group(2):
                path = match.group(2)
                lines.append(f"{hashlib.sha256(fs.files[path]['data']).hexdigest()}  {path}")
            else:
                path = match.group(3)
                lines.append(fs.files[path]["data"].decode().strip())
        return ("\n".join(lines) + "\n").encode()


def request_metadata():
    return {"schema": "worker-provision/1", "host": "192.0.2.10", "root_user": "root",
            "model_base_url": "https://model.example", "model": "test-model",
            "output_dir": str(Path(tempfile.gettempdir()) / "manager-provisioning" / "worker-test"),
            "attempt_id": "attempt-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}


def write_local_files(root, files):
    local = {}
    for name, content in files.items():
        path = root / name
        path.write_bytes(content)
        local[name] = path
    return local


def expected_records(files):
    return {name: {"bytes": len(content), "sha256": hashlib.sha256(content).hexdigest()}
            for name, content in files.items()}


UPLOAD_FILES = {
    "aw-cli": b"worker-binary-contents",
    "libsqlite3.so.0": b"loader-binary-contents",
    "worker.json": b'{"schema":"native-worker-config/1"}',
    "model-endpoint.json": b'{"schema":"model-endpoint/1"}',
    "protocol.key": b"p" * 32,
}
UPLOAD_IDENTITY = {"user": "operator", "uid": 1007, "gid": 1011, "home": "/home/operator"}
UPLOAD_ROOT = "/home/operator/cross-runtime-aaaaaaaaaaaa"


class ProvisionBoundaryTests(unittest.TestCase):
    def setUp(self):
        self.helper = load_helper()

    def test_malformed_origins_and_metadata_secrets_are_rejected(self):
        for url in ("https://bad host", "https://model.example:99999", "https://model.example:abc",
                    "https://model.example\n", "https://user@model.example", "https://model.example/v1"):
            with self.subTest(url=url), self.assertRaises(ValueError):
                self.helper.validate_request(dict(request_metadata(), model_base_url=url), b"password", b"token")
        for field in ("password", "root_password", "token", "model_token", "api_key"):
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.helper.encode_frame(dict(request_metadata(), **{field: "must-not-serialize"}), b"password", b"token")

    def test_result_rejects_nested_secret_facts_and_redacts_echoes(self):
        with self.assertRaises(ValueError):
            self.helper.redacted_result("BLOCKED_OR_FAILED", facts={"api_key": "secret"})
        result = self.helper.redacted_result("BLOCKED_OR_FAILED", failed_stage="input",
            error_type="input_error", next_step="echo root-password api-key",
            root_password=b"root-password", model_token=b"api-key")
        encoded = json.dumps(result)
        self.assertNotIn("root-password", encoded)
        self.assertNotIn("api-key", encoded)

    def test_staging_prefix_cannot_escape_parent(self):
        with tempfile.TemporaryDirectory() as temp:
            for prefix in ("../outside", "/absolute", "..", "a/b", "a\\b"):
                with self.subTest(prefix=prefix), self.assertRaises(ValueError):
                    self.helper.create_unique_staging(Path(temp), prefix)

    def test_helper_requires_a_new_manager_owned_output_directory(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for output in ("relative-output", str(root), str(root / ".." / "escape")):
                with self.subTest(output=output), self.assertRaisesRegex(ValueError, "output_dir"):
                    self.helper.validate_request(
                        dict(request_metadata(), output_dir=output), b"password", b"token", require_output_dir=True,
                    )
            target = root / "provisioning" / "worker-new"
            self.helper.validate_request(
                dict(request_metadata(), output_dir=str(target)), b"password", b"token", require_output_dir=True,
            )
            self.assertFalse(target.exists(), "validation must not create the Manager-owned directory")

    def test_in_progress_attempt_directory_is_accepted_by_later_stage_validation(self):
        # Regression: bootstrap re-validates the same metadata after this
        # attempt created its directory and wrote progress.jsonl. The strict
        # entry rule must stay strict, while later stages accept only that
        # progress-only in-progress shape.
        with tempfile.TemporaryDirectory() as temp:
            attempt = Path(temp) / "provisioning" / "worker-attempt"
            attempt.mkdir(parents=True)
            (attempt / "progress.jsonl").write_text('{"stage":"connect"}\n', encoding="utf-8")
            metadata = dict(request_metadata(), output_dir=str(attempt))
            with self.assertRaisesRegex(ValueError, "output_dir"):
                self.helper._validate_metadata(metadata)
            self.helper._validate_metadata(metadata, allow_existing_output=True)
            (attempt / "unexpected.txt").write_text("x", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "output_dir"):
                self.helper._validate_metadata(metadata, allow_existing_output=True)

    def test_helper_rejects_output_directory_symlink(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            real = root / "real"
            real.mkdir()
            link = root / "link"
            try:
                link.symlink_to(real, target_is_directory=True)
            except OSError as exc:
                self.skipTest(f"directory symlink unavailable: {exc}")
            with self.assertRaisesRegex(ValueError, "symlink"):
                self.helper.validate_request(
                    dict(request_metadata(), output_dir=str(link)), b"password", b"token", require_output_dir=True,
                )

    def test_frame_rejects_truncation_trailing_and_clears_owned_secret_buffers(self):
        frame = self.helper.encode_frame(request_metadata(), b"password", b"token")
        for bad in (frame[:4], frame[:-1], frame + b"x"):
            with self.assertRaises(ValueError):
                self.helper.decode_frame(bad)
        raw = bytearray(frame)
        password = bytearray(b"password")
        token = bytearray(b"token")
        self.helper.clear_buffers(raw, password, token)
        self.assertEqual(raw, bytearray(len(frame)))
        self.assertEqual(password, bytearray(8))
        self.assertEqual(token, bytearray(5))

    def test_result_frame_keeps_private_key_outside_json(self):
        result = {"schema": "worker-provision/1", "status": "PASS_WORKER_PROVISION", "preflight": True}
        frame = self.helper.encode_result_frame(result, b"synthetic-private-key")
        magic = b"AW-WORKER-PROVISION-RESULT/1\n"
        self.assertTrue(frame.startswith(magic))
        size = int.from_bytes(frame[len(magic):len(magic) + 4], "big")
        metadata = frame[len(magic) + 4:len(magic) + 4 + size]
        self.assertNotIn(b"synthetic-private-key", metadata)
        self.assertEqual(json.loads(metadata), result)
        self.assertTrue(frame.endswith(b"synthetic-private-key"))

    def test_result_frame_round_trip_and_rejects_trailing_bytes(self):
        result = {"schema": "worker-provision/1", "status": "BLOCKED_OR_FAILED", "error_type": "preflight"}
        frame = self.helper.encode_result_frame(result, b"private-key")
        decoded, private_key = self.helper.decode_result_frame(frame)
        self.assertEqual(decoded, result)
        self.assertEqual(private_key, b"private-key")
        with self.assertRaises(ValueError):
            self.helper.decode_result_frame(frame + b"trailing")
        with self.assertRaises(ValueError):
            self.helper.decode_result_frame(frame[:-1])

    def test_asset_bundle_hashes_checked_before_use(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            worker = b"\x7fELF\x02\x01\x01" + b"\x00" * 57
            loader = worker + b"sqlite"
            (root / "aw-cli").write_bytes(worker)
            (root / "libsqlite3.so.0").write_bytes(loader)
            manifest = {"schema": "worker-provision-assets/1", "version": "0.2.0",
                "worker": {"path": "aw-cli", "bytes": len(worker), "sha256": hashlib.sha256(worker).hexdigest()},
                "loader": {"path": "libsqlite3.so.0", "bytes": len(loader), "sha256": hashlib.sha256(loader).hexdigest()}}
            path = root / "provision-assets.json"
            path.write_text(json.dumps(manifest), encoding="utf-8")
            assets = self.helper.load_assets(path, "0.2.0")
            self.assertEqual(assets["worker"]["sha256"], hashlib.sha256(worker).hexdigest())
            (root / "aw-cli").write_bytes(worker + b"changed")
            with self.assertRaises(ValueError):
                self.helper.load_assets(path, "0.2.0")
            with self.assertRaises(ValueError):
                self.helper.load_assets(path, "0.1.0")

    def test_prepare_local_provisioning_loads_explicit_trust_and_assets(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            worker = b"synthetic-worker"
            loader = b"synthetic-loader"
            (root / "aw-cli").write_bytes(worker)
            (root / "libsqlite3.so.0").write_bytes(loader)
            (root / "provision-assets.json").write_text(json.dumps({
                "schema": "worker-provision-assets/1", "version": "0.2.0",
                "worker": {"path": "aw-cli", "bytes": len(worker), "sha256": hashlib.sha256(worker).hexdigest()},
                "loader": {"path": "libsqlite3.so.0", "bytes": len(loader), "sha256": hashlib.sha256(loader).hexdigest()},
            }), encoding="utf-8")
            (root / "known_hosts").write_text("synthetic-host-key\n", encoding="ascii")
            certificate = "-----BEGIN CERTIFICATE-----\nsynthetic\n-----END CERTIFICATE-----\n"
            (root / "model-ca.pem").write_text(certificate, encoding="ascii")
            prepared = self.helper.prepare_local_provisioning(request_metadata(), {
                "schema": "worker-provision-prerequisites/1",
                "asset_manifest": "provision-assets.json",
                "asset_version": "0.2.0",
                "known_hosts": "known_hosts",
                "tls_certificate": "model-ca.pem",
            }, root)
            self.assertEqual(prepared["assets"]["worker"]["content"], worker)
            self.assertEqual(prepared["known_hosts"], str((root / "known_hosts").resolve()))
            self.assertEqual(prepared["endpoint"]["certificate_pem"], certificate)

    def test_prepare_local_provisioning_identifies_each_missing_prerequisite(self):
        prerequisites = {
            "schema": "worker-provision-prerequisites/1",
            "asset_manifest": "provision-assets.json",
            "asset_version": "0.2.0",
            "known_hosts": "known_hosts",
            "tls_certificate": "model-ca.pem",
        }
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for missing, error_type in (
                ("provision-assets.json", "assets_unavailable"),
                ("known_hosts", "known_hosts_unavailable"),
                ("model-ca.pem", "tls_certificate_unavailable"),
            ):
                with self.subTest(missing=missing):
                    for path in root.iterdir():
                        path.unlink()
                    worker = b"synthetic-worker"
                    loader = b"synthetic-loader"
                    if missing != "provision-assets.json":
                        (root / "aw-cli").write_bytes(worker)
                        (root / "libsqlite3.so.0").write_bytes(loader)
                        (root / "provision-assets.json").write_text(json.dumps({
                            "schema": "worker-provision-assets/1", "version": "0.2.0",
                            "worker": {"path": "aw-cli", "bytes": len(worker), "sha256": hashlib.sha256(worker).hexdigest()},
                            "loader": {"path": "libsqlite3.so.0", "bytes": len(loader), "sha256": hashlib.sha256(loader).hexdigest()},
                        }), encoding="utf-8")
                    if missing != "known_hosts":
                        (root / "known_hosts").write_text("synthetic-host-key\n", encoding="ascii")
                    if missing != "model-ca.pem":
                        (root / "model-ca.pem").write_text(
                            "-----BEGIN CERTIFICATE-----\nsynthetic\n-----END CERTIFICATE-----\n", encoding="ascii")
                    with self.assertRaises(self.helper.LocalPrerequisiteError) as caught:
                        self.helper.prepare_local_provisioning(request_metadata(), prerequisites, root)
                    self.assertEqual(caught.exception.error_type, error_type)

    def test_unknown_host_is_rejected_before_password_authentication(self):
        import paramiko
        host_key = paramiko.RSAKey.generate(2048)
        authenticated = []
        class Server(paramiko.ServerInterface):
            def check_auth_password(self, username, password):
                authenticated.append(username)
                return paramiko.AUTH_SUCCESSFUL
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(5)
        port = listener.getsockname()[1]
        def serve():
            transport = None
            try:
                connection, _ = listener.accept()
                transport = paramiko.Transport(connection)
                transport.add_server_key(host_key)
                transport.start_server(server=Server())
                transport.accept(2)
            except (EOFError, OSError, paramiko.SSHException):
                pass
            finally:
                if transport:
                    transport.close()
        thread = threading.Thread(target=serve, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as temp:
                known = Path(temp) / "known_hosts"
                known.write_text("", encoding="ascii")
                with self.assertRaises(paramiko.SSHException):
                    self.helper.connect_ssh(
                        "127.0.0.1", "root", known,
                        password=b"never-send-this", port=port,
                    )
                self.assertEqual(known.read_text(), "")
                self.assertEqual(authenticated, [], "unknown host must fail before password auth")
        finally:
            listener.close()
            thread.join(5)

    def test_generate_worker_key_returns_private_bytes_and_public_line(self):
        private_key, public_line = self.helper.generate_worker_key()
        self.assertGreater(len(private_key), 100)
        self.assertTrue(private_key.startswith(b"-----BEGIN RSA PRIVATE KEY-----"))
        self.assertRegex(public_line, r"^ssh-rsa [A-Za-z0-9+/=]+$")
        self.assertNotIn(private_key, public_line.encode())

    def test_identity_verification_and_ordinary_user_discovery_are_bounded(self):
        class Stream:
            def __init__(self, value):
                self.value = value
                self.channel = self
            def read(self, _limit=-1):
                return self.value
            def recv_exit_status(self):
                return 0
            def close(self):
                pass
        class Client:
            def __init__(self, values):
                self.values = iter(values)
            def exec_command(self, _command, timeout=15):
                stdout_value = next(self.values)
                return Stream(b""), Stream(stdout_value), Stream(b"")
        self.assertTrue(self.helper.verify_root_identity(Client([b"0\n"])))
        identity = self.helper.discover_ordinary_user(Client([
            b"ubuntu:x:1000:1000::/home/ubuntu:/bin/bash\n"
        ]))
        self.assertEqual(identity["user"], "ubuntu")
        self.assertEqual(identity["home"], "/home/ubuntu")
        with self.assertRaises(ValueError):
            self.helper.discover_ordinary_user(Client([
                b"ubuntu:x:1000:1000::/home/ubuntu:/bin/bash\n"
                b"admin:x:1001:1001::/home/admin:/bin/bash\n"
            ]))

    def test_bootstrap_root_identity_verifies_root_discovers_one_user_and_closes(self):
        class Stream:
            def __init__(self, value):
                self.value = value
                self.channel = self
            def read(self, _limit=-1):
                return self.value
            def recv_exit_status(self):
                return 0
            def close(self):
                pass
        class Client:
            def __init__(self):
                self.outputs = iter((
                    b"0\n",
                    b"operator:x:1007:1011::/home/operator:/bin/bash\n",
                ))
                self.closed = False
            def exec_command(self, _command, timeout=15):
                return Stream(b""), Stream(next(self.outputs)), Stream(b"")
            def close(self):
                self.closed = True
        client = Client()
        calls = []
        def connector(host, user, known_hosts, *, password, port=22, timeout=15):
            calls.append((host, user, str(known_hosts), password, port, timeout))
            return client
        identity = self.helper.bootstrap_root_identity(
            request_metadata(), b"root-password", Path("known_hosts"), connector=connector
        )
        self.assertEqual(identity, {
            "user": "operator", "uid": 1007, "gid": 1011, "home": "/home/operator"
        })
        self.assertEqual(calls, [("192.0.2.10", "root", "known_hosts", b"root-password", 22, 15)])
        self.assertTrue(client.closed)

    def test_bootstrap_root_identity_blocks_non_root_before_user_discovery(self):
        class Stream:
            def __init__(self, value):
                self.value = value
                self.channel = self
            def read(self, _limit=-1):
                return self.value
            def recv_exit_status(self):
                return 0
            def close(self):
                pass
        class Client:
            def __init__(self):
                self.closed = False
            def exec_command(self, _command, timeout=15):
                return Stream(b""), Stream(b"1000\n"), Stream(b"")
            def close(self):
                self.closed = True
        client = Client()
        with self.assertRaises(self.helper.ProvisionStageError) as caught:
            self.helper.bootstrap_root_identity(
                request_metadata(), b"root-password", Path("known_hosts"),
                connector=lambda *args, **kwargs: client,
            )
        self.assertEqual(caught.exception.error_type, "root_identity_invalid")
        self.assertTrue(client.closed)

    def test_bootstrap_ordinary_access_installs_key_and_verifies_key_login(self):
        class Stream:
            def __init__(self, value):
                self.value = value
                self.channel = self
            def read(self, _limit=-1):
                return self.value
            def recv_exit_status(self):
                return 0
            def close(self):
                pass
        class Sftp:
            def __init__(self):
                self.content = b"ssh-rsa existing-key\n"
            def lstat(self, path):
                if path == "/home":
                    return types.SimpleNamespace(st_mode=stat.S_IFDIR | 0o755, st_uid=0, st_gid=0)
                if path.endswith("authorized_keys"):
                    return types.SimpleNamespace(st_mode=stat.S_IFREG | 0o600, st_uid=1007, st_gid=1011)
                return types.SimpleNamespace(st_mode=stat.S_IFDIR | 0o700, st_uid=1007, st_gid=1011)
            def open(self, path, mode):
                class File:
                    def __init__(self, outer, append):
                        self.outer, self.append = outer, append
                    def read(self, _limit=-1):
                        return self.outer.content[:_limit]
                    def write(self, raw):
                        if not self.append:
                            raise AssertionError("authorization must be append-only")
                        self.outer.content += raw
                    def flush(self):
                        pass
                    def __enter__(self):
                        return self
                    def __exit__(self, *_args):
                        return False
                return File(self, mode == "ab")
            def close(self):
                pass
        class RootClient:
            def __init__(self, sftp):
                self.sftp = sftp
                self.closed = False
            def exec_command(self, command, timeout=15):
                values = {
                    "id -u": b"0\n",
                    "getent passwd": b"operator:x:1007:1011::/home/operator:/bin/bash\n",
                }
                return Stream(b""), Stream(values[command]), Stream(b"")
            def open_sftp(self):
                return self.sftp
            def close(self):
                self.closed = True
        class OrdinaryClient:
            def __init__(self):
                self.closed = False
            def exec_command(self, command, timeout=15):
                class Stream:
                    def __init__(self, value):
                        self.value = value
                        self.channel = self
                    def read(self, _limit=-1):
                        return self.value
                    def recv_exit_status(self):
                        return 0
                    def close(self):
                        pass
                values = {"id -u": b"1007\n", "id -un": b"operator\n"}
                return Stream(b""), Stream(values[command]), Stream(b"")
            def close(self):
                self.closed = True
        sftp = Sftp()
        root_client = RootClient(sftp)
        ordinary_client = OrdinaryClient()
        calls = []
        def connector(host, user, known_hosts, *, password, port=22, timeout=15):
            calls.append((host, user, password, port, timeout))
            return root_client
        def key_connector(host, user, known_hosts, *, private_key, port=22, timeout=15):
            calls.append((host, user, private_key, port, timeout))
            return ordinary_client
        private_key = b"synthetic-private-key"
        public_line = "ssh-rsa synthetic-public-key"
        result = self.helper.bootstrap_ordinary_access(
            request_metadata(), b"root-password", Path("known_hosts"),
            identity={"user": "operator", "uid": 1007, "gid": 1011, "home": "/home/operator"},
            key_generator=lambda: (private_key, public_line),
            connector=connector,
            key_connector=key_connector,
        )
        self.assertEqual(result["identity"]["user"], "operator")
        self.assertEqual(result["private_key"], private_key)
        self.assertEqual(result["public_key"], public_line)
        self.assertIn(public_line.encode(), sftp.content.splitlines())
        self.assertTrue(root_client.closed)
        self.assertTrue(ordinary_client.closed)
        self.assertEqual(calls[0][1], "root")
        self.assertEqual(calls[1][1], "operator")

    def test_bootstrap_ordinary_access_rejects_identity_mismatch_without_key_login(self):
        class Client:
            def __init__(self):
                self.closed = False
            def exec_command(self, command, timeout=15):
                class Stream:
                    def __init__(self, value):
                        self.value = value
                        self.channel = self
                    def read(self, _limit=-1):
                        return self.value
                    def recv_exit_status(self):
                        return 0
                    def close(self):
                        pass
                return Stream(b""), Stream(b"1000\n"), Stream(b"")
            def close(self):
                self.closed = True
        root_client = Client()
        with self.assertRaises(self.helper.ProvisionStageError) as caught:
            self.helper.bootstrap_ordinary_access(
                request_metadata(), b"root-password", Path("known_hosts"),
                identity={"user": "operator", "uid": 1007, "gid": 1011, "home": "/home/operator"},
                connector=lambda *args, **kwargs: root_client,
                key_connector=lambda *args, **kwargs: self.fail("ordinary login must not run"),
            )
        self.assertEqual(caught.exception.error_type, "root_identity_invalid")
        self.assertTrue(root_client.closed)

    def test_stage_local_provisioning_creates_fresh_configs_without_tokens(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            endpoint = {
                "schema": "model-endpoint/1",
                "base_url": "https://model.example",
                "model": "test-model",
                "certificate_pem": "-----BEGIN CERTIFICATE-----x-----END CERTIFICATE-----",
                "timeout_secs": 240,
            }
            identity = {"user": "operator", "uid": 1007, "gid": 1011, "home": "/home/operator"}
            assets = {
                "worker": {"path": "/bundle/aw-cli", "bytes": 100, "sha256": "a" * 64, "content": b"worker"},
                "loader": {"path": "/bundle/libsqlite3.so.0", "bytes": 200, "sha256": "b" * 64, "content": b"loader"},
            }
            output_dir = root / "linux221-a1b2c3d4e5f6"
            staged = self.helper.stage_local_provisioning(
                output_dir, "linux221-a1b2c3d4e5f6", "worker-b", "192.0.2.10", 22,
                identity=identity, known_hosts=root / "known_hosts",
                private_key=b"synthetic-private-key", protocol_key=b"p" * 32,
                remote_root="/home/operator/cross-runtime-a1b2c3d4e5f6",
                assets=assets, endpoint=endpoint,
            )
            output = Path(staged["output_dir"])
            self.assertTrue(output.is_dir())
            self.assertFalse((output / "ordinary-user-rsa").exists(), "SSH private key stays in the result pipe, not on disk")
            self.assertEqual((output / "protocol.key").read_bytes(), b"70" * 32 + b"\n")
            self.assertEqual(bytes.fromhex((output / "protocol.key").read_text().strip()), b"p" * 32)
            self.assertFalse(any(b"synthetic-private-key" in path.read_bytes() for path in output.iterdir() if path.is_file()))
            self.assertEqual(json.loads((output / "gateway.json").read_text()), staged["configs"]["gateway"])
            self.assertEqual(json.loads((output / "model-endpoint.json").read_text()), endpoint)
            serialized = json.dumps(staged, ensure_ascii=False)
            self.assertNotIn("token", serialized.lower())
            self.assertNotIn("api-secret", serialized)
            with self.assertRaises(FileExistsError):
                self.helper.stage_local_provisioning(
                    output, "linux221-a1b2c3d4e5f6", "worker-b", "192.0.2.10", 22,
                    identity=identity, known_hosts=root / "known_hosts",
                    private_key=b"synthetic-private-key", protocol_key=b"p" * 32,
                    remote_root="/home/operator/cross-runtime-a1b2c3d4e5f6",
                    assets=assets, endpoint=endpoint,
                )

    def test_preflight_uses_the_verified_loader_for_all_cli_probes(self):
        identity = {"user": "operator", "uid": 1007, "gid": 1011, "home": "/home/operator"}
        assets = {"worker": {"sha256": "a" * 64, "bytes": 10}, "loader": {"sha256": "b" * 64, "bytes": 20}}
        configs = {"worker": {"cgroup_root": "/sys/fs/cgroup/user.slice/user-1007.slice/user@1007.service"},
                   "gateway": {"remote_worker": "/home/operator/cross-runtime-test/aw-cli", "remote_library_path": "/home/operator/cross-runtime-test/lib"}}
        class Client:
            def exec_command(self, command, timeout=30):
                # Model a host whose SQLite is available only from the bundled loader.
                probes = re.findall(r"(?:[^;]+) --(?:identity|help|capabilities)", command)
                if len(probes) != 3 or any("LD_LIBRARY_PATH=/home/operator/cross-runtime-test/lib" not in probe for probe in probes):
                    return chan_streams(b"", b"error while loading shared libraries: libsqlite3.so.0")
                return chan_streams(b'{"binary":"aw-cli"}\nowner-exec --config FILE\n' + PROJECT_CAPABILITIES)
        self.assertEqual(self.helper.remote_preflight(Client(), configs, identity, assets)["status"], "PASS_REMOTE_PREFLIGHT")

    def test_remote_preflight_checks_owner_artifacts_cgroup_and_cli_identity(self):
        identity = {"user": "operator", "uid": 1007, "gid": 1011, "home": "/home/operator"}
        assets = {
            "worker": {"path": "/bundle/aw-cli", "bytes": 100, "sha256": "a" * 64, "content": b"worker"},
            "loader": {"path": "/bundle/libsqlite3.so.0", "bytes": 200, "sha256": "b" * 64, "content": b"loader"},
        }
        endpoint = {
            "schema": "model-endpoint/1", "base_url": "https://model.example",
            "model": "test-model", "certificate_pem": "-----BEGIN CERTIFICATE-----x-----END CERTIFICATE-----",
            "timeout_secs": 240,
        }
        configs = self.helper.build_internal_configs(
            output_dir="C:/manager-state/provisioned/linux221-a1b2c3d4e5f6",
            deployment="linux221-a1b2c3d4e5f6", worker_id="worker-b", host="192.0.2.10", port=22,
            identity=identity, known_hosts="C:/manager-state/known_hosts",
            identity_file="C:/manager-state/provisioned/linux221-a1b2c3d4e5f6/ordinary-user-rsa",
            protocol_key_file="C:/manager-state/provisioned/linux221-a1b2c3d4e5f6/protocol.key",
            remote_root="/home/operator/cross-runtime-a1b2c3d4e5f6", assets=assets, endpoint=endpoint,
        )
        class Client:
            def __init__(self, status=0):
                self.status = status
                self.command = None
            def exec_command(self, command, timeout=30):
                self.command = command
                if self.status != 0:
                    return chan_streams(b"", b"", self.status)
                return chan_streams(b'{"binary":"aw-cli"}\nusage: owner-exec --config FILE\n' + PROJECT_CAPABILITIES)
        client = Client()
        result = self.helper.remote_preflight(client, configs, identity, assets)
        self.assertEqual(result["status"], "PASS_REMOTE_PREFLIGHT")
        self.assertTrue(result["owner_exec_supported"])
        self.assertIn("id -u", client.command)
        self.assertIn("sha256sum", client.command)
        self.assertIn("owner-exec --config FILE", result["stdout"])
        self.assertNotIn("api-secret", client.command)
        with self.assertRaises(self.helper.ProvisionStageError) as caught:
            self.helper.remote_preflight(Client(status=1), configs, identity, assets)
        self.assertEqual(caught.exception.error_type, "remote_preflight_failed")

    def test_upload_staged_worker_creates_new_remote_tree_and_verifies_hashes(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            files = {
                "aw-cli": b"worker-binary",
                "libsqlite3.so.0": b"loader-binary",
                "worker.json": b'{"schema":"native-worker-config/1"}',
                "model-endpoint.json": b'{"schema":"model-endpoint/1"}',
                "protocol.key": b"p" * 32,
            }
            local = {}
            for name, content in files.items():
                path = root / name
                path.write_bytes(content)
                local[name] = path
            identity = {"user": "operator", "uid": 1007, "gid": 1011, "home": "/home/operator"}
            remote_root = "/home/operator/cross-runtime-a1b2c3d4e5f6"
            remote_paths = {
                "aw-cli": remote_root + "/aw-cli",
                "libsqlite3.so.0": remote_root + "/lib/libsqlite3.so.0",
                "worker.json": remote_root + "/worker.json",
                "model-endpoint.json": remote_root + "/model-endpoint.json",
                "protocol.key": remote_root + "/protocol.key",
            }
            remote = FakeRemote(identity)
            staged = self.helper.upload_staged_worker(
                remote, local, remote_root, identity,
                expected={name: {"bytes": len(content), "sha256": hashlib.sha256(content).hexdigest()}
                          for name, content in files.items()},
            )
            self.assertEqual(staged["status"], "PASS_REMOTE_UPLOAD")
            for name, content in files.items():
                entry = remote.fs.files[remote_paths[name]]
                self.assertEqual(entry["data"], content)
                self.assertEqual(entry["mode"], 0o700 if name in ("aw-cli", "libsqlite3.so.0") else 0o600)
            self.assertIn("mkdir", remote.commands[0])
            with self.assertRaises(self.helper.ProvisionStageError) as caught:
                self.helper.upload_staged_worker(
                    FakeRemote(identity), local, remote_root, identity,
                    expected={name: {"bytes": len(content), "sha256": ("0" * 64 if name == "aw-cli" else hashlib.sha256(content).hexdigest())}
                              for name, content in files.items()},
                )
            self.assertEqual(caught.exception.error_type, "remote_upload_failed")

    def test_provision_worker_uploads_consumer_compatible_protocol_key(self):
        # Keep staging and upload identity checks real; only SSH is synthetic.
        identity = {"user": "operator", "uid": 1007, "gid": 1011, "home": "/home/operator"}
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            contents = {"aw-cli": b"synthetic-worker", "libsqlite3.so.0": b"synthetic-loader"}
            for name, content in contents.items():
                (root / name).write_bytes(content)
            (root / "assets.json").write_text(json.dumps({
                "schema": "worker-provision-assets/1", "version": "0.2.0",
                **{kind: {"path": name, "bytes": len(contents[name]),
                          "sha256": hashlib.sha256(contents[name]).hexdigest()}
                   for kind, name in (("worker", "aw-cli"), ("loader", "libsqlite3.so.0"))},
            }), encoding="utf-8")
            (root / "known_hosts").write_text("synthetic-host-key\n", encoding="ascii")
            (root / "model.pem").write_text(
                "-----BEGIN CERTIFICATE-----\nsynthetic\n-----END CERTIFICATE-----\n", encoding="ascii")
            prerequisites = {"schema": "worker-provision-prerequisites/1", "asset_manifest": "assets.json",
                             "asset_version": "0.2.0", "known_hosts": "known_hosts", "tls_certificate": "model.pem"}
            output = root / "state" / "worker-new"
            remote = FakeRemote(identity, preflight=True)
            access = {"identity": identity, "private_key": b"synthetic-private-key", "public_key": "ssh-rsa public"}
            with patch.object(self.helper, "bootstrap_ordinary_access", return_value=access), \
                 patch.object(self.helper.os, "urandom", side_effect=lambda size: b"p" * size):
                result, private_key = self.helper.provision_worker(
                    dict(request_metadata(), output_dir=str(output)), b"root-password", b"api-secret",
                    prerequisites, root, output, key_connector=lambda *args, **kwargs: remote,
                )
            self.assertEqual(result["status"], "PASS_WORKER_PROVISION")
            self.assertEqual(private_key, b"synthetic-private-key")
            self.assertTrue(remote.closed)
            protocol_path = next(path for path in remote.fs.files if path.endswith("/protocol.key")
                                 and "/cross-runtime-" in path)
            protocol = remote.fs.files[protocol_path]["data"]
            self.assertEqual(protocol, b"70" * 32 + b"\n")
            self.assertEqual(bytes.fromhex(protocol.decode().strip()), b"p" * 32)
            for path in output.iterdir():
                if path.is_file():
                    for secret in (b"synthetic-private-key", b"root-password", b"api-secret"):
                        self.assertNotIn(secret, path.read_bytes())

    def test_provision_worker_composes_verified_stages_without_secret_metadata(self):
        calls = []
        identity = {"user": "operator", "uid": 1007, "gid": 1011, "home": "/home/operator"}
        assets = {
            "worker": {"path": "/bundle/aw-cli", "bytes": 10, "sha256": "a" * 64, "content": b"worker"},
            "loader": {"path": "/bundle/libsqlite3.so.0", "bytes": 11, "sha256": "b" * 64, "content": b"loader"},
        }
        endpoint = {"schema": "model-endpoint/1", "base_url": "https://model.example", "model": "test-model",
                    "certificate_pem": "-----BEGIN CERTIFICATE-----x-----END CERTIFICATE-----", "timeout_secs": 240}
        class Client:
            def close(self):
                calls.append("close")
        stage_root = Path(tempfile.mkdtemp())
        (stage_root / "worker.json").write_bytes(b"worker-config")
        (stage_root / "model-endpoint.json").write_bytes(b"endpoint-config")
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / "new"
            with patch.object(self.helper, "prepare_local_provisioning", return_value={"assets": assets, "known_hosts": "known_hosts", "endpoint": endpoint}) as prepare, \
                 patch.object(self.helper, "bootstrap_ordinary_access", return_value={"identity": identity, "private_key": b"private", "public_key": "ssh-rsa public"}) as bootstrap, \
                 patch.object(self.helper, "build_internal_configs", side_effect=AssertionError("configs must be built by staging")) as build_configs, \
                 patch.object(self.helper, "stage_local_provisioning", return_value={"output_dir": str(stage_root), "configs": {"gateway": {"worker_id": "worker-b"}}}) as stage, \
                 patch.object(self.helper, "connect_ordinary_ssh", return_value=Client()) as connect, \
                 patch.object(self.helper, "upload_staged_worker", return_value={"status": "PASS_REMOTE_UPLOAD"}) as upload, \
                 patch.object(self.helper, "remote_preflight", return_value={"status": "PASS_REMOTE_PREFLIGHT", "owner_exec_supported": True}) as preflight:
                metadata = dict(request_metadata(), output_dir=str(output))
                result, private_key = self.helper.provision_worker(
                    metadata, b"root-password", b"api-secret", {}, Path("C:/install"), output,
                )
        self.assertEqual(result["status"], "PASS_WORKER_PROVISION")
        self.assertTrue(result["preflight"])
        self.assertEqual(result["gateway_path"], str(stage_root / "gateway.json"))
        self.assertEqual(private_key, b"private")
        encoded = json.dumps(result).encode()
        self.assertNotIn(b"root-password", encoded)
        self.assertNotIn(b"api-secret", encoded)
        prepare.assert_called_once()
        bootstrap.assert_called_once()
        stage.assert_called_once()
        upload.assert_called_once()
        preflight.assert_called_once()
        self.assertEqual(calls, ["close"])

    def test_build_internal_configs_uses_discovered_user_and_manager_capabilities(self):
        endpoint = {
            "schema": "model-endpoint/1",
            "base_url": "https://model.example",
            "model": "test-model",
            "certificate_pem": "-----BEGIN CERTIFICATE-----x-----END CERTIFICATE-----",
            "timeout_secs": 240,
        }
        identity = {"user": "operator", "uid": 1007, "gid": 1011, "home": "/home/operator"}
        assets = {
            "worker": {"path": "/bundle/aw-cli", "bytes": 100, "sha256": "a" * 64, "content": b"worker"},
            "loader": {"path": "/bundle/libsqlite3.so.0", "bytes": 200, "sha256": "b" * 64, "content": b"loader"},
        }
        configs = self.helper.build_internal_configs(
            output_dir="C:/manager-state/provisioned/linux221-a1b2c3d4e5f6",
            deployment="linux221-a1b2c3d4e5f6",
            worker_id="worker-b",
            host="192.0.2.10",
            port=22,
            identity=identity,
            known_hosts="C:/manager-state/known_hosts",
            identity_file="C:/manager-state/provisioned/linux221-a1b2c3d4e5f6/ordinary-user-rsa",
            protocol_key_file="C:/manager-state/provisioned/linux221-a1b2c3d4e5f6/protocol.key",
            remote_root="/home/operator/cross-runtime-a1b2c3d4e5f6",
            assets=assets,
            endpoint=endpoint,
        )
        controller = configs["controller"]
        gateway = configs["gateway"]
        worker = configs["worker"]
        assert controller["nodes"][0]["templates"] == ["sum-v1", "control-v1", "project-work-v1"]
        assert controller["nodes"][0]["address"] == "192.0.2.10:22"
        assert gateway["user"] == "operator"
        assert gateway["remote_worker"] == "/home/operator/cross-runtime-a1b2c3d4e5f6/aw-cli"
        assert worker["worker_id"] == "worker-b"
        assert worker["artifact_sha256"] == "a" * 64
        assert "token" not in json.dumps(configs).lower()

    def test_public_key_install_creates_missing_paths_with_safe_owner_and_modes(self):
        import errno
        import io
        identity = {"user": "operator", "uid": 1007, "gid": 1011, "home": "/home/operator"}
        class Sftp:
            def __init__(self):
                self.attrs = {"/home": types.SimpleNamespace(st_mode=stat.S_IFDIR | 0o755, st_uid=0, st_gid=0),
                              "/home/operator": types.SimpleNamespace(st_mode=stat.S_IFDIR | 0o755, st_uid=1007, st_gid=1011)}
                self.content = b""
            def lstat(self, path):
                if path not in self.attrs:
                    raise FileNotFoundError(errno.ENOENT, "synthetic missing path")
                return self.attrs[path]
            def mkdir(self, path, mode):
                if path in self.attrs:
                    raise FileExistsError(path)
                self.attrs[path] = types.SimpleNamespace(st_mode=stat.S_IFDIR | mode, st_uid=0, st_gid=0)
            def chown(self, path, uid, gid):
                self.attrs[path].st_uid, self.attrs[path].st_gid = uid, gid
            def chmod(self, path, mode):
                self.attrs[path].st_mode = stat.S_IFMT(self.attrs[path].st_mode) | mode
            def open(self, path, mode):
                if "x" in mode:
                    if path in self.attrs:
                        raise FileExistsError(path)
                    self.attrs[path] = types.SimpleNamespace(st_mode=stat.S_IFREG | 0o600, st_uid=0, st_gid=0)
                elif path not in self.attrs:
                    raise FileNotFoundError(path)
                outer = self
                class File(io.BytesIO):
                    def close(self):
                        if "a" in mode or "x" in mode:
                            outer.content = self.getvalue()
                        super().close()
                stream = File(self.content)
                if "a" in mode:
                    stream.seek(0, 2)
                return stream
        sftp = Sftp()
        self.assertEqual(self.helper.install_public_key(sftp, "ssh-rsa synthetic-public-key", identity=identity), "APPENDED")
        self.assertEqual(sftp.content, b"ssh-rsa synthetic-public-key\n")
        self.assertEqual(self.helper.install_public_key(sftp, "ssh-rsa synthetic-public-key", identity=identity), "ALREADY_PRESENT")
        for path, mode in (("/home/operator/.ssh", 0o700), ("/home/operator/.ssh/authorized_keys", 0o600)):
            self.assertEqual(stat.S_IMODE(sftp.attrs[path].st_mode), mode)
            self.assertEqual((sftp.attrs[path].st_uid, sftp.attrs[path].st_gid), (1007, 1011))
        sftp.attrs["/home/operator/.ssh"].st_mode = stat.S_IFLNK | 0o700
        with self.assertRaises(ValueError):
            self.helper.install_public_key(sftp, "ssh-rsa another-key", identity=identity)
        self.assertEqual(sftp.content, b"ssh-rsa synthetic-public-key\n")

    def test_main_returns_success_key_only_in_binary_result(self):
        import io
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            output = root / "provisioned"
            metadata = dict(request_metadata(), output_dir=str(output))
            response = {"schema": "worker-provision/1", "status": "PASS_WORKER_PROVISION", "preflight": True,
                        "gateway_path": str(output / "gateway.json")}
            stdin = types.SimpleNamespace(buffer=io.BytesIO(self.helper.encode_frame(metadata, b"root-password", b"api-secret")))
            stdout = types.SimpleNamespace(buffer=io.BytesIO())
            with patch.object(self.helper, "__file__", str(root / "paramiko_provision.py")), \
                 patch.object(self.helper, "load_prerequisites_descriptor", return_value={}), \
                 patch.object(self.helper, "prepare_local_provisioning", return_value={}), \
                 patch.object(self.helper, "provision_worker", return_value=(response, b"synthetic-private-key")), \
                 patch.object(sys, "stdin", stdin), patch.object(sys, "stdout", stdout):
                code = self.helper.main()
            self.assertEqual(code, 0)
            result, key = self.helper.decode_result_frame(stdout.buffer.getvalue())
            self.assertEqual(result["status"], "PASS_WORKER_PROVISION")
            self.assertEqual(key, b"synthetic-private-key")
            self.assertNotIn("synthetic-private-key", json.dumps(result))
            self.assertNotIn(b"root-password", stdout.buffer.getvalue())
            self.assertNotIn(b"api-secret", stdout.buffer.getvalue())

    def test_main_preserves_safe_provision_stage_failure_without_key(self):
        import io
        metadata = request_metadata()
        stdin = types.SimpleNamespace(buffer=io.BytesIO(self.helper.encode_frame(metadata, b"root-password", b"api-secret")))
        stdout = types.SimpleNamespace(buffer=io.BytesIO())
        failure = self.helper.ProvisionStageError(
            "remote_upload_failed",
            "检查远端目录权限、文件 owner/mode 和资产 hash 后重试",
            {
                "remote_root": "/home/operator/cross-runtime-abc123",
                "remote_side_effects": "present",
                "reason_code": "remote_upload_failed",
            },
        )
        with patch.object(self.helper, "load_prerequisites_descriptor", return_value={}), \
             patch.object(self.helper, "prepare_local_provisioning", return_value={}), \
             patch.object(self.helper, "provision_worker", side_effect=failure), \
             patch.object(sys, "stdin", stdin), patch.object(sys, "stdout", stdout):
            code = self.helper.main()
        self.assertEqual(code, 2)
        result, key = self.helper.decode_result_frame(stdout.buffer.getvalue())
        self.assertEqual(result["status"], "BLOCKED_OR_FAILED")
        self.assertEqual(result["error_type"], "remote_upload_failed")
        self.assertEqual(result["attempt_id"], metadata["attempt_id"])
        self.assertEqual(result["remote_root"], "/home/operator/cross-runtime-abc123")
        self.assertEqual(result["remote_side_effects"], "present")
        self.assertEqual(result["reason_code"], "remote_upload_failed")
        self.assertEqual(key, b"")

    def test_provision_preserves_missing_local_prerequisite_before_ssh(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            output = root / "new"
            descriptor = {"schema": "worker-provision-prerequisites/1", "asset_manifest": "assets.json",
                          "asset_version": "0.2.0", "known_hosts": "known_hosts", "tls_certificate": "model.pem"}
            with self.assertRaises(self.helper.LocalPrerequisiteError) as caught:
                self.helper.provision_worker(
                    dict(request_metadata(), output_dir=str(output)), b"root-password", b"api-secret",
                    descriptor, root, output, connector=lambda *a, **k: self.fail("must not connect"))
            self.assertEqual(caught.exception.error_type, "assets_unavailable")
            self.assertFalse(output.exists())

    def test_helper_process_returns_versioned_result_frame_on_block(self):
        frame = self.helper.encode_frame(request_metadata(), b"password", b"token")
        process = subprocess.run(
            [sys.executable, "-I", "-B", str(HELPER)],
            input=frame,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        self.assertEqual(process.returncode, 2)
        metadata, private_key = self.helper.decode_result_frame(process.stdout)
        self.assertEqual(metadata["schema"], "worker-provision/1")
        self.assertEqual(metadata["status"], "BLOCKED_OR_FAILED")
        self.assertEqual(metadata["error_type"], "prerequisites_descriptor_unavailable")
        self.assertEqual(metadata["attempt_id"], request_metadata()["attempt_id"])
        self.assertTrue(metadata["next_step"])
        self.assertEqual(private_key, b"")
        self.assertNotIn(b"password", process.stdout)
        self.assertNotIn(b"token", process.stdout)

    def test_helper_without_manager_output_dir_blocks_instead_of_passing(self):
        metadata = request_metadata()
        metadata.pop("output_dir")
        process = subprocess.run(
            [sys.executable, "-I", "-B", str(HELPER)],
            input=self.helper.encode_frame(metadata, b"password", b"token"),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        self.assertEqual(process.returncode, 2)
        result, private_key = self.helper.decode_result_frame(process.stdout)
        self.assertEqual(result["status"], "BLOCKED_OR_FAILED")
        self.assertNotEqual(result.get("status"), "PASS_WORKER_PROVISION")
        self.assertEqual(private_key, b"")

    def test_identity_verification_rejects_stderr_or_nonzero_status(self):
        class Stream:
            def __init__(self, value, status):
                self.value, self.status, self.channel = value, status, self
            def read(self, _limit=-1):
                return self.value
            def recv_exit_status(self):
                return self.status
            def close(self):
                pass
        class Client:
            def exec_command(self, _command, timeout=15):
                return Stream(b"", 0), Stream(b"0\n", 1), Stream(b"denied\\n", 0)
        with self.assertRaises(ValueError):
            self.helper.verify_root_identity(Client())

    def test_public_key_install_uses_discovered_home_and_owner(self):
        class Stream:
            def __init__(self, store, append):
                self.store, self.append = store, append
            def read(self, limit=-1):
                return bytes(self.store[:limit])
            def write(self, raw):
                if not self.append:
                    raise AssertionError("authorization must be append-only")
                self.store.extend(raw)
            def flush(self):
                pass
            def __enter__(self):
                return self
            def __exit__(self, *_args):
                return False
        class Sftp:
            def __init__(self):
                self.store = bytearray(b"ssh-rsa prior-key\n")
            def lstat(self, path):
                modes = {"/home": (stat.S_IFDIR | 0o755, 0, 0),
                         "/home/operator": (stat.S_IFDIR | 0o750, 1007, 1011),
                         "/home/operator/.ssh": (stat.S_IFDIR | 0o700, 1007, 1011),
                         "/home/operator/.ssh/authorized_keys": (stat.S_IFREG | 0o600, 1007, 1011)}
                mode, uid, gid = modes[path]
                return types.SimpleNamespace(st_mode=mode, st_uid=uid, st_gid=gid)
            def open(self, path, mode):
                if path != "/home/operator/.ssh/authorized_keys":
                    raise AssertionError("wrong user's authorization file")
                return Stream(self.store, mode == "ab")
        sftp = Sftp()
        identity = {"user": "operator", "home": "/home/operator", "uid": 1007, "gid": 1011}
        self.assertEqual(self.helper.install_public_key(sftp, "ssh-rsa new-key", identity=identity), "APPENDED")
        self.assertEqual(bytes(sftp.store), b"ssh-rsa prior-key\nssh-rsa new-key\n")
        self.assertEqual(self.helper.install_public_key(sftp, "ssh-rsa new-key", identity=identity), "ALREADY_PRESENT")
        for bad in (dict(identity, home="/root"), dict(identity, uid=0),
                    dict(identity, gid=65534), dict(identity, user="../operator")):
            with self.subTest(identity=bad), self.assertRaises(ValueError):
                self.helper.install_public_key(sftp, "ssh-rsa new-key", identity=bad)

    def test_install_public_key_is_append_only_and_rejects_unsafe_paths(self):
        class Attrs:
            st_mode = stat.S_IFDIR | 0o700
            st_uid = 1000
            st_gid = 1000
        class Stream:
            def __init__(self, store, mode):
                self.store, self.mode = store, mode
            def read(self, _limit=-1):
                return bytes(self.store)
            def write(self, value):
                self.store.extend(value)
            def flush(self):
                pass
            def __enter__(self):
                return self
            def __exit__(self, *_args):
                return False
        class Sftp:
            def __init__(self):
                self.store = bytearray(b"ssh-rsa existing\n")
            def lstat(self, path):
                attrs = Attrs()
                if path == "/home":
                    attrs.st_uid = attrs.st_gid = 0
                if path.endswith("authorized_keys"):
                    attrs.st_mode = stat.S_IFREG | 0o600
                return attrs
            def open(self, path, mode):
                return Stream(self.store, mode)
        sftp = Sftp()
        result = self.helper.install_public_key(sftp, "ssh-rsa new-key")
        self.assertEqual(result, "APPENDED")
        self.assertEqual(self.helper.install_public_key(sftp, "ssh-rsa new-key"), "ALREADY_PRESENT")
        self.assertEqual(bytes(sftp.store).count(b"ssh-rsa new-key"), 1)
        with self.assertRaises(ValueError):
            self.helper.install_public_key(sftp, "ssh-ed25519 new-key")


    def _read_progress(self, temp):
        path = Path(temp) / self.helper.PROGRESS_FILENAME
        return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]

    def test_connect_timeout_surfaces_connect_timeout(self):
        def connector(*_args, **_kwargs):
            raise TimeoutError("timed out")
        with self.assertRaises(self.helper.ProvisionStageError) as caught:
            self.helper.bootstrap_ordinary_access(
                request_metadata(), b"root-password", Path("known_hosts"), connector=connector)
        self.assertEqual(caught.exception.error_type, "connect_timeout")
        self.assertEqual(caught.exception.diagnostics.get("stage"), "connect")

    def test_upload_progress_lines_carry_stage_bytes_and_remote_root(self):
        with tempfile.TemporaryDirectory() as temp:
            files = dict(UPLOAD_FILES)
            local = write_local_files(Path(temp), files)
            progress = self.helper.ProgressWriter(temp)
            remote = FakeRemote(UPLOAD_IDENTITY)
            self.helper.upload_staged_worker(
                remote, local, UPLOAD_ROOT, UPLOAD_IDENTITY,
                expected=expected_records(files), progress=progress,
            )
            lines = self._read_progress(temp)
        self.assertIn("upload", {line["stage"] for line in lines})
        self.assertIn("verify", {line["stage"] for line in lines})
        byte_lines = [line for line in lines if line["stage"] == "upload" and "bytes" in line and "file" in line]
        self.assertTrue(byte_lines)
        self.assertTrue(any(line["bytes"] == line["total"] for line in byte_lines))
        for line in lines:
            if line["stage"] in ("upload", "verify"):
                self.assertEqual(line.get("remote_root"), UPLOAD_ROOT)
        serialized = json.dumps(lines)
        self.assertNotIn("root-password", serialized)
        self.assertNotIn("api-secret", serialized)

    def test_upload_budget_matches_spec_and_rejects_slow_links(self):
        budget = self.helper._upload_budget_secs(13_120_024)
        self.assertEqual(int(budget), 437)
        self.assertAlmostEqual(budget, 13_120_024 / 30_000, places=3)
        for rate, fits in ((20 * 1024, False), (50 * 1024, True), (60 * 1024, True)):
            self.assertEqual(13_120_024 / rate <= budget, fits)
        self.assertEqual(self.helper._upload_budget_secs(0), self.helper.UPLOAD_BUDGET_FLOOR_SECS)

    def test_full_resume_source_is_linked_without_reupload(self):
        with tempfile.TemporaryDirectory() as temp:
            files = dict(UPLOAD_FILES)
            local = write_local_files(Path(temp), files)
            remote = FakeRemote(UPLOAD_IDENTITY)
            source = "/home/operator/cross-runtime-bbbbbbbbbbbb"
            remote.fs.mkdir(source)
            remote.fs.mkdir(source + "/lib")
            remote.fs.put_bytes(source + "/aw-cli", files["aw-cli"], 0o700)
            remote.fs.put_bytes(source + "/lib/libsqlite3.so.0", files["libsqlite3.so.0"], 0o700)
            progress = self.helper.ProgressWriter(temp)
            self.helper.upload_staged_worker(
                remote, local, UPLOAD_ROOT, UPLOAD_IDENTITY,
                expected=expected_records(files), resume_roots=[source], progress=progress,
            )
            lines = self._read_progress(temp)
            self.assertEqual(remote.fs.files[UPLOAD_ROOT + "/aw-cli"]["data"], files["aw-cli"])
            self.assertEqual(remote.fs.files[UPLOAD_ROOT + "/lib/libsqlite3.so.0"]["data"],
                             files["libsqlite3.so.0"])
            binary_bytes = [line for line in lines if line["stage"] == "upload" and "bytes" in line
                            and line.get("file") in ("aw-cli", "libsqlite3.so.0")]
            self.assertEqual(binary_bytes, [])
            actions = [line.get("action") for line in lines
                       if line.get("phase") == "file" and line.get("file") == "aw-cli"]
            self.assertEqual(actions, ["link"])
            self.assertEqual(remote.fs.files[source + "/aw-cli"]["data"], files["aw-cli"])

    def test_partial_resume_source_is_copied_then_appended(self):
        with tempfile.TemporaryDirectory() as temp:
            files = dict(UPLOAD_FILES)
            local = write_local_files(Path(temp), files)
            remote = FakeRemote(UPLOAD_IDENTITY)
            source = "/home/operator/cross-runtime-cccccccccccc"
            remote.fs.mkdir(source)
            remote.fs.mkdir(source + "/lib")
            partial = files["aw-cli"][:5]
            remote.fs.put_bytes(source + "/aw-cli", partial, 0o700)
            remote.fs.put_bytes(source + "/lib/libsqlite3.so.0", files["libsqlite3.so.0"], 0o700)
            self.helper.upload_staged_worker(
                remote, local, UPLOAD_ROOT, UPLOAD_IDENTITY,
                expected=expected_records(files), resume_roots=[source],
            )
            self.assertEqual(remote.fs.files[UPLOAD_ROOT + "/aw-cli"]["data"], files["aw-cli"])
            # Partial proof is copied, never hardlinked-then-appended.
            self.assertEqual(remote.fs.files[source + "/aw-cli"]["data"], partial)

    def test_hash_mismatch_reuploads_once_then_fails(self):
        with tempfile.TemporaryDirectory() as temp:
            files = dict(UPLOAD_FILES)
            local = write_local_files(Path(temp), files)
            remote = FakeRemote(UPLOAD_IDENTITY)
            checks = []
            original = self.helper._remote_sha256

            def fake_sha(client, path, **kwargs):
                if path.endswith("/aw-cli"):
                    checks.append(path)
                    return "0" * 64
                return original(client, path, **kwargs)

            with patch.object(self.helper, "_remote_sha256", side_effect=fake_sha):
                with self.assertRaises(self.helper.ProvisionStageError) as caught:
                    self.helper.upload_staged_worker(
                        remote, local, UPLOAD_ROOT, UPLOAD_IDENTITY,
                        expected=expected_records(files),
                    )
        self.assertEqual(caught.exception.error_type, "upload_hash_mismatch")
        self.assertEqual(len(checks), 2, "expected one reupload then a second failing verify")

    def test_cache_hit_uploads_only_configs(self):
        with tempfile.TemporaryDirectory() as temp:
            files = dict(UPLOAD_FILES)
            local = write_local_files(Path(temp), files)
            remote = FakeRemote(UPLOAD_IDENTITY)
            version = "0.2.0"
            cache = f"/home/operator/{self.helper.ASSET_CACHE_DIRNAME}/{version}"
            remote.fs.mkdir(cache)
            remote.fs.mkdir(cache + "/lib")
            remote.fs.put_bytes(cache + "/aw-cli", files["aw-cli"], 0o700)
            remote.fs.put_bytes(cache + "/lib/libsqlite3.so.0", files["libsqlite3.so.0"], 0o700)
            progress = self.helper.ProgressWriter(temp)
            self.helper.upload_staged_worker(
                remote, local, UPLOAD_ROOT, UPLOAD_IDENTITY,
                expected=expected_records(files), asset_version=version, progress=progress,
            )
            lines = self._read_progress(temp)
            self.assertEqual(remote.fs.files[UPLOAD_ROOT + "/aw-cli"]["data"], files["aw-cli"])
            binary_bytes = [line for line in lines if line["stage"] == "upload" and "bytes" in line
                            and line.get("file") in ("aw-cli", "libsqlite3.so.0")]
            self.assertEqual(binary_bytes, [])
            actions = {line["file"]: line["action"] for line in lines if line.get("phase") == "file"}
            self.assertEqual(actions["aw-cli"], "reuse")
            self.assertEqual(actions["worker.json"], "transfer")
            self.assertEqual(remote.fs.files[cache + "/.asset-version"]["data"], (version + "\n").encode())
            self.assertEqual(remote.fs.files[UPLOAD_ROOT + "/.asset-version"]["data"],
                             (version + "\n").encode())

    def test_cache_eviction_keeps_referenced_and_newest(self):
        remote = FakeRemote(UPLOAD_IDENTITY)
        base = f"/home/operator/{self.helper.ASSET_CACHE_DIRNAME}"
        remote.fs.mkdir(base)
        mtimes = {"v1": 1, "v2": 2, "v3": 3, "v4": 4, "v5": 5}
        for name, mtime in mtimes.items():
            remote.fs.mkdir(f"{base}/{name}")
            remote.fs.dirs[f"{base}/{name}"]["mtime"] = mtime
        live = "/home/operator/cross-runtime-dddddddddddd"
        remote.fs.mkdir(live)
        remote.fs.put_bytes(live + "/.asset-version", b"v3\n", 0o600)
        self.helper._evict_cache_versions(
            remote, UPLOAD_IDENTITY, f"{base}/v5", "v5", timeout=30, progress=None,
        )
        self.assertNotIn(f"{base}/v1", remote.fs.dirs)
        for kept in ("v2", "v3", "v4", "v5"):
            self.assertIn(f"{base}/{kept}", remote.fs.dirs)

    def test_resume_and_cleanup_roots_are_strictly_validated(self):
        good = [f"/home/operator/cross-runtime-{i:012x}" for i in range(2)]
        self.helper.validate_request(
            dict(request_metadata(), resume_roots=good, cleanup_roots=good), b"p", b"t")
        for bad in (["/etc/passwd"], ["/home/operator/cross-runtime-x/../y"],
                    good + good, [f"/home/operator/cross-runtime-{i}" for i in range(65)]):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                self.helper.validate_request(dict(request_metadata(), resume_roots=bad), b"p", b"t")
        with self.assertRaises(ValueError):
            self.helper.validate_request(dict(request_metadata(), cleanup_roots="nope"), b"p", b"t")
        remote = FakeRemote(UPLOAD_IDENTITY)
        remote.fs.mkdir("/home/operator/cross-runtime-owned")
        remote.fs.dirs["/home/operator/cross-runtime-foreign"] = {"mode": 0o700, "uid": 999, "gid": 999}
        valid = self.helper._valid_resume_roots(remote.open_sftp(), UPLOAD_IDENTITY, [
            "/home/operator/cross-runtime-owned",
            "/home/operator/cross-runtime-foreign",
            "/home/other/cross-runtime-x",
        ])
        self.assertEqual(valid, ["/home/operator/cross-runtime-owned"])

    def test_cleanup_removes_only_owned_staging_roots(self):
        remote = FakeRemote(UPLOAD_IDENTITY)
        good = "/home/operator/cross-runtime-eeeeeeeeeeee"
        bad = "/home/operator/cross-runtime-ffffffffffff"
        remote.fs.mkdir(good)
        remote.fs.put_bytes(good + "/aw-cli", b"x", 0o700)
        remote.fs.dirs[bad] = {"mode": 0o700, "uid": 999, "gid": 999}
        removed = self.helper.cleanup_remote_roots(remote, UPLOAD_IDENTITY, [
            good, bad, "/tmp/not-staging", "/home/other/cross-runtime-x",
        ])
        self.assertEqual(removed, [good])
        self.assertNotIn(good, remote.fs.dirs)
        self.assertIn(bad, remote.fs.dirs)

    def test_cleanup_only_runs_after_successful_preflight(self):
        identity = dict(UPLOAD_IDENTITY)
        assets = {"worker": {"path": "/b/aw-cli", "bytes": 10, "sha256": "a" * 64, "content": b"w"},
                  "loader": {"path": "/b/lib", "bytes": 11, "sha256": "b" * 64, "content": b"l"}}
        endpoint = {"schema": "model-endpoint/1", "base_url": "https://model.example",
                    "model": "test-model",
                    "certificate_pem": "-----BEGIN CERTIFICATE-----x-----END CERTIFICATE-----",
                    "timeout_secs": 240}
        stage_root = Path(tempfile.mkdtemp())
        (stage_root / "worker.json").write_bytes(b"worker-config")
        (stage_root / "model-endpoint.json").write_bytes(b"endpoint-config")

        class Client:
            def close(self):
                pass

        def run(metadata, preflight_status):
            with patch.object(self.helper, "remote_preflight",
                              return_value={"status": preflight_status}):
                return self.helper.provision_worker(
                    metadata, b"root-password", b"api-secret", {"asset_version": "0.2.0"},
                    Path("C:/install"), Path(metadata["output_dir"]),
                )

        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            with patch.object(self.helper, "prepare_local_provisioning",
                              return_value={"assets": assets, "known_hosts": "known_hosts",
                                            "endpoint": endpoint}), \
                 patch.object(self.helper, "bootstrap_ordinary_access",
                              return_value={"identity": identity, "private_key": b"private",
                                            "public_key": "ssh-rsa public"}), \
                 patch.object(self.helper, "stage_local_provisioning",
                              return_value={"output_dir": str(stage_root),
                                            "configs": {"gateway": {"worker_id": "worker-b"}}}), \
                 patch.object(self.helper, "connect_ordinary_ssh", return_value=Client()), \
                 patch.object(self.helper, "upload_staged_worker",
                              return_value={"status": "PASS_REMOTE_UPLOAD"}), \
                 patch.object(self.helper, "cleanup_remote_roots", return_value=[]) as cleanup:
                failed = dict(request_metadata(), output_dir=str(root / "fail"),
                              cleanup_roots=[good_root()])
                with self.assertRaises(self.helper.ProvisionStageError):
                    run(failed, "BLOCKED_OR_FAILED")
                cleanup.assert_not_called()
                cleanup.reset_mock()
                passed = dict(request_metadata(), output_dir=str(root / "ok"),
                              cleanup_roots=[good_root()])
                result, _key = run(passed, "PASS_REMOTE_PREFLIGHT")
                self.assertEqual(result["status"], "PASS_WORKER_PROVISION")
                cleanup.assert_called_once()

    def test_slow_upload_stage_timeout_raises_upload_stalled(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "big"
            path.write_bytes(b"x" * (self.helper.UPLOAD_CHUNK_BYTES * 3))
            sftp = FakeRemote(UPLOAD_IDENTITY).open_sftp()
            values = iter([0.0, 0.0, 0.0, 100.0, 100.0, 100.0])

            def clock():
                return next(values, 100.0)

            with patch.object(self.helper.time, "monotonic", clock):
                budget = self.helper._StageBudget(10.0)
                with self.assertRaises(self.helper.ProvisionStageError) as caught:
                    self.helper._write_chunks(
                        sftp, path, "/home/operator/cross-runtime-x/aw-cli", 0,
                        path.stat().st_size, budget, None, file_name="aw-cli",
                    )
        self.assertEqual(caught.exception.error_type, "upload_stalled")
        self.assertEqual(caught.exception.diagnostics["file"], "aw-cli")
        self.assertIn("bytes", caught.exception.diagnostics)
        self.assertIn("total", caught.exception.diagnostics)

    def test_slow_20k_link_stalls_then_second_attempt_resumes_without_rewriting(self):
        """P4 injection: first attempt stalls, the retry resumes from the partial.

        20 KB/s means one 256 KiB chunk takes ~12.8 s. A 10 s budget therefore
        stalls after two chunks; the second attempt starts at that offset and
        appends the rest instead of rewriting the prefix.
        """
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "aw-cli"
            total = self.helper.UPLOAD_CHUNK_BYTES * 5
            path.write_bytes(bytes(index % 251 for index in range(total)))
            remote = FakeRemote(UPLOAD_IDENTITY)
            sftp = remote.open_sftp()
            target = "/home/operator/cross-runtime-resume/aw-cli"

            ticks = iter([0.0, 0.0, 0.0, 100.0, 100.0, 100.0])
            with patch.object(self.helper.time, "monotonic", lambda: next(ticks, 100.0)):
                with self.assertRaises(self.helper.ProvisionStageError) as caught:
                    self.helper._write_chunks(
                        sftp, path, target, 0, total, self.helper._StageBudget(10.0), None,
                        file_name="aw-cli",
                    )
            self.assertEqual(caught.exception.error_type, "upload_stalled")
            partial = remote.fs.files[target]["data"]
            self.assertGreater(len(partial), 0)
            self.assertLess(len(partial), total)
            self.assertEqual(partial, path.read_bytes()[:len(partial)])

            real_open = sftp.open
            opened_modes = []

            def recording_open(remote_path, mode):
                opened_modes.append(mode)
                return real_open(remote_path, mode)

            sftp.open = recording_open
            with patch.object(self.helper.time, "monotonic", lambda: 0.0):
                sent = self.helper._write_chunks(
                    sftp, path, target, len(partial), total,
                    self.helper._StageBudget(self.helper._upload_budget_secs(total)), None,
                    file_name="aw-cli",
                )
            self.assertEqual(sent, total)
            self.assertEqual(opened_modes, ["ab"], "a resumed upload must append, not rewrite")
            self.assertEqual(remote.fs.files[target]["data"], path.read_bytes())

    def test_exec_bounded_enforces_wall_deadline(self):
        class NeverClient:
            def exec_command(self, command, timeout=None):
                channel = _FakeChannel()
                channel.exit_status_ready = lambda: False
                return _FakeSide(channel), _FakeSide(channel), _FakeSide(channel)
        with self.assertRaises(self.helper.ProvisionStageError) as caught:
            self.helper.exec_bounded(NeverClient(), "sleep 100", 0.0,
                                     stage="verify", failure_type="preflight_timeout")
        self.assertEqual(caught.exception.error_type, "preflight_timeout")
        self.assertEqual(caught.exception.diagnostics["stage"], "verify")

    def test_stage_accepts_existing_progress_only_directory(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            endpoint = {"schema": "model-endpoint/1", "base_url": "https://model.example",
                        "model": "test-model",
                        "certificate_pem": "-----BEGIN CERTIFICATE-----x-----END CERTIFICATE-----",
                        "timeout_secs": 240}
            assets = {"worker": {"path": "/b/aw-cli", "bytes": 100, "sha256": "a" * 64, "content": b"worker"},
                      "loader": {"path": "/b/lib", "bytes": 200, "sha256": "b" * 64, "content": b"loader"}}
            output = root / "worker-new"
            output.mkdir()
            (output / self.helper.PROGRESS_FILENAME).write_text("{}\n", encoding="utf-8")
            staged = self.helper.stage_local_provisioning(
                output, "linux-x", "worker-b", "192.0.2.10", 22,
                identity=dict(UPLOAD_IDENTITY), known_hosts=root / "known_hosts",
                private_key=b"private", protocol_key=b"p" * 32,
                remote_root="/home/operator/cross-runtime-aaaaaaaaaaaa",
                assets=assets, endpoint=endpoint,
            )
            self.assertTrue((output / "gateway.json").exists())
            self.assertTrue((output / self.helper.PROGRESS_FILENAME).exists())
            (output / "stray.txt").write_text("x", encoding="utf-8")
            with self.assertRaises(FileExistsError):
                self.helper.stage_local_provisioning(
                    output, "linux-x", "worker-b", "192.0.2.10", 22,
                    identity=dict(UPLOAD_IDENTITY), known_hosts=root / "known_hosts",
                    private_key=b"private", protocol_key=b"p" * 32,
                    remote_root="/home/operator/cross-runtime-aaaaaaaaaaaa",
                    assets=assets, endpoint=endpoint,
                )


def good_root():
    return "/home/operator/cross-runtime-eeeeeeeeeeee"


if __name__ == "__main__":
    unittest.main()
