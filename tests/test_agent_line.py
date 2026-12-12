"""Backend half of the editor's quiet "---" line -> headless agent feature.

The editor posts ``/api/agent-line/run``; the backend runs the agent CLI
headless in the project folder, waits for it to exit and tidies away the
"---" request comment if the agent left it in place.
"""
from __future__ import annotations

import sys
from pathlib import Path

import pytest
from fastapi.testclient import TestClient

from backend import agent_bridge
from backend.agent_bridge import agent_argv, run_line_agent, strip_request_comment
from backend.server import app


@pytest.fixture()
def client():
    with TestClient(app) as test_client:
        yield test_client


def _fake_agent(monkeypatch, tmp_path, body: str) -> None:
    """Make every agent command run a small Python script instead of a real CLI."""
    script = tmp_path.parent / f"fake_agent_{tmp_path.name}.py"
    script.write_text(body, encoding="utf-8")
    monkeypatch.setattr(agent_bridge, "agent_argv", lambda cmd, prompt: [sys.executable, str(script), prompt])


def test_agent_argv_known_clis():
    assert agent_argv("claude", "fix it")[1:] == ["-p", "fix it", "--permission-mode", "acceptEdits"]
    assert agent_argv("codex", "fix it")[1:] == ["exec", "--full-auto", "fix it"]
    assert agent_argv("gemini", "fix it")[1:] == ["--approval-mode", "auto_edit", "-p", "fix it"]
    assert agent_argv("my-agent", "fix it")[1:] == ["fix it"]


def test_strip_keeps_code_before_the_comment():
    text = "a <= b;\r\nled <= x; --- make it active-low\r\nend;\r\n"
    assert strip_request_comment(text, "--- make it active-low") == "a <= b;\r\nled <= x;\r\nend;\r\n"


def test_strip_removes_a_comment_only_line():
    text = "a <= b;\n    --- add a reset\nend;\n"
    assert strip_request_comment(text, "--- add a reset") == "a <= b;\nend;\n"


def test_strip_is_noop_when_agent_already_removed_it():
    assert strip_request_comment("a <= b;\n", "--- add a reset") is None
    assert strip_request_comment("a <= b;\n", "") is None


def test_run_works_on_a_copy_and_returns_changes(monkeypatch, tmp_path):
    src = tmp_path / "top.vhd"
    src.write_text("led <= x; --- invert led\n", encoding="utf-8")
    (tmp_path / "top.qsf").write_text("set_global_assignment -name TOP_LEVEL_ENTITY top\n", encoding="utf-8")
    _fake_agent(monkeypatch, tmp_path, (
        "from pathlib import Path\n"
        "p = Path('top.vhd')\n"
        "p.write_text(p.read_text().replace('led <= x;', 'led <= not x;'))\n"
        "Path('top.qsf').write_text(Path('top.qsf').read_text() + 'set_location_assignment PIN_87 -to led\\n')\n"
        "Path('extra.vhd').write_text('-- new\\n')\n"
        "print('Inverted led.')\n"
    ))
    out = run_line_agent(tmp_path, "top.vhd", "prompt", "--- invert led")
    assert out["ok"] is True and out["output"] == "Inverted led."
    # The user's files are untouched until they press OK.
    assert src.read_text(encoding="utf-8") == "led <= x; --- invert led\n"
    assert not (tmp_path / "extra.vhd").exists()
    by_name = {c["name"]: {k: (v.replace("\r\n", "\n") if isinstance(v, str) else v) for k, v in c.items()}
               for c in out["changes"]}
    assert set(by_name) == {"top.vhd", "top.qsf", "extra.vhd"}
    assert by_name["top.vhd"]["after"] == "led <= not x;\n"  # request comment tidied
    assert by_name["top.vhd"]["before"] == "led <= x; --- invert led\n"
    assert by_name["top.qsf"]["after"].endswith("PIN_87 -to led\n")
    assert by_name["extra.vhd"]["before"] is None


def test_failed_run_has_no_changes(monkeypatch, tmp_path):
    src = tmp_path / "top.vhd"
    src.write_text("led <= x; --- invert led\n", encoding="utf-8")
    _fake_agent(monkeypatch, tmp_path, "import sys\nsys.stderr.write('no credits')\nsys.exit(3)\n")
    out = run_line_agent(tmp_path, "top.vhd", "prompt", "--- invert led")
    assert out == {"ok": False, "exitCode": 3, "output": "no credits", "changes": []}
    assert src.read_text(encoding="utf-8") == "led <= x; --- invert led\n"


def test_missing_agent_command(monkeypatch, tmp_path):
    (tmp_path / "top.vhd").write_text("x\n", encoding="utf-8")
    monkeypatch.setattr(agent_bridge, "agent_argv", lambda cmd, prompt: ["definitely-not-an-agent-xyz", prompt])
    out = run_line_agent(tmp_path, "top.vhd", "prompt", "--- x")
    assert out["ok"] is False and "not found" in out["output"]


@pytest.mark.parametrize("bad_file", ["", "../outside.vhd", "missing.vhd"])
def test_files_outside_the_project_are_refused(tmp_path, bad_file):
    (tmp_path.parent / "outside.vhd").write_text("x\n", encoding="utf-8")
    with pytest.raises(ValueError):
        run_line_agent(tmp_path, bad_file, "prompt", "--- x")


def test_endpoint(client, monkeypatch, tmp_path):
    (tmp_path / "top.vhd").write_text("a; --- hi\n", encoding="utf-8")
    _fake_agent(monkeypatch, tmp_path, "print('ok')\n")
    res = client.post("/api/agent-line/run", json={
        "dir": str(tmp_path), "file": "top.vhd", "prompt": "p", "request": "--- hi", "agent": "claude",
    })
    assert res.status_code == 200
    body = res.json()
    assert body["ok"] is True and body["output"] == "ok"
    assert [(c["name"], c["before"].replace("\r\n", "\n"), c["after"].replace("\r\n", "\n"))
            for c in body["changes"]] == [("top.vhd", "a; --- hi\n", "a;\n")]
    assert (tmp_path / "top.vhd").read_text(encoding="utf-8") == "a; --- hi\n"


def test_endpoint_rejects_bad_input(client, tmp_path):
    assert client.post("/api/agent-line/run", json={"dir": str(tmp_path), "file": "nope.vhd", "prompt": "p"}).status_code == 400
    assert client.post("/api/agent-line/run", json={"dir": "", "file": "a.vhd", "prompt": "p"}).status_code == 400
