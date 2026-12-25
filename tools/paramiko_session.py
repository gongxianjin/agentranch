#!/usr/bin/env python3
"""Interactive SSH session relay for remote AI coding sessions (protocol v2).

Frame on stdin: MAGIC + u32be(json_len) + json + u32be(password_len) + password.
The v2 metadata carries a Manager-generated `session_id` (ao- + 8 hex) and a
`resume` mode (`new` | `attach` | `query`). After the frame, stdout carries one
`AO-HELLO {...}` line, then raw terminal bytes; the password stays in memory
and is never placed on argv/env.

`new`: when the worker has tmux, the original command runs exactly once inside
a detached `tmux new-session` that prints an `__AO_EXIT__<code>__` marker; the
PTY then attaches to that session. Without tmux the helper falls back to the
v1 direct PTY exec (reattach reported as `none`).
`attach`: re-attach to a live detached session (tmux only).
`query`: one-shot liveness probe — prints a single-line
`ao-session-query/1` JSON report and always exits 0.
"""

from __future__ import annotations

import json
import re
import struct
import sys
import threading
import time

# Framing constant; the protocol version lives in the metadata schema field.
MAGIC = b"AO-PARAMIKO-SESSION/1\n"
MAX_METADATA = 64 * 1024
MAX_PASSWORD = 16 * 1024
SCHEMA = "ao-paramiko-session/2"
SESSION_ID_PATTERN = re.compile(r"ao-[0-9a-f]{8}")
EXIT_MARKER_PATTERN = re.compile(r"__AO_EXIT__(\d+)__")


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
    if not isinstance(metadata, dict) or metadata.get("schema") != SCHEMA:
        raise ValueError("unsupported session schema")
    if not isinstance(metadata.get("session_id"), str) or not SESSION_ID_PATTERN.fullmatch(
        metadata["session_id"]
    ):
        raise ValueError("invalid session session_id")
    if metadata.get("resume") not in ("new", "attach", "query"):
        raise ValueError("invalid session resume mode")
    return metadata, password


def shell_quote(value: str) -> str:
    return "'" + value.replace("'", "'\\''") + "'"


def build_tmux_wrap(session_id: str, command: str) -> str:
    """Run the original command exactly once inside a detached tmux session,
    then attach. The detached shell prints the exit marker when the command
    finishes so a later query can read the exit code from the pane tail.

    `remain-on-exit` keeps the dead pane (and its tail, including the marker)
    readable after the command exits — without it tmux destroys the window and
    every post-exit query would report not_found. The `\\;` reaches tmux as a
    command separator, so the option is set server-side right after creation.
    """
    # Drain beat: a pane that dies the instant the marker is printed can race
    # tmux's PTY drain — real-Worker test (2026-12-24) lost the diff tail and
    # marker in 1 of 10 concurrent runs, leaving the manager's done gate
    # without evidence. Keep the pane alive briefly so the tail reaches the
    # attached client and the pane content before pane death.
    inner = f'sh -c {shell_quote(command)} ; printf "\\n__AO_EXIT__%s__" "$?" ; sleep 0.3'
    return (
        f"tmux new-session -d -s {session_id} {shell_quote(inner)}"
        " \\; set-option -w remain-on-exit on"
        f" && tmux attach-session -t {session_id}"
    )


def parse_exit_marker(tail: str) -> int | None:
    match = EXIT_MARKER_PATTERN.search(tail)
    return int(match.group(1)) if match else None


def build_query_report(state: str, exit_code: int | None, tail: str, reason: str | None = None) -> str:
    report = {"schema": "ao-session-query/1", "state": state, "exit_code": exit_code, "tail": tail}
    if reason is not None:
        report["reason"] = reason
    return json.dumps(report, ensure_ascii=False)


def _require_str(metadata: dict, key: str, limit: int = 4096) -> str:
    value = metadata.get(key)
    if not isinstance(value, str) or not value or len(value) > limit:
        raise ValueError(f"invalid session {key}")
    return value


def _exec_code(client, command: str) -> int:
    channel = client.get_transport().open_session()
    channel.exec_command(command)
    while True:
        while channel.recv_ready():
            channel.recv(65536)
        if channel.exit_status_ready():
            return channel.recv_exit_status()
        time.sleep(0.01)


def _exec_output(client, command: str) -> str:
    channel = client.get_transport().open_session()
    channel.exec_command(command)
    chunks = []
    while True:
        while channel.recv_ready():
            chunks.append(channel.recv(65536))
        if channel.exit_status_ready():
            while channel.recv_ready():
                chunks.append(channel.recv(65536))
            return b"".join(chunks).decode("utf-8", "replace")
        time.sleep(0.01)


def _tmux_available(client) -> bool:
    return _exec_code(client, "command -v tmux") == 0


def probe_pane_status(client, session_id: str) -> int | None:
    """Return the pane's exit status once its command is dead, None otherwise.

    `remain-on-exit` keeps a dead pane's attach client alive forever, so the
    relay channel never reports an exit status on its own. tmux itself is the
    ground truth: `pane_dead` flags the command's death and `pane_dead_status`
    carries its real exit status — immune to a marker-looking diff body.
    """
    try:
        report = _exec_output(
            client, f"tmux list-panes -t {session_id} -F '#{{pane_dead}} #{{pane_dead_status}}'"
        )
        fields = report.strip().split(" ")
        if fields and fields[0] == "1":
            if len(fields) > 1 and fields[1]:
                try:
                    return int(fields[1])
                except ValueError:
                    pass
            tail = _exec_output(client, f"tmux capture-pane -p -t {session_id} -S -200")
            marker = parse_exit_marker(tail)
            return marker if marker is not None else 1
    except Exception:
        pass
    return None


def watch_pane_death(client, session_id: str, interval: float = 0.5, exit_fn=None) -> None:
    """Poll the pane until its command dies, then end the helper with the
    pane's exit status. Without this the helper would stream the dead pane's
    redraws forever and the manager would never observe the completion."""
    if exit_fn is None:
        exit_fn = _os_exit
    while True:
        try:
            status = probe_pane_status(client, session_id)
        except Exception:
            status = None
        if status is not None:
            exit_fn(status)
            return
        time.sleep(interval)


def _arm_pane_watcher(client, session_id: str | None, exit_fn=None, interval: float = 0.5):
    """Start the pane-death watcher as a daemon thread for tmux-backed relays;
    None for relays whose channel ends with the command itself."""
    if not session_id:
        return None
    thread = threading.Thread(
        target=watch_pane_death,
        args=(client, session_id),
        kwargs={"interval": interval, "exit_fn": exit_fn},
        name=f"pane-watch-{session_id}",
        daemon=True,
    )
    thread.start()
    return thread


def run_query(client, session_id: str) -> str:
    if not _tmux_available(client):
        return build_query_report("unknown", None, "", "no reattach capability")
    if _exec_code(client, f"tmux has-session -t {session_id}") != 0:
        return build_query_report("not_found", None, "")
    tail = _exec_output(client, f"tmux capture-pane -p -t {session_id} -S -200")
    marker = parse_exit_marker(tail)
    if marker is not None:
        return build_query_report("exited", marker, tail)
    return build_query_report("running", None, tail)


def _write_hello(session_id: str, reattach: str) -> None:
    line = json.dumps(
        {"schema": "ao-session-hello/1", "protocol": 2, "session_id": session_id, "reattach": reattach}
    )
    sys.stdout.buffer.write(f"AO-HELLO {line}\n".encode("utf-8"))
    sys.stdout.buffer.flush()


def _os_exit(code: int) -> None:
    import os

    sys.stdout.buffer.flush()
    sys.stderr.buffer.flush()
    os._exit(code)


def relay_stdin_to_channel(stdin, channel, gate=None) -> None:
    """Forward local keystrokes to the remote PTY as they arrive.

    read1 is load-bearing: BufferedReader.read(n) blocks until n bytes or
    EOF, so interactive keystrokes (tens of bytes each) would sit in the
    buffer, unforwarded, until 4KiB accumulated — the session looks alive
    (output streams fine) but never hears input.

    gate, when given (tmux-wrap mode), holds input until the channel's
    first output — the attach client's initial screen draw. The wrap
    command's pre-attach window would otherwise echo the keystrokes on a
    bare tty and discard them once the attach client takes over: input
    typed quickly after session start silently vanished (real-worker
    evidence: the echoed bytes reached the output log but never the pane).
    Bytes typed early stay in the local pipe and go out when the gate opens.
    """
    if gate is not None:
        gate.wait()
    while True:
        data = stdin.read1(4096)
        if not data:
            try:
                channel.shutdown_write()
            except Exception:
                pass
            return
        try:
            channel.sendall(data)
        except Exception:
            return


def _relay_pty(client, command: str, cols: int, rows: int, watch_session: str | None = None,
               hold_input_until_output: bool = False) -> None:
    if watch_session:
        _arm_pane_watcher(client, watch_session)
    channel = client.get_transport().open_session()
    channel.get_pty(term="xterm-256color", width=cols, height=rows)
    channel.exec_command(command)
    channel.set_combine_stderr(True)
    # Wrap mode only: the pre-attach window swallows early keystrokes, so the
    # input relay waits for the attach's first output before forwarding.
    input_gate = threading.Event() if hold_input_until_output else None

    def pump_out() -> None:
        status = 0
        try:
            while True:
                if channel.recv_ready():
                    chunk = channel.recv(65536)
                    if not chunk:
                        break
                    if input_gate is not None:
                        input_gate.set()
                    sys.stdout.buffer.write(chunk)
                    sys.stdout.buffer.flush()
                    continue
                if channel.exit_status_ready():
                    while channel.recv_ready():
                        chunk = channel.recv(65536)
                        if not chunk:
                            break
                        if input_gate is not None:
                            input_gate.set()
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
            _os_exit(status or 0)

    reader = threading.Thread(target=pump_out, daemon=True)
    reader.start()
    try:
        relay_stdin_to_channel(sys.stdin.buffer, channel, gate=input_gate)
    except Exception:
        pass
    # Channel closed while stdin still open: the reader thread owns exit.
    while reader.is_alive():
        time.sleep(0.05)


def resolve_command(metadata: dict, resume: str) -> str:
    """Return the sanitized command text, or "" when absent.

    `attach`/`query` readdress a live session and never run the command: a
    manager restarted since `new` reconstructs the frame from the ledger,
    which stores a command digest only, so the command may be empty there.
    Only `new` requires one.
    """
    command = metadata.get("command")
    if not isinstance(command, str) or len(command) > 8192 or "\n" in command or "\0" in command:
        command = ""
    if resume == "new" and not command:
        raise ValueError("remote command is required")
    return command


def main() -> int:
    try:
        metadata, password = read_frame(sys.stdin.buffer)
        session_id = metadata["session_id"]
        resume = metadata["resume"]
        host = _require_str(metadata, "host", 255)
        port = metadata.get("port", 22)
        if type(port) is not int or not 1 <= port <= 65535:
            raise ValueError("invalid session port")
        user = _require_str(metadata, "user", 256)
        command = resolve_command(metadata, resume)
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

        if resume == "query":
            sys.stdout.write(run_query(client, session_id) + "\n")
            sys.stdout.flush()
            _os_exit(0)

        if resume == "attach":
            if not _tmux_available(client):
                raise ValueError("no reattach capability")
            if _exec_code(client, f"tmux has-session -t {session_id}") != 0:
                raise ValueError("session not found on worker")
            _write_hello(session_id, "tmux")
            _relay_pty(client, f"tmux attach-session -t {session_id}", cols, rows, session_id)

        if _tmux_available(client):
            _write_hello(session_id, "tmux")
            _relay_pty(client, build_tmux_wrap(session_id, command), cols, rows, session_id,
                       hold_input_until_output=True)
        else:
            _write_hello(session_id, "none")
            _relay_pty(client, command, cols, rows)
        return 0
    except Exception as exc:
        sys.stderr.buffer.write(
            (f"Paramiko session failure: {type(exc).__name__}: {exc}\n").encode("utf-8", "replace")
        )
        sys.stderr.buffer.flush()
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
