"""Board-reality design-rule checks (backend/practicum_lint.py).

Each check is exercised with a positive case (the classic student mistake)
and a negative case (the textbook-correct fix) so the heuristics stay quiet
on good designs.
"""
from __future__ import annotations

from pathlib import Path

import pytest

from backend.device import BOARD
from backend.practicum_lint import lint_practicum
from backend.vhdl_parser import VHDLParser
from backend.waveform import map_board

ROOT = Path(__file__).resolve().parents[1]

HDR = "library ieee;\nuse ieee.std_logic_1164.all;\nuse ieee.numeric_std.all;\n"


def _lint(src: str, qsf_pins=None, name: str = "design.vhd"):
    design = VHDLParser().parse(src)
    entity = design.entities[0]
    return lint_practicum([(name, src)], entity, map_board(entity, qsf_pins), BOARD)


def _codes(warnings):
    return sorted(w["code"] for w in warnings)


# -- PRAC-SYNC ---------------------------------------------------------------

RAW_KEY = HDR + """
entity raw_key is
    port (clk : in std_logic; key : in std_logic_vector(3 downto 0);
          led : out std_logic_vector(3 downto 0));
end entity;
architecture rtl of raw_key is
    signal cnt : unsigned(3 downto 0) := (others => '0');
begin
    process (clk) begin
        if rising_edge(clk) then
            if key(0) = '0' then          -- raw, asynchronous key
                cnt <= cnt + 1;
            end if;
        end if;
    end process;
    led <= std_logic_vector(cnt);
end architecture;
"""

SYNCED_KEY = HDR + """
entity synced_key is
    port (clk : in std_logic; key : in std_logic_vector(3 downto 0);
          led : out std_logic_vector(3 downto 0));
end entity;
architecture rtl of synced_key is
    signal s1, s2 : std_logic_vector(3 downto 0) := (others => '1');
    signal cnt : unsigned(3 downto 0) := (others => '0');
begin
    process (clk) begin
        if rising_edge(clk) then
            s1 <= key;                    -- synchronizer stage 1
            s2 <= s1;                     -- synchronizer stage 2
            if s2(0) = '0' then
                cnt <= cnt + 1;
            end if;
        end if;
    end process;
    led <= std_logic_vector(cnt);
end architecture;
"""

DERIVED_COMB = HDR + """
entity via_comb is
    port (clk, btn1, btn2 : in std_logic; q : out std_logic);
end entity;
architecture rtl of via_comb is
    signal any_btn : std_logic;
    signal r : std_logic := '0';
begin
    any_btn <= (not btn1) or (not btn2);
    process (clk) begin
        if rising_edge(clk) then
            if any_btn = '1' then r <= not r; end if;
        end if;
    end process;
    q <= r;
end architecture;
"""

PURE_COMB = HDR + """
entity pure_comb is
    port (key : in std_logic_vector(3 downto 0); led : out std_logic_vector(3 downto 0));
end entity;
architecture rtl of pure_comb is
begin
    led <= "0000" when key = "0111" else key;
end architecture;
"""


def test_raw_key_in_clocked_logic_is_flagged():
    warnings = _lint(RAW_KEY)
    assert _codes(warnings) == ["PRAC-SYNC"]
    assert warnings[0]["line"] == 14  # the `if key(0) = '0'` line
    assert "key" in warnings[0]["message"]


def test_two_flop_synchronizer_is_accepted():
    assert _lint(SYNCED_KEY) == []


def test_input_through_concurrent_logic_is_traced():
    warnings = _lint(DERIVED_COMB)
    assert _codes(warnings) == ["PRAC-SYNC"]
    assert "btn1, btn2" in warnings[0]["message"]


def test_purely_combinational_key_logic_is_not_flagged():
    assert _lint(PURE_COMB) == []


# -- PRAC-CLK ----------------------------------------------------------------

RIPPLE = HDR + """
entity ripple is
    port (clk : in std_logic; led : out std_logic);
end entity;
architecture rtl of ripple is
    signal div : unsigned(3 downto 0) := (others => '0');
    signal slow_clk : std_logic := '0';
    signal r : std_logic := '0';
begin
    process (clk) begin
        if rising_edge(clk) then
            div <= div + 1;
            if div = 0 then slow_clk <= not slow_clk; end if;
        end if;
    end process;
    process (slow_clk) begin
        if rising_edge(slow_clk) then
            r <= not r;
        end if;
    end process;
    led <= r;
end architecture;
"""

PORTMAP_CLOCK = HDR + """
entity child is
    port (clk : in std_logic; q : out std_logic);
end entity;
architecture rtl of child is
    signal r : std_logic := '0';
begin
    process (clk) begin
        if rising_edge(clk) then r <= not r; end if;
    end process;
    q <= r;
end architecture;

library ieee;
use ieee.std_logic_1164.all;
entity parent is
    port (clk : in std_logic; led : out std_logic);
end entity;
architecture rtl of parent is
    signal clk_div : std_logic := '0';
begin
    process (clk) begin
        if rising_edge(clk) then clk_div <= not clk_div; end if;
    end process;
    u0 : entity work.child port map (clk => clk_div, q => led);
end architecture;
"""

FUNC_IN_DECLS = HDR + """
entity with_func is
    port (clk : in std_logic; sw : in std_logic_vector(3 downto 0);
          seg : out std_logic_vector(6 downto 0));
end entity;
architecture rtl of with_func is
    function dec(x : std_logic_vector(3 downto 0)) return std_logic_vector is
        variable p : std_logic_vector(6 downto 0);
    begin
        case x is
            when "0000" => p := "1000000";
            when others => p := "1111111";
        end case;
        if x = "1111" then p := "0000000"; end if;
        return p;
    end function;
    signal s1, s2 : std_logic_vector(3 downto 0) := (others => '0');
begin
    process (clk) begin
        if rising_edge(clk) then
            s1 <= sw;
            s2 <= s1;
        end if;
    end process;
    seg <= dec(s2);
end architecture;
"""


def test_logic_generated_clock_is_flagged():
    warnings = _lint(RIPPLE)
    assert _codes(warnings) == ["PRAC-CLK"]
    assert "slow_clk" in warnings[0]["message"]
    assert warnings[0]["line"] == 20  # if rising_edge(slow_clk)


def test_derived_clock_into_submodule_port_map_is_flagged():
    design = VHDLParser().parse(PORTMAP_CLOCK)
    parent = next(e for e in design.entities if e.name == "parent")
    warnings = lint_practicum([("design.vhd", PORTMAP_CLOCK)], parent, map_board(parent), BOARD)
    assert _codes(warnings) == ["PRAC-CLK"]
    assert "clk_div" in warnings[0]["message"]


def test_function_body_in_declarative_region_does_not_confuse_the_scanner():
    assert _lint(FUNC_IN_DECLS) == []


# -- PRAC-RST ----------------------------------------------------------------

def test_active_high_reset_on_board_reset_key_is_flagged():
    src = (ROOT / "examples" / "counter.vhd").read_text(encoding="utf-8")
    warnings = _lint(src, name="counter.vhd")
    assert _codes(warnings) == ["PRAC-RST"]
    assert "PIN_25" in warnings[0]["message"]


def test_active_low_reset_on_board_reset_key_is_accepted():
    src = (ROOT / "examples" / "counter.vhd").read_text(encoding="utf-8")
    src = src.replace("reset = '1'", "reset = '0'")
    assert _lint(src, name="counter.vhd") == []


def test_active_high_reset_on_a_non_board_pin_is_not_flagged():
    src = (ROOT / "examples" / "counter.vhd").read_text(encoding="utf-8")
    # Pin Planner put reset on a header GPIO (PIN_24): polarity is the user's choice.
    warnings = _lint(src, qsf_pins={"reset": ["PIN_24"], "clk": ["PIN_23"]}, name="counter.vhd")
    assert "PRAC-RST" not in _codes(warnings)


# -- the bundled examples ------------------------------------------------------

@pytest.mark.parametrize("name,expected", [
    ("buzz1.vhd", ["PRAC-SYNC"]),
    ("buzzb.vhd", ["PRAC-SYNC"]),
    ("sevseg_keys.vhd", []),
    ("sevseg_4tube.vhd", []),
    ("seven_segment.vhd", []),
    ("a22_demo.vhd", []),
])
def test_bundled_examples(name, expected):
    src = (ROOT / "examples" / name).read_text(encoding="utf-8")
    assert _codes(_lint(src, name=name)) == expected


def test_buzzb_lists_every_unsynchronized_key():
    src = (ROOT / "examples" / "buzzb.vhd").read_text(encoding="utf-8")
    msg = _lint(src, name="buzzb.vhd")[0]["message"]
    assert "btn1, btn2, btn3, btn4" in msg
