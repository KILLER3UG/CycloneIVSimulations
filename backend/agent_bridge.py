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
# "--" line tasks: the editor sends one comment line to the terminal agent and
# asks it to write its answer to a small Markdown file that the editor polls.
# Agents' TUIs repaint the screen with cursor movement, so scraping the
# terminal for the answer is unreliable; a file works with every agent.
# ---------------------------------------------------------------------------

import re as _re

LINE_TASK_DIR = ".cyclone-agent"
_TASK_ID_RE = _re.compile(r"^[A-Za-z0-9_-]{4,64}$")
_MAX_ANSWER_BYTES = 64 * 1024


def _task_answer_path(project_dir: str | Path, task_id: str) -> Path:
    from .workspace import _resolve_root

    if not _TASK_ID_RE.match(str(task_id or "")):
        raise ValueError("Invalid line-task id")
    root = _resolve_root(project_dir)
    return root / LINE_TASK_DIR / f"answer-{task_id}.md"


def prepare_line_task(project_dir: str | Path, task_id: str) -> dict:
    """Create the answer folder and clear a stale answer for ``task_id``.

    Returns ``{"answerPath": <absolute path>}`` - the path the prompt tells
    the agent to write.  The folder gets a ``.gitignore`` so answers never
    end up in the student's repository.
    """
    path = _task_answer_path(project_dir, task_id)
    path.parent.mkdir(parents=True, exist_ok=True)
    ignore = path.parent / ".gitignore"
    if not ignore.exists():
        ignore.write_text("*\n", encoding="utf-8")
    if path.exists():
        path.unlink()
    return {"answerPath": str(path)}


def read_line_answer(project_dir: str | Path, task_id: str) -> dict:
    """``{"ready": bool, "answer": str, "mtime": float}`` for one line task."""
    path = _task_answer_path(project_dir, task_id)
    if not path.is_file():
        return {"ready": False, "answer": "", "mtime": 0.0}
    with path.open("rb") as fh:
        data = fh.read(_MAX_ANSWER_BYTES + 1)
    text = data[:_MAX_ANSWER_BYTES].decode("utf-8", errors="replace").replace("\r\n", "\n")
    if len(data) > _MAX_ANSWER_BYTES:
        text += "\n\n[answer truncated at 64 KiB]"
    return {"ready": True, "answer": text, "mtime": path.stat().st_mtime}
