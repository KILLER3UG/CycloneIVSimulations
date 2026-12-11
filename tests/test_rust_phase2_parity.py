"""Phase 2 parity: Rust batch simulator (cyclone-server simulate) vs Python.

Runs the same VHDL designs, QSF and generic overrides through
``backend.simulator`` and the Rust CLI, then compares top entity, signal
names/widths, final values, LED states, 7-segment POV masks and buzzer
frequency. Wall-clock timings are printed side by side.
"""
from __future__ import annotations

import json
import shutil
import subprocess
import sys
import time
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from backend.simulator import SimulationRequest, Simulator  # noqa: E402
from backend.testbench_gen import Stimulus  # noqa: E402


def _binary() -> Path:
    name = "cyclone-server.exe" if sys.platform == "win32" else "cyclone-server"
    return ROOT / "src-tauri" / "target" / "debug" / name


@pytest.fixture(scope="session")
def rust_cli() -> Path:
    if shutil.which("cargo") is None:
        pytest.skip("cargo is not installed")
    subprocess.run(["cargo", "build", "-p", "cyclone-server"], cwd=ROOT, check=True)
    exe = _binary()
    assert exe.exists(), f"missing {exe}"
    return exe


def run_python(files, *, top=None, generics=None, qsf=None, stimuli=None, duration=1000.0, clock=10.0):
    request = SimulationRequest(
        vhdl="",
        files=[{"name": n, "content": c} for n, c in files],
        top=top,
        generics=generics or {},
        qsf=qsf,
        stimuli=stimuli or [],
        duration=duration,
        clock_period=clock,
    )
    started = time.perf_counter()
    result = Simulator().simulate(request)
    return result, time.perf_counter() - started


def run_rust(
    exe: Path,
    tmp: Path,
    files,
    *,
    top=None,
    generics=None,
    qsf=None,
    stimuli=None,
    duration=1000.0,
    clock=10.0,
):
    args = [str(exe), "--root", str(ROOT), "simulate"]
    for index, (name, content) in enumerate(files):
        path = tmp / f"{index}_{Path(name).name}"
        path.write_text(content, encoding="utf-8")
        args += ["--file", str(path)]
    if top:
        args += ["--top", top]
    for key, value in (generics or {}).items():
        args += ["--generic", f"{key}={value}"]
    if qsf:
        qsf_path = tmp / "project.qsf"
        qsf_path.write_text(qsf, encoding="utf-8")
        args += ["--qsf", str(qsf_path)]
    for stim in stimuli or []:
        args += [
            "--stimulus",
            f"{stim.port}={stim.kind}:{stim.value}:{stim.period_cycles}:{stim.pulse_cycles}",
        ]
    args += ["--duration-ns", str(duration), "--clock-period-ns", str(clock)]
    started = time.perf_counter()
    proc = subprocess.run(args, cwd=ROOT, capture_output=True, text=True, timeout=600)
    elapsed = time.perf_counter() - started
    assert proc.stdout.strip(), proc.stderr
    return json.loads(proc.stdout), elapsed


def _norm(value):
    if isinstance(value, bool):
        return int(value)
    if isinstance(value, int):
        return value
    text = str(value)
    if text and all(ch in "01" for ch in text):
        return int(text, 2)
    return text.upper()


def _base(name: str) -> str:
    return str(name).split("[")[0].strip().lower()


def _widths(result):
    out = {}
    for signal in result["waveforms"]["signals"]:
        base = _base(signal["name"])
        width = signal.get("width")
        if base not in out or (width or 0) > (out[base] or 0):
            out[base] = width
    return out


def _final(result):
    return {_base(k): _norm(v) for k, v in (result["waveforms"].get("final") or {}).items()}


def compare(py, rs, label: str) -> None:
    # Python's `top` is the elaborated testbench; the DUT entity is `entity.name`.
    py_top = ((py.get("entity") or {}).get("name") or py.get("top") or "").lower()
    rs_top = (rs.get("top") or "").lower()
    assert py_top == rs_top, f"{label}: top {py_top!r} vs {rs_top!r}"

    py_widths, rs_widths = _widths(py), _widths(rs)
    common = set(py_widths) & set(rs_widths)
    assert common, f"{label}: no common signals {sorted(py_widths)} vs {sorted(rs_widths)}"
    for name in common:
        assert py_widths[name] == rs_widths[name], f"{label}: width mismatch for {name}"

    py_final, rs_final = _final(py), _final(rs)
    for name in set(py_final) & set(rs_final):
        assert py_final[name] == rs_final[name], f"{label}: final mismatch for {name}: {py_final[name]} vs {rs_final[name]}"

    py_image = (py.get("waveforms") or {}).get("boardImage") or {}
    rs_image = rs.get("boardImage") or {}

    py_leds = py_image.get("leds") or []
    rs_leds = [entry.get("final") for entry in rs_image.get("ledDetail") or []]
    n = min(len(py_leds), len(rs_leds))
    assert n > 0, f"{label}: no LED data"
    assert [int(x) for x in py_leds[:n]] == [int(x) for x in rs_leds[:n]], (
        f"{label}: LED states differ: {py_leds[:n]} vs {rs_leds[:n]}"
    )

    py_pov = [1 if float(v) > 0 else 0 for v in py_image.get("pov") or []]
    rs_pov = [1 if float(v) > 0 else 0 for v in rs_image.get("pov") or []]
    if py_pov or rs_pov:
        assert len(py_pov) == len(rs_pov), f"{label}: POV size {len(py_pov)} vs {len(rs_pov)}"
        assert py_pov == rs_pov, f"{label}: active 7-seg cells differ"

    py_bz = (py.get("peripherals") or {}).get("buzzer") or {}
    rs_bz = (rs.get("peripherals") or {}).get("buzzer") or {}
    if not py_bz and not rs_bz:
        return
    py_f, rs_f = float(py_bz.get("frequency") or 0), float(rs_bz.get("frequency") or 0)
    if py_f or rs_f:
        tolerance = max(5.0, py_f * 0.02)
        assert abs(py_f - rs_f) <= tolerance, f"{label}: buzzer {py_f} vs {rs_f}"


def _report(label: str, py_s: float, rs_s: float) -> None:
    print(f"[parity] {label:<22} python={py_s * 1000:8.1f} ms   rust={rs_s * 1000:8.1f} ms")


def _case(exe, tmp, label, files, **kwargs):
    py, py_s = run_python(files, **kwargs)
    rs, rs_s = run_rust(exe, tmp, files, **kwargs)
    _report(label, py_s, rs_s)
    assert py.get("ok"), f"{label}: python failed: {py.get('errors')}"
    assert rs.get("ok"), f"{label}: rust failed: {rs.get('errors')}"
    compare(py, rs, label)


def test_counter(rust_cli, tmp_path):
    files = [("counter.vhd", (ROOT / "examples" / "counter.vhd").read_text(encoding="utf-8"))]
    _case(rust_cli, tmp_path, "counter", files, duration=300.0, clock=10.0)


def test_seven_segment_multiplexed(rust_cli, tmp_path):
    files = [("sevseg_4tube.vhd", (ROOT / "examples" / "sevseg_4tube.vhd").read_text(encoding="utf-8"))]
    # Python's auto-TB drives unbound inputs to 0; pin the key vector so both
    # engines see identical stimulus.
    stimuli = [Stimulus(port="key", kind="constant", value=0)]
    _case(rust_cli, tmp_path, "sevseg_4tube", files, stimuli=stimuli, duration=200_000.0, clock=20.0)


def test_buzzer_tone(rust_cli, tmp_path):
    files = [("buzz1.vhd", (ROOT / "examples" / "buzz1.vhd").read_text(encoding="utf-8"))]
    stimuli = [
        Stimulus(port="btn1", kind="constant", value=0),
        Stimulus(port="btn2", kind="constant", value=0),
    ]
    _case(rust_cli, tmp_path, "buzz1", files, stimuli=stimuli, duration=2_000_000.0, clock=20.0)


def test_vendor_qsf_project(rust_cli, tmp_path):
    base = ROOT / "board" / "vendor" / "examples" / "ckey_led"
    files = [("ckey_led.vhd", (base / "ckey_led_vhdl.vhd").read_text(encoding="utf-8"))]
    # Drop the source-file list: it references the Verilog original, while we
    # upload the VHDL version of the same design.
    qsf = "\n".join(
        line for line in (base / "ckey_led.qsf").read_text(encoding="utf-8").splitlines()
        if "_FILE" not in line
    )
    stimuli = [Stimulus(port="ckey", kind="constant", value=0)]
    _case(rust_cli, tmp_path, "ckey_led+qsf", files, qsf=qsf, stimuli=stimuli, duration=200.0, clock=10.0)


def test_generic_override(rust_cli, tmp_path):
    src = """library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;
entity gen_acc is generic(NSEG: integer := 8);
  port(clk: in std_logic; seg: out std_logic_vector(NSEG-1 downto 0)); end;
architecture rtl of gen_acc is signal c: unsigned(15 downto 0) := (others => '0');
begin
  process(clk) begin if rising_edge(clk) then c <= c + 1; end if; end process;
  seg <= std_logic_vector(c(NSEG-1 downto 0));
end;
"""
    _case(rust_cli, tmp_path, "generic NSEG=12", [("gen_acc.vhd", src)], generics={"NSEG": 12}, duration=300.0, clock=10.0)
