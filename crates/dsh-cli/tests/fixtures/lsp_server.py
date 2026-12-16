import json
import os
from pathlib import Path
import sys


def read_message():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line == b"\r\n":
            break
        key, value = line.split(b":", 1)
        headers[key.lower()] = value.strip()
    return json.loads(sys.stdin.buffer.read(int(headers[b"content-length"])))


def send(**fields):
    body = json.dumps({"jsonrpc": "2.0", **fields}, ensure_ascii=False).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
    sys.stdout.buffer.flush()


def request(request_id, method, params):
    send(id=request_id, method=method, params=params)
    reply = read_message()
    assert reply["id"] == request_id, reply
    return reply["result"]


assert not any(key in os.environ for key in ["DEEPSEEK_API_KEY", "FIXTURE_TOKEN", "DSH_FIXTURE"])
receipt = Path(sys.argv[1])
with receipt.open("a", encoding="utf-8") as log:
    log.write("start\n")


def mark(value):
    with receipt.open("a", encoding="utf-8") as log:
        log.write(f"{value}\n")


cursor = {"line": 0, "character": 4}
span = {"start": cursor, "end": {"line": 0, "character": 6}}
current = None
shutdown = False

while packet := read_message():
    method = packet["method"]
    params = packet.get("params")
    if method == "initialize":
        assert params["capabilities"]["general"]["positionEncodings"] == ["utf-16"]
        assert params["rootUri"] == Path.cwd().as_uri()
        assert params["initializationOptions"] == {"fixture": True}
        assert request("configuration", "workspace/configuration", {"items": [{"section": "fixture"}]}) == [{"enabled": True}]
        assert request("folders", "workspace/workspaceFolders", {}) == [{"uri": Path.cwd().as_uri(), "name": "workspace"}]
        assert request("edit", "workspace/applyEdit", {"edit": {"changes": {}}})["applied"] is False
        send(id=packet["id"], result={"capabilities": {
            "textDocumentSync": {"openClose": True},
            "positionEncoding": "utf-16",
            "definitionProvider": True,
            "referencesProvider": True,
            "implementationProvider": {"workDoneProgress": False},
            "hoverProvider": True,
        }})
    elif method == "initialized":
        mark("initialized")
    elif method == "textDocument/didOpen":
        assert current is None
        current = params["textDocument"]
        assert current["languageId"] == "rust"
        assert current["version"] == 1
        assert current["uri"].endswith("/source%20sample.rs")
        mark("open:" + current["text"].splitlines()[0])
    elif method == "textDocument/didClose":
        assert current["uri"] == params["textDocument"]["uri"]
        uri = current["uri"]
        current = None
        mark("close")
        # A notification larger than a pipe buffer can overlap the next didOpen.
        send(method="textDocument/publishDiagnostics", params={
            "uri": uri, "diagnostics": [{"range": span, "message": "x" * 160_000}]
        })
    elif method == "shutdown":
        assert current is None
        shutdown = True
        send(id=packet["id"], result=None)
    elif method == "exit":
        assert shutdown
        mark("exit")
        break
    else:
        assert current["uri"] == params["textDocument"]["uri"]
        assert params["position"] == cursor
        if method == "textDocument/definition":
            result = [{"targetUri": current["uri"], "targetSelectionRange": span}]
        elif method == "textDocument/references":
            assert params["context"]["includeDeclaration"] is True
            result = [{"uri": current["uri"], "range": span}] * 2
        elif method == "textDocument/implementation":
            result = None
        else:
            assert method == "textDocument/hover"
            result = {"contents": ["Fixture documentation", {"language": "rust", "value": current["text"].splitlines()[0]}]}
        send(id=packet["id"], result=result)
