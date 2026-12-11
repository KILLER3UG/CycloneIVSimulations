"""FastAPI server for the Cyclone IV VHDL simulator.

Two interfaces are exposed:

* ``/api/*`` - request/response JSON, used by the UI for compile and run.
* ``/ws``    - a small WebSocket protocol that mirrors the REST endpoints,
  emits stage/progress messages while GHDL works, and additionally streams a
  finished simulation cycle-by-cycle with real pause / step / stop / reset
  playback control (see ``backend/session.py``).

The frontend in ``../frontend`` is served as static files, so the whole app is
a single ``python -m backend serve`` process.  The frontend may live in its
original layout (``frontend/index.html``), as a built Vite app
(``frontend/dist/``) or with the legacy files moved aside
(``frontend/legacy/``); ``GET /`` and the static routes resolve whichever
layout is present.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import tempfile
from pathlib import Path
from typing import Any, Dict, Optional

from fastapi import Body, FastAPI, WebSocket, WebSocketDisconnect
from fastapi.middleware.cors import CORSMiddleware
from fastapi.responses import FileResponse, JSONResponse

from . import __version__
from .device import (
    DEVICE,
    DEVICES,
    get_active_board_id,
    get_active_board_raw,
    get_device,
    import_board_manifest,
    list_available_boards,
    select_board,
    set_device,
)
from .terminal import (
    TerminalSession,
    cleanup_all_terminals,
    exec_terminal_command,
    list_available_shells,
)
from .paths import bundle_root, projects_dir, user_data_dir
from .device import BOARD
from .ghdl_tool import GhdlNotFoundError
from .live_session import LiveController, build_live_controller
from .modelsim_tool import simulate_vho_with_modelsim
from .qsf_parser import parse_qsf
from .quartus_tool import (
    QuartusCompileRunner,
    launch_quartus_gui,
    launch_quartus_programmer,
    resolve_project_dir,
    sanitize_project_name,
    sync_quartus_project,
)
from .session import SimSession
from .settings import get_settings_with_status, load_settings, save_settings, validate_quartus_path
from .workspace import delete_workspace_file, scan_workspace, workspace_fingerprint, write_workspace_files
from .agent_bridge import (active_top_for, ensure_agent_guide, prepare_line_task,
                           read_line_answer, remember_active_top)
from .pin_assigner import apply_to_qsf, auto_assign, board_pin_table, format_report, read_qsf_assignments
from .simulator import SimulationRequest, Simulator
from .testbench_gen import detect_clock, detect_reset
from .vhdl_parser import VHDLParser
from .waveform import map_board

FRONTEND_DIR = bundle_root() / "frontend"
EXAMPLES_DIR = bundle_root() / "examples"

logging.basicConfig(level=logging.INFO)
logger = logging.getLogger("cyclone.server")

app = FastAPI(title="Cyclone IV VHDL Simulator", version=__version__)

app.add_middleware(
    CORSMiddleware,
    allow_origin_regex=r"^https?://(localhost|127\.0\.0\.1)(:\d+)?$|^tauri://localhost$|^https?://tauri\.localhost$",
    allow_methods=["*"],
    allow_headers=["*"],
)


@app.on_event("shutdown")
def _on_shutdown() -> None:
    """Never leave terminal child processes behind on server shutdown."""
    cleanup_all_terminals()


@app.middleware("http")
async def no_cache_static(request, call_next):
    """Never cache the frontend: it makes frontend edits invisible on reload."""
    response = await call_next(request)
    path = request.url.path
    if not path.startswith(("/api", "/docs", "/openapi.json")):
        response.headers["Cache-Control"] = "no-cache"
    return response

_simulator: Optional[Simulator] = None
_simulator_error: Optional[str] = None


def get_simulator() -> Simulator:
    global _simulator, _simulator_error
    if _simulator is not None:
        return _simulator
    try:
        # Shared GHDL analysis cache: re-running an interactive stimulus walk
        # (KEY/SW toggle) skips re-analysis entirely, so toggles feel immediate.
        lib_cache = Path(tempfile.gettempdir()) / "cyclone_iv_studio_ghdl_libcache"
        _simulator = Simulator(library_cache=lib_cache)
        _simulator_error = None
    except GhdlNotFoundError as exc:
        _simulator_error = str(exc)
        raise
    return _simulator


def _error_response(message: str, status_code: int = 400, errors=None) -> JSONResponse:
    return JSONResponse(
        status_code=status_code,
        content={"ok": False, "message": message, "errors": errors or []},
    )


# ---------------------------------------------------------------------------
# Examples
# ---------------------------------------------------------------------------


def _list_examples() -> list:
    if not EXAMPLES_DIR.is_dir():
        return []
    examples = []
    for path in sorted(EXAMPLES_DIR.glob("*.vhd")):
        source = path.read_text(encoding="utf-8", errors="replace")
        design = VHDLParser().parse(source)
        entity = design.primary
        examples.append(
            {
                "id": path.stem,
                "name": path.stem,
                "file": path.name,
                "entity": entity.name if entity else None,
                "description": _example_description(path.stem),
                "source": source,
            }
        )
    return examples


_DESCRIPTIONS = {
    "counter": "8-bit free-running counter with synchronous reset, wired to the LEDs.",
    "gated_counter": "Counter that only runs while `enable` is high; try a toggle stimulus.",
    "seven_segment": "Hex input decoded onto a 7-segment display.",
    "traffic_light": "Moore finite state machine driving red / yellow / green LEDs.",
    "uart_tx": "Continuous 8N1 UART transmitter with a simulation-friendly TX_DIV.",
    "debounce": "Synchroniser and edge detector for a mechanical push button.",
    "sevseg_keys": "4-digit display driven by the DIP/keys (s1..s4); close S1 + any of S2..S4 and the lit glyph rotates across the tubes.",
    "buzzb": "Real 4-tone latched buzzer (btn1..btn4 -> 500/800/1000/1600 Hz) with a 5 s release-hold timer on the passive speaker.",
}


def _example_description(name: str) -> str:
    return _DESCRIPTIONS.get(name, "Example design.")


# ---------------------------------------------------------------------------
# REST API
# ---------------------------------------------------------------------------


@app.get("/api/version")
def app_version() -> dict:
    return {"ok": True, "version": __version__}


@app.get("/api/health")
def health() -> dict:
    data_dir = str(user_data_dir())
    projects_dir()
    try:
        simulator = get_simulator()
        result = simulator.health()
        result["appVersion"] = __version__
        result["frontend"] = str(FRONTEND_DIR)
        result["userDataDir"] = data_dir
        result["device"] = DEVICE()
        return result
    except GhdlNotFoundError as exc:
        return {
            "ok": False,
            "appVersion": __version__,
            "ghdl": None,
            "version": None,
            "error": str(exc),
            "userDataDir": data_dir,
            "device": DEVICE(),
        }


@app.post("/api/device/select")
def device_select(payload: Dict[str, Any] = Body(...)) -> JSONResponse:
    key = str(payload.get("device", ""))
    try:
        device = set_device(key)
    except ValueError as exc:
        return _error_response(str(exc), 400)
    # The selected chip changes the I/O / resource warnings, so cached
    # compact results must not survive a device switch (same as board select).
    _clear_simulator_request_cache()
    return {"ok": True, "device": DEVICE(), "selected": device["key"]}


@app.get("/api/device")
def device() -> dict:
    return {"ok": True, "device": DEVICE(), "devices": DEVICES}


def _active_profile() -> dict:
    """Full active board profile: board fields + pin map + facts + layout."""
    raw = get_active_board_raw()
    profile = dict(raw["board"])
    profile["pinMap"] = raw.get("pinMap", {})
    profile["facts"] = raw.get("facts", [])
    profile.setdefault("id", raw.get("id"))
    profile.setdefault("layout3d", raw.get("layout3d", {}))
    return profile


def _clear_simulator_request_cache() -> None:
    """Drop interactive result caches so a board change cannot be served stale."""
    if _simulator is not None:
        try:
            _simulator.clear_request_cache()
        except Exception:  # pragma: no cover - cache is best-effort
            pass


@app.get("/api/boards")
def boards_list() -> dict:
    return {
        "ok": True,
        "activeBoard": get_active_board_id(),
        "boards": list_available_boards(),
    }


@app.post("/api/boards/select")
def boards_select(payload: Dict[str, Any] = Body(...)) -> Any:
    board_id = payload.get("board") or payload.get("id")
    try:
        select_board(str(board_id or ""))
    except ValueError as exc:
        return _error_response(str(exc), 400)
    _clear_simulator_request_cache()
    return {
        "ok": True,
        "activeBoard": get_active_board_id(),
        "board": _active_profile(),
        "device": DEVICE(),
    }


@app.post("/api/boards/import")
def boards_import(payload: Dict[str, Any] = Body(...)) -> Any:
    if not isinstance(payload, dict):
        return _error_response("Expected a board manifest object", 400)
    manifest = payload.get("manifest")
    raw = manifest if isinstance(manifest, dict) else payload
    select = True
    if isinstance(manifest, dict) and "select" in payload:
        flag = payload.get("select")
        select = flag if isinstance(flag, bool) else str(flag).lower() in ("1", "true", "yes", "on")
    try:
        import_board_manifest(raw, select=select)
    except (ValueError, TypeError, KeyError) as exc:
        return _error_response(str(exc), 400)
    _clear_simulator_request_cache()
    return {
        "ok": True,
        "activeBoard": get_active_board_id(),
        "board": _active_profile(),
        "device": DEVICE(),
        "boards": list_available_boards(),
    }


@app.get("/api/board")
def board() -> dict:
    """The *active* board profile plus its device (default: board/board.json)."""
    return {"ok": True, "board": _active_profile(), "device": DEVICE()}


@app.get("/api/examples")
def examples() -> dict:
    return {"ok": True, "examples": _list_examples()}


@app.get("/api/examples/{example_id}")
def example(example_id: str):
    for item in _list_examples():
        if item["id"].lower() == example_id.lower():
            return {"ok": True, "example": item}
    return _error_response(f"Unknown example '{example_id}'", 404)


def _extract_vhdl(payload: Dict[str, Any]) -> str:
    """Return primary HDL source from ``vhdl`` or fall back to non-empty ``files``."""
    vhdl = payload.get("vhdl") or ""
    if isinstance(vhdl, str) and vhdl.strip():
        return vhdl
    for item in payload.get("files") or []:
        if not isinstance(item, dict):
            continue
        name = str(item.get("name") or "").lower()
        content = item.get("content")
        if content is None:
            content = item.get("vhdl")
        if isinstance(content, str) and content.strip() and (
            not name or name.endswith((".vhd", ".vhdl", ".v", ".sv"))
        ):
            return content
    return vhdl if isinstance(vhdl, str) else ""


@app.post("/api/compile")
def compile_endpoint(payload: Dict[str, Any] = Body(...)) -> JSONResponse:
    vhdl = _extract_vhdl(payload)
    if not vhdl.strip():
        return _error_response("No VHDL source provided")
    top = payload.get("top") or None
    try:
        simulator = get_simulator()
    except GhdlNotFoundError as exc:
        return _error_response(str(exc), 503)
    strict_pins = bool(payload.get("strictPins", payload.get("strict_pins", False)))
    result = simulator.compile_source(
        vhdl,
        top,
        payload.get("files"),
        payload.get("qsf"),
        strict_pins=strict_pins,
    )
    status = 200 if result.get("ok") else 400
    return JSONResponse(status_code=status, content=result)


@app.post("/api/simulate")
def simulate_endpoint(payload: Dict[str, Any] = Body(...)) -> JSONResponse:
    vhdl = _extract_vhdl(payload)
    if not vhdl.strip():
        return _error_response("No VHDL source provided")
    try:
        simulator = get_simulator()
    except GhdlNotFoundError as exc:
        return _error_response(str(exc), 503)
    request = SimulationRequest.from_dict(payload)
    result = simulator.simulate(request)
    status = 200 if result.get("ok") else 400
    return JSONResponse(status_code=status, content=result)


@app.get("/api/simulate")
def simulate_options() -> dict:
    return {
        "ok": True,
        "options": {
            "duration": {"min": 10, "max": 1000000, "default": 1000},
            "clockPeriod": {"min": 1, "max": 1000, "default": 10},
            "resetCycles": {"min": 0, "max": 1000, "default": 2},
            "stimulusKinds": ["constant", "toggle", "pulse", "sequence"],
        },
    }


# ---------------------------------------------------------------------------
# Settings, Quartus Prime CLI & ModelSim netlist simulation
# ---------------------------------------------------------------------------


@app.get("/api/settings")
def get_settings_endpoint() -> dict:
    info = get_settings_with_status()
    return {"ok": True, **info}


@app.post("/api/settings")
def save_settings_endpoint(payload: Dict[str, Any] = Body(...)) -> dict:
    if not isinstance(payload, dict):
        return _error_response("Expected a settings JSON object", 400)
    save_settings(payload)
    info = get_settings_with_status()
    return {"ok": True, **info}


@app.get("/api/terminal/shells")
def terminal_shells_endpoint() -> dict:
    return {"ok": True, "shells": list_available_shells()}


def _sync_quartus_from_payload(payload: Dict[str, Any]) -> Dict[str, Any]:
    settings = load_settings()
    files = payload.get("files") or []
    if not files and payload.get("vhdl"):
        files = [{"name": "design.vhd", "content": str(payload.get("vhdl") or "")}]
    top = str(payload.get("top") or "").strip()
    if not top and files:
        top = Path(str(files[0].get("name") or "design")).stem
    proj_name = sanitize_project_name(payload.get("projectName") or top or "design")
    proj_dir = resolve_project_dir(payload.get("projectDir") or settings.get("projectDir"), proj_name)
    device_part = str((DEVICE() or {}).get("quartusDevice") or (DEVICE() or {}).get("part") or "EP4CE6E22C8")
    return sync_quartus_project(
        proj_dir,
        proj_name,
        files,
        top or proj_name,
        str(payload.get("qsf") or ""),
        device=device_part,
        family=str((DEVICE() or {}).get("family") or "Cyclone IV E"),
    )


@app.post("/api/quartus/compile")
def quartus_compile_endpoint(payload: Dict[str, Any] = Body(...)) -> JSONResponse:
    settings = load_settings()
    q_path = str(payload.get("quartusPath") or settings.get("quartusPath") or "")
    q_info = validate_quartus_path(q_path)
    if not q_info["valid"]:
        return JSONResponse(
            status_code=400,
            content={"ok": False, "missingQuartus": True, "error": q_info["error"], "quartus": q_info},
        )
    proj = _sync_quartus_from_payload(payload)
    runner = QuartusCompileRunner(q_info["path"], Path(proj["projectDir"]), proj["projectName"])
    result = runner.run_blocking(stage=payload.get("stage"))
    result["project"] = proj
    return JSONResponse(status_code=200 if result.get("ok") else 400, content=result)


@app.post("/api/quartus/open-gui")
def quartus_open_gui_endpoint(payload: Dict[str, Any] = Body(default={})) -> JSONResponse:
    settings = load_settings()
    q_path = str(payload.get("quartusPath") or settings.get("quartusPath") or "")
    qpf_path = payload.get("qpfPath")
    if not qpf_path and (payload.get("files") or payload.get("vhdl")):
        proj = _sync_quartus_from_payload(payload)
        qpf_path = proj["qpfPath"]
    res = launch_quartus_gui(Path(qpf_path) if qpf_path else None, q_path)
    return JSONResponse(status_code=200 if res.get("ok") else 400, content=res)


@app.post("/api/quartus/programmer")
def quartus_programmer_endpoint(payload: Dict[str, Any] = Body(default={})) -> JSONResponse:
    settings = load_settings()
    q_path = str(payload.get("quartusPath") or settings.get("quartusPath") or "")
    sof = payload.get("sofPath")
    res = launch_quartus_programmer(q_path, Path(sof) if sof else None)
    return JSONResponse(status_code=200 if res.get("ok") else 400, content=res)


@app.get("/api/workspace/files")
def workspace_files_endpoint(dir: str = "") -> JSONResponse:
    try:
        return JSONResponse(status_code=200, content=scan_workspace(dir))
    except ValueError as exc:
        return _error_response(str(exc), 400)


@app.post("/api/workspace/open")
def workspace_open_endpoint(payload: Dict[str, Any] = Body(...)) -> JSONResponse:
    raw = str(payload.get("dir") or "").strip()
    if not raw:
        return _error_response("Workspace directory path is required", 400)
    try:
        target = Path(raw).expanduser().resolve()
        if not target.is_dir():
            return _error_response(f"Directory does not exist: {raw}", 400)
        return JSONResponse(status_code=200, content=scan_workspace(target))
    except OSError as exc:
        return _error_response(f"Cannot open directory: {exc}", 400)
    except ValueError as exc:
        return _error_response(str(exc), 400)


@app.post("/api/pins/auto-assign")
def pins_auto_assign_endpoint(payload: Dict[str, Any] = Body(...)) -> JSONResponse:
    """Smart pin assignment for the UI and for terminal agents.

    Body: ``{files?: [{name, content}], dir?: str, top?: str, write?: bool,
    onlyMissing?: bool, existing?: {node: pin}}``.  With ``dir`` (and no
    ``files``) the sources are read from that folder and, unless
    ``write`` is false, the result is merged into the project ``.qsf``.
    """
    raw_dir = str(payload.get("dir") or "").strip()
    files = payload.get("files") or []
    top = str(payload.get("top") or "").strip() or None
    sources = [(str(f.get("name") or ""), str(f.get("content") or "")) for f in files if isinstance(f, dict)]
    project: Optional[Path] = None
    if raw_dir:
        project = Path(raw_dir).expanduser().resolve()
        if not project.is_dir():
            return _error_response(f"Directory does not exist: {raw_dir}", 400)
    if not sources and project is not None:
        try:
            snap = scan_workspace(project)
        except (OSError, ValueError) as exc:
            return _error_response(f"Cannot read project folder: {exc}", 400)
        sources = [(f["name"], f.get("content") or "") for f in snap.get("files", [])]
    if not sources:
        return _error_response("Provide 'files' or a project 'dir' with VHDL/Verilog sources", 400)
    if top is None and project is not None:
        top = active_top_for(project)  # what the user has open in the app
    existing = {str(k): str(v) for k, v in (payload.get("existing") or {}).items() if v}
    result = auto_assign(sources, BOARD, top=top)
    if result.get("ok") and payload.get("onlyMissing"):
        if project is not None and not existing:
            existing = read_qsf_assignments(project, result["top"])
        result = auto_assign(sources, BOARD, top=result["top"], existing=existing)
    if not result.get("ok"):
        return _error_response(result.get("error") or "Pin assignment failed", 422)
    write = payload.get("write")
    if write is None:
        write = project is not None and not files
    if write and project is not None and result["assignments"]:
        qsf = apply_to_qsf(project, result["top"], result["assignments"])
        result["qsf"] = str(qsf)
    result["report"] = format_report(result)
    return JSONResponse(status_code=200, content=result)


@app.get("/api/pins/table")
def pins_table_endpoint() -> JSONResponse:
    return JSONResponse(status_code=200, content={"board": BOARD.get("name"), "pins": board_pin_table(BOARD)})


@app.post("/api/workspace/write")
def workspace_write_endpoint(payload: Dict[str, Any] = Body(...)) -> JSONResponse:
    raw = str(payload.get("dir") or "").strip()
    files = payload.get("files") or []
    try:
        return JSONResponse(status_code=200, content=write_workspace_files(raw, files))
    except ValueError as exc:
        return _error_response(str(exc), 400)
    except OSError as exc:
        return _error_response(f"Failed writing workspace files: {exc}", 500)


@app.post("/api/agent-line/start")
def agent_line_start_endpoint(payload: Dict[str, Any] = Body(...)) -> JSONResponse:
    """Prepare a "--" line task: ``{dir, id}`` -> ``{ok, answerPath}``."""
    try:
        out = prepare_line_task(str(payload.get("dir") or ""), str(payload.get("id") or ""))
        return JSONResponse(status_code=200, content={"ok": True, **out})
    except ValueError as exc:
        return _error_response(str(exc), 400)
    except OSError as exc:
        return _error_response(f"Cannot prepare agent answer folder: {exc}", 500)


@app.get("/api/agent-line/answer")
def agent_line_answer_endpoint(dir: str = "", id: str = "") -> JSONResponse:
    """Poll a "--" line task's answer file: ``{ok, ready, answer, mtime}``."""
    try:
        return JSONResponse(status_code=200, content={"ok": True, **read_line_answer(dir, id)})
    except ValueError as exc:
        return _error_response(str(exc), 400)
    except OSError as exc:
        return _error_response(f"Cannot read agent answer: {exc}", 500)


@app.post("/api/workspace/delete")
def workspace_delete_endpoint(payload: Dict[str, Any] = Body(...)) -> JSONResponse:
    raw = str(payload.get("dir") or "").strip()
    name = str(payload.get("name") or "").strip()
    try:
        return JSONResponse(status_code=200, content=delete_workspace_file(raw, name))
    except ValueError as exc:
        return _error_response(str(exc), 400)
    except OSError as exc:
        return _error_response(f"Failed deleting workspace file: {exc}", 500)


@app.post("/api/workspace/open-files")
def workspace_open_files_endpoint(payload: Dict[str, Any] = Body(...)) -> JSONResponse:
    raw_paths = [str(p or "").strip() for p in (payload.get("paths") or []) if str(p or "").strip()]
    if not raw_paths:
        return _error_response("At least one file path is required", 400)
    resolved: list[Path] = []
    for raw in raw_paths:
        p = Path(raw).expanduser().resolve()
        if not p.is_file():
            return _error_response(f"File does not exist: {raw}", 400)
        resolved.append(p)
    try:
        common = Path(os.path.commonpath([str(p.parent) for p in resolved]))
        if not common.is_dir():
            common = resolved[0].parent
        snap = scan_workspace(common, max_depth=0)
        present = {f["name"] for f in snap["files"]}
        selected_rel = []
        for p in resolved:
            try:
                rel = p.relative_to(common).as_posix()
            except ValueError:
                rel = p.name
            selected_rel.append(rel)
            if rel not in present:
                raw_bytes = p.read_bytes()
                snap["files"].append({
                    "name": rel,
                    "content": raw_bytes.decode("utf-8", errors="replace"),
                    "size": len(raw_bytes),
                })
        snap["selectedFiles"] = selected_rel
        return JSONResponse(status_code=200, content=snap)
    except ValueError as exc:
        return _error_response(str(exc), 400)
    except OSError as exc:
        return _error_response(f"Cannot open selected files: {exc}", 400)


@app.post("/api/quartus/simulate-netlist")
def quartus_simulate_netlist_endpoint(payload: Dict[str, Any] = Body(...)) -> JSONResponse:
    settings = load_settings()
    vho_path_raw = str(payload.get("vhoPath") or "").strip()
    sdo_path_raw = str(payload.get("sdoPath") or "").strip()
    if vho_path_raw and Path(vho_path_raw).is_file():
        ms_res = simulate_vho_with_modelsim(
            Path(vho_path_raw),
            modelsim_path=settings.get("modelsimPath") or None,
            quartus_bin=settings.get("quartusPath") or None,
            top_entity=payload.get("top") or None,
            sdo_path=Path(sdo_path_raw) if sdo_path_raw else None,
            qsf_text=str(payload.get("qsf") or ""),
            strict_pins=bool(payload.get("strictPins", False)),
            duration_ns=float(payload.get("duration", 2000.0) or 2000.0),
            clock_period_ns=float(payload.get("clockPeriod", 20.0) or 20.0),
            reset_cycles=int(payload.get("resetCycles", 2) or 2),
            reset_active_high=bool(payload.get("resetActiveHigh", True)),
            clock_port=payload.get("clockPort") or None,
            reset_port=payload.get("resetPort") or None,
            stimuli=payload.get("stimuli") or [],
            compact=bool(payload.get("compactBoard", True)),
        )
        if ms_res.get("ok"):
            return JSONResponse(status_code=200, content=ms_res)

    # Fallback to built-in GHDL simulator using the exact same source files
    vhdl = _extract_vhdl(payload)
    if not vhdl.strip():
        return _error_response("No EDA netlist or HDL source available to simulate", 400)
    try:
        simulator = get_simulator()
    except GhdlNotFoundError as exc:
        return _error_response(str(exc), 503)
    req = SimulationRequest.from_dict(payload)
    res = simulator.simulate(req)
    res["engine"] = "builtin-ghdl"
    return JSONResponse(status_code=200 if res.get("ok") else 400, content=res)


# ---------------------------------------------------------------------------
# WebSocket
# ---------------------------------------------------------------------------


@app.websocket("/ws")
async def websocket_endpoint(websocket: WebSocket) -> None:
    await websocket.accept()
    try:
        simulator = get_simulator()
        health_info = simulator.health()
    except GhdlNotFoundError as exc:
        await websocket.send_json({"type": "error", "message": str(exc)})
        await websocket.close()
        return

    await websocket.send_json(
        {
            "type": "hello",
            "ghdl": health_info.get("ghdl"),
            "version": health_info.get("version"),
        }
    )

    # At most one playback session per connection; sim_start replaces it.
    session: Optional[SimSession] = None

    # Active Quartus compilation runner (cancellable via quartus_stop or disconnect).
    quartus_runner: Optional[QuartusCompileRunner] = None
    quartus_queue: asyncio.Queue = asyncio.Queue()
    quartus_pump_task: Optional[asyncio.Task] = None
    quartus_loop = asyncio.get_running_loop()

    async def _quartus_pump() -> None:
        try:
            while True:
                item = await quartus_queue.get()
                await websocket.send_json(item)
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("quartus pump ended")

    async def handle_quartus(kind: str, message: dict) -> None:
        nonlocal quartus_runner, quartus_pump_task
        if kind == "quartus_stop":
            if quartus_runner is not None:
                quartus_runner.stop()
            return
        if kind == "quartus_compile":
            if quartus_runner is not None:
                quartus_runner.stop()
                quartus_runner = None
            settings = load_settings()
            q_path = str(message.get("quartusPath") or settings.get("quartusPath") or "")
            q_info = validate_quartus_path(q_path)
            if not q_info["valid"]:
                await websocket.send_json({
                    "type": "quartus_done",
                    "ok": False,
                    "missingQuartus": True,
                    "error": q_info["error"],
                    "errors": [{"severity": "error", "id": "", "message": q_info["error"]}],
                    "warnings": [],
                    "counts": {"error": 1, "critical_warning": 0, "warning": 0, "info": 0},
                })
                return
            proj = _sync_quartus_from_payload(message)
            if quartus_pump_task is None or quartus_pump_task.done():
                quartus_pump_task = asyncio.create_task(_quartus_pump())

            await websocket.send_json({"type": "quartus_started", "project": proj})

            def _on_stage(ev: dict) -> None:
                quartus_loop.call_soon_threadsafe(quartus_queue.put_nowait, {"type": "quartus_stage", **ev})

            def _on_msg(ev: dict) -> None:
                quartus_loop.call_soon_threadsafe(quartus_queue.put_nowait, {"type": "quartus_message", **ev})

            def _on_done(ev: dict) -> None:
                quartus_loop.call_soon_threadsafe(
                    quartus_queue.put_nowait,
                    {"type": "quartus_done", "project": proj, **ev},
                )

            quartus_runner = QuartusCompileRunner(
                q_info["path"],
                Path(proj["projectDir"]),
                proj["projectName"],
                on_stage=_on_stage,
                on_message=_on_msg,
                on_done=_on_done,
            )
            quartus_runner.start_background(stage=message.get("stage"))
            return

    # Disk workspace watcher for live two-way sync with CLI agents & external editors.
    watch_dir: Optional[str] = None
    watch_version: str = ""
    watch_task: Optional[asyncio.Task] = None

    async def _workspace_watch_loop(target_dir: str) -> None:
        nonlocal watch_version
        last_fp = ""
        try:
            while True:
                await asyncio.sleep(0.4)
                try:
                    # Cheap stat-only probe first; read + hash every source
                    # only when a name/size/mtime actually changed.
                    fp = await asyncio.to_thread(workspace_fingerprint, target_dir)
                    if fp == last_fp:
                        continue
                    snap = await asyncio.to_thread(scan_workspace, target_dir)
                    last_fp = fp
                except Exception:
                    continue
                ver = snap.get("version") or ""
                if ver and ver != watch_version:
                    watch_version = ver
                    await websocket.send_json({
                        "type": "workspace_changed",
                        "dir": snap["dir"],
                        "version": ver,
                        "files": snap["files"],
                    })
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("workspace watch loop ended")

    async def handle_workspace(kind: str, message: dict) -> None:
        nonlocal watch_dir, watch_version, watch_task
        if kind == "workspace_top":
            remember_active_top(str(message.get("dir") or ""), str(message.get("top") or ""))
            return
        if kind == "workspace_ack":
            ver = str(message.get("version") or "")
            if ver:
                watch_version = ver
            return
        if kind == "workspace_watch":
            if watch_task is not None:
                watch_task.cancel()
                watch_task = None
            raw_dir = str(message.get("dir") or "").strip()
            watch_dir = raw_dir or None
            watch_version = str(message.get("lastVersion") or "")
            if watch_dir:
                try:
                    snap = await asyncio.to_thread(scan_workspace, watch_dir)
                    if not watch_version:
                        watch_version = snap.get("version") or ""
                    elif snap.get("version") != watch_version:
                        watch_version = snap.get("version") or ""
                        await websocket.send_json({
                            "type": "workspace_changed",
                            "dir": snap["dir"],
                            "version": watch_version,
                            "files": snap["files"],
                        })
                except Exception:
                    pass
                watch_task = asyncio.create_task(_workspace_watch_loop(watch_dir))
                # Terminal agents (Claude Code, Codex, ...) read AGENTS.md /
                # CLAUDE.md from the project folder: tell them how to
                # assign pins on this board.
                await asyncio.to_thread(ensure_agent_guide, watch_dir, BOARD)
            return

    # Live interactive co-simulation (persistent GHDL stepping).
    live: Optional[LiveController] = None
    live_session: Optional[Any] = None  # backend.live_session.LiveSession
    live_queue: asyncio.Queue = asyncio.Queue()
    live_tasks: list = []
    live_stop_requested = False
    live_loop = asyncio.get_running_loop()
    live_wake = asyncio.Event()

    def _on_live_frame(frame: dict) -> None:
        # reader thread → event loop (wake pace loop immediately: zero 33 ms gap)
        live_loop.call_soon_threadsafe(live_queue.put_nowait, dict(frame))
        live_loop.call_soon_threadsafe(live_wake.set)

    def _on_live_exit(reason: str) -> None:
        # The GHDL process ended on its own (crash or clean finish): the pace
        # loop stops silently, so tell the client explicitly.
        if live_stop_requested:
            return
        detail = ""
        if live_session is not None:
            detail = str(getattr(live_session, "reader_error", None) or "")
        live_loop.call_soon_threadsafe(
            live_queue.put_nowait,
            {"type": "live_stopped", "reason": str(reason or "ghdl-exited"),
             "detail": detail},
        )

    async def _live_frame_pump() -> None:
        sent = 0
        try:
            while True:
                frame = await live_queue.get()
                payload = dict(frame)
                # Telemetry frames carry the reader's internal "frame" marker;
                # the frontend dispatches on "live_frame".
                if payload.get("type") in (None, "frame"):
                    payload["type"] = "live_frame"
                await websocket.send_json(payload)
                sent += 1
                if os.environ.get("CYCLESIM_LIVE_DEBUG") and sent % 100 == 0:
                    logger.info("live pump sent=%d", sent)
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("live frame pump ended")

    async def _live_pace_loop() -> None:
        steps = 0
        # Frame sequence that must arrive before the next paced step.  Frames
        # from reset pulses / key-press steps also bump frame_seq, so counting
        # paced steps against frame_seq let a SECOND step slip into flight;
        # the frame-size tuner then mis-measured and shrank frames to the
        # 2k-cycle floor (~150 tiny frames/s of pure overhead in GHDL, Python,
        # the WebSocket and the UI).  Exactly one paced step in flight.
        wait_seq = -1
        try:
            while live is not None and live_session is not None and live_session.alive:
                live_wake.clear()
                is_max = live.pace == "max"
                tick_s = 0.016 if is_max else (1.0 / 30.0)
                if live.pace != "single" and not live.combinational and not live.suspended:
                    # Flow control: wait for the previous step's frame before
                    # queueing the next T command.  Event-driven wakeups fire
                    # immediately when a frame completes or a user clicks a key.
                    if live.frame_seq > wait_seq:
                        cycles = live.cycles_for_tick(tick_s)
                        if cycles > 0:
                            # Commands are processed in order, so the frame
                            # of THIS step is the newest one once every frame
                            # already requested (inputs/reset) has arrived.
                            wait_seq = live.frame_seq + live.session.pending_frames()
                            live.session.step(cycles)
                            steps += 1
                            if os.environ.get("CYCLESIM_LIVE_DEBUG") and steps % 100 == 0:
                                logger.info("live pace steps=%d", steps)
                try:
                    await asyncio.wait_for(live_wake.wait(), timeout=tick_s)
                except asyncio.TimeoutError:
                    pass
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("live pace loop crashed")
            return
        logger.info("live pace loop ended (alive=%s)",
                    live_session.alive if live_session is not None else "no-session")

    async def _live_stop() -> None:
        nonlocal live, live_session, live_stop_requested
        live_stop_requested = True
        for task in live_tasks:
            task.cancel()
        live_tasks.clear()
        if live_session is not None:
            live_session.close()
        live = None
        live_session = None

    async def handle_live(kind: str, message: dict) -> None:
        nonlocal live, live_session, live_stop_requested
        if kind == "live_start":
            await _live_stop()
            live_stop_requested = False
            sources_in = []
            if message.get("files"):
                for item in message["files"]:
                    sources_in.append((str(item.get("name") or "design.vhd"),
                                       str(item.get("content") or "")))
            else:
                sources_in.append(("design.vhd", str(message.get("vhdl") or "")))
            design = VHDLParser().parse("\n".join(c for _n, c in sources_in))
            top = message.get("top")
            entity = None
            for ent in design.entities:
                if top and ent.name.lower() == str(top).lower():
                    entity = ent
                    break
            if entity is None:
                candidates = [e for e in design.entities if not e.name.lower().startswith("tb_")]
                entity = candidates[0] if candidates else (design.entities[0] if design.entities else None)
            if entity is None:
                await websocket.send_json({"type": "live_error", "message": "No entity found in source"})
                return
            try:
                nonlocal live_session
                live_session = None  # re-set below on success
                qsf_text = message.get("qsf")
                qsf_pins = None
                bit_pins = None
                if qsf_text:
                    parsed_qsf = parse_qsf(str(qsf_text))
                    qsf_pins = parsed_qsf.pins
                    bit_pins = parsed_qsf.bit_pins
                strict_pins = bool(message.get("strictPins", message.get("strict_pins", False)))
                board_map = map_board(entity, qsf_pins, strict_pins=strict_pins, bit_pins=bit_pins)

                clock = None
                if message.get("clockPort"):
                    clock = next((p for p in entity.ports if p.name == message["clockPort"]), None)
                if clock is None and board_map.clock:
                    clock = next((p for p in entity.ports if p.name == board_map.clock), None)
                if clock is None and not strict_pins:
                    clock = detect_clock(entity)

                reset = detect_reset(entity)
                reset_port = (
                    message.get("resetPort")
                    or board_map.reset
                    or (reset[0].name if reset else None)
                )
                default_rst_high = board_map.reset_active_high if board_map.reset else (reset[1] if reset else True)
                reset_active_high = bool(message.get("resetActiveHigh", default_rst_high))
                default_clock_ns = 1e9 / float(BOARD.get("clockHz") or 50_000_000)
                clock_period_ns = float(message.get("clockPeriod") or default_clock_ns)
                controller, translated = build_live_controller(
                    simulator.ghdl.executable, entity, sources_in,
                    board_map, BOARD, clock.name if clock else None,
                    clock_period_ns,
                    reset_port, int(message.get("resetCycles", 2 if clock else 0) or 0),
                    reset_active_high,
                    on_frame=_on_live_frame, on_exit=_on_live_exit,
                )
                live_session_local = controller.session
                if not live_session_local.start():
                    await websocket.send_json({"type": "live_error",
                                               "message": "GHDL live build failed",
                                               "detail": (live_session_local.start_error or "")[-2000:]})
                    return
                live = controller
                live_session = live_session_local
                controller.assert_reset()
                live_tasks.append(asyncio.create_task(_live_frame_pump()))
                live_tasks.append(asyncio.create_task(_live_pace_loop()))
                await websocket.send_json({
                    "type": "live_ready",
                    "entity": entity.name,
                    "clockPort": clock.name if clock else None,
                    "combinational": clock is None,
                    "clockPeriodNs": controller.clock_period_ns,
                    "board": board_map.as_dict(),
                    "inputs": controller.wrapper["inputs"],
                    "outputs": controller.wrapper["outputs"],
                    "pace": controller.pace,
                })
            except Exception as exc:
                logger.exception("live_start failed")
                await websocket.send_json({"type": "live_error", "message": str(exc)})
            return
        if kind == "live_input":
            if live is None:
                await websocket.send_json({"type": "live_error", "message": "live_start first"})
                return
            keys = message.get("keys") or []
            dip = message.get("dip") or []
            bounce_ms = float(message.get("bounceMs", 0.0) or 0.0)
            live.apply_channel_state([bool(k) for k in keys], [bool(d) for d in dip],
                                     bool(message.get("reset", False)),
                                     bounce=bool(message.get("bounce", False)),
                                     bounce_ms=bounce_ms)
            live_wake.set()
            return
        if kind == "live_suspend":
            # UI hidden/minimized: stop stepping (GHDL idles in readline at
            # ~0 % CPU); resume exactly where it left off when visible.
            if live is not None:
                live.suspended = bool(message.get("suspended", True))
                live_wake.set()
            return
        if kind == "live_pace":
            if live is None:
                await websocket.send_json({"type": "live_error", "message": "live_start first"})
                return
            live.set_pace(str(message.get("pace", "max")))
            live_wake.set()
            await websocket.send_json({"type": "live_pace", "pace": live.pace})
            return
        if kind == "live_step":
            if live is None or live_session is None:
                await websocket.send_json({"type": "live_error", "message": "live_start first"})
                return
            live.session.step(int(message.get("cycles", 1) or 1))
            return
        if kind == "live_uart_tx":
            if live is None:
                await websocket.send_json({"type": "live_error", "message": "live_start first"})
                return
            baud = int(message.get("baud", 115200) or 115200)
            live.uart_baud = baud
            sent = []
            for byte in message.get("bytes") or []:
                if live.session.uart_tx(int(byte), baud):
                    sent.append(int(byte) & 0xFF)
            await websocket.send_json({"type": "live_uart_tx", "bytes": sent, "baud": baud})
            return
        if kind == "live_ps2":
            if live is None:
                await websocket.send_json({"type": "live_error", "message": "live_start first"})
                return
            ok = live.session.ps2_inject(int(message.get("byte", 0) or 0))
            await websocket.send_json({"type": "live_ps2", "ok": bool(ok)})
            return
        if kind == "live_ir":
            if live is None:
                await websocket.send_json({"type": "live_error", "message": "live_start first"})
                return
            ok = live.session.ir_trigger(int(message.get("address", 0) or 0),
                                         int(message.get("command", 1) or 1))
            await websocket.send_json({"type": "live_ir", "ok": bool(ok)})
            return
        if kind == "live_temp":
            if live is None:
                await websocket.send_json({"type": "live_error", "message": "live_start first"})
                return
            ok = live.session.set_temp(int(message.get("celsius", 25) or 25))
            await websocket.send_json({"type": "live_temp", "celsius": int(message.get("celsius", 25) or 25),
                                       "ok": bool(ok)})
            return
        if kind == "live_stop":
            await _live_stop()
            await websocket.send_json({"type": "live_stopped"})
            return

    async def handle_sim(kind: str, message: dict) -> None:
        nonlocal session
        if kind == "sim_start":
            # Only one active session per connection: stop (and join) the
            # previous one before the replacement takes over.
            if session is not None:
                await session.stop()
            replacement = SimSession(simulator)
            if await replacement.start(message, websocket.send_json):
                session = replacement
            return
        if session is None:
            await websocket.send_json(
                {"type": "sim_error", "message": f"{kind} requires sim_start first", "errors": []}
            )
            return
        if kind == "sim_pause":
            await session.pause()
        elif kind == "sim_resume":
            await session.resume()
        elif kind == "sim_step":
            await session.step(message.get("cycles", 1))
        elif kind == "sim_stop":
            await session.stop()
        elif kind == "sim_reset":
            await session.reset()

    try:
        while True:
            raw = await websocket.receive_text()
            try:
                message = json.loads(raw)
            except json.JSONDecodeError:
                await websocket.send_json({"type": "error", "message": "Invalid JSON"})
                continue
            if not isinstance(message, dict):
                await websocket.send_json(
                    {"type": "error", "message": "Invalid message: expected a JSON object"}
                )
                continue

            kind = message.get("type", "")
            try:
                if kind == "compile":
                    await _ws_compile(websocket, simulator, message)
                elif kind == "simulate":
                    await _ws_simulate(websocket, simulator, message)
                elif kind == "ping":
                    await websocket.send_json({"type": "pong"})
                elif kind in ("sim_start", "sim_pause", "sim_resume", "sim_step", "sim_stop", "sim_reset"):
                    await handle_sim(kind, message)
                elif kind in ("live_start", "live_input", "live_pace", "live_suspend", "live_step", "live_stop",
                              "live_uart_tx", "live_ps2", "live_ir", "live_temp"):
                    await handle_live(kind, message)
                elif kind in ("quartus_compile", "quartus_stop"):
                    await handle_quartus(kind, message)
                elif kind in ("workspace_watch", "workspace_ack", "workspace_top"):
                    await handle_workspace(kind, message)
                else:
                    await websocket.send_json(
                        {"type": "error", "message": f"Unknown message type '{kind}'"}
                    )
            except WebSocketDisconnect:
                raise
            except Exception as exc:  # pragma: no cover - defensive
                logger.exception("WebSocket handler failed")
                try:
                    await websocket.send_json({"type": "error", "message": str(exc)})
                except Exception:
                    break
    except WebSocketDisconnect:
        logger.info("WebSocket client disconnected")
    finally:
        if watch_task is not None:
            watch_task.cancel()
        if quartus_pump_task is not None:
            quartus_pump_task.cancel()
        if quartus_runner is not None:
            try:
                quartus_runner.stop()
            except Exception:
                pass
        for task in live_tasks:
            task.cancel()
        if live_session is not None:
            try:
                live_session.close()
            except Exception:  # pragma: no cover - defensive teardown
                pass
        if session is not None:
            try:
                await session.stop()
            except Exception:  # pragma: no cover - socket already dying
                pass


@app.websocket("/ws/terminal")
async def websocket_terminal(websocket: WebSocket) -> None:
    """Interactive OS shell with GHDL/Quartus on PATH; disabled when desktop IPC owns PTY."""
    if os.environ.get("CYCLONE_DISABLE_NETWORK_TERMINAL") == "1":
        await websocket.close(code=1008)
        return
    await websocket.accept()
    loop = asyncio.get_running_loop()
    outputs: asyncio.Queue[str] = asyncio.Queue()
    exits: asyncio.Queue[int] = asyncio.Queue()

    def on_output(text: str) -> None:
        loop.call_soon_threadsafe(outputs.put_nowait, text)

    def on_exit(code: int) -> None:
        loop.call_soon_threadsafe(exits.put_nowait, code)

    shell_param = websocket.query_params.get("shell")
    cwd_param = websocket.query_params.get("cwd")
    term = TerminalSession(cwd=cwd_param, shell=shell_param, on_output=on_output, on_exit=on_exit)
    try:
        # Off the event loop: a slow/stalled PTY spawn must not freeze every
        # other WebSocket and request served by this process.
        await asyncio.to_thread(term.start)
    except Exception as exc:
        await websocket.send_json({"type": "error", "message": str(exc)})
        await websocket.close()
        return

    async def send_ready() -> None:
        await websocket.send_json({
            "type": "ready",
            "cwd": term.cwd,
            "home": str(Path.home()),
            "ghdlOnPath": term.ghdl_on_path,
            "pid": getattr(term._proc, "pid", None),
        })

    await send_ready()

    async def receive_loop() -> None:
        while True:
            raw = await websocket.receive_text()
            try:
                message = json.loads(raw)
            except json.JSONDecodeError:
                await websocket.send_json({"type": "error", "message": "Invalid JSON"})
                continue
            if not isinstance(message, dict):
                await websocket.send_json(
                    {"type": "error", "message": "Invalid message: expected a JSON object"}
                )
                continue
            kind = message.get("type", "")
            try:
                if kind == "input":
                    term.write(str(message.get("data", "")))
                elif kind == "interrupt":
                    term.interrupt()
                elif kind == "resize":
                    term.resize(int(message.get("cols", 80)), int(message.get("rows", 24)))
                elif kind == "restart":
                    await asyncio.to_thread(term.close)
                    term.start()
                    await send_ready()
                else:
                    await websocket.send_json(
                        {"type": "error", "message": f"Unknown message type '{kind}'"}
                    )
            except Exception as exc:
                await websocket.send_json({"type": "error", "message": str(exc)})

    async def pump() -> None:
        while True:
            data = await outputs.get()
            await websocket.send_json({"type": "output", "data": data})

    async def exit_watch() -> None:
        code = await exits.get()
        await websocket.send_json({"type": "exit", "code": code})

    # Drive the lifecycle from the receive task: it ends naturally on a
    # client disconnect.  Cancelling it mid-handshake is what makes Starlette's
    # TestClient raise CancelledError on websocket close, so only the helper
    # tasks are cancelled here.
    pump_task = asyncio.create_task(pump())
    exit_task = asyncio.create_task(exit_watch())
    try:
        await receive_loop()
    except WebSocketDisconnect:
        logger.info("terminal WebSocket client disconnected")
    except Exception:  # pragma: no cover - socket already failing
        pass
    finally:
        for task in (pump_task, exit_task):
            task.cancel()
        await asyncio.gather(pump_task, exit_task, return_exceptions=True)
        # taskkill/wait/join are blocking; keep the event loop responsive.
        await asyncio.to_thread(term.close)


@app.post("/api/terminal/exec")
def terminal_exec(payload: Dict[str, Any] = Body(...)) -> Any:
    if os.environ.get("CYCLONE_DISABLE_NETWORK_TERMINAL") == "1":
        return JSONResponse(status_code=403, content={"ok": False, "error": "Network terminal disabled in desktop mode"})
    command = str(payload.get("command") or "")
    if not command.strip():
        return {"ok": False, "error": "No command provided"}
    return exec_terminal_command(
        command,
        payload.get("cwd"),
        float(payload.get("timeout", 15.0)),
    )


async def _ws_compile(websocket: WebSocket, simulator: Simulator, message: dict) -> None:
    vhdl = _extract_vhdl(message)
    if not vhdl.strip():
        await websocket.send_json({"type": "error", "message": "No VHDL source provided"})
        return
    request_id = message.get("requestId")
    await websocket.send_json({"type": "progress", "stage": "analyze", "requestId": request_id})
    result = await asyncio.to_thread(
        simulator.compile_source,
        vhdl,
        message.get("top"),
        message.get("files"),
        message.get("qsf"),
        strict_pins=bool(message.get("strictPins", message.get("strict_pins", False))),
    )
    await websocket.send_json({"type": "compiled", "requestId": request_id, **result})


async def _ws_simulate(websocket: WebSocket, simulator: Simulator, message: dict) -> None:
    vhdl = _extract_vhdl(message)
    if not vhdl.strip():
        await websocket.send_json({"type": "error", "message": "No VHDL source provided"})
        return

    request_id = message.get("requestId")
    request = SimulationRequest.from_dict(message)
    await websocket.send_json({"type": "simulation_started", "requestId": request_id})
    for stage in ("analyze", "elaborate", "run"):
        await websocket.send_json({"type": "progress", "stage": stage, "requestId": request_id})

    result = await asyncio.to_thread(simulator.simulate, request)
    await websocket.send_json({"type": "simulation_complete", "requestId": request_id, **result})


# ---------------------------------------------------------------------------
# Static frontend
# ---------------------------------------------------------------------------
#
# The frontend is being restructured into a Vite app, so any of three layouts
# may be present at a given time:
#
#   1. frontend/dist/index.html    (built Vite app)
#   2. frontend/legacy/index.html  (previous files moved aside)
#   3. frontend/index.html         (original flat layout)
#
# ``GET /`` and the static routes below resolve these in priority order so
# the server keeps working in every state.

_INDEX_CANDIDATES = ("dist/index.html", "legacy/index.html", "index.html")
_STATIC_ROOTS = ("dist", "legacy", ".")


def _resolve_frontend(relative: str) -> Optional[Path]:
    """Find ``relative`` under the frontend roots (traversal-safe)."""
    if not relative:
        return None
    for root in _STATIC_ROOTS:
        base = (FRONTEND_DIR / root).resolve()
        candidate = (base / relative).resolve()
        try:
            candidate.relative_to(base)
        except ValueError:
            continue  # path escape attempt; try the next root
        if candidate.is_file():
            return candidate
    return None


@app.get("/")
def index() -> FileResponse:
    for relative in _INDEX_CANDIDATES:
        candidate = FRONTEND_DIR / relative
        if candidate.is_file():
            return FileResponse(candidate)
    return JSONResponse(status_code=404, content={"message": "frontend/index.html not found"})


def _serve_static(static_path: str):
    found = _resolve_frontend(static_path)
    if found is None:
        return JSONResponse(
            status_code=404,
            content={"message": f"frontend file '{static_path}' not found"},
        )
    return FileResponse(found)


@app.get("/static/{static_path:path}")
def static_under_prefix(static_path: str):
    """Legacy ``/static/...`` asset URLs, resolved against all layouts."""
    return _serve_static(static_path)


@app.get("/{static_path:path}")
def static_file(static_path: str):
    """Root-relative asset URLs (e.g. Vite's ``/assets/...``)."""
    return _serve_static(static_path)


__all__ = ["app", "get_simulator"]