"""Backend half of the editor's "--" line -> terminal agent feature.

The editor prepares a task (``POST /api/agent-line/start``), the agent writes
its answer to ``<project>/.cyclone-agent/answer-<id>.md``, and the editor
polls ``GET /api/agent-line/answer`` until it appears.
"""
from __future__ import annotations

import pytest
from fastapi.testclient import TestClient

from backend.agent_bridge import prepare_line_task, read_line_answer
from backend.server import app


@pytest.fixture()
def client():
    with TestClient(app) as test_client:
        yield test_client


def test_prepare_creates_ignored_answer_folder(tmp_path):
    out = prepare_line_task(tmp_path, "task_0001")
    answer = tmp_path / ".cyclone-agent" / "answer-task_0001.md"
    assert out["answerPath"] == str(answer.resolve())
    assert (tmp_path / ".cyclone-agent" / ".gitignore").read_text(encoding="utf-8") == "*\n"
    assert read_line_answer(tmp_path, "task_0001")["ready"] is False


def test_prepare_clears_a_stale_answer(tmp_path):
    prepare_line_task(tmp_path, "task_0002")
    stale = tmp_path / ".cyclone-agent" / "answer-task_0002.md"
    stale.write_text("old answer", encoding="utf-8")
    prepare_line_task(tmp_path, "task_0002")
    assert not stale.exists()


def test_answer_round_trip(tmp_path):
    out = prepare_line_task(tmp_path, "abcd-1234")
    from pathlib import Path
    Path(out["answerPath"]).write_text("Use a 2-FF synchronizer.\n", encoding="utf-8")
    got = read_line_answer(tmp_path, "abcd-1234")
    assert got["ready"] is True
    assert got["answer"] == "Use a 2-FF synchronizer.\n"


def test_large_answer_is_truncated(tmp_path):
    from pathlib import Path
    out = prepare_line_task(tmp_path, "big_answer")
    Path(out["answerPath"]).write_text("x" * (70 * 1024), encoding="utf-8")
    got = read_line_answer(tmp_path, "big_answer")
    assert got["answer"].endswith("[answer truncated at 64 KiB]")


@pytest.mark.parametrize("bad_id", ["", "abc", "../../etc", "a/b/c/d", "x" * 65, "id with space"])
def test_task_ids_cannot_escape_the_answer_folder(tmp_path, bad_id):
    with pytest.raises(ValueError):
        prepare_line_task(tmp_path, bad_id)
    with pytest.raises(ValueError):
        read_line_answer(tmp_path, bad_id)


def test_endpoints(client, tmp_path):
    res = client.post("/api/agent-line/start", json={"dir": str(tmp_path), "id": "ui_task_01"})
    assert res.status_code == 200 and res.json()["ok"] is True
    answer_path = res.json()["answerPath"]

    res = client.get("/api/agent-line/answer", params={"dir": str(tmp_path), "id": "ui_task_01"})
    assert res.json() == {"ok": True, "ready": False, "answer": "", "mtime": 0.0}

    with open(answer_path, "w", encoding="utf-8") as fh:
        fh.write("done")
    res = client.get("/api/agent-line/answer", params={"dir": str(tmp_path), "id": "ui_task_01"})
    body = res.json()
    assert body["ready"] is True and body["answer"] == "done"


def test_endpoints_reject_bad_input(client, tmp_path):
    assert client.post("/api/agent-line/start", json={"dir": str(tmp_path), "id": "../x"}).status_code == 400
    assert client.post("/api/agent-line/start", json={"dir": str(tmp_path / "missing"), "id": "abcd"}).status_code == 400
    assert client.get("/api/agent-line/answer", params={"dir": "", "id": "abcd"}).status_code == 400
