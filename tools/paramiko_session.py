#!/usr/bin/env python3
"""Interactive SSH session relay for remote AI coding sessions (P0).

Frame on stdin: MAGIC + u32be(json_len) + json + u32be(password_len) + password.
After the frame, the remaining stdin/stdout/stderr are raw terminal streams:
local stdin bytes are forwarded to the remote PTY, remote output is written to
local stdout. The password stays in memory and is never placed on argv/env.
"""

from __future__ import annotations

import json
import struct
import sys
import threading
import time

MAGIC = b"AO-PARAMIKO-SESSION/1\n"
MAX_METADATA = 64 * 1024
MAX_PASSWORD = 16 * 1024


def _read_exact(stream, length: int) -> bytes:
    data = bytearray()
    while len(data) < length:
        chunk = stream.read(length - len(data))
        if not chunk:
            raise ValueError("truncated session frame")
        data.extend(chunk)
    return bytes(data)


def read_frame(stream) -> tuple[dict, bytes]:
    magic = _read_exact(stream, len(MAGIC))
    if magic != MAGIC:
        raise ValueError("invalid session frame magic")
    (metadata_length,) = struct.unpack(">I", _read_exact(stream, 4))
    if metadata_length > MAX_METADATA:
        raise ValueError("session metadata oversized")
    metadata_raw = _read_exact(stream, metadata_length)
    (password_length,) = struct.unpack(">I", _read_exact(stream, 4))
    if password_length == 0 or password_length > MAX_PASSWORD:
        raise ValueError("session password field invalid")
    password = _read_exact(stream, password_length)
    metadata = json.loads(metadata_raw.decode("utf-8"))
    if not isinstance(metadata, dict) or metadata.get("schema") != "ao-paramiko-session/1":
        raise ValueError("unsupported session schema")
    return metadata, password


def _require_str(metadata: dict, key: str, limit: int = 4096) -> str:
    value = metadata.get(key)
    if not isinstance(value, str) or not value or len(value) > limit:
        raise ValueError(f"invalid session {key}")
    return value


def main() -> int:
    try:
        metadata, password = read_frame(sys.stdin.buffer)
        host = _require_str(metadata, "host", 255)
        port = metadata.get("port", 22)
        if type(port) is not int or not 1 <= port <= 65535:
            raise ValueError("invalid session port")
        user = _require_str(metadata, "user", 256)
        command = _require_str(metadata, "command", 8192)
        known_hosts = metadata.get("known_hosts") or ""
        cols = metadata.get("cols", 120)
        rows = metadata.get("rows", 36)
        if type(cols) is not int or not 1 <= cols <= 1000:
            cols = 120
        if type(rows) is not int or not 1 <= rows <= 1000:
            rows = 36
        import paramiko

        client = paramiko.SSHClient()
        if isinstance(known_hosts, str) and known_hosts:
            client.load_host_keys(known_hosts)
            client.set_missing_host_key_policy(paramiko.RejectPolicy())
        else:
            client.set_missing_host_key_policy(paramiko.AutoAddPolicy())
        client.connect(
            hostname=host,
            port=port,
            username=user,
            password=password.decode("utf-8"),
            look_for_keys=False,
            allow_agent=False,
            timeout=15,
            auth_timeout=15,
            banner_timeout=15,
        )
        password = b""
        channel = client.get_transport().open_session()
        channel.get_pty(term="xterm-256color", width=cols, height=rows)
        channel.exec_command(command)
        channel.set_combine_stderr(True)

        def pump_out() -> None:
            status = 0
            try:
                while True:
                    if channel.recv_ready():
                        chunk = channel.recv(65536)
                        if not chunk:
                            break
                        sys.stdout.buffer.write(chunk)
                        sys.stdout.buffer.flush()
                        continue
                    if channel.exit_status_ready():
                        while channel.recv_ready():
                            chunk = channel.recv(65536)
                            if not chunk:
                                break
                            sys.stdout.buffer.write(chunk)
                        sys.stdout.buffer.flush()
                        status = channel.recv_exit_status()
                        break
                    if channel.closed:
                        break
                    time.sleep(0.01)
            finally:
                try:
                    client.close()
                except Exception:
                    pass
                # stdin may still be blocked in read(); exit the helper when the
                # remote shell finishes so the manager observes a clean exit.
                os_exit(status or 0)

        def os_exit(code: int) -> None:
            import os

            sys.stdout.buffer.flush()
            sys.stderr.buffer.flush()
            os._exit(code)

        reader = threading.Thread(target=pump_out, daemon=True)
        reader.start()
        try:
            while True:
                data = sys.stdin.buffer.read(4096)
                if not data:
                    try:
                        channel.shutdown_write()
                    except Exception:
                        pass
                    break
                try:
                    channel.sendall(data)
                except Exception:
                    break
        except Exception:
            pass
        # Channel closed while stdin still open: the reader thread owns exit.
        while reader.is_alive():
            time.sleep(0.05)
        return 0
    except Exception as exc:
        sys.stderr.buffer.write(
            (f"Paramiko session failure: {type(exc).__name__}: {exc}\n").encode("utf-8", "replace")
        )
        sys.stderr.buffer.flush()
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
