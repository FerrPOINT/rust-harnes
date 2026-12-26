#!/usr/bin/env python3
"""Contract gate of the dsh-sdk-server binary (stdlib only).

Runs inside the pinned container after `cargo build -p dsh-sdk-server`:

    cargo build -p dsh-sdk-server
    python3 crates/dsh-sdk-server/tests/gate/sdk_gate.py

Coverage:
- stdio: initialize (byte-exact result), the TS error-text matrix, malformed
  line resilience, a full fixtures/sdk/max-tokens-continue replay with the
  golden comparison (normalizations D1-D5, D12) and notification
  self-consistency, the text-turn finalResponse, resume across processes,
  shutdown with exit code 0.
- websocket: handshake (RFC 6455 accept hash), initialize, unknown method,
  a rejected garbage handshake, shutdown with exit code 0.
"""

import base64
import hashlib
import json
import os
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

REPO = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", "..", ".."))
BIN = os.environ.get("SDK_SERVER_BIN", os.path.join(REPO, "target", "debug", "dsh-sdk-server"))
FIXTURES = os.path.join(REPO, "fixtures", "sdk")
TIMEOUT = 30.0

CHECKS = 0


def check(condition, label, detail=""):
    global CHECKS
    CHECKS += 1
    if not condition:
        raise AssertionError(f"FAIL: {label}\n{detail}")
    print(f"  ok: {label}")


def read_jsonl(path):
    with open(path, encoding="utf-8") as handle:
        return [json.loads(line) for line in handle if line.strip()]


def golden_lines(scenario):
    return read_jsonl(os.path.join(FIXTURES, scenario, "session.v4.jsonl"))


def write_replay_script(golden, path):
    """Extract the recorded assistant streams verbatim into a replay script."""
    streams = [
        line["data"]["stream"]
        for line in golden
        if line.get("type") == "assistant/message"
    ]
    with open(path, "w", encoding="utf-8") as handle:
        json.dump({"streams": streams}, handle)


# ---------------------------------------------------------------------------
# Golden comparator (mirrors tests/common/mod.rs: D1-D5, D12)
# ---------------------------------------------------------------------------

TIME_KEYS = {"time", "time0", "createdAt", "startedAt", "finishedAt", "acceptedAt"}
SEQ_REF_KEYS = {"messageSeqs", "sourceEventSeqs"}


def normalize_golden(lines):
    out = []
    for line in lines:
        if line.get("type") == "user/message":
            data = line.get("data", {})
            content = data.get("content") or []
            text = content[0].get("text", "") if content else ""
            # D1: the skill catalog requires the unported skills service.
            if text.startswith("<system-reminder>\nA skill is a reusable"):
                continue
            # D4: drop the subagent:identity section (unported service) and
            # rebuild the reminder text.
            source = data.get("source") or {}
            if source.get("kind") == "runtime-context" and source.get("sections"):
                kept = [s for s in source["sections"] if s.get("name") != "subagent:identity"]
                source["sections"] = kept
                joined = "\n\n".join(s.get("text", "") for s in kept)
                content[0]["text"] = (
                    "<system-reminder>\nThe following information describes your current "
                    f"session:\n\n{joined}\n</system-reminder>"
                )
        out.append(line)
    return out


def is_capture(text):
    if not (text.startswith("{{") and text.endswith("}}")):
        return False
    inner = text[2:-2]
    if ":" not in inner:
        return False
    name, _, index = inner.partition(":")
    return bool(name) and name.islower() and index.isdigit()


def compare(expected, actual, cwd, bindings, path):
    if isinstance(expected, str):
        # D3: compare the SDK scenario independently of the tool inventory.
        if expected == "{{tools}}":
            return
        if expected == "{{system}}":
            if not isinstance(actual, str):
                raise AssertionError(f"{path}: expected a system text block, got {actual!r}")
            return
        if is_capture(expected):
            if expected in bindings:
                if bindings[expected] != actual:
                    raise AssertionError(f"{path}: placeholder {expected} rebound")
            else:
                bindings[expected] = actual
            return
        if "{{cwd}}" in expected:
            substituted = expected.replace("{{cwd}}", cwd)
            if actual != substituted:
                raise AssertionError(f"{path}: cwd-substituted text differs: {substituted!r} vs {actual!r}")
            return
    if isinstance(expected, dict) and isinstance(actual, dict):
        for key, expected_value in expected.items():
            if expected_value == "{{tools}}":
                continue
            if key not in actual:
                raise AssertionError(f"{path}: missing key {key} (expected {expected_value!r})")
            if key in TIME_KEYS:
                continue
            if key == "dt" or key in SEQ_REF_KEYS:
                if len(expected_value or []) != len(actual[key] or []):
                    raise AssertionError(f"{path}.{key}: length differs")
                continue
            compare(expected_value, actual[key], cwd, bindings, f"{path}.{key}")
        for key in actual:
            if key not in expected:
                raise AssertionError(f"{path}: unexpected key {key} (actual {actual[key]!r})")
        return
    if isinstance(expected, list) and isinstance(actual, list):
        if len(expected) != len(actual):
            raise AssertionError(f"{path}: array length differs ({len(expected)} vs {len(actual)})")
        for index, (left, right) in enumerate(zip(expected, actual)):
            compare(left, right, cwd, bindings, f"{path}[{index}]")
        return
    if isinstance(expected, (int, float)) and isinstance(actual, (int, float)):
        if float(expected) != float(actual):
            raise AssertionError(f"{path}: number differs ({expected} vs {actual})")
        return
    if expected != actual:
        raise AssertionError(f"{path}: values differ ({expected!r} vs {actual!r})")


def match_line(expected, actual, cwd, bindings):
    """None on match; the failure reason otherwise (bindings committed by caller)."""
    trial = dict(bindings)
    # Deep copies: D12 deletes keys, and a shallow copy would mutate the
    # caller's lines through the shared nested dicts.
    actual = json.loads(json.dumps(actual))
    actual.pop("seq", None)
    actual.pop("time", None)
    expected = json.loads(json.dumps(expected))
    try:
        # D2: system/message pins the turn coordinates only.
        if expected.get("type") == "system/message":
            reduced_expected = {
                "type": "system/message",
                "data": {"turn": expected["data"].get("turn"), "step": expected["data"].get("step")},
            }
            reduced_actual = {
                "type": actual.get("type"),
                "data": {"turn": actual.get("data", {}).get("turn"), "step": actual.get("data", {}).get("step")},
            }
            if reduced_expected != reduced_actual:
                return f"system/message coordinates differ: {reduced_expected} vs {reduced_actual}"
            return None
        # D12: replayState is adapter-specific; presence only.
        source = expected.get("data", {}).get("message", {}).get("source")
        if isinstance(source, dict) and "replayState" in source:
            actual_source = actual.get("data", {}).get("message", {}).get("source")
            if not isinstance(actual_source, dict) or "replayState" not in actual_source:
                return "assistant message has no replayState"
            del source["replayState"]
            del actual_source["replayState"]
        compare(expected, actual, cwd, trial, "line")
    except AssertionError as error:
        return str(error)
    bindings.update(trial)
    return None


def assert_sdk_golden(scenario, actual, cwd):
    golden = normalize_golden(golden_lines(scenario))
    bindings = {}
    cursor = 0
    for index, expected in enumerate(golden):
        found = False
        last_error = ""
        for candidate in range(cursor, len(actual)):
            error = match_line(expected, actual[candidate], cwd, bindings)
            if error is None:
                cursor = candidate + 1
                found = True
                break
            last_error = error
        if not found:
            raise AssertionError(
                f"{scenario}: golden line {index + 1} ({expected.get('type')}) has no match "
                f"from actual line {cursor + 1}: {last_error}\nexpected: {json.dumps(expected)}"
            )


# ---------------------------------------------------------------------------
# stdio JSON-RPC client
# ---------------------------------------------------------------------------


class StdioClient:
    def __init__(self, proc):
        self.proc = proc
        self.next_id = 0
        self.notifications = []
        self.responses = {}
        self.lock = threading.Lock()
        self.stderr_lines = []
        self.reader = threading.Thread(target=self._read_loop, daemon=True)
        self.reader.start()
        self.err_reader = threading.Thread(target=self._err_loop, daemon=True)
        self.err_reader.start()

    def _read_loop(self):
        for raw in self.proc.stdout:
            try:
                message = json.loads(raw.decode("utf-8"))
            except ValueError:
                continue
            with self.lock:
                if "method" in message and "id" not in message:
                    self.notifications.append(message)
                elif "id" in message:
                    self.responses[json.dumps(message["id"])] = message

    def _err_loop(self):
        for raw in self.proc.stderr:
            self.stderr_lines.append(raw.decode("utf-8", "replace"))

    def send_raw(self, text):
        self.proc.stdin.write(text.encode("utf-8") + b"\n")
        self.proc.stdin.flush()

    def request(self, method, params=None, timeout=TIMEOUT):
        self.next_id += 1
        request_id = self.next_id
        frame = {"jsonrpc": "2.0", "id": request_id, "method": method}
        if params is not None:
            frame["params"] = params
        self.send_raw(json.dumps(frame))
        key = json.dumps(request_id)
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with self.lock:
                if key in self.responses:
                    return self.responses.pop(key)
            time.sleep(0.005)
        raise AssertionError(f"{method}: timed out\nstderr: {''.join(self.stderr_lines)}")

    def call_ok(self, method, params=None):
        response = self.request(method, params)
        if "error" in response:
            raise AssertionError(f"{method} unexpectedly failed: {response['error']}")
        return response

    def call_err(self, method, params=None):
        response = self.request(method, params)
        if "error" not in response:
            raise AssertionError(f"{method} unexpectedly succeeded: {response.get('result')}")
        return response["error"]

    def wait_notification(self, label, predicate, timeout=TIMEOUT):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with self.lock:
                if any(predicate(n) for n in self.notifications):
                    return
            time.sleep(0.005)
        raise AssertionError(f"timed out waiting for {label}")


def spawn_server(sessions_dir, script, extra_args=()):
    command = [BIN, "--sessions", sessions_dir, "--permission-mode", "danger-full-access", "--replay", script, *extra_args]
    return subprocess.Popen(
        command,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )


def expect_exit_zero(proc, label):
    try:
        code = proc.wait(timeout=TIMEOUT)
    except subprocess.TimeoutExpired:
        proc.kill()
        raise AssertionError(f"{label}: the server did not exit")
    check(code == 0, f"{label}: exit code 0", f"exit code {code}")


def initialize_params(cwd):
    return {"cwd": cwd, "provider": "deepseek-official", "model": "deepseek-v4-flash"}


# ---------------------------------------------------------------------------
# stdio passes
# ---------------------------------------------------------------------------


def stdio_validation_pass(workdir):
    print("stdio: validation")
    sessions = os.path.join(workdir, "sessions-validation")
    script = os.path.join(workdir, "replay-empty.json")
    with open(script, "w", encoding="utf-8") as handle:
        json.dump({"streams": []}, handle)
    proc = spawn_server(sessions, script)
    try:
        client = StdioClient(proc)
        workspace = os.path.join(workdir, "workspace")
        os.makedirs(workspace)

        error = client.call_err("session/prompt", {"sessionId": "s", "contentBlocks": [{"type": "text", "text": "hi"}]})
        check(error["code"] == -32603 and error["message"] == "SDK server is not initialized",
              "prompt before initialize", json.dumps(error))

        # Malformed lines are ignored; the next request is still answered.
        client.send_raw("this is not json")
        client.send_raw('{"jsonrpc":"2.0","method":"session.event"}')
        error = client.call_err("bogus/method")
        check(error["message"] == "unknown DeepSeek Harness SDK runtime method: bogus/method",
              "unknown method after a malformed line", json.dumps(error))

        response = client.call_ok("initialize", initialize_params(workspace))
        check(response["result"] == {"serverInfo": {"name": "deepseek-harness-sdk-runtime", "version": "0.0.1"}},
              "initialize result", json.dumps(response))

        error = client.call_err("initialize", {})
        check(error["message"] == "initialize cwd must be a string", "initialize without cwd")
        error = client.call_err("initialize", {"cwd": workspace, "provider": "bogus", "model": "m"})
        check(error["message"] == 'no adapter registered for provider "bogus"', "unknown provider")
        error = client.call_err("session/resume", {"sessionId": "missing"})
        check(error["message"] == 'session "missing" not found', "resume of a missing session")
        error = client.call_err(
            "session/working-directory/set", {"sessionId": "wd", "path": ""})
        check(error["message"] == "working-directory: path must not be empty", "empty working directory")

        client.call_ok("shutdown", {})
        expect_exit_zero(proc, "stdio validation")
    finally:
        if proc.poll() is None:
            proc.kill()


def stdio_replay_pass(workdir):
    print("stdio: max-tokens-continue replay")
    sessions = os.path.join(workdir, "sessions-replay")
    workspace = os.path.join(workdir, "workspace-replay")
    os.makedirs(workspace)
    golden = golden_lines("max-tokens-continue")
    script = os.path.join(workdir, "replay-mtc.json")
    write_replay_script(golden, script)
    proc = spawn_server(sessions, script)
    try:
        client = StdioClient(proc)
        client.call_ok("initialize", initialize_params(workspace))

        for prompt in [
            "This turn is cut off at the output limit while calling a tool.",
            "Continue: summarize what happened without retrying the tool.",
        ]:
            receipt = client.call_ok("session/prompt", {
                "sessionId": "sdk-gate",
                "contentBlocks": [{"type": "text", "text": prompt}],
                "timeZone": "UTC",
            })
            check(isinstance(receipt["result"].get("messageId"), str), "prompt receipt")
            client.call_ok("session/wait", {"sessionId": "sdk-gate"})

        client.wait_notification(
            "turn 2 turn/end",
            lambda n: n.get("method") == "session.event"
            and n["params"]["event"].get("type") == "turn/end"
            and n["params"]["event"]["data"].get("turn") == 2,
        )
        client.call_ok("shutdown", {})
        expect_exit_zero(proc, "stdio replay")

        log_path = find_session_log(sessions)
        actual = read_jsonl(log_path)
        assert_sdk_golden("max-tokens-continue", actual, workspace)
        check(True, "golden comparison (D1-D5, D12)")

        events = [n["params"]["event"] for n in client.notifications if n.get("method") == "session.event"]
        logged = actual[4:]
        check(len(events) == len(logged), "notification count vs durable events",
              f"{len(events)} vs {len(logged)}")
        for index, (notified, persisted) in enumerate(zip(events, logged)):
            left = {k: v for k, v in notified.items() if k not in ("seq", "time")}
            right = {k: v for k, v in persisted.items() if k not in ("seq", "time")}
            if left != right:
                raise AssertionError(
                    f"notification {index + 1} differs from the durable record\n"
                    f"notified:  {json.dumps(left, sort_keys=True)}\n"
                    f"persisted: {json.dumps(right, sort_keys=True)}"
                )
        check(True, "session.event notifications match the log in order")
        statuses = [n["params"]["status"] for n in client.notifications if n.get("method") == "session.status"]
        check("running" in statuses and statuses[-1] == "idle", "status notifications", str(statuses))
    finally:
        if proc.poll() is None:
            proc.kill()
    return sessions


def stdio_text_turn_pass(workdir):
    print("stdio: text-turn finalResponse")
    sessions = os.path.join(workdir, "sessions-text")
    workspace = os.path.join(workdir, "workspace-text")
    os.makedirs(workspace)
    script = os.path.join(workdir, "replay-tt.json")
    write_replay_script(golden_lines("text-turn"), script)
    proc = spawn_server(sessions, script)
    try:
        client = StdioClient(proc)
        client.call_ok("initialize", initialize_params(workspace))
        client.call_ok("session/prompt", {
            "sessionId": "text-turn",
            "contentBlocks": [{"type": "text", "text": "Reply with exactly: SDK snapshot OK"}],
        })
        client.call_ok("session/wait", {"sessionId": "text-turn"})
        client.call_ok("shutdown", {})
        expect_exit_zero(proc, "stdio text-turn")

        actual = read_jsonl(find_session_log(sessions))
        assistants = [l for l in actual if l.get("type") == "assistant/message"]
        text_blocks = [
            block.get("text")
            for block in assistants[-1]["data"]["message"]["content"]
            if block.get("type") == "text"
        ]
        check(text_blocks == ["SDK snapshot OK"], "text-turn finalResponse", json.dumps(text_blocks))
    finally:
        if proc.poll() is None:
            proc.kill()


def stdio_resume_pass(workdir, sessions):
    print("stdio: resume across processes")
    script = os.path.join(workdir, "replay-resume.json")
    write_replay_script(golden_lines("text-turn"), script)
    workspace = os.path.join(workdir, "workspace-replay")
    path = find_session_log(sessions)
    original = read_jsonl(path)
    proc = spawn_server(sessions, script)
    try:
        client = StdioClient(proc)
        client.call_ok("initialize", initialize_params(workspace))
        result = client.call_ok("session/resume", {"sessionId": "sdk-gate"})
        check(result.get("result") == {}, "resume of a persisted session")
        client.call_ok("session/prompt", {
            "sessionId": "sdk-gate",
            "contentBlocks": [{"type": "text", "text": "Reply with exactly: SDK snapshot OK"}],
        })
        client.call_ok("session/wait", {"sessionId": "sdk-gate"})
        client.call_ok("shutdown", {})
        expect_exit_zero(proc, "stdio resume")
        current = read_jsonl(path)
        check(current[:len(original)] == original, "resumed session preserves its log prefix")
        turns = [line["data"]["turn"] for line in current if line.get("type") == "turn/end"]
        check(turns == [1, 2, 3], "turn sequence continues after restart", str(turns))
    finally:
        if proc.poll() is None:
            proc.kill()


def find_session_log(sessions_dir):
    for root, _dirs, files in os.walk(sessions_dir):
        if "session.v4.jsonl" in files:
            return os.path.join(root, "session.v4.jsonl")
    raise AssertionError(f"no session.v4.jsonl under {sessions_dir}")


# ---------------------------------------------------------------------------
# WebSocket pass
# ---------------------------------------------------------------------------

WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def ws_send_text(sock, payload):
    data = payload.encode("utf-8")
    mask = os.urandom(4)
    header = bytearray([0x81])
    length = len(data)
    if length <= 125:
        header.append(0x80 | length)
    elif length <= 0xFFFF:
        header.append(0x80 | 126)
        header.extend(struct.pack(">H", length))
    else:
        header.append(0x80 | 127)
        header.extend(struct.pack(">Q", length))
    header.extend(mask)
    header.extend(bytes(byte ^ mask[index % 4] for index, byte in enumerate(data)))
    sock.sendall(bytes(header))


def ws_recv_exact(sock, count):
    data = b""
    while len(data) < count:
        chunk = sock.recv(count - len(data))
        if not chunk:
            raise AssertionError("websocket closed mid-frame")
        data += chunk
    return data


def ws_recv_frame(sock):
    first, second = ws_recv_exact(sock, 2)
    opcode = first & 0x0F
    if second & 0x80:
        raise AssertionError("server frames must not be masked")
    length = second & 0x7F
    if length == 126:
        (length,) = struct.unpack(">H", ws_recv_exact(sock, 2))
    elif length == 127:
        (length,) = struct.unpack(">Q", ws_recv_exact(sock, 8))
    return opcode, ws_recv_exact(sock, length)


def ws_request(sock, method, params=None, request_id=[0]):
    request_id[0] += 1
    frame = {"jsonrpc": "2.0", "id": request_id[0], "method": method}
    if params is not None:
        frame["params"] = params
    ws_send_text(sock, json.dumps(frame))
    while True:
        opcode, payload = ws_recv_frame(sock)
        if opcode == 0x1:
            message = json.loads(payload.decode("utf-8"))
            if message.get("id") == request_id[0]:
                return message
        elif opcode == 0x8:
            raise AssertionError("websocket closed before the response")
        elif opcode == 0x9:
            ws_send_pong(sock, payload)


def ws_send_pong(sock, payload):
    mask = os.urandom(4)
    header = bytearray([0x8A, 0x80 | len(payload)])
    header.extend(mask)
    header.extend(bytes(byte ^ mask[index % 4] for index, byte in enumerate(payload)))
    sock.sendall(bytes(header))


def websocket_pass(workdir):
    print("websocket: handshake and methods")
    sessions = os.path.join(workdir, "sessions-ws")
    script = os.path.join(workdir, "replay-empty.json")
    probe = socket.socket()
    probe.bind(("127.0.0.1", 0))
    port = probe.getsockname()[1]
    probe.close()
    proc = spawn_server(sessions, script, extra_args=["--listen", f"127.0.0.1:{port}"])
    try:
        # A garbage handshake is rejected and does not consume the client slot.
        deadline = time.monotonic() + TIMEOUT
        while True:
            try:
                bad = socket.create_connection(("127.0.0.1", port), timeout=TIMEOUT)
                break
            except ConnectionRefusedError as error:
                if proc.poll() is not None:
                    stderr = proc.stderr.read().decode("utf-8", errors="replace")
                    raise AssertionError(f"WebSocket server exited during startup: {stderr}") from error
                if time.monotonic() >= deadline:
                    raise AssertionError("WebSocket server did not start before the gate deadline") from error
                time.sleep(0.02)
        bad.sendall(b"GET / HTTP/1.0\r\n\r\n")
        response = bad.recv(4096)
        check(response.startswith(b"HTTP/1.1 400"), "garbage handshake rejected", repr(response))
        bad.close()

        sock = socket.create_connection(("127.0.0.1", port), timeout=TIMEOUT)
        key = base64.b64encode(os.urandom(16)).decode("ascii")
        handshake = (
            f"GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n"
            f"Connection: keep-alive, Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
            f"Sec-WebSocket-Version: 13\r\n\r\n"
        )
        sock.sendall(handshake.encode("ascii"))
        head = b""
        while b"\r\n\r\n" not in head:
            chunk = sock.recv(4096)
            if not chunk:
                raise AssertionError("handshake closed early")
            head += chunk
        head_text = head.decode("latin1")
        expect_accept = base64.b64encode(
            hashlib.sha1((key + WS_GUID).encode("ascii")).digest()
        ).decode("ascii")
        check(head_text.startswith("HTTP/1.1 101"), "101 status", head_text)
        check(f"Sec-WebSocket-Accept: {expect_accept}" in head_text, "accept hash", head_text)

        workspace = os.path.join(workdir, "workspace-ws")
        os.makedirs(workspace)
        response = ws_request(sock, "initialize", initialize_params(workspace))
        check(response.get("result") == {"serverInfo": {"name": "deepseek-harness-sdk-runtime", "version": "0.0.1"}},
              "ws initialize", json.dumps(response))
        response = ws_request(sock, "bogus/method")
        check(response["error"]["message"] == "unknown DeepSeek Harness SDK runtime method: bogus/method",
              "ws unknown method", json.dumps(response))
        response = ws_request(sock, "shutdown", {})
        check(response.get("result") == {}, "ws shutdown", json.dumps(response))
        expect_exit_zero(proc, "websocket")
    finally:
        if proc.poll() is None:
            proc.kill()


def main():
    if not os.path.exists(BIN):
        print(f"gate: build the binary first: cargo build -p dsh-sdk-server (missing {BIN})")
        return 1
    with tempfile.TemporaryDirectory(prefix="dsh-sdk-gate-") as workdir:
        stdio_validation_pass(workdir)
        sessions = stdio_replay_pass(workdir)
        stdio_text_turn_pass(workdir)
        stdio_resume_pass(workdir, sessions)
        websocket_pass(workdir)
    print(f"SDK GATE: PASS ({CHECKS} checks)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
