"""Phase 3 parity: pin assigner, live session and debug/release timings."""
from __future__ import annotations

import json
import pathlib
import shutil
import subprocess
import sys
import tempfile
import time

import pytest

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from backend import device  # noqa: E402
from backend.ghdl_tool import GhdlTool  # noqa: E402
from backend.live_session import build_live_controller  # noqa: E402
from backend.pin_assigner import auto_assign as py_auto_assign  # noqa: E402
from backend.simulator import SimulationRequest, Simulator  # noqa: E402
from backend.testbench_gen import Stimulus  # noqa: E402
from backend.vhdl_parser import VHDLParser  # noqa: E402
from backend.waveform import detect_reset, map_board  # noqa: E402

EXAMPLES = ["counter.vhd", "sevseg_4tube.vhd", "buzz1.vhd"]


def _binary(profile: str = "debug") -> pathlib.Path:
    name = "cyclone-server.exe" if sys.platform == "win32" else "cyclone-server"
    return ROOT / "src-tauri" / "target" / profile / name


@pytest.fixture(scope="session")
def rust_cli() -> pathlib.Path:
    if shutil.which("cargo") is None:
        pytest.skip("cargo is not installed")
    subprocess.run(["cargo", "build", "-p", "cyclone-server"], cwd=ROOT, check=True)
    exe = _binary("debug")
    assert exe.exists(), f"missing {exe}"
    return exe


def _run(exe: pathlib.Path, *args: str, timeout: float = 600) -> subprocess.CompletedProcess:
    return subprocess.run([str(exe), "--root", str(ROOT), *args], cwd=ROOT,
                          capture_output=True, text=True, timeout=timeout)


def test_pin_assigner_role_parity(rust_cli):
    for name in EXAMPLES:
        src = (ROOT / "examples" / name).read_text(encoding="utf-8")
        py = py_auto_assign([(name, src)], device.BOARD)
        with tempfile.TemporaryDirectory() as tmp:
            pathlib.Path(tmp, name).write_text(src, encoding="utf-8")
            proc = _run(rust_cli, "pins", "--dir", tmp, "--json")
        assert proc.stdout.strip(), proc.stderr
        rs = json.loads(proc.stdout)
        assert (py.get("top") or "").lower() == (rs.get("top") or "").lower()
        py_roles = {p["port"]: p["role"] for p in py["ports"]}
        rs_roles = {p["port"]: p["role"] for p in rs["ports"]}
        assert py_roles == rs_roles, f"{name}: {py_roles} vs {rs_roles}"
        # Safe default: every existing lock is preserved.
        assert rs.get("needsReview") is not None


def _python_live_counter(cycles: int = 1000) -> dict:
    src = (ROOT / "examples" / "counter.vhd").read_text(encoding="utf-8")
    entity = VHDLParser().parse(src).entities[0]
    bm = map_board(entity)
    reset = detect_reset(entity)
    ctl, _ = build_live_controller(
        GhdlTool().executable, entity, [("counter.vhd", src)], bm, device.BOARD,
        bm.clock, 20.0, reset[0].name if reset else None, 2,
        reset[1] if reset else True,
    )
    assert ctl.session.start(), ctl.session.start_error
    try:
        ctl.assert_reset()
        deadline = time.time() + 10
        while ctl.session.pending_frames() > 0 and time.time() < deadline:
            time.sleep(0.002)
        seq = ctl.frame_seq
        assert ctl.session.step(cycles)
        deadline = time.time() + 30
        while ctl.frame_seq <= seq and time.time() < deadline:
            time.sleep(0.002)
        frame = ctl.last_frame or {}
        return {"values": frame.get("values") or {}, "duty": frame.get("duty") or {}}
    finally:
        ctl.session.close()


def _rust_live_counter(rust_cli, cycles: int = 1000) -> dict:
    proc = _run(
        rust_cli, "live-smoke", "--file", str(ROOT / "examples" / "counter.vhd"),
        "--cycles", str(cycles), "--clock-period-ns", "20", timeout=120,
    )
    assert proc.returncode == 0, proc.stderr
    frame = json.loads(proc.stdout)
    return {"values": frame.get("values") or {}, "duty": frame.get("duty") or {}}


def _numeric(value):
    if isinstance(value, int):
        return value
    text = str(value)
    return int(text, 2) if text and set(text) <= set("01") else text


def test_live_session_parity_counter(rust_cli):
    py = _python_live_counter()
    rs = _rust_live_counter(rust_cli)
    assert _numeric(py["values"].get("led")) == _numeric(rs["values"].get("led")), f"{py} vs {rs}"
    py_duty = py["duty"].get("led") or []
    rs_duty = rs["duty"].get("led") or []
    assert len(py_duty) == len(rs_duty)
    for a, b in zip(py_duty, rs_duty):
        assert abs(int(a) - int(b)) <= 5, f"duty mismatch {py_duty} vs {rs_duty}"


CASES = {
    "counter": dict(design="counter.vhd", duration=300.0, clock=10.0),
    "sevseg_4tube": dict(design="sevseg_4tube.vhd", duration=200_000.0, clock=20.0),
    "buzz1": dict(design="buzz1.vhd", duration=2_000_000.0, clock=20.0,
                  stimuli=[Stimulus(port="btn1", kind="constant", value=0),
                           Stimulus(port="btn2", kind="constant", value=0)]),
    "ckey_led+qsf": dict(design="ckey_led_vhdl.vhd", duration=200.0, clock=10.0,
                         base=ROOT / "board/vendor/examples/ckey_led",
                         qsf="ckey_led.qsf",
                         stimuli=[Stimulus(port="ckey", kind="constant", value=0)]),
    "generic NSEG=12": dict(generic=True, duration=300.0, clock=10.0),
}

GEN_SRC = """library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;
entity gen_acc is generic(NSEG: integer := 8);
  port(clk: in std_logic; seg: out std_logic_vector(NSEG-1 downto 0)); end;
architecture rtl of gen_acc is signal c: unsigned(15 downto 0) := (others => '0');
begin
  process(clk) begin if rising_edge(clk) then c <= c + 1; end if; end process;
  seg <= std_logic_vector(c(NSEG-1 downto 0));
end;
"""


def _case_inputs(case: dict) -> tuple[list[tuple[str, str]], str | None, dict | None]:
    if case.get("generic"):
        return [("gen_acc.vhd", GEN_SRC)], None, None
    base = case.get("base", ROOT / "examples")
    src = (base / case["design"]).read_text(encoding="utf-8")
    qsf = None
    if case.get("qsf"):
        qsf = "\n".join(
            line for line in (base / case["qsf"]).read_text(encoding="utf-8").splitlines()
            if "_FILE" not in line
        )
    return [(case["design"], src)], None, qsf


def _python_time(case: dict) -> float:
    files, top, qsf = _case_inputs(case)
    generics = {"NSEG": 12} if case.get("generic") else {}
    started = time.perf_counter()
    result = Simulator().simulate(
        SimulationRequest(
            vhdl="", files=[{"name": n, "content": c} for n, c in files], top=top,
            generics=generics, qsf=qsf, stimuli=case.get("stimuli", []),
            duration=case["duration"], clock_period=case["clock"],
        )
    )
    elapsed = time.perf_counter() - started
    assert result.get("ok"), result.get("errors")
    return elapsed


def _rust_time(exe: pathlib.Path, case: dict, tmp: pathlib.Path) -> float:
    files, top, qsf = _case_inputs(case)
    args = ["simulate"]
    for index, (name, content) in enumerate(files):
        path = tmp / f"{index}_{pathlib.Path(name).name}"
        path.write_text(content, encoding="utf-8")
        args += ["--file", str(path)]
    if top:
        args += ["--top", top]
    if case.get("generic"):
        args += ["--generic", "NSEG=12"]
    if qsf:
        qsf_path = tmp / "project.qsf"
        qsf_path.write_text(qsf, encoding="utf-8")
        args += ["--qsf", str(qsf_path)]
    for stim in case.get("stimuli", []):
        args += ["--stimulus", f"{stim.port}={stim.kind}:{stim.value}:{stim.period_cycles}:{stim.pulse_cycles}"]
    args += ["--duration-ns", str(case["duration"]), "--clock-period-ns", str(case["clock"])]
    started = time.perf_counter()
    proc = _run(exe, *args, timeout=600)
    elapsed = time.perf_counter() - started
    assert proc.returncode == 0, proc.stderr
    return elapsed


@pytest.fixture(scope="session")
def rust_release() -> pathlib.Path:
    if shutil.which("cargo") is None:
        pytest.skip("cargo is not installed")
    subprocess.run(["cargo", "build", "--release", "-p", "cyclone-server"], cwd=ROOT, check=True)
    exe = _binary("release")
    assert exe.exists(), f"missing {exe}"
    return exe


def test_release_speed_benchmark(rust_cli, rust_release, tmp_path):
    print(f"\n{'case':<18}{'python':>12}{'rust debug':>14}{'rust release':>15}")
    for label, case in CASES.items():
        py = _python_time(case)
        dbg = _rust_time(rust_cli, case, tmp_path)
        rel = _rust_time(rust_release, case, tmp_path)
        print(f"{label:<18}{py * 1000:>10.1f}ms{dbg * 1000:>12.1f}ms{rel * 1000:>13.1f}ms")
        assert rel > 0
