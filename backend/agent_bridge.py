"""Bridge for AI coding agents running in the app's terminal.

Agents (Claude Code, Codex, Gemini CLI, …) start in the project folder and
read ``AGENTS.md`` / ``CLAUDE.md`` from it.  When the app opens a project we
drop a short guide there explaining how to assign pins on this board:

1. ask the running app's smart assigner over HTTP (address published in
   ``<user data dir>/agent-api.json``), which writes the project ``.qsf`` and
   updates the Pin Planner live, or
2. edit ``set_location_assignment`` lines in the ``.qsf`` by hand using the
   board pin table embedded in the guide (the app live-reloads it too).

User-written AGENTS.md / CLAUDE.md files are never touched: we only create
them, or regenerate files that still carry our marker line.
"""

from __future__ import annotations

import json
import logging
import os
import time
from pathlib import Path
from typing import Optional

from .paths import user_data_dir

logger = logging.getLogger(__name__)

GUIDE_MARK = "<!-- cyclone-studio:agent-guide v1 (auto-generated; delete this line to keep your own edits) -->"
DISCOVERY_NAME = "agent-api.json"


_ACTIVE_TOPS: dict[str, str] = {}


def _dir_key(d: str | Path) -> str:
    try:
        return str(Path(d).expanduser().resolve()).lower()
    except OSError:
        return str(d).lower()


def remember_active_top(project_dir: str, top: str) -> None:
    """Record the top-level entity the user has open for a project folder."""
    if project_dir and top:
        _ACTIVE_TOPS[_dir_key(project_dir)] = top


def active_top_for(project_dir: str | Path) -> Optional[str]:
    return _ACTIVE_TOPS.get(_dir_key(project_dir))


def discovery_path() -> Path:
    return user_data_dir() / DISCOVERY_NAME


def write_discovery(host: str, port: int) -> Optional[Path]:
    """Publish the live backend URL for terminal agents."""
    h = "127.0.0.1" if host in ("0.0.0.0", "", "::") else host
    data = {
        "url": f"http://{h}:{port}",
        "pid": os.getpid(),
        "started": int(time.time()),
        "endpoints": {
            "autoAssignPins": "POST /api/pins/auto-assign  {\"dir\": \"<project folder>\", \"write\": true}",
            "pinTable": "GET /api/pins/table",
        },
    }
    try:
        p = discovery_path()
        p.write_text(json.dumps(data, indent=2), encoding="utf-8")
        return p
    except OSError:
        logger.warning("could not write agent discovery file", exc_info=True)
        return None


def _pin_table_md(board: dict) -> str:
    from .pin_assigner import board_pin_table

    rows = board_pin_table(board)
    out = ["| Board function | FPGA pin |", "|---|---|"]
    for r in rows:
        out.append(f"| {r['label']} ({r['role']}) | {r['pin']} |")
    return "\n".join(out)


def guide_text(board: dict) -> str:
    disc = str(discovery_path()).replace("\\", "/")
    name = board.get("name") or "FPGA board"
    fpga = (board.get("fpga") or {})
    part = fpga.get("part") if isinstance(fpga, dict) else None
    clock_mhz = (board.get("clockHz") or 50e6) / 1e6
    return f"""{GUIDE_MARK}
# Agent guide: Cyclone IV Studio project

This folder is an FPGA project opened in **Cyclone IV Studio**, targeting
**{name}** ({part or 'Cyclone IV E EP4CE6E22C8'}, {clock_mhz:g} MHz clock).

## Pin assignment ("assign my pins", "set up the pin planner", "map my ports")

Pin assignments live in the project's `.qsf` as Quartus lines:

    set_location_assignment PIN_23 -to clk
    set_instance_assignment -name IO_STANDARD "3.3-V LVTTL" -to clk

Vector bits use `name[bit]` (e.g. `seven_seg[0]`). The app watches this
folder: when the `.qsf` changes, its **Pin Planner and 3D board update live**.

### Preferred: ask the app's smart assigner

It reads the VHDL/Verilog, infers what each port does (clock, reset,
7-segment bus, digit select, buzzer tone, LEDs, keys, UART, ...) whatever
the port names are, writes the `.qsf`, and prints the reason for every pin.
The running app's address is in `{disc}` (field `url`).

PowerShell:

    $api = (Get-Content "{disc}" | ConvertFrom-Json).url
    $r = Invoke-RestMethod -Method Post -Uri "$api/api/pins/auto-assign" -ContentType "application/json" -Body (@{{ dir = (Get-Location).Path; write = $true }} | ConvertTo-Json)
    $r.report

bash / Git Bash:

    API=$(python -c "import json;print(json.load(open(r'{disc}'))['url'])")
    curl -s -X POST "$API/api/pins/auto-assign" -H "Content-Type: application/json" -d "{{\\"dir\\": \\"$(pwd -W 2>/dev/null || pwd)\\", \\"write\\": true}}"

Options in the JSON body: `"top": "<entity>"` to pick the top-level entity
(defaults to the entity the user has open in the app, so normally omit it),
`"onlyMissing": true` to keep pins the user already set, `"write": false`
for a dry run. Show the user the returned `report` and point out any
`needsReview` ports and `warnings`.

### Manual / specific requests ("put led2 on KEY3", app not running)

Edit the `.qsf` directly with the table below (one pin per node, never reuse
a pin, keep the IO_STANDARD line). Buttons, keys, LEDs, segments and digit
selects on this board are **active-low**.

{_pin_table_md(board)}

Do not change the user's HDL just to fit pins unless they ask; if a port
cannot be placed, say so and suggest the closest board resource.
"""


def ensure_agent_guide(project_dir: str | Path, board: Optional[dict] = None) -> bool:
    """Create/refresh AGENTS.md and CLAUDE.md in ``project_dir``. Returns True if written."""
    try:
        root = Path(project_dir)
        if not root.is_dir():
            return False
        if board is None:
            from . import device
            board = device.BOARD
        text = guide_text(board)
        wrote = False
        targets = {
            "AGENTS.md": text,
            # Claude Code reads CLAUDE.md; import the shared guide.
            "CLAUDE.md": f"{GUIDE_MARK}\n@AGENTS.md\n",
        }
        for fname, body in targets.items():
            p = root / fname
            if p.exists():
                try:
                    cur = p.read_text(encoding="utf-8", errors="replace")
                except OSError:
                    continue
                if not cur.startswith(GUIDE_MARK) or cur == body:
                    continue  # user-owned file, or already current
            p.write_text(body, encoding="utf-8")
            wrote = True
        return wrote
    except OSError:
        logger.debug("agent guide not written for %s", project_dir, exc_info=True)
        return False

# ---------------------------------------------------------------------------
# Quiet "---" line tasks: the editor sends one "---" comment line and the
# backend runs the CLI agent headless (``claude -p`` and friends) in the
# project folder. The agent edits the file on disk; the workspace watcher
# brings the edit into the editor. No terminal, no answer file, no polling:
# the request returns when the agent process exits.
# ---------------------------------------------------------------------------

import shutil
import subprocess

AGENT_RUN_TIMEOUT_S = 10 * 60
_MAX_OUTPUT_CHARS = 4000


def agent_argv(agent_command: str, prompt: str) -> list[str]:
    """Headless argv for a known agent CLI; unknown commands get the prompt as their only argument.

    ``claude -p`` cannot ask for permission, so file edits must be pre-allowed
    (``acceptEdits`` = edits only, no shell commands).
    """
    cmd = (agent_command or "claude").strip() or "claude"
    exe = shutil.which(cmd) or cmd
    name = Path(cmd).stem.lower()
    if name == "claude":
        return [exe, "-p", prompt, "--permission-mode", "acceptEdits"]
    if name == "codex":
        return [exe, "exec", "--full-auto", prompt]
    if name == "gemini":
        return [exe, "--approval-mode", "auto_edit", "-p", prompt]
    return [exe, prompt]


def strip_request_comment(text: str, request: str) -> Optional[str]:
    """``text`` with the first line holding the ``---`` ``request`` comment cleaned up.

    The comment is cut off (code before it is kept); a line that held only the
    comment is removed. Returns None when the request is no longer in the file
    (the agent already removed it) - then nothing needs writing.
    """
    req = (request or "").strip()
    if not req:
        return None
    lines = text.split("\n")
    for i, raw in enumerate(lines):
        cr = "\r" if raw.endswith("\r") else ""
        body = raw[:-1] if cr else raw
        at = body.find(req)
        if at < 0:
            continue
        code = body[:at].rstrip()
        if code:
            lines[i] = code + cr
        else:
            del lines[i]
        return "\n".join(lines)
    return None


def _safe_source(root: Path, file_name: str) -> Path:
    path = (root / str(file_name or "")).resolve()
    if root not in path.parents or not path.is_file():
        raise ValueError(f"Not a file in the project: {file_name}")
    return path


_GUIDE_FILES = ("AGENTS.md", "CLAUDE.md")


def _snapshot(root: Path) -> dict[str, bytes]:
    """Project sources (+ .qsf etc.) by posix relative path."""
    from .workspace import _MAX_FILE_BYTES, _collect_sources

    out: dict[str, bytes] = {}
    for rel, path in _collect_sources(root, 3):
        try:
            if path.stat().st_size <= _MAX_FILE_BYTES:
                out[rel.replace("\\", "/")] = path.read_bytes()
        except OSError:
            continue
    return out


def run_line_agent(project_dir: str | Path, file_name: str, prompt: str,
                   request: str = "", agent_command: str = "claude",
                   timeout_s: float = AGENT_RUN_TIMEOUT_S) -> dict:
    """Run the agent headless on one "---" request in a private COPY of the project.

    The user's files are not touched: the agent edits the copy, and the result
    lists what it changed (``changes: [{name, before, after}]``, before None
    for a new file) so the editor can ask "Apply these changes?" first.
    """
    import tempfile
    from .workspace import _resolve_root

    root = _resolve_root(project_dir)
    _safe_source(root, file_name)
    rel_file = str(file_name).replace("\\", "/")
    if not str(prompt or "").strip():
        raise ValueError("Empty agent prompt")
    before = _snapshot(root)
    with tempfile.TemporaryDirectory(prefix="cyclone-agent-") as tmp:
        work = Path(tmp)
        for rel, data in before.items():
            dst = work / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_bytes(data)
        for guide in _GUIDE_FILES:  # pin guide for the agent, if the app wrote one
            if (root / guide).is_file():
                shutil.copyfile(root / guide, work / guide)
        result = _run_agent(work, work / rel_file, prompt, request, agent_command, timeout_s)
        changes = []
        if result["ok"]:
            after = _snapshot(work)
            for rel, data in sorted(after.items()):
                old = before.get(rel)
                if old != data:
                    changes.append({
                        "name": rel,
                        "before": None if old is None else old.decode("utf-8", errors="replace"),
                        "after": data.decode("utf-8", errors="replace"),
                    })
    result["changes"] = changes
    return result


def _run_agent(cwd: Path, path: Path, prompt: str, request: str,
               agent_command: str, timeout_s: float) -> dict:
    argv = agent_argv(agent_command, prompt)
    flags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
    try:
        proc = subprocess.run(argv, cwd=str(cwd), stdin=subprocess.DEVNULL,
                              capture_output=True, text=True, encoding="utf-8",
                              errors="replace", timeout=timeout_s, creationflags=flags)
    except FileNotFoundError:
        return {"ok": False, "exitCode": None,
                "output": f"Agent command not found: {argv[0]} (set it with 'Set Agent Command...')"}
    except subprocess.TimeoutExpired:
        return {"ok": False, "exitCode": None,
                "output": f"Agent took longer than {int(timeout_s // 60)} minutes and was stopped."}
    output = (proc.stdout or "").strip() or (proc.stderr or "").strip()
    if len(output) > _MAX_OUTPUT_CHARS:
        output = output[-_MAX_OUTPUT_CHARS:]
    if proc.returncode == 0 and path.is_file():
        # The agent may have left the request comment in place: tidy it up.
        current = path.read_bytes().decode("utf-8", errors="replace")
        cleaned = strip_request_comment(current, request)
        if cleaned is not None and cleaned != current:
            path.write_bytes(cleaned.encode("utf-8"))
    return {"ok": proc.returncode == 0, "exitCode": proc.returncode, "output": output}
