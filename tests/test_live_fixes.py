"""Step 0 lock-in: regression tests for the four live-simulation fixes.

These tests are PERMANENT: they pin the exact behaviours that the live-sim
repair introduced so no later refactor can silently regress them.

1. Frame wiring: ``build_live_controller``/``LiveController`` accept
   ``on_frame``/``on_exit`` and fan every decoded frame out to the caller;
   the WebSocket pump normalizes telemetry frames to ``type: "live_frame"``.
2. 32-bit VHDL timestamp overflow: the wrapper emits timestamps as
   ``(seconds, ns-within-second)`` and the Python reader reassembles them, so
   live sessions step cleanly past 2^31 ns (~2.15 s) where
   ``integer(now / 1 ns)`` used to abort GHDL.
3. Pace-loop backpressure: the pace loop only queues the next ``T`` step once
   the previous frame has been produced (``live.frame_seq >= steps``), so the
   GHDL stdin pipe never fills and the asyncio event loop never stalls.
4. Empty Pin Planner ``strictPins`` gating: with no assignments the backend
   keeps its name-based auto alias mapping (buzzerb->PIN_110, btn1->PIN_88...);
   ``strictPins=True`` applies ONLY explicit assignments.
"""
from __future__ import annotations

import json
import threading
import time

import pytest
from fastapi.testclient import TestClient

from backend import live_session as live_session_mod
from backend.ghdl_tool import GhdlNotFoundError, GhdlTool
from backend.live_session import LiveController, build_live_controller
from backend.live_wrapper import build_live_wrapper
from backend.server import app
from backend.vhdl_parser import VHDLParser
from backend.waveform import map_board

# The real user design from the adversarial matrix: scalar ports btn1..btn4
# and buzzerb — the exact names the empty-Pin-Planner fix must keep mapped.
BUZZB_VHDL = """
library IEEE;
use IEEE.STD_LOGIC_1164.ALL;
use IEEE.NUMERIC_STD.ALL;
entity buzzb is
    Port ( clk     : in  STD_LOGIC;
           btn1    : in  STD_LOGIC;
           btn2    : in  STD_LOGIC;
           btn3    : in  STD_LOGIC;
           btn4    : in  STD_LOGIC;
           buzzerb : out STD_LOGIC );
end buzzb;
architecture tingog of buzzb is
begin
  buzzerb <= not btn1;
end architecture;
"""

COUNTER_VHDL = """
library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;
entity fix_counter is
  port (clk : in std_logic; reset : in std_logic; led : out std_logic_vector(7 downto 0));
end entity;
architecture rtl of fix_counter is
  signal cnt : unsigned(7 downto 0) := (others => '0');
begin
  process (clk, reset)
  begin
    if reset = '1' then
      cnt <= (others => '0');
    elsif rising_edge(clk) then
      cnt <= cnt + 1;
    end if;
  end process;
  led <= std_logic_vector(cnt);
end architecture;
"""


@pytest.fixture(scope="module")
def ghdl_exe():
    try:
        return GhdlTool().executable
    except GhdlNotFoundError as exc:
        pytest.skip(f"GHDL not available: {exc}")


@pytest.fixture(scope="module")
def client():
    try:
        GhdlTool()
    except GhdlNotFoundError as exc:
        pytest.skip(f"GHDL not available: {exc}")
    with TestClient(app) as test_client:
        yield test_client


# ---------------------------------------------------------------------------
# Fix 2: overflow-free timestamps
# ---------------------------------------------------------------------------

def test_parse_time_ns_split_form():
    parse = live_session_mod._parse_time_ns
    assert parse("2 500000000") == 2.5e9
    assert parse("0 0") == 0.0
    assert parse("4 1") == 4e9 + 1.0


def test_parse_time_ns_legacy_single_number():
    parse = live_session_mod._parse_time_ns
    assert parse("12345") == 12345.0
    assert parse("") == 0.0
    assert parse("not-a-number") == 0.0


def test_wrapper_emits_overflow_safe_timestamps(ghdl_exe):
    entity = VHDLParser().parse(COUNTER_VHDL).entities[0]
    wrapper = build_live_wrapper(entity, "clk", 10.0)
    vhdl = wrapper["vhdl"]
    assert "constant ONE_S" in vhdl and "constant ONE_NS" in vhdl
    # The F line must write the SPLIT timestamp, never a bare integer(now/1ns).
    assert "integer(now / ONE_S)" in vhdl
    assert "integer((now mod ONE_S) / ONE_NS)" in vhdl
    assert "integer(now / 1 ns)" not in vhdl


def test_live_steps_past_2pow31_ns_without_abort(ghdl_exe):
    """The killer scenario: simulated time crosses 2^31 ns (~2.147 s) and the
    session must keep stepping with exact nanosecond timestamps, no GHDL
    overflow abort."""
    entity = VHDLParser().parse(COUNTER_VHDL).entities[0]
    # 1 µs clock period: 3.3M cycles = 3.3e9 ns, safely past 2^31 ns.
    controller, _ = build_live_controller(
        ghdl_exe, entity, [("fix_counter.vhd", COUNTER_VHDL)], map_board(entity),
        {"resetPin": "PIN_25", "resetActiveLow": True},
        "clk", 1000.0, "reset", 2, True)
    try:
        assert controller.session.start(), controller.session.start_error
        controller.assert_reset()
        deadline = time.time() + 15.0
        while controller.frame_seq < 1 and time.time() < deadline:
            time.sleep(0.01)
        assert controller.frame_seq >= 1, "no frame after reset"

        # resetCycles=2 steps 2 clocks of 1000 ns before the design runs.
        sim_ns = 2 * 1000.0
        total = 0
        for _ in range(3):
            seq = controller.frame_seq
            assert controller.session.step(1_100_000)
            deadline = time.time() + 20.0
            while controller.frame_seq < seq + 1 and time.time() < deadline:
                time.sleep(0.01)
            assert controller.frame_seq >= seq + 1, "frame missing after 1.1M-cycle step"
            total += 1_100_000
            sim_ns += 1_100_000 * 1000.0
            frame = controller.last_frame
            # Exact reassembly: 3.3M cycles at 1000 ns == 3.3e9 ns.
            assert frame["timeNs"] == pytest.approx(sim_ns, rel=1e-9), frame["timeNs"]

        assert controller.session.alive, "session died crossing 2^31 ns"
        assert controller.session.reader_error is None, controller.session.reader_error
        assert controller.session.sim_time_ns > 2.5e9
        log_text = json.dumps(controller.last_frame.get("log", []))
        assert "overflow" not in log_text.lower()
    finally:
        controller.session.close()


# ---------------------------------------------------------------------------
# Fix 1: on_frame / on_exit wiring
# ---------------------------------------------------------------------------

def test_controller_forwards_frames_to_on_frame(ghdl_exe):
    entity = VHDLParser().parse(COUNTER_VHDL).entities[0]
    seen: list = []
    exits: list = []
    controller, _ = build_live_controller(
        ghdl_exe, entity, [("fix_counter.vhd", COUNTER_VHDL)], map_board(entity),
        {"resetPin": "PIN_25", "resetActiveLow": True},
        "clk", 10.0, "reset", 2, True,
        on_frame=seen.append, on_exit=lambda reason: exits.append(reason))
    try:
        assert controller.session.start(), controller.session.start_error
        controller.assert_reset()
        # Two explicit steps after the reset frame: every completed step must
        # reach the outer on_frame callback.
        for _ in range(2):
            seq_target = len(seen) + 1
            assert controller.session.step(10)
            deadline = time.time() + 10.0
            while len(seen) < seq_target and time.time() < deadline:
                time.sleep(0.01)
        assert len(seen) >= 3, "on_frame callback did not fire for every step"
        for frame in seen:
            assert frame.get("type") == "frame"  # internal telemetry marker
            assert "timeNs" in frame and "values" in frame
        # The controller's own bookkeeping still sees the same frames.
        assert controller.frame_seq >= 3
        assert controller.last_frame is seen[-1]
        assert exits == [], exits  # still running
    finally:
        controller.session.close()
    # After close, the reader loop ends and on_exit must have fired.
    deadline = time.time() + 5.0
    while not exits and time.time() < deadline:
        time.sleep(0.01)
    assert exits, "on_exit callback never fired after close"


def test_ws_live_frames_normalized_and_pace_responsive(client):
    """End-to-end over the WebSocket: live_start streams frames typed
    ``live_frame`` and the pace loop keeps the control channel responsive
    (backpressure never stalls the event loop)."""
    with client.websocket_connect("/ws") as ws:
        hello = ws.receive_json()
        assert hello["type"] == "hello"

        ws.send_text(json.dumps({
            "type": "live_start",
            "vhdl": COUNTER_VHDL,
            "top": "fix_counter",
            "clockPeriod": 10.0,
            "resetCycles": 2,
        }))
        while True:
            msg = ws.receive_json()
            if msg["type"] == "live_ready":
                break
            assert msg["type"] == "live_error", msg  # fail loudly, never hang

        ws.send_text(json.dumps({"type": "live_pace", "pace": "max"}))
        frames = []
        while len(frames) < 8:
            msg = ws.receive_json()
            if msg["type"] == "live_frame":
                frames.append(msg)
        # Every streamed telemetry frame carries the public type.
        assert all(f.get("type") == "live_frame" for f in frames)
        times = [f["timeNs"] for f in frames]
        assert times == sorted(times), times  # sim time advances monotonically
        assert len(set(times)) == len(times), times  # no duplicate frames

        # Responsiveness probe: while (or after) streaming, a control message
        # still gets its reply promptly — proof the event loop is not blocked
        # on GHDL's stdin pipe.
        ws.send_text(json.dumps({"type": "live_pace", "pace": "single"}))
        while True:
            msg = ws.receive_json()
            if msg["type"] == "live_pace":
                assert msg["pace"] == "single"
                break

        ws.send_text(json.dumps({"type": "live_stop"}))
        while True:
            msg = ws.receive_json()
            if msg["type"] == "live_stopped":
                break


def test_ws_notifies_client_when_ghdl_exits(client):
    """If GHDL dies on its own, the server must push live_stopped (with the
    reader error detail) instead of going silent."""
    with client.websocket_connect("/ws") as ws:
        assert ws.receive_json()["type"] == "hello"
        ws.send_text(json.dumps({
            "type": "live_start",
            "vhdl": COUNTER_VHDL,
            "top": "fix_counter",
            "clockPeriod": 10.0,
            "resetCycles": 2,
        }))
        while True:
            msg = ws.receive_json()
            if msg["type"] == "live_ready":
                break
            assert msg["type"] == "live_error", msg

        # The registry holds every live session; the newest one is ours.
        session = live_session_mod._SESSIONS[-1]
        assert session.alive
        session.proc.kill()  # simulate a GHDL crash mid-session

        while True:
            msg = ws.receive_json()
            if msg["type"] == "live_stopped":
                break


# ---------------------------------------------------------------------------
# Fix 4: strictPins gating semantics (empty vs. populated Pin Planner)
# ---------------------------------------------------------------------------

def test_empty_pin_planner_keeps_auto_alias_pins():
    """strictPins=False (empty Pin Planner) must keep the name-based alias
    resolver active: buzzerb -> PIN_110, btn1..4 -> KEY1..4 pins."""
    entity = VHDLParser().parse(BUZZB_VHDL).entities[0]
    board_map = map_board(entity, qsf_pins=None, strict_pins=False)
    assert board_map.pins.get("buzzerb") == ["PIN_110"], board_map.pins
    assert board_map.pins.get("btn1") == ["PIN_88"], board_map.pins
    assert board_map.pins.get("btn2") == ["PIN_89"], board_map.pins
    assert board_map.pins.get("btn3") == ["PIN_90"], board_map.pins
    assert board_map.pins.get("btn4") == ["PIN_91"], board_map.pins
    assert board_map.pins.get("clk"), board_map.pins  # clock auto-detected


def test_strict_pins_applies_only_explicit_assignments():
    """strictPins=True with NO assignments maps nothing (this is exactly why
    the frontend must not send it for an empty planner), and with explicit
    QSF assignments it applies them without name-based leakage."""
    entity = VHDLParser().parse(BUZZB_VHDL).entities[0]
    empty = map_board(entity, qsf_pins=None, strict_pins=True)
    assert "buzzerb" not in empty.pins
    assert "btn1" not in empty.pins

    explicit = map_board(entity, qsf_pins={"buzzerb": ["PIN_110"]}, strict_pins=True)
    assert explicit.pins.get("buzzerb") == ["PIN_110"]
    assert "btn1" not in explicit.pins  # unassigned ports stay unmapped


def test_simulate_rest_honours_strict_pins_flag(client):
    """The REST path parses strictPins and keeps the auto alias map when it
    is false (the payload the frontend sends for an empty Pin Planner)."""
    auto = client.post("/api/simulate", json={
        "vhdl": BUZZB_VHDL, "duration": 100, "strictPins": False})
    assert auto.status_code == 200, auto.text
    pins = auto.json()["board"]["pins"]
    assert pins.get("buzzerb") == ["PIN_110"], pins
    assert pins.get("btn1") == ["PIN_88"], pins

    strict = client.post("/api/simulate", json={
        "vhdl": BUZZB_VHDL, "duration": 100, "strictPins": True})
    assert strict.status_code == 200, strict.text
    strict_pins = strict.json()["board"]["pins"]
    assert "buzzerb" not in strict_pins, strict_pins


def test_simulate_header_only_qsf_keeps_auto_alias(client):
    """A fresh Pin Planner still sends a header-only QSF body; with
    strictPins=false the auto alias map must survive it untouched."""
    header_qsf = (
        "# Generated by Cyclone IV Studio Pin Planner\n"
        'set_global_assignment -name FAMILY "Cyclone IV E"\n'
        "set_global_assignment -name DEVICE EP4CE6E22C8\n"
        "set_global_assignment -name TOP_LEVEL_ENTITY buzzb\n"
        "\n"
    )
    response = client.post("/api/simulate", json={
        "vhdl": BUZZB_VHDL, "duration": 100, "qsf": header_qsf, "strictPins": False})
    assert response.status_code == 200, response.text
    pins = response.json()["board"]["pins"]
    assert pins.get("buzzerb") == ["PIN_110"], pins
    assert pins.get("btn4") == ["PIN_91"], pins


# ---------------------------------------------------------------------------
# Fix 5: RZ-EasyFPGA A2.2 physical accuracy (combinational live, QSF pins,
#        50 MHz default, pin-order-aware 7-seg coincidence, non-shared SW)
# ---------------------------------------------------------------------------

COMB_AND_VHDL = """
library ieee;
use ieee.std_logic_1164.all;
entity my_and_comb is
  port (
    s1   : in  std_logic;
    s2   : in  std_logic;
    led1 : out std_logic
  );
end entity;
architecture rtl of my_and_comb is
begin
  -- Active-low board: pressing BOTH keys (s1='0' and s2='0') lights led1 ('0')
  led1 <= s1 or s2;
end architecture;
"""

MSB_FIRST_SEVSEG_VHDL = """
library ieee;
use ieee.std_logic_1164.all;
entity msb_sevseg is
  port (
    clk       : in  std_logic;
    seven_seg : out std_logic_vector(6 downto 0);
    dtube     : out std_logic_vector(3 downto 0)
  );
end entity;
architecture rtl of msb_sevseg is
begin
  -- MSB-first (a..g): only bit 6 ('a') is active-low '0'; only dtube(0) (DIG0) is '0'
  seven_seg <= "0111111";
  dtube     <= "1110";
end architecture;
"""


def test_ws_combinational_live_mode_and_50mhz_default(client):
    """Clockless combinational designs (like RZ-EasyFPGA my_and / Deeds-DcS)
    must run in live mode and update immediately on key/DIP presses, with
    default 20 ns (50 MHz) clock period and QSF Pin Planner honouring."""
    qsf = (
        "set_location_assignment PIN_88 -to s1\n"
        "set_location_assignment PIN_89 -to s2\n"
        "set_location_assignment PIN_87 -to led1\n"
    )
    with client.websocket_connect("/ws") as ws:
        assert ws.receive_json()["type"] == "hello"
        ws.send_text(json.dumps({
            "type": "live_start",
            "vhdl": COMB_AND_VHDL,
            "top": "my_and_comb",
            "qsf": qsf,
            "strictPins": True,
        }))
        ready = None
        first_frame = None
        while ready is None or first_frame is None:
            msg = ws.receive_json()
            assert msg["type"] != "live_error", msg
            if msg["type"] == "live_ready":
                ready = msg
            elif msg["type"] == "live_frame":
                first_frame = msg

        assert ready["combinational"] is True
        assert ready["clockPort"] is None
        assert ready["clockPeriodNs"] == pytest.approx(20.0)
        assert ready["board"]["pins"]["led1"] == ["PIN_87"]
        # Released keys -> s1='1', s2='1' -> led1='1' (active-low LED OFF)
        assert first_frame["values"]["led1"] == 1

        # Press both KEY1 + KEY2 -> s1='0', s2='0' -> led1='0' (active-low LED ON)
        ws.send_text(json.dumps({
            "type": "live_input",
            "keys": [True, True, False, False],
            "dip": [False, False, False, False],
            "reset": False,
        }))
        frame = ws.receive_json()
        while frame["type"] != "live_frame":
            frame = ws.receive_json()
        assert frame["values"]["led1"] == 0, frame
        assert frame["duty"]["led1"] == [0], frame

        ws.send_text(json.dumps({"type": "live_stop"}))


def test_live_sevseg_coincidence_honours_pin_bit_order(ghdl_exe):
    """MSB-first seven_seg(6 downto 0) mapped with bit 6 -> PIN_128 (SEG0 = a)
    must light physical cell (DIG0, SEG0) = coin[0], not coin[6]."""
    from backend.qsf_parser import parse_qsf
    from backend.device import BOARD

    qsf = (
        "set_location_assignment PIN_23  -to clk\n"
        "set_location_assignment PIN_128 -to seven_seg[6]\n"
        "set_location_assignment PIN_121 -to seven_seg[5]\n"
        "set_location_assignment PIN_125 -to seven_seg[4]\n"
        "set_location_assignment PIN_129 -to seven_seg[3]\n"
        "set_location_assignment PIN_132 -to seven_seg[2]\n"
        "set_location_assignment PIN_126 -to seven_seg[1]\n"
        "set_location_assignment PIN_124 -to seven_seg[0]\n"
        "set_location_assignment PIN_133 -to dtube[0]\n"
        "set_location_assignment PIN_135 -to dtube[1]\n"
        "set_location_assignment PIN_136 -to dtube[2]\n"
        "set_location_assignment PIN_137 -to dtube[3]\n"
    )
    parsed = parse_qsf(qsf)
    entity = VHDLParser().parse(MSB_FIRST_SEVSEG_VHDL).entities[0]
    bmap = map_board(entity, parsed.pins, strict_pins=True, bit_pins=parsed.bit_pins)
    controller, _ = build_live_controller(
        ghdl_exe, entity, [("msb_sevseg.vhd", MSB_FIRST_SEVSEG_VHDL)], bmap,
        BOARD, "clk", 20.0, None, 0, True,
    )
    try:
        assert controller.session.start(), controller.session.start_error
        seq = controller.frame_seq
        assert controller.session.step(8)
        deadline = time.time() + 10.0
        while controller.frame_seq < seq + 1 and time.time() < deadline:
            time.sleep(0.01)
        frame = controller.last_frame
        coin = frame.get("coin") or []
        assert len(coin) == 32, coin
        # Only DIG0 (tube 0) segment a (SEG0 = index 0) is active!
        assert coin[0] == 1000, coin[:8]
        assert sum(coin[1:]) == 0, coin
    finally:
        controller.session.close()


def test_non_shared_active_low_switch_polarity():
    """On boards where switches do not share KEY pins, an active-low switch
    flipped ON must drive pin level '0' (and OFF -> '1')."""
    vhdl = (
        "library ieee;\nuse ieee.std_logic_1164.all;\n"
        "entity sw_only is port (clk : in std_logic; sw : in std_logic; led : out std_logic); end entity;\n"
        "architecture rtl of sw_only is begin led <= sw; end architecture;\n"
    )
    entity = VHDLParser().parse(vhdl).entities[0]
    bmap = map_board(entity, qsf_pins={"sw": ["PIN_50"], "led": ["PIN_87"]}, strict_pins=True)
    profile = {
        "buttons": {"pins": ["PIN_88"], "activeLow": True},
        "switches": {"pins": ["PIN_50"], "activeLow": True, "sharedWithButtons": False},
        "resetPin": "PIN_25",
    }
    ctrl = LiveController(
        "ghdl", entity, [("sw_only.vhd", vhdl)], bmap, profile,
        "clk", 20.0, None, 0, True,
    )
    ctrl.state["dip"] = [False]
    assert ctrl._channel_levels()["sw"] == [1]
    ctrl.state["dip"] = [True]
    assert ctrl._channel_levels()["sw"] == [0]


def test_uppercase_std_logic_vector_parses_width_and_runs_live(ghdl_exe):
    """Uppercase STD_LOGIC_VECTOR(3 downto 0) must resolve width=4 (not None)
    so both batch testbench and live wrapper work on Quartus-style VHDL."""
    from backend.device import BOARD

    vhdl = (
        "library IEEE;\nuse IEEE.STD_LOGIC_1164.ALL;\n"
        "entity upper_vec is\n"
        "  Port (Y : in STD_LOGIC_VECTOR(3 downto 0); LED : out STD_LOGIC_VECTOR(3 downto 0));\n"
        "end upper_vec;\n"
        "architecture rtl of upper_vec is begin LED <= Y; end rtl;\n"
    )
    ent = VHDLParser().parse(vhdl).entities[0]
    assert ent.ports[0].width == 4 and ent.ports[1].width == 4
    bmap = map_board(
        ent,
        qsf_pins={"Y": ["PIN_88", "PIN_89", "PIN_90", "PIN_91"],
                  "LED": ["PIN_87", "PIN_86", "PIN_85", "PIN_84"]},
        strict_pins=True,
    )
    ctrl, _ = build_live_controller(
        ghdl_exe, ent, [("upper_vec.vhd", vhdl)], bmap, BOARD, None, 20.0, None, 0, True,
    )
    try:
        assert ctrl.session.start(), ctrl.session.start_error
        ctrl.assert_reset()
        deadline = time.time() + 5.0
        while ctrl.frame_seq < 1 and time.time() < deadline:
            time.sleep(0.01)
        # All keys released -> Y = "1111" (15) -> LED = 15 (all active-low LEDs off)
        assert ctrl.last_frame["values"]["LED"] == 15
        seq = ctrl.frame_seq
        ctrl.apply_channel_state([True, False, False, True], [False]*4, False)
        deadline = time.time() + 5.0
        while ctrl.frame_seq < seq + 1 and time.time() < deadline:
            time.sleep(0.01)
        # KEY1 + KEY4 pressed -> Y = "0110" (6) -> LED = 6
        assert ctrl.last_frame["values"]["LED"] == 6
    finally:
        ctrl.session.close()


def test_synopsys_std_logic_unsigned_compiles_and_runs_live(ghdl_exe):
    """Designs using legacy IEEE.STD_LOGIC_UNSIGNED.ALL auto-enable -fsynopsys
    in both batch and live GHDL flows."""
    from backend.device import BOARD

    vhdl = (
        "library IEEE;\nuse IEEE.STD_LOGIC_1164.ALL;\nuse IEEE.STD_LOGIC_UNSIGNED.ALL;\n"
        "entity syn_cnt is\n"
        "  port (clk : in std_logic; q : out std_logic_vector(3 downto 0));\n"
        "end entity;\n"
        "architecture rtl of syn_cnt is\n"
        "  signal r : std_logic_vector(3 downto 0) := (others => '0');\n"
        "begin\n"
        "  process(clk) begin\n"
        "    if rising_edge(clk) then r <= r + 1; end if;\n"
        "  end process;\n"
        "  q <= r;\n"
        "end architecture;\n"
    )
    ent = VHDLParser().parse(vhdl).entities[0]
    ctrl, _ = build_live_controller(
        ghdl_exe, ent, [("syn_cnt.vhd", vhdl)], map_board(ent), BOARD, "clk", 20.0, None, 0, True,
    )
    try:
        assert ctrl.session.start(), ctrl.session.start_error
        seq = ctrl.frame_seq
        assert ctrl.session.step(5)
        deadline = time.time() + 5.0
        while ctrl.frame_seq < seq + 1 and time.time() < deadline:
            time.sleep(0.01)
        assert ctrl.last_frame["values"]["q"] == 5
    finally:
        ctrl.session.close()


def test_generic_vector_range_parses_and_runs_live(ghdl_exe):
    """Generic expressions like `WIDTH - 1 downto 0` must not falsely parse as
    `1 downto 0`, and live_wrapper must resolve them from entity generic defaults."""
    from backend.device import BOARD

    vhdl = (
        "library IEEE;\nuse IEEE.STD_LOGIC_1164.ALL;\n"
        "entity gen_reg is\n"
        "  generic (WIDTH : integer := 8);\n"
        "  port (clk : in std_logic; d : in std_logic_vector(WIDTH - 1 downto 0);"
        "        q : out std_logic_vector(WIDTH - 1 downto 0));\n"
        "end entity;\n"
        "architecture rtl of gen_reg is\n"
        "  signal r : std_logic_vector(WIDTH - 1 downto 0) := (others => '0');\n"
        "begin\n"
        "  process(clk) begin\n"
        "    if rising_edge(clk) then r <= d; end if;\n"
        "  end process;\n"
        "  q <= r;\n"
        "end architecture;\n"
    )
    ent = VHDLParser().parse(vhdl).entities[0]
    d_port = next(p for p in ent.ports if p.name == "d")
    # Resolved from the generic default (never the false `1 downto 0`).
    assert (d_port.left, d_port.right, d_port.width) == (7, 0, 8)
    ctrl, _ = build_live_controller(
        ghdl_exe, ent, [("gen_reg.vhd", vhdl)], map_board(ent), BOARD, "clk", 20.0, None, 0, True,
    )
    try:
        assert ctrl.wrapper["widths"]["q"] == 8
        assert ctrl.session.start(), ctrl.session.start_error
        seq = ctrl.frame_seq
        assert ctrl.session.step(4)
        deadline = time.time() + 5.0
        while ctrl.frame_seq < seq + 1 and time.time() < deadline:
            time.sleep(0.01)
        assert ctrl.last_frame["values"]["q"] == 0
    finally:
        ctrl.session.close()


# ---------------------------------------------------------------------------
# Wave 3: 7-seg scanHz + ghosting, active-region VGA, HY57V641620 SDRAM,
#         and low-latency adaptive stepping
# ---------------------------------------------------------------------------

def test_live_sevseg_scan_rate_and_unblanked_ghosting(ghdl_exe):
    """Unblanked simultaneous DIG+SEG switching emits non-zero ghost telemetry
    and accurate scanHz; blanked switching keeps ghost counts at zero."""
    from backend.device import BOARD

    unblanked_vhdl = """
library ieee;
use ieee.std_logic_1164.all;
entity ghost_mux is
  port (clk : in std_logic; seg : out std_logic_vector(7 downto 0); dig : out std_logic_vector(3 downto 0));
end entity;
architecture rtl of ghost_mux is
  signal phase : integer range 0 to 1 := 0;
begin
  process(clk) begin
    if rising_edge(clk) then
      phase <= 1 - phase;
      if phase = 0 then
        dig <= "1110"; -- DIG0 active
        seg <= "11111110"; -- seg a
      else
        dig <= "1101"; -- DIG1 active simultaneously with seg change (no blank!)
        seg <= "11111101"; -- seg b
      end if;
    end if;
  end process;
end architecture;
"""
    blanked_vhdl = """
library ieee;
use ieee.std_logic_1164.all;
entity clean_mux is
  port (clk : in std_logic; seg : out std_logic_vector(7 downto 0); dig : out std_logic_vector(3 downto 0));
end entity;
architecture rtl of clean_mux is
  signal st : integer range 0 to 3 := 0;
begin
  process(clk) begin
    if rising_edge(clk) then
      st <= (st + 1) mod 4;
      case st is
        when 0 => dig <= "1110"; seg <= "11111110";
        when 1 => dig <= "1111"; seg <= "11111110"; -- dead-time blank
        when 2 => dig <= "1101"; seg <= "11111101";
        when others => dig <= "1111"; seg <= "11111101";
      end case;
    end if;
  end process;
end architecture;
"""
    for src, expect_ghost in ((unblanked_vhdl, True), (blanked_vhdl, False)):
        ent = VHDLParser().parse(src).entities[0]
        ctrl, _ = build_live_controller(
            ghdl_exe, ent, [(f"{ent.name}.vhd", src)], map_board(ent),
            BOARD, "clk", 20.0, None, 0, True,
        )
        try:
            assert ctrl.session.start(), ctrl.session.start_error
            seq = ctrl.frame_seq
            assert ctrl.session.step(40)
            deadline = time.time() + 10.0
            while ctrl.frame_seq < seq + 1 and time.time() < deadline:
                time.sleep(0.01)
            frame = ctrl.last_frame
            assert frame["scanHz"] > 0, frame
            assert len(frame.get("instSeg") or []) == 32
            ghost_total = sum(frame.get("ghost") or [])
            if expect_ghost:
                assert ghost_total > 0, f"expected unblanked ghosting, got {frame}"
            else:
                assert ghost_total == 0, f"expected clean blanked mux, got {frame}"
        finally:
            ctrl.session.close()


def test_live_vga_active_region_sampling(ghdl_exe):
    """VGA lines whose RGB is black during HSYNC + back porch (like 640x480)
    must still produce non-zero packed active-region pixel data."""
    from backend.device import BOARD

    vga_vhdl = """
library ieee;
use ieee.std_logic_1164.all;
entity vga_porch is
  port (
    clk       : in  std_logic;
    vga_hsync : out std_logic;
    vga_vsync : out std_logic;
    vga_r     : out std_logic;
    vga_g     : out std_logic;
    vga_b     : out std_logic
  );
end entity;
architecture rtl of vga_porch is
  signal hc : integer range 0 to 799 := 0;
  signal vc : integer range 0 to 15  := 0;
begin
  process(clk) begin
    if rising_edge(clk) then
      if hc = 799 then
        hc <= 0;
        vc <= (vc + 1) mod 16;
      else
        hc <= hc + 1;
      end if;
    end if;
  end process;
  vga_hsync <= '0' when hc < 96 else '1';
  vga_vsync <= '0' when vc < 2 else '1';
  -- Strictly black during HSYNC + back porch (hc < 144) and front porch (hc >= 784)
  vga_r <= '1' when (hc >= 144 and hc < 464) else '0';
  vga_g <= '1' when (hc >= 304 and hc < 624) else '0';
  vga_b <= '1' when (hc >= 464 and hc < 784) else '0';
end architecture;
"""
    ent = VHDLParser().parse(vga_vhdl).entities[0]
    ctrl, _ = build_live_controller(
        ghdl_exe, ent, [("vga_porch.vhd", vga_vhdl)], map_board(ent),
        BOARD, "clk", 20.0, None, 0, True,
    )
    try:
        assert ctrl.session.start(), ctrl.session.start_error
        seq = ctrl.frame_seq
        assert ctrl.session.step(5000)  # 6+ full 800-cycle lines
        deadline = time.time() + 10.0
        while ctrl.frame_seq < seq + 1 and time.time() < deadline:
            time.sleep(0.01)
        lines = ctrl.last_frame.get("vgaLines") or []
        assert len(lines) >= 4, f"expected >=4 VGA lines, got {lines}"
        # After line 1 calibrates vga_hlen=800, subsequent lines sample across
        # the active region and capture non-zero R/G/B colors!
        non_black = [packed for _ln, packed in lines if packed != 0]
        assert len(non_black) >= 3, f"active-region RGB was missed: {lines}"
    finally:
        ctrl.session.close()


def test_hy57v641620_sdram_model_in_live_and_batch(ghdl_exe):
    """HY57V641620 behavioral SDRAM auto-attaches to designs exposing the SDRAM
    bus, supports ACTIVATE -> WRITE -> DQM byte mask -> READ with CAS=2."""
    from backend.board_detect import board_models, model_files
    from backend.device import BOARD

    sdram_dut = """
library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;
entity sdram_smoke is
  port (
    clk        : in    std_logic;
    sdram_clk  : out   std_logic;
    sdram_cke  : out   std_logic;
    sdram_cs_n : out   std_logic;
    sdram_ras_n: out   std_logic;
    sdram_cas_n: out   std_logic;
    sdram_we_n : out   std_logic;
    sdram_ba   : out   std_logic_vector(1 downto 0);
    sdram_addr : out   std_logic_vector(11 downto 0);
    sdram_ldqm : out   std_logic;
    sdram_udqm : out   std_logic;
    sdram_dq   : inout std_logic_vector(15 downto 0);
    readback   : out   std_logic_vector(15 downto 0)
  );
end entity;
architecture rtl of sdram_smoke is
  signal st      : integer range 0 to 15 := 0;
  signal dq_drv  : std_logic_vector(15 downto 0) := (others => '0');
  signal dq_oe   : std_logic := '0';
  signal rb      : std_logic_vector(15 downto 0) := (others => '0');
begin
  sdram_clk  <= not clk;  -- inverted clock so SDRAM samples DUT commands cleanly
  sdram_cke  <= '1';
  sdram_dq   <= dq_drv when dq_oe = '1' else (others => 'Z');
  readback   <= rb;

  process(clk) begin
    if rising_edge(clk) then
      -- Default NOP
      sdram_cs_n  <= '0';
      sdram_ras_n <= '1';
      sdram_cas_n <= '1';
      sdram_we_n  <= '1';
      sdram_ba    <= "01";
      sdram_addr  <= (others => '0');
      sdram_ldqm  <= '0';
      sdram_udqm  <= '0';
      dq_oe       <= '0';

      case st is
        when 0 => -- LOAD MODE (CAS=2, burst=1 -> addr(6 downto 0) = 010_0_000)
          sdram_ras_n <= '0'; sdram_cas_n <= '0'; sdram_we_n <= '0';
          sdram_addr  <= x"020";
        when 1 => -- ACTIVATE bank 1, row 3
          sdram_ras_n <= '0';
          sdram_addr  <= x"003";
        when 2 => -- WRITE col 5 = 0xCAFE (both bytes enabled)
          sdram_cas_n <= '0'; sdram_we_n <= '0';
          sdram_addr  <= x"005";
          dq_drv      <= x"CAFE";
          dq_oe       <= '1';
        when 3 => -- WRITE col 5 = 0x1234 with LDQM='1' (mask low byte -> 0x12FE)
          sdram_cas_n <= '0'; sdram_we_n <= '0';
          sdram_addr  <= x"005";
          sdram_ldqm  <= '1';
          dq_drv      <= x"1234";
          dq_oe       <= '1';
        when 4 => -- READ col 5 (CAS=2)
          sdram_cas_n <= '0';
          sdram_addr  <= x"005";
        when 7 => -- Capture readback after CAS=2 latency
          rb <= sdram_dq;
        when others =>
          null;
      end case;

      if st < 15 then
        st <= st + 1;
      end if;
    end if;
  end process;
end architecture;
"""
    ent = VHDLParser().parse(sdram_dut).entities[0]
    models = board_models(ent)
    assert any(m["kind"] == "sdram" for m in models), models
    assert "board/models/hy57v641620.vhd" in model_files(models)

    ctrl, _ = build_live_controller(
        ghdl_exe, ent, [("sdram_smoke.vhd", sdram_dut)], map_board(ent),
        BOARD, "clk", 20.0, None, 0, True,
    )
    try:
        assert "hy57v641620" in ctrl.wrapper["models"]
        assert ctrl.session.start(), ctrl.session.start_error
        seq = ctrl.frame_seq
        assert ctrl.session.step(14)
        deadline = time.time() + 10.0
        while ctrl.frame_seq < seq + 1 and time.time() < deadline:
            time.sleep(0.01)
        assert ctrl.last_frame["values"]["readback"] == 0x12FE, ctrl.last_frame["values"]
    finally:
        ctrl.session.close()


def test_live_low_latency_adaptive_budget_and_urgent_probe():
    """Adaptive chunk size starts low (16k), urgent inputs trigger an immediate
    small probe step (<=2k), and bounce_ms spreads chatter across cycles."""
    from backend.device import BOARD

    ent = VHDLParser().parse(COUNTER_VHDL).entities[0]
    ctrl = LiveController(
        "ghdl", ent, [("fix_counter.vhd", COUNTER_VHDL)], map_board(ent),
        BOARD, "clk", 20.0, "reset", 2, True,
    )
    assert ctrl.adaptive_cycles == 16_000
    assert ctrl.cycles_for_tick(0.016) == 16_000

    # Mark an urgent input (as apply_channel_state does) -> next tick is a fast probe
    ctrl._urgent_input = True
    assert ctrl.cycles_for_tick(0.016) == 2_000
    assert ctrl._urgent_input is False
    # Next tick returns to adaptive budget
    assert ctrl.cycles_for_tick(0.016) == 16_000
