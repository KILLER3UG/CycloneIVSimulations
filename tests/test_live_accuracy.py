"""Live 3D-board accuracy: same logic, different coding styles, same board.

Regression tests for designs that used to break or mis-render in live mode:
generic-width ports, std_ulogic / bit types, an un-pinned active-low reset,
and exact buzzer pitch from edge timestamps.
"""
from __future__ import annotations

import time

import pytest

from backend.device import BOARD
from backend.ghdl_tool import GhdlNotFoundError, GhdlTool
from backend.live_session import build_live_controller
from backend.vhdl_parser import VHDLParser
from backend.waveform import detect_reset, map_board

# active-high a..g patterns -> glyph
GLYPH = {0x3F: "0", 0x06: "1", 0x5B: "2", 0x4F: "3", 0x66: "4", 0x6D: "5",
         0x7D: "6", 0x07: "7", 0x7F: "8", 0x6F: "9", 0x00: " "}


@pytest.fixture(scope="module")
def ghdl_exe():
    try:
        return GhdlTool().executable
    except GhdlNotFoundError as exc:
        pytest.skip(f"GHDL not available: {exc}")


def _run(ghdl_exe, vhdl, frames=12, cycles=50_000, keys=None):
    entity = VHDLParser().parse(vhdl).entities[0]
    bm = map_board(entity)
    reset = detect_reset(entity)
    ctl, _ = build_live_controller(
        ghdl_exe, entity, [(entity.name + ".vhd", vhdl)], bm, BOARD, bm.clock, 20.0,
        reset[0].name if reset else None, 2, reset[1] if reset else True)
    assert ctl.session.start(), ctl.session.start_error
    out = []
    try:
        ctl.assert_reset()
        if keys:
            ctl.apply_channel_state(keys, [False] * 4, False)
        for _ in range(frames):
            seq = ctl.frame_seq
            assert ctl.session.step(cycles)
            deadline = time.time() + 30
            while ctl.frame_seq <= seq and time.time() < deadline:
                time.sleep(0.002)
            out.append(ctl.last_frame)
    finally:
        ctl.session.close()
    return out


def _display(frames):
    """Left-to-right tube glyphs (DIG[3] is the leftmost tube)."""
    coin = [0.0] * 32
    for f in frames:
        for i, v in enumerate((f.get("coin") or [])[:32]):
            coin[i] += v / len(frames)
    text = ""
    for d in (3, 2, 1, 0):
        mask = sum(1 << s for s in range(7) if coin[d * 8 + s] > 30)
        text += GLYPH.get(mask, "?")
    return text


MUX_BODY = """
  process(clk) begin if rising_edge(clk) then cnt <= cnt + 1; end if; end process;
  process(cnt) begin
    case cnt(17 downto 16) is
      when "00" => dig <= "1110"; seg <= "11111001";
      when "01" => dig <= "1101"; seg <= "10100100";
      when "10" => dig <= "1011"; seg <= "10110000";
      when others => dig <= "0111"; seg <= "10011001";
    end case; end process;
end;
"""


def test_generic_width_mux_display(ghdl_exe):
    vhdl = """library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;
entity acc_gen is generic(NDIG: integer := 4; NSEG: integer := 8);
 port(clk: in std_logic; seg: out std_logic_vector(NSEG-1 downto 0);
      dig: out std_logic_vector(NDIG-1 downto 0)); end;
architecture rtl of acc_gen is signal cnt: unsigned(17 downto 0) := (others=>'0'); begin""" + MUX_BODY
    assert _display(_run(ghdl_exe, vhdl, frames=6, cycles=100_000)) == "4321"


def test_std_ulogic_mux_display(ghdl_exe):
    vhdl = """library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;
entity acc_ul is port(clk: in std_ulogic; seg: out std_ulogic_vector(7 downto 0);
 dig: out std_ulogic_vector(3 downto 0)); end;
architecture rtl of acc_ul is signal cnt: unsigned(17 downto 0) := (others=>'0'); begin""" + MUX_BODY
    assert _display(_run(ghdl_exe, vhdl, frames=6, cycles=100_000)) == "4321"


def test_bit_vector_ports_run_live(ghdl_exe):
    vhdl = """entity acc_bit is port(clk: in bit; seg: out bit_vector(7 downto 0);
 dig: out bit_vector(3 downto 0)); end;
architecture rtl of acc_bit is begin seg <= "11111000"; dig <= "0000"; end;"""
    assert _display(_run(ghdl_exe, vhdl, frames=2, cycles=1_000)) == "7777"


def test_unpinned_active_low_reset_is_released(ghdl_exe):
    """`rst_n` without a board pin must idle released, not held in reset."""
    vhdl = """library ieee; use ieee.std_logic_1164.all;
entity acc_rst is port(clk, rst_n: in std_logic; seg: out std_logic_vector(7 downto 0);
 dig: out std_logic_vector(3 downto 0)); end;
architecture rtl of acc_rst is
  signal div: integer range 0 to 24999 := 0; signal pos: integer range 0 to 3 := 0;
begin
  process(clk, rst_n) begin
    if rst_n = '0' then div <= 0; pos <= 0;
    elsif rising_edge(clk) then
      if div = 24999 then div <= 0; pos <= (pos + 1) mod 4; else div <= div + 1; end if;
    end if; end process;
  dig <= "0111" when pos = 0 else "1011" when pos = 1 else "1101" when pos = 2 else "1110";
  seg <= x"90" when pos = 0 else x"C0" when pos = 1 else x"A4" when pos = 2 else x"99";
end;"""
    assert _display(_run(ghdl_exe, vhdl, frames=8, cycles=50_000)) == "9024"


def test_buzzer_edge_timestamps_give_exact_pitch(ghdl_exe):
    vhdl = """library ieee; use ieee.std_logic_1164.all;
entity acc_tone is port(clk: in std_logic; beep: out std_logic); end;
architecture rtl of acc_tone is signal cnt: integer range 0 to 56817 := 0; signal b: std_logic := '0';
begin
  process(clk) begin if rising_edge(clk) then
    if cnt = 56817 then cnt <= 0; b <= not b; else cnt <= cnt + 1; end if; end if; end process;
  beep <= b;   -- 50 MHz / (2 * 56818) = 440.00 Hz
end;"""
    frames = _run(ghdl_exe, vhdl, frames=30, cycles=7_000)
    pts, edges = [], 0
    for f in frames:
        bz = f["buzzer"]
        if bz.get("edges"):
            pts.append((edges + 1, f["timeNs"] - bz["firstAgoNs"]))
            edges += bz["edges"]
            pts.append((edges, f["timeNs"] - bz["lastAgoNs"]))
    assert len(pts) >= 4
    e0, t0 = pts[0]
    e1, t1 = next(p for p in reversed(pts) if p[0] > e0 and (p[0] - e0) % 2 == 0)
    freq = (e1 - e0) / (2 * (t1 - t0) * 1e-9)
    assert abs(freq - 50e6 / (2 * 56818)) < 0.01, freq
