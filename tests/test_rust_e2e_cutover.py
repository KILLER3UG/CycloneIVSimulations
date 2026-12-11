"""End-to-end cutover test for the native Rust cyclone-server.

Spawns the real release binary exactly as the Tauri cutover does
(``serve --root . --host 127.0.0.1 --port 0 --user-data-dir <temp>``) and
exercises the HTTP + WebSocket surface over real TCP.
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
EXE = ROOT / "src-tauri" / "target" / "release" / (
    "cyclone-server.exe" if sys.platform == "win32" else "cyclone-server"
)

pytestmark = pytest.mark.skipif(not EXE.is_file(), reason="release cyclone-server binary not built")


class Server:
    def __init__(self) -> None:
        self.user_data = tempfile.mkdtemp(prefix="cyclone_e2e_user_")
        self.proc = subprocess.Popen(
            [str(EXE), "--root", str(ROOT), "serve", "--host", "127.0.0.1", "--port", "0",
             "--user-data-dir", self.user_data, "--log-level", "info"],
            cwd=str(ROOT), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        line = self.proc.stdout.readline() if self.proc.stdout else ""
        try:
            info = json.loads(line)
        except json.JSONDecodeError:
            stderr = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"server did not report a URL: {line!r} {stderr[-1000:]}")
        self.base = info["url"].rstrip("/")

    def stop(self) -> None:
        self.proc.terminate()
        try:
            self.proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=10)


@pytest.fixture(scope="module")
def server():
    srv = Server()
    yield srv
    srv.stop()


def _get(server, path):
    try:
        with urllib.request.urlopen(server.base + path, timeout=120) as resp:
            body = resp.read().decode("utf-8", "replace")
            ctype = resp.headers.get("content-type", "")
            return resp.status, body, ctype
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read().decode("utf-8", "replace"), exc.headers.get("content-type", "")


def _post(server, path, payload):
    req = urllib.request.Request(
        server.base + path,
        data=json.dumps(payload).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=180) as resp:
            return resp.status, json.loads(resp.read().decode() or "{}")
    except urllib.error.HTTPError as exc:
        return exc.code, json.loads(exc.read().decode() or "{}")


def test_static_and_api_404(server):
    status, body, ctype = _get(server, "/")
    assert status == 200 and "text/html" in ctype and "<html" in body.lower()
    status, body, ctype = _get(server, "/api/nope")
    assert status == 404 and "application/json" in ctype
    assert json.loads(body)["ok"] is False


def test_core_get_routes(server):
    for path in ["/api/version", "/api/boards", "/api/board", "/api/device", "/api/examples",
                 "/api/settings", "/api/simulate", "/api/terminal/shells"]:
        status, body, _ = _get(server, path)
        assert status == 200, path
        data = json.loads(body)
        assert data.get("ok", True) is not False, (path, data)
    _, body, _ = _get(server, "/api/health")
    health = json.loads(body)
    assert health["engine"] == "rust" and health["ok"] is True
    assert health["userDataDir"] == server.user_data


def test_compile_simulate_and_pins(server):
    source = (ROOT / "examples" / "counter.vhd").read_text(encoding="utf-8")
    files = [{"name": "counter.vhd", "content": source}]
    status, body = _post(server, "/api/compile", {"files": files, "top": "counter"})
    assert status == 200 and body["ok"] is True, body

    status, body = _post(server, "/api/simulate", {
        "files": files, "top": "counter", "durationNs": 300.0, "clockPeriodNs": 10.0,
    })
    assert status == 200 and body["ok"] is True, body.get("errors")
    assert body["waveforms"]["final"]
    assert body["boardImage"]["ledDetail"]

    status, body = _post(server, "/api/pins/auto-assign", {"files": files, "top": "counter"})
    assert status == 200 and body.get("ok") is True, body


def test_workspace_lifecycle_and_traversal(server):
    workspace = tempfile.mkdtemp(prefix="cyclone_e2e_ws_")
    status, body = _post(server, "/api/workspace/open", {"dir": workspace})
    assert status == 200 and body["ok"] is True
    status, body = _post(server, "/api/workspace/write", {
        "dir": workspace, "files": [{"name": "top.vhd", "content": "entity top is end;"}],
    })
    assert status == 200 and len(body["files"]) == 1
    status, body, _ = _get(server, f"/api/workspace/files?dir={urllib.request.quote(workspace)}")
    assert status == 200 and len(json.loads(body)["files"]) == 1
    status, body = _post(server, "/api/workspace/delete", {"dir": workspace, "name": "top.vhd"})
    assert status == 200 and body["files"] == []
    status, _ = _post(server, "/api/workspace/write", {
        "dir": workspace, "files": [{"name": "../escape.vhd", "content": "x"}],
    })
    assert status == 400


def test_device_select_and_board_import(server):
    status, body = _post(server, "/api/device/select", {"device": "ep4ce10"})
    assert status == 200 and body["ok"] is True and body["selected"] == "ep4ce10"
    manifest = {
        "id": "e2e_imported",
        "board": {"name": "E2E Imported", "clockHz": 50_000_000},
        "devices": {"ep4ce6": {"part": "EP4CE6E22C8N", "quartusDevice": "EP4CE6E22C8"}},
        "pinMap": {"CLOCK_50": ["PIN_23"]},
    }
    status, body = _post(server, "/api/boards/import", {"manifest": manifest, "select": False})
    assert status == 200 and body["ok"] is True, body
    assert any(item["id"] == "e2e_imported" for item in body["boards"])


def test_live_ws_roundtrip(server):
    ws = pytest.importorskip("websocket")
    counter = (ROOT / "examples" / "counter.vhd").read_text(encoding="utf-8")
    conn = ws.create_connection(
        server.base.replace("http", "ws") + "/ws", timeout=60
    )
    try:
        conn.send(json.dumps({
            "type": "live_start",
            "files": [{"name": "counter.vhd", "content": counter}],
            "clockPeriodNs": 20.0,
        }))
        saw_ready = saw_frame = False
        deadline = time.time() + 60
        while time.time() < deadline and not (saw_ready and saw_frame):
            value = json.loads(conn.recv())
            if value.get("type") == "live_error":
                raise AssertionError(f"live_error: {value}")
            saw_ready = saw_ready or value.get("type") == "live_ready"
            saw_frame = saw_frame or value.get("type") == "live_frame"
        assert saw_ready, "no live_ready"
        assert saw_frame, "no live_frame"
        conn.send(json.dumps({"type": "live_stop"}))
    finally:
        conn.close()
