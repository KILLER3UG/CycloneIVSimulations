"""Phase 1 parity: Rust cyclone-server CLI vs the Python backend contracts.

Compares board discovery, QSF parsing and VHDL entity/port elaboration on the
real repository profiles and fixtures. The Rust binary is built on demand.
"""
from __future__ import annotations

import json
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from backend import board_registry, device  # noqa: E402
from backend.qsf_parser import parse_qsf  # noqa: E402
from backend.vhdl_parser import VHDLParser  # noqa: E402


def _binary() -> Path:
    name = "cyclone-server.exe" if sys.platform == "win32" else "cyclone-server"
    # .cargo/config.toml pins target-dir to src-tauri/target.
    return ROOT / "src-tauri" / "target" / "debug" / name


@pytest.fixture(scope="session")
def rust_cli() -> Path:
    if shutil.which("cargo") is None:
        pytest.skip("cargo is not installed")
    # Always rebuild once per session: never execute a stale binary.
    subprocess.run(["cargo", "build", "-p", "cyclone-server"], cwd=ROOT, check=True)
    exe = _binary()
    assert exe.exists(), f"missing {exe}"
    return exe


def _run(exe: Path, *args: str) -> dict:
    proc = subprocess.run(
        [str(exe), "--root", str(ROOT), *args],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=180,
    )
    assert proc.returncode == 0, proc.stderr or proc.stdout
    return json.loads(proc.stdout)


def test_board_discovery_matches_python(rust_cli):
    py = {item["id"]: item for item in board_registry.list_boards()}
    rs = {item["id"]: item for item in _run(rust_cli, "boards")}
    assert set(py) == set(rs), f"python={sorted(py)} rust={sorted(rs)}"
    for board_id, py_item in py.items():
        rs_item = rs[board_id]
        assert rs_item["name"] == py_item["name"]
        assert rs_item["clockHz"] == py_item["clockHz"]
        assert rs_item["leds"] == py_item["leds"]
        assert rs_item["buttons"] == py_item["buttons"]
        assert rs_item["switches"] == py_item["switches"]
        assert rs_item["default"] == py_item["default"]


def test_active_board_pin_map_matches_python(rust_cli):
    assert device.BOARD  # the Python active profile is loaded
    rs_board = _run(rust_cli, "qsf", "--file", str(_first_qsf()))
    assert rs_board["ok"] is True
    # Every pin assigned by the vendor QSF is also understood by the Rust profile.
    py = parse_qsf(_first_qsf().read_text(encoding="utf-8", errors="replace"))
    assert set(py.pins) == {node.split("[")[0] for node in rs_board["pins"]}


def _first_qsf() -> Path:
    files = sorted((ROOT / "board" / "vendor" / "examples").rglob("*.qsf"))
    assert files, "no vendor QSF fixtures"
    return files[0]


def test_qsf_parse_parity(rust_cli):
    path = _first_qsf()
    text = path.read_text(encoding="utf-8", errors="replace")
    py = parse_qsf(text)
    rs = _run(rust_cli, "qsf", "--file", str(path))

    py_flat = {}
    for base, pins in py.pins.items():
        for bit, pin in (py.bit_pins.get(base) or {}).items():
            py_flat[f"{base}[{bit}]"] = pin
        if base not in py.bit_pins:
            for idx, pin in enumerate(pins):
                py_flat[base if len(pins) == 1 else f"{base}[{idx}]"] = pin
    assert py_flat == dict(rs["pins"])
    assert (py.top or "").lower() == (rs["top"] or "").lower()
    assert (py.device or "").upper() == (rs["device"] or "").upper()
    assert py.ok == rs["ok"]


def test_elaboration_parity_counter(rust_cli):
    path = ROOT / "examples" / "counter.vhd"
    src = path.read_text(encoding="utf-8")
    py_entity = VHDLParser().parse(src).entities[0]
    rs = _run(rust_cli, "elaborate", "--file", str(path))
    assert rs["ok"] is True, rs
    rs_entity = rs["entities"][0]
    assert rs_entity["name"].lower() == py_entity.name.lower()
    py_ports = {p.name.lower(): p for p in py_entity.ports}
    rs_ports = {p["name"].lower(): p for p in rs_entity["ports"]}
    assert set(py_ports) == set(rs_ports)
    for name, py_port in py_ports.items():
        rs_port = rs_ports[name]
        assert rs_port["width"] == (py_port.width or 1)
        assert rs_port["left"] == py_port.left
        assert rs_port["right"] == py_port.right
        assert rs_port["downto"] == py_port.downto
        assert rs_port["direction"] == py_port.direction


def test_elaboration_generic_width_and_override(rust_cli, tmp_path):
    src = (
        "library ieee; use ieee.std_logic_1164.all;\n"
        "entity acc is generic(NSEG: integer := 8);\n"
        "  port(clk: in std_logic; seg: out std_logic_vector(NSEG-1 downto 0)); end;\n"
        "architecture rtl of acc is begin seg <= (others => '0'); end;\n"
    )
    path = tmp_path / "acc.vhd"
    path.write_text(src, encoding="utf-8")
    py_entity = VHDLParser().parse(src).entities[0]
    py_seg = next(p for p in py_entity.ports if p.name == "seg")
    def seg_width(result):
        ports = {p["name"]: p for p in result["entities"][0]["ports"]}
        return ports["seg"]["width"]

    rs = _run(rust_cli, "elaborate", "--file", str(path))
    assert seg_width(rs) == (py_seg.width or 1) == 8
    rs16 = _run(rust_cli, "elaborate", "--file", str(path), "--generic", "NSEG=16")
    assert seg_width(rs16) == 16
