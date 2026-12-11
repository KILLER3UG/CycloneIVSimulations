"""VHDL-2008 live-stepping co-simulation wrapper generator.

Generates a wrapper entity that instantiates the user design and talks over
``std.textio`` (``readline(input)`` / ``writeline(output, l)`` + VHDL-2008
``flush(output)``) so it runs natively on the bundled GHDL 6.0.0 (mcode)
binary with zero external C compiler/DLL dependencies.

Wire protocol (fixed-width fields, trivial to parse in VHDL):

stdin commands (one per line):
    S<iii><bb><v>         drive input port #<iii>, bit <bb> (2 digits), to <v>
    I<iii><s><vvvvvvvv>   drive integer input #<iii> to <+/-><magnitude>
    T<nnnnnnn>            step <n> clock cycles (state persists!), then
                          emit one telemetry frame on stdout
    U<baud8><hex2>        bit-bang one 8N1 UART frame onto the RXD pin
    P<hex2>               bit-bang one PS/2 scancode frame (device-clocked)
    R<addr2><cmd2>        bit-bang one NEC IR frame (active-low bursts)
    M<s><magnitude8>      set the live LM75 ambient temperature (°C, signed)
    Q                     quit (process ends cleanly)

Telemetry frame (several stdout lines, terminated by "END"):
    F <sim_time_ns>
    N <cycles_in_frame>
    V <port>=<metachars>          final value of every output port, one char
                                  per bit: U X 0 1 Z W L H -  (no coercion)
    D <port> <p0>,<p1>,...        per-bit high-duty permille over the frame
                                  (exact within-frame integration)
    B <toggles> <active_cycles>   buzzer pin toggles + active (low) cycles
    L <rs> <rw> <db>              HD44780 E falling-edge bus event
    END

Sampling discipline (zero off-by-one): input commands take effect with a
1 ns settle wait, and the frame integrates the output pins sampled at every
FALLING clock edge (mid-cycle, stable for synchronous outputs) across the N
edges of the frame.  Simulated time freezes while the wrapper blocks on
``readline`` — the design does not run away between frames.
"""
from __future__ import annotations

import re
from typing import Dict, List, Optional

from .testbench_gen import _eval_const_expr
from .vhdl_parser import Entity, Port

_MAX_TRACK_BITS = 256
_MAX_LCD_EVENTS_PER_FRAME = 64
_MAX_STEP_DIGITS = 7
_VEC_TYPES = {"std_logic_vector", "std_ulogic_vector", "unsigned", "signed", "bit_vector"}
_SCALAR_LOGIC = {"std_logic", "std_ulogic", "bit"}
_BIT_TYPES = {"bit", "bit_vector"}


def _resolve_port_spec(port: Port, generics: Dict[str, str]) -> dict:
    """Resolve generic-dependent range/width for a port signal in the wrapper."""
    tname = (port.type_name or "").lower()
    ttext = port.type_text or port.type_name or "std_logic"
    left, right, downto, width = port.left, port.right, port.downto, port.width
    is_vec = tname in _VEC_TYPES
    # Re-resolve whenever generics exist: the parser may already have filled
    # left/right from generic defaults while type_text still names them.
    if is_vec and generics:
        m = re.search(r"\((.*)\)\s*$", ttext)
        if m:
            parts = re.split(r"\s+(downto|to)\s+", m.group(1), maxsplit=1, flags=re.IGNORECASE)
            if len(parts) == 3:
                ev_l = _eval_const_expr(parts[0], generics)
                ev_r = _eval_const_expr(parts[2], generics)
                if ev_l is not None and ev_r is not None:
                    left, right = ev_l, ev_r
                    downto = parts[1].lower() == "downto"
                    width = abs(left - right) + 1
                    ttext = f"{port.type_name}({left} {parts[1].lower()} {right})"
    elif tname in ("integer", "natural", "positive") and generics:
        m = re.search(r"\brange\s+(.*?)\s+(downto|to)\s+(.*)$", ttext, re.IGNORECASE)
        if m:
            ev_l = _eval_const_expr(m.group(1), generics)
            ev_r = _eval_const_expr(m.group(3), generics)
            if ev_l is not None and ev_r is not None:
                ttext = f"{port.type_name} range {ev_l} {m.group(2).lower()} {ev_r}"
    eff_width = width or (abs(left - right) + 1 if (left is not None and right is not None) else 1)
    eff_right = right if right is not None else 0
    return {
        "type_text": ttext,
        "width": eff_width,
        "left": left,
        "right": eff_right,
        "downto": downto,
        "is_vec": is_vec,
    }


def _sn(name: str) -> str:
    """VHDL-safe identifier for a port name."""
    out = []
    for ch in name:
        out.append(ch if (ch.isalnum() or ch == "_") else "_")
    text = "".join(out)
    if not text or text[0].isdigit():
        text = "p_" + text
    return text.lower()


class LiveWrapperBuildError(RuntimeError):
    """Raised when a design cannot be wrapped for live stepping."""


def _is_std(port: Port) -> bool:
    """Inputs the wrapper can drive bit by bit (any single-bit logic type)."""
    return (port.type_name or "").lower() in (_SCALAR_LOGIC | _VEC_TYPES)


def _is_trackable(port: Port) -> bool:
    """Outputs we can bit-sample: std_logic/std_ulogic/bit vectors and scalars."""
    return (port.type_name or "").lower() in (_SCALAR_LOGIC | _VEC_TYPES)


def _is_bit(port: Port) -> bool:
    return (port.type_name or "").lower() in _BIT_TYPES


def _sl(expr: str, port: Port) -> str:
    """Convert a whole-port expression into std_logic_vector."""
    tname = (port.type_name or "").lower()
    if tname in ("unsigned", "signed", "std_ulogic_vector"):
        return f"std_logic_vector({expr})"
    if tname == "bit_vector":
        return f"to_stdlogicvector({expr})"
    return expr


def _sb(expr: str, port: Port) -> str:
    """Convert a single-bit expression (scalar or element) into std_ulogic."""
    if _is_bit(port):
        return f"to_stdulogic({expr})"
    return expr


def build_live_wrapper(
    entity: Entity,
    clock_port: Optional[str],
    clock_period_ns: float,
    buzzer_port: Optional[str] = None,
    buzzer_bit: int = 0,
    lcd_ports: Optional[dict] = None,
    seg_dig_map: Optional[dict] = None,
    live_peripherals: Optional[dict] = None,
) -> dict:
    """Generate the live-stepping wrapper VHDL for ``entity``.

    ``clock_port`` may be ``None`` for purely combinational designs: the
    wrapper still runs an internal sampling clock so ``T<n>`` frames, duty
    integration, and instant input updates work identically to clocked designs.

    Returns ``{"vhdl": str, "inputs": [port names], "int_inputs": [...],
    "outputs": [port names], "widths": {port: width}, "total_bits": int,
    "buzzer_index": int|None, "entity": entity.name}`` — the bridge needs the
    layout to decode frames and to map semantic inputs onto indices.
    """
    if not entity.ports:
        raise LiveWrapperBuildError("design has no ports to wrap")
    clock = None
    if clock_port:
        clock = next((p for p in entity.ports if p.name.lower() == clock_port.lower()), None)
        if (clock is None or clock.direction != "in"
                or (clock.type_name or "").lower() not in _SCALAR_LOGIC):
            raise LiveWrapperBuildError(f"clock input '{clock_port}' not found")

    generic_vals: Dict[str, str] = {}
    for g in (entity.generics or []):
        if g.default is not None:
            generic_vals[g.name] = g.default
            generic_vals[g.name.upper()] = g.default
            generic_vals[g.name.lower()] = g.default
    pspec = {p.name: _resolve_port_spec(p, generic_vals) for p in entity.ports}

    inputs = [p for p in entity.ports if p.is_input and _is_std(p) and p is not clock]
    int_inputs = [p for p in entity.ports if p.is_input
                  and (p.type_name or "").lower() in ("integer", "natural", "positive")]
    outputs = [p for p in entity.ports if (not p.is_input) and _is_trackable(p)]
    total_bits = sum(pspec[p.name]["width"] for p in outputs)
    if total_bits > _MAX_TRACK_BITS:
        raise LiveWrapperBuildError(
            f"design exposes {total_bits} output bits; live mode tracks up to {_MAX_TRACK_BITS}")

    # Observed-vector layout: (port, bit_index_within_port, flat_index).
    layout: List[tuple] = []
    for p in outputs:
        w = pspec[p.name]["width"]
        for b in range(w):
            layout.append((p, b, len(layout)))

    buzzer_index = None
    if buzzer_port:
        for p, b, flat in layout:
            if p.name.lower() == buzzer_port.lower() and b == buzzer_bit:
                buzzer_index = flat
                break

    lcd = lcd_ports or {}
    lcd_e = lcd.get("e")
    lcd_rs = lcd.get("rs")
    lcd_rw = lcd.get("rw")
    lcd_data = lcd.get("data")
    port_lowers = {p.name.lower() for p in entity.ports}
    has_lcd = bool(lcd_e and lcd_rs and lcd_data
                   and str(lcd_e).lower() in port_lowers
                   and str(lcd_rs).lower() in port_lowers
                   and str(lcd_data).lower() in port_lowers)

    # DIG×SEG coincidence tracking: the wrapper counts, per (digit, segment)
    # cell, the clock cycles where BOTH lines are active — the exact POV duty
    # a real multiplexed display integrates (dimming, flicker, ghosting).
    # When explicit pin-resolved ``dig_slots`` / ``seg_slots`` are supplied
    # (dict of physical index -> (port_name, elem_idx_or_None)), they win over
    # linear port indexing so arbitrary Pin Planner / MSB-first bit orders map
    # to the exact physical tubes and segments on the board.
    sdm = seg_dig_map or {}
    seg_port = sdm.get("seg_port")
    dig_port = sdm.get("dig_port")
    seg_act = "'1'" if sdm.get("seg_active_high") else "'0'"
    dig_act = "'1'" if sdm.get("dig_active_high") else "'0'"
    n_dig = int(sdm.get("n_dig", 4))
    n_seg = int(sdm.get("n_seg", 8))
    ports_by_lower = {p.name.lower(): p for p in entity.ports}

    def _slot_expr(slot_val) -> Optional[str]:
        if not slot_val:
            return None
        pname, elem = slot_val
        p_obj = ports_by_lower.get(str(pname).lower())
        if p_obj is None:
            return None
        if elem is None or (p_obj.width or 1) == 1:
            return _sb(f"p_{_sn(p_obj.name)}", p_obj)
        return _sb(f"p_{_sn(p_obj.name)}({int(elem)})", p_obj)

    raw_dig_slots = sdm.get("dig_slots") or {}
    raw_seg_slots = sdm.get("seg_slots") or {}
    coin_dig_exprs: Dict[int, str] = {}
    coin_seg_exprs: Dict[int, str] = {}
    for d_idx, sv in raw_dig_slots.items():
        expr = _slot_expr(sv)
        if expr is not None and 0 <= int(d_idx) < n_dig:
            coin_dig_exprs[int(d_idx)] = expr
    for s_idx, sv in raw_seg_slots.items():
        expr = _slot_expr(sv)
        if expr is not None and 0 <= int(s_idx) < n_seg:
            coin_seg_exprs[int(s_idx)] = expr

    if not coin_dig_exprs and not coin_seg_exprs and seg_port and dig_port:
        _seg_p = ports_by_lower.get(str(seg_port).lower())
        _dig_p = ports_by_lower.get(str(dig_port).lower())
        if _seg_p is not None and _dig_p is not None:
            coin_dig_w = max(1, min(n_dig, _dig_p.width or 1))
            coin_seg_w = max(1, min(n_seg, _seg_p.width or 1))
            for dd in range(coin_dig_w):
                if (_dig_p.width or 1) == 1:
                    coin_dig_exprs[dd] = _sb(f"p_{_sn(_dig_p.name)}", _dig_p)
                else:
                    elem = (_dig_p.right + dd) if _dig_p.downto else (_dig_p.right - dd)
                    coin_dig_exprs[dd] = _sb(f"p_{_sn(_dig_p.name)}({elem})", _dig_p)
            for ss in range(coin_seg_w):
                if (_seg_p.width or 1) == 1:
                    coin_seg_exprs[ss] = _sb(f"p_{_sn(_seg_p.name)}", _seg_p)
                else:
                    elem = (_seg_p.right + ss) if _seg_p.downto else (_seg_p.right - ss)
                    coin_seg_exprs[ss] = _sb(f"p_{_sn(_seg_p.name)}({elem})", _seg_p)

    has_coin = bool(coin_dig_exprs and coin_seg_exprs)
    n_coin = n_dig * n_seg

    # Live peripheral injection/capture wiring (Phase 5).
    lp = live_peripherals or {}
    uart_rx_port = lp.get("uart_rx_port")
    uart_tx_port = lp.get("uart_tx_port")
    ps2_clk_port = lp.get("ps2_clk_port")
    ps2_data_port = lp.get("ps2_data_port")
    ir_port = lp.get("ir_port")
    i2c_buses = lp.get("i2c_buses") or []
    vga_ports = lp.get("vga_ports") or {}
    vga_hs = vga_ports.get("hs")
    vga_vs = vga_ports.get("vs")
    vga_r = vga_ports.get("r")
    vga_g = vga_ports.get("g")
    vga_b = vga_ports.get("b")

    # Name-based fallback: when the pin-map route is missing (a design may
    # name its ports vga_hs instead of VGA_HSYNC), resolve by port-name
    # pattern against the entity interface.
    def _resolve_port(patterns, current, direction=None):
        if current and str(current).lower() in port_lowers:
            return current
        for p in entity.ports:
            if direction == "in" and not p.is_input:
                continue
            if direction == "out" and p.is_input:
                continue
            for pat in patterns:
                if re.search(pat, p.name, re.IGNORECASE):
                    return p.name
        return None

    uart_rx_port = _resolve_port([r"uart_rxd", r"(^|_)rxd"], uart_rx_port, "in")
    uart_tx_port = _resolve_port([r"uart_txd", r"(^|_)txd"], uart_tx_port, "out")
    ps2_clk_port = _resolve_port([r"ps_clock", r"ps_clk"], ps2_clk_port, "in")
    ps2_data_port = _resolve_port([r"ps_data"], ps2_data_port, "in")
    ir_port = _resolve_port([r"^ir$", r"_ir$", r"^ir_"], ir_port, "in")
    vga_hs = _resolve_port([r"vga_hs", r"vga_hsync"], vga_hs, "out")
    vga_vs = _resolve_port([r"vga_vs", r"vga_vsync"], vga_vs, "out")
    vga_r = _resolve_port([r"vga_r"], vga_r, "out")
    vga_g = _resolve_port([r"vga_g"], vga_g, "out")
    vga_b = _resolve_port([r"vga_b"], vga_b, "out")

    has_uart_rx = bool(uart_rx_port and uart_rx_port.lower() in port_lowers)
    has_uart_tx = bool(uart_tx_port and uart_tx_port.lower() in port_lowers)
    has_ps2 = bool(ps2_clk_port and ps2_data_port
                   and ps2_clk_port.lower() in port_lowers
                   and ps2_data_port.lower() in port_lowers)
    has_ir = bool(ir_port and ir_port.lower() in port_lowers)
    # VGA (8-color): track HSYNC/VSYNC/RGB lines when all five pins exist.
    has_vga = all(x and x.lower() in port_lowers
                  for x in (vga_hs, vga_vs, vga_r, vga_g, vga_b))
    # I²C buses whose ports exist on the design (model + 'H' pull-up wiring).
    i2c_wired = []
    for bus in i2c_buses:
        scl, sda = bus.get("scl_port"), bus.get("sda_port")
        if scl and sda and scl.lower() in port_lowers and sda.lower() in port_lowers:
            i2c_wired.append(bus)
    # Behavioral SDRAM (HY57V641620) when the design exposes a full SDRAM bus.
    sdram_cfg = lp.get("sdram") or None
    sdram_wired = None
    if isinstance(sdram_cfg, dict):
        req_keys = ("clk", "cs_n", "ras_n", "cas_n", "we_n", "ba", "addr", "dq")
        if all(sdram_cfg.get(k) and str(sdram_cfg[k]).lower() in port_lowers for k in req_keys):
            sdram_wired = sdram_cfg
    # Ports tied to a model bus are resolved by the bus itself — they are not
    # S-command targets (a pushed level would fight the open-drain/tristate bus).
    bus_port_lowers = {b.lower() for bus in i2c_wired
                       for b in (bus.get("scl_port"), bus.get("sda_port"))}
    if sdram_wired:
        bus_port_lowers.add(str(sdram_wired["dq"]).lower())
    inputs = [p for p in inputs if p.name.lower() not in bus_port_lowers]

    sn = {p.name: _sn(p.name) for p in entity.ports}
    lines: List[str] = []
    add = lines.append

    add("-- Auto-generated live-stepping co-simulation wrapper (Cyclone IV Studio).")
    add("-- Driven over stdin/stdout textio; see backend/live_wrapper.py.")
    add("library ieee;")
    add("use ieee.std_logic_1164.all;")
    add("use ieee.numeric_std.all;")
    add("use std.textio.all;")
    add("")
    add(f"entity live_{_sn(entity.name)} is")
    add("end entity;")
    add("")
    add(f"architecture sim of live_{_sn(entity.name)} is")
    add("    constant CLK_HALF : time := %.4f ns;" % (float(clock_period_ns) / 2.0))
    add("    constant CLK_PER  : time := 2 * CLK_HALF;")
    # Time-split constants for overflow-free timestamps (see F-line note):
    # integer(now / 1 ns) overflows the 32-bit VHDL integer at 2^31 ns
    # (~2.147 s of simulated time) and aborts every long live session.
    add("    constant ONE_S  : time := 1000000000 ns;")
    add("    constant ONE_NS : time := 1 ns;")
    add("    signal clk   : std_logic := '0';")
    add("    signal done  : boolean := false;")
    if clock is not None and _is_bit(clock):
        add("    signal clk_bit : bit := '0';")
    for p in entity.ports:
        lname = p.name.lower()
        sp = pspec[p.name]
        if p.direction == "inout" and not _is_bit(p):
            default = "(others => 'Z')" if (sp["is_vec"] or sp["width"] > 1) else "'Z'"
        elif p.is_input and (lname in ("ps_clock", "ps_data", "ir") or lname.endswith(("rxd", "_rxd"))
                             or lname in ("ps_clk", "ir_in")):
            default = "'1'"   # idle-high peripherals (PS/2, IR, UART RX)
        elif not p.is_input and uart_tx_port and lname == str(uart_tx_port).lower():
            default = "'1'"   # UART TX idles high
        elif (p.type_name or "").lower() in ("integer", "natural", "positive"):
            default = "0"
        elif sp["is_vec"] or sp["width"] > 1:
            default = "(others => '0')"
        else:
            default = "'0'"
        add(f"    signal p_{sn[p.name]} : {sp['type_text']} := {default};")
    # I²C model buses (open-drain 'H' pull-ups, same wiring as the batch TB):
    # the DUT port connects straight to the resolved bus signal.
    ambient_signals = []
    ambient_by_bus = {}
    for bus in i2c_wired:
        ssn, dsn = _sn(bus["scl_port"]), _sn(bus["sda_port"])
        add(f"    signal bus_{ssn} : std_logic := 'H';")
        add(f"    signal bus_{dsn} : std_logic := 'H';")
        if str(bus.get("model", "")).lower() == "lm75":
            ambient = f"ambient_{ssn}"
            add(f"    signal {ambient} : integer := {int(bus.get('temperature', 25))};")
            ambient_signals.append((bus, ambient))
            ambient_by_bus[id(bus)] = ambient
    if has_vga:
        add("    signal vga_tracked : std_logic_vector(4 downto 0) := (others => '0');")
    if total_bits:
        add(f"    signal obs : std_logic_vector(0 to {total_bits - 1});")
    if has_lcd:
        add("    signal lcd_e_prev : std_logic := '0';")

    # Meta-string + parsing helpers live in the architecture declarative
    # region (VHDL requires them before `begin`).
    helpers: List[str] = []
    hadd = helpers.append
    hadd("")
    hadd("    function metastr(v : std_logic_vector) return string is")
    hadd("        variable s : string(1 to v'length);")
    hadd("    begin")
    hadd("        for i in v'range loop")
    hadd("            -- abs(i - v'left) = position from the left edge, valid")
    hadd("            -- for both ascending and descending ranges.")
    hadd("            s(1 + abs(i - v'left)) := std_logic'image(v(i))(2);")
    hadd("        end loop;")
    hadd("        return s;")
    hadd("    end function;")
    hadd("")
    hadd("    function dig(s : string; pos : natural) return integer is")
    hadd("    begin")
    hadd("        if pos <= s'length and s(pos) >= '0' and s(pos) <= '9' then")
    hadd("            return character'pos(s(pos)) - character'pos('0');")
    hadd("        end if;")
    hadd("        return 0;")
    hadd("    end function;")
    hadd("")
    hadd("    function num(s : string; from : natural; len : natural) return integer is")
    hadd("        variable v : integer := 0;")
    hadd("    begin")
    hadd("        for j in from to from + len - 1 loop")
    hadd("            v := v * 10 + dig(s, j);")
    hadd("        end loop;")
    hadd("        return v;")
    hadd("    end function;")
    hadd("")
    hadd("    function hexd(c : character) return integer is")
    hadd("    begin")
    hadd("        if c >= '0' and c <= '9' then")
    hadd("            return character'pos(c) - character'pos('0');")
    hadd("        end if;")
    hadd("        if c >= 'a' and c <= 'f' then")
    hadd("            return character'pos(c) - character'pos('a') + 10;")
    hadd("        end if;")
    hadd("        if c >= 'A' and c <= 'F' then")
    hadd("            return character'pos(c) - character'pos('A') + 10;")
    hadd("        end if;")
    hadd("        return 0;")
    hadd("    end function;")
    hadd("")
    hadd("    -- high-time / frame-time in permille (event-driven integration)")
    hadd("    function permille(t : time; total : time) return integer is")
    hadd("        variable r : integer;")
    hadd("    begin")
    hadd("        if total < 1000 fs then")
    hadd("            return 0;")
    hadd("        end if;")
    hadd("        r := t / (total / 1000);")
    hadd("        if r > 1000 then")
    hadd("            return 1000;")
    hadd("        elsif r < 0 then")
    hadd("            return 0;")
    hadd("        end if;")
    hadd("        return r;")
    hadd("    end function;")
    hadd("")
    hadd("    function hexbyte(s : string; pos : natural) return integer is")
    hadd("    begin")
    hadd("        return hexd(s(pos)) * 16 + hexd(s(pos + 1));")
    hadd("    end function;")
    add("\n".join(helpers))
    add("begin")
    add("")
    add("    clk <= not clk after CLK_HALF when not done else '0';")
    if clock is not None and _is_bit(clock):
        add("    clk_bit <= to_bit(clk);")
    add("")
    add(f"    uut : entity work.{entity.name}")
    if entity.ports:
        add("        port map (")
        # The clock port is driven by the wrapper's own toggling clock; the
        # I²C bus ports connect to the resolved open-drain bus signals; the
        # S-command input signals drive everything else.
        bus_by_port = {}
        for bus in i2c_wired:
            bus_by_port[bus["scl_port"].lower()] = f"bus_{_sn(bus['scl_port'])}"
            bus_by_port[bus["sda_port"].lower()] = f"bus_{_sn(bus['sda_port'])}"
        pm = []
        for p in entity.ports:
            if p is clock:
                driver = "clk_bit" if _is_bit(p) else "clk"
            elif p.name.lower() in bus_by_port:
                driver = bus_by_port[p.name.lower()]
            else:
                driver = f"p_{sn[p.name]}"
            pm.append(f"            {p.name} => {driver}")
        add(",\n".join(pm))
        add("        );")
    if total_bits:
        for p, b, flat in layout:
            sp = pspec[p.name]
            # Element/scalar accesses are std_logic already — no conversion.
            # Value-bit b maps to right + b (downto) or right - b (ascending).
            if not sp["is_vec"] and sp["width"] == 1:
                add(f"    obs({flat}) <= {_sb(f'p_{sn[p.name]}', p)};")
            else:
                elem = (sp["right"] + b) if sp["downto"] else (sp["right"] - b)
                add(f"    obs({flat}) <= {_sb(f'p_{sn[p.name]}({elem})', p)};")
    add("")

    # I²C device models on their open-drain buses ('H' pull-ups, exactly like
    # the batch testbench): the DUT is the master, the model responds.
    models_used = set()
    for bus in i2c_wired:
        ssn, dsn = _sn(bus["scl_port"]), _sn(bus["sda_port"])
        add(f"    bus_{ssn} <= 'H';   -- I²C pull-ups")
        add(f"    bus_{dsn} <= 'H';")
        if str(bus.get("model", "")).lower() == "lm75":
            models_used.add("lm75")
            temp = float(bus.get("temperature", 25) or 25)
            amb = ambient_by_bus.get(id(bus), "25")
            add(f"    u_lm75_{ssn} : entity work.lm75 generic map (TEMPERATURE => {temp})")
            add(f"        port map (scl => bus_{ssn}, sda => bus_{dsn}, ambient_c => {amb});")
        else:
            models_used.add("at24c08")
            add(f"    u_eeprom_{ssn} : entity work.at24c08")
            add(f"        port map (scl => bus_{ssn}, sda => bus_{dsn}, wp => '1');")
    if sdram_wired:
        models_used.add("hy57v641620")
        def _sd_sig(key: str, fallback: Optional[str] = None) -> str:
            pname = sdram_wired.get(key)
            if pname and str(pname).lower() in ports_by_lower:
                p_obj = ports_by_lower[str(pname).lower()]
                return "clk" if (clock is not None and p_obj is clock) else f"p_{sn[p_obj.name]}"
            return fallback or "'0'"
        sd_cke = _sd_sig("cke", "'1'")
        sd_ldqm = _sd_sig("ldqm", "'0'")
        sd_udqm = _sd_sig("udqm", "'0'")
        add("    u_sdram : entity work.hy57v641620 port map ("
            f"clk => {_sd_sig('clk')}, cke => {sd_cke}, "
            f"cs_n => {_sd_sig('cs_n')}, ras_n => {_sd_sig('ras_n')}, "
            f"cas_n => {_sd_sig('cas_n')}, we_n => {_sd_sig('we_n')}, "
            f"ba => {_sd_sig('ba')}, addr => {_sd_sig('addr')}, "
            f"ldqm => {sd_ldqm}, udqm => {sd_udqm}, "
            f"dq => {_sd_sig('dq')});")
    add("")

    # Event-driven frame integration (default).  The legacy loop woke the
    # wrapper on EVERY falling clock edge and re-sampled every tracked bit
    # plus all 32 DIG×SEG cells — that bookkeeping, not the design, capped a
    # multiplexed 7-segment design at ~0.3 M cycles/s (0.6 % of 50 MHz), so
    # 1 Hz counters crawled and scan rates looked wrong.  Here the process
    # sleeps until an OUTPUT changes (``wait on obs for <rest of frame>``)
    # and integrates exact high-time between changes, which is also what
    # the eye / a passive buzzer integrate on real hardware.  Zero-time
    # (delta) glitches contribute no time and no edges.  VGA keeps the
    # per-clock loop: its line sampler counts clock ticks.
    event_mode = not has_vga

    def _emit_event_steps() -> None:
        dig_ids = sorted(coin_dig_exprs) if has_coin else []
        seg_ids = sorted(coin_seg_exprs) if has_coin else []

        def _refresh(ind: str) -> None:
            if total_bits:
                add(f"{ind}obs_cur := obs;")
            for dd in dig_ids:
                add(f"{ind}dig_cur({dd}) := {coin_dig_exprs[dd]};")
            for ss in seg_ids:
                add(f"{ind}seg_cur({ss}) := {coin_seg_exprs[ss]};")

        def _integrate(ind: str) -> None:
            """Accumulate the held values (obs_cur/dig_cur/seg_cur) over dt."""
            if total_bits:
                add(f"{ind}for i in obs_cur'range loop")
                add(f"{ind}    if obs_cur(i) = '1' then")
                add(f"{ind}        highv_t(i) := highv_t(i) + dt;")
                add(f"{ind}    end if;")
                add(f"{ind}end loop;")
            for dd in dig_ids:
                add(f"{ind}if dig_cur({dd}) = {dig_act} then")
                for ss in seg_ids:
                    cell = dd * n_seg + ss
                    add(f"{ind}    if seg_cur({ss}) = {seg_act} then coin_t({cell}) := coin_t({cell}) + dt; end if;")
                add(f"{ind}end if;")
            if buzzer_index is not None:
                add(f"{ind}if obs_cur({buzzer_index}) = '0' then")
                add(f"{ind}    buzz_act_t := buzz_act_t + dt;")
                add(f"{ind}end if;")

        add("            elsif l'length >= 1 and l(1) = 'T' then")
        add("                -- T<nnnnnnn>: advance n clock cycles, then report")
        add("                n := num(buf, 2, %d);" % _MAX_STEP_DIGITS)
        add("                if n > 0 then")
        if total_bits:
            add("                    for i in highv_t'range loop")
            add("                        highv_t(i) := 0 fs;  -- per-frame duty window")
            add("                    end loop;")
        if has_coin:
            add("                    for i in coin_t'range loop")
            add("                        coin_t(i) := 0 fs;")
            add("                        ghost_cnt(i) := 0;")
            add("                        inst_seg(i) := 0;")
            add("                    end loop;")
            add("                    dig_edges := 0;")
            add("                    any_ghost := false;")
        add("                    buzz_act_t := 0 fs;")
        # Same frame as the per-edge sampler: n falling edges f_1..f_n, each
        # standing for the cycle [r_k, r_k + P) around it.  Wake once at f_1
        # (registers settled after r_1), integrate events up to f_n, then
        # add the half-cycle tail [f_n, r_n+1) that f_n's value represents.
        add("                    wait until falling_edge(clk);")
        _refresh("                    ")
        periph_init_pos = len(lines)   # frame-start LCD/UART check goes here
        add("                    fdur := n * CLK_PER;")
        add("                    t_last := now - CLK_HALF;")
        add("                    t_end := now + (n - 1) * CLK_PER;")
        add("                    loop")
        add("                        if now < t_end then")
        if total_bits:
            add("                            wait on obs for t_end - now;")
        else:
            add("                            wait for t_end - now;")
        add("                        end if;")
        add("                        t_now := now;")
        add("                        if t_now > t_last then")
        add("                            -- integrate the values held over [t_last, t_now)")
        add("                            dt := t_now - t_last;")
        _integrate("                            ")
        if has_coin:
            # Settled transition dig_set/seg_set -> dig_cur/seg_cur (it
            # happened at t_last): scan edges + unblanked-mux ghosting.
            add("                            seg_chg := false;")
            add("                            dig_chg := false;")
            add("                            prev_dig_on := false;")
            for ss in seg_ids:
                add(f"                            if seg_set({ss}) /= 'U' and seg_cur({ss}) /= seg_set({ss}) then seg_chg := true; end if;")
            for dd in dig_ids:
                add(f"                            if dig_set({dd}) = {dig_act} then prev_dig_on := true; end if;")
                add(f"                            if dig_set({dd}) /= 'U' and dig_cur({dd}) = {dig_act} and dig_set({dd}) /= {dig_act} then")
                add("                                dig_edges := dig_edges + 1;")
                add("                                dig_chg := true;")
                add("                            end if;")
            add("                            if prev_dig_on and dig_chg and seg_chg then")
            for dd in dig_ids:
                add(f"                                if dig_cur({dd}) = {dig_act} and dig_set({dd}) /= {dig_act} then")
                for ss in seg_ids:
                    cell = dd * n_seg + ss
                    add(f"                                    if seg_set({ss}) = {seg_act} and seg_cur({ss}) /= {seg_act} then ghost_cnt({cell}) := ghost_cnt({cell}) + 1; any_ghost := true; end if;")
                add("                                end if;")
            add("                            end if;")
            add("                            dig_set := dig_cur;")
            add("                            seg_set := seg_cur;")
        if buzzer_index is not None:
            bix = buzzer_index
            add(f"                            if obs_cur({bix}) /= buzz_set then")
            add("                                buzz_toggles := buzz_toggles + 1;  -- per-edge sampler count")
            add(f"                                if (buzz_set = '0' or buzz_set = '1') and (obs_cur({bix}) = '0' or obs_cur({bix}) = '1') then")
            add("                                    buzz_edges := buzz_edges + 1;")
            add("                                    if buzz_edges = 1 then buzz_t1 := t_last; end if;")
            add("                                    buzz_t2 := t_last;")
            add("                                end if;")
            add("                            end if;")
            add(f"                            buzz_set := obs_cur({bix});")
        add("                            t_last := t_now;")
        add("                        end if;")
        _refresh("                        ")
        periph_mark = len(lines)
        if has_lcd:
            add(f"                        if lcd_e_v = '1' and to_x01(p_{sn[lcd_e]}) = '0' then")
            add("                            -- HD44780 E falling edge: latch RS/RW/DB")
            add("                            lcd_events := lcd_events + 1;")
            add("                            if lcd_events <= %d then" % _MAX_LCD_EVENTS_PER_FRAME)
            add("                            l := null;")
            add("                            write(l, string'(\"L \"));")
            add(f"                            write(l, std_logic'image(to_x01(p_{sn[lcd_rs]}))(2));")
            add("                            write(l, string'(\" \"));")
            if lcd_rw and str(lcd_rw).lower() in port_lowers:
                add(f"                            write(l, std_logic'image(to_x01(p_{sn[next(pp.name for pp in entity.ports if pp.name.lower() == str(lcd_rw).lower())]}))(2));")
            else:
                add("                            write(l, string'(\"0\"));")
            add("                            write(l, string'(\" \"));")
            add("                            nv := 0;")
            add("                            for i in 0 to 7 loop")
            add(f"                                if to_x01(p_{sn[lcd_data]}(i)) = '1' then")
            add("                                    nv := nv + 2 ** i;")
            add("                                end if;")
            add("                            end loop;")
            add("                            write(l, nv);")
            add("                            writeline(output, l);")
            add("                            end if;")
            add("                        end if;")
            add(f"                        lcd_e_v := to_x01(p_{sn[lcd_e]});")
        if has_uart_tx:
            add(f"                        utx_now := to_x01(p_{sn[uart_tx_port]});")
            add("                        if utx_prev /= utx_now then")
            add("                            utx_count := utx_count + 1;")
            add("                            if utx_count <= 512 then")
            add("                                l := null;")
            add("                                write(l, string'(\"X \"));")
            add("                                write(l, integer(now / ONE_S));")
            add("                                write(l, string'(\" \"));")
            add("                                write(l, integer((now mod ONE_S) / ONE_NS));")
            add("                                write(l, string'(\" \"));")
            add("                                write(l, std_logic'image(utx_now)(2));")
            add("                                writeline(output, l);")
            add("                            end if;")
            add("                            utx_prev := utx_now;")
            add("                        end if;")
        # Run the same capture once at f_1 too, so an E strobe / TX edge on
        # the frame's first rising edge (and the initial TX idle level, as
        # the per-edge sampler reported it) is never missed.
        periph = [ln[4:] for ln in lines[periph_mark:]]
        lines[periph_init_pos:periph_init_pos] = periph
        add("                        exit when t_now >= t_end;")
        add("                    end loop;")
        add("                    dt := CLK_HALF;  -- tail: f_n's value holds until r_n+1")
        _integrate("                    ")
        if total_bits:
            add("                    for i in highv_t'range loop")
            add("                        highv(i) := permille(highv_t(i), fdur);")
            add("                    end loop;")
        if has_coin:
            add("                    for i in coin_t'range loop")
            add("                        coin(i) := permille(coin_t(i), fdur);")
            add("                    end loop;")
            for dd in dig_ids:
                for ss in seg_ids:
                    cell = dd * n_seg + ss
                    add(f"                    if dig_cur({dd}) = {dig_act} and seg_cur({ss}) = {seg_act} then inst_seg({cell}) := 1; end if;")
        add("                    buzz_active := buzz_act_t / CLK_PER;")
        add("                end if;")

    add("    main : process")
    add("        variable l        : line;")
    add("        variable buf      : string(1 to 256);")
    add("        variable blen     : natural := 0;")
    add("        variable n        : natural := 0;")
    add("        variable nv       : integer := 0;")
    add("        variable pi       : integer := 0;")
    add("        variable bi       : integer := 0;")
    add("        variable vi       : integer := 0;")
    if total_bits:
        add(f"        type intarr_t is array (0 to {total_bits - 1}) of integer;")
        add("        variable highv : intarr_t := (others => 0);")
    if has_coin:
        add(f"        type coinar_t is array (0 to {n_coin - 1}) of integer;")
        add("        variable coin      : coinar_t := (others => 0);")
        add("        variable ghost_cnt : coinar_t := (others => 0);")
        add("        variable inst_seg  : coinar_t := (others => 0);")
        add(f"        type digst_t is array (0 to {n_dig - 1}) of std_logic;")
        add(f"        type segst_t is array (0 to {n_seg - 1}) of std_logic;")
        add("        variable dig_prev  : digst_t := (others => 'U');")
        add("        variable seg_prev  : segst_t := (others => 'U');")
        add("        variable dig_edges : integer := 0;")
        add("        variable any_ghost : boolean := false;")
        add("        variable seg_chg   : boolean := false;")
        add("        variable dig_chg   : boolean := false;")
        add("        variable prev_dig_on : boolean := false;")
    if event_mode:
        add("        variable t_end  : time := 0 fs;")
        add("        variable t_last : time := 0 fs;")
        add("        variable t_now  : time := 0 fs;")
        add("        variable dt     : time := 0 fs;")
        add("        variable fdur   : time := 0 fs;")
        if total_bits:
            add(f"        type timearr_t is array (0 to {total_bits - 1}) of time;")
            add("        variable highv_t : timearr_t := (others => 0 fs);")
            add(f"        variable obs_cur : std_logic_vector(0 to {total_bits - 1}) := (others => 'U');")
        if has_coin:
            add(f"        type cointm_t is array (0 to {n_coin - 1}) of time;")
            add("        variable coin_t  : cointm_t := (others => 0 fs);")
            add("        variable dig_cur : digst_t := (others => 'U');")
            add("        variable seg_cur : segst_t := (others => 'U');")
            add("        variable dig_set : digst_t := (others => 'U');")
            add("        variable seg_set : segst_t := (others => 'U');")
        add("        variable buzz_set   : std_logic := 'U';")
        add("        variable buzz_act_t : time := 0 fs;")
        if has_lcd:
            add("        variable lcd_e_v : std_logic := '0';")
    add("        variable buzz_edges   : integer := 0;  -- real 0<->1 edges in frame")
    add("        variable buzz_t1      : time := 0 fs;  -- first buzzer edge in frame")
    add("        variable buzz_t2      : time := 0 fs;  -- last buzzer edge in frame")
    add("        variable buzz_prev    : std_logic := 'U';")
    add("        variable buzz_toggles : integer := 0;")
    add("        variable buzz_active  : integer := 0;")
    if has_lcd:
        add("        variable lcd_events : integer := 0;")
    if has_uart_rx:
        add("        variable bit_time : time := 8680 ns;")
    if has_uart_rx or has_ps2 or has_ir:
        add("        variable bval  : integer := 0;")
        add("        variable pbit  : integer := 0;")
        add("        variable ones  : integer := 0;")
    if has_ir:
        add("        variable ir_addr : integer := 0;")
        add("        variable ir_cmd  : integer := 0;")
        add("        variable ir_byte : integer := 0;")
    if has_vga:
        add("        variable vs_now : std_logic := '0';")
        add("        variable hs_now : std_logic := '0';")
        add("        variable vs_prev : std_logic := '0';")
        add("        variable hs_prev : std_logic := '0';")
        add("        variable vga_line   : integer := 0;")
        add("        variable vga_slice  : integer := 0;")
        add("        variable vga_col    : integer := 0;")
        add("        variable vga_htick  : integer := 0;")
        add("        variable vga_hlen   : integer := 0;")
        add("        variable vga_next_t : integer := 0;")
        add("        variable vga_step_t : integer := 1;")
        add(f"        type vgasamp_t is array (0 to 7) of integer;")
        add("        variable vga_samp : vgasamp_t := (others => 0);")
    if has_uart_tx:
        add("        variable utx_prev  : std_logic := 'U';")
        add("        variable utx_now   : std_logic := 'U';")
        add("        variable utx_count : integer := 0;")
    add("    begin")
    add("        loop")
    add("            -- blocking readline: simulated time freezes while waiting")
    add("            -- for the next command (no runaway clock between frames)")
    add("            readline(input, l);")
    add("            blen := l'length;")
    add("            if blen > 256 then")
    add("                blen := 256;")
    add("            end if;")
    add("            for j in 1 to blen loop")
    add("                buf(j) := l(j);")
    add("            end loop;")
    add("            if l'length >= 1 and l(1) = 'S' then")
    add("                -- S<iii><bb><v>: drive one input bit")
    add("                pi := num(buf, 2, 3);")
    add("                bi := num(buf, 5, 2);")
    add("                vi := dig(buf, 7);")
    add("                if vi = 0 then")
    add("                    vi := 0;")
    add("                else")
    add("                    vi := 1;")
    add("                end if;")
    for i, p in enumerate(inputs):
        cond = "if" if i == 0 else "elsif"
        sp = pspec[p.name]
        # Element index for value-bit `bi`: right + bi (downto) or
        # right - bi (ascending) — matches the value-bit convention.
        elem = f"{sp['right']} + bi" if sp["downto"] else f"{sp['right']} - bi"
        if not sp["is_vec"] and sp["width"] == 1:
            add(f"                {cond} pi = {i} then")
            add(f"                    p_{sn[p.name]} <= '1' when vi = 1 else '0';")
        else:
            add(f"                {cond} pi = {i} then")
            add("                    if vi = 1 then")
            add(f"                        p_{sn[p.name]}({elem}) <= '1';")
            add("                    else")
            add(f"                        p_{sn[p.name]}({elem}) <= '0';")
            add("                    end if;")
    if inputs:
        add("                end if;")
    add("                wait for 1 ns;  -- settle: the next frame sees the new input")
    add("            elsif l'length >= 1 and l(1) = 'I' then")
    add("                -- I<iii><s><magnitude>: drive an integer input")
    add("                pi := num(buf, 2, 3);")
    add("                nv := num(buf, 6, 8);")
    add("                if dig(buf, 5) = 1 then")
    add("                    nv := -nv;")
    add("                end if;")
    for i, p in enumerate(int_inputs):
        cond = "if" if i == 0 else "elsif"
        add(f"                {cond} pi = {1000 + i} then")
        add(f"                    p_{sn[p.name]} <= nv;")
    if int_inputs:
        add("                end if;")
    add("                wait for 1 ns;")
    if event_mode:
        _emit_event_steps()
    else:
        add("            elsif l'length >= 1 and l(1) = 'T' then")
        add("                -- T<nnnnnnn>: advance n clock cycles, then report")
        add("                n := num(buf, 2, %d);" % _MAX_STEP_DIGITS)
        add("                if n > 0 then")
        if total_bits:
            add("                    for i in obs'range loop")
            add("                        highv(i) := 0;  -- per-frame duty window")
            add("                    end loop;")
        if has_coin:
            add("                    for i in coin'range loop")
            add("                        coin(i) := 0;       -- per-frame coincidence window")
            add("                        ghost_cnt(i) := 0;  -- unblanked same-edge bleed")
            add("                        inst_seg(i) := 0;")
            add("                    end loop;")
            add("                    dig_edges := 0;")
            add("                    any_ghost := false;")
        add("                    for k in 1 to n loop")
        add("                        wait until falling_edge(clk);")
        if total_bits:
            add("                        for i in obs'range loop")
            add("                            if obs(i) = '1' then")
            add("                                highv(i) := highv(i) + 1;")
            add("                            end if;")
            add("                        end loop;")
        if has_coin:
            add("                        seg_chg := false;")
            add("                        dig_chg := false;")
            add("                        prev_dig_on := false;")
            for ss in sorted(coin_seg_exprs):
                s_expr = coin_seg_exprs[ss]
                add(f"                        if seg_prev({ss}) /= 'U' and {s_expr} /= seg_prev({ss}) then seg_chg := true; end if;")
            for dd in sorted(coin_dig_exprs):
                d_expr = coin_dig_exprs[dd]
                add(f"                        if dig_prev({dd}) = {dig_act} then prev_dig_on := true; end if;")
                add(f"                        if dig_prev({dd}) /= 'U' and {d_expr} = {dig_act} and dig_prev({dd}) /= {dig_act} then")
                add("                            dig_edges := dig_edges + 1;")
                add("                            dig_chg := true;")
                add("                        end if;")
            for dd in sorted(coin_dig_exprs):
                d_expr = coin_dig_exprs[dd]
                add(f"                        if {d_expr} = {dig_act} then")
                for ss in sorted(coin_seg_exprs):
                    s_expr = coin_seg_exprs[ss]
                    cell_idx = dd * n_seg + ss
                    add(f"                            if {s_expr} = {seg_act} then")
                    add(f"                                coin({cell_idx}) := coin({cell_idx}) + 1;")
                    add(f"                                if k = n then inst_seg({cell_idx}) := 1; end if;")
                    add("                            end if;")
                    add(f"                            if prev_dig_on and dig_chg and seg_chg and dig_prev({dd}) /= {dig_act} and seg_prev({ss}) = {seg_act} and {s_expr} /= {seg_act} then")
                    add(f"                                ghost_cnt({cell_idx}) := ghost_cnt({cell_idx}) + 1;")
                    add("                                any_ghost := true;")
                    add("                            end if;")
                add("                        end if;")
            for dd in sorted(coin_dig_exprs):
                d_expr = coin_dig_exprs[dd]
                add(f"                        dig_prev({dd}) := {d_expr};")
            for ss in sorted(coin_seg_exprs):
                s_expr = coin_seg_exprs[ss]
                add(f"                        seg_prev({ss}) := {s_expr};")
        if buzzer_index is not None:
            add(f"                        if obs({buzzer_index}) = '0' then")
            add("                            buzz_active := buzz_active + 1;")
            add("                        end if;")
            add(f"                        if buzz_prev /= obs({buzzer_index}) then")
            add("                            buzz_toggles := buzz_toggles + 1;")
            add("                            if buzz_prev = '0' or buzz_prev = '1' then")
            add("                                buzz_edges := buzz_edges + 1;")
            add("                                if buzz_edges = 1 then buzz_t1 := now; end if;")
            add("                                buzz_t2 := now;")
            add("                            end if;")
            add(f"                            buzz_prev := obs({buzzer_index});")
            add("                        end if;")
        if has_lcd:
            add(f"                        if lcd_e_prev = '1' and to_x01(p_{sn[lcd_e]}) = '0' then")
            add("                            -- HD44780 strobe captured mid-burst")
            add("                            lcd_events := lcd_events + 1;")
            add("                            if lcd_events <= %d then" % _MAX_LCD_EVENTS_PER_FRAME)
            add("                            l := null;")
            add("                            write(l, string'(\"L \"));")
            add(f"                            write(l, std_logic'image(p_{sn[lcd_rs]})(2));")
            add("                            write(l, string'(\" \"));")
            add(f"                            write(l, std_logic'image(p_{sn[lcd_rw]})(2));")
            add("                            write(l, string'(\" \"));")
            add("                            nv := 0;")
            add("                            for i in 0 to 7 loop")
            add(f"                                if to_x01(p_{sn[lcd_data]}(i)) = '1' then")
            add("                                    nv := nv + 2 ** i;")
            add("                                end if;")
            add("                            end loop;")
            add("                            write(l, nv);")
            add("                            writeline(output, l);")
            add("                            end if;")
            add("                        end if;")
            add(f"                        lcd_e_prev <= to_x01(p_{sn[lcd_e]});")
        if has_vga:
            add(f"                        vs_now := to_x01(p_{sn[vga_vs]});")
            add(f"                        hs_now := to_x01(p_{sn[vga_hs]});")
            add("                        if vs_prev = '1' and vs_now = '0' then")
            add("                            vga_line := 0; vga_slice := 0; vga_htick := 0;")
            add("                        end if;")
            add("                        if hs_prev = '1' and hs_now = '0' then")
            add("                            -- completed line: emit 8 packed 3-bit active-region samples")
            add("                            if vga_slice >= 8 and vga_line < 525 then")
            add("                                vga_col := 0;")
            add("                                for s in 0 to 7 loop")
            add("                                    vga_col := vga_col * 8 + vga_samp(s);")
            add("                                end loop;")
            add("                                l := null;")
            add("                                write(l, string'(\"G \"));")
            add("                                write(l, vga_line);")
            add("                                write(l, string'(\" \"));")
            add("                                write(l, vga_col);")
            add("                                writeline(output, l);")
            add("                            end if;")
            add("                            if vga_htick >= 16 then")
            add("                                vga_hlen := vga_htick;")
            add("                            end if;")
            add("                            vga_line := vga_line + 1;")
            add("                            vga_slice := 0;")
            add("                            vga_htick := 0;")
            add("                            -- Sample across active video (~18%..98% of line after HSYNC fall)")
            add("                            if vga_hlen >= 32 then")
            add("                                vga_next_t := (vga_hlen * 18) / 100;")
            add("                                vga_step_t := (vga_hlen * 80) / 800;")
            add("                                if vga_step_t < 1 then vga_step_t := 1; end if;")
            add("                            else")
            add("                                vga_next_t := 0;")
            add("                                vga_step_t := 1;")
            add("                            end if;")
            add("                            for s in 0 to 7 loop")
            add("                                vga_samp(s) := 0;")
            add("                            end loop;")
            add("                        else")
            add("                            if vga_slice < 8 and vga_htick >= vga_next_t then")
            add("                                vga_samp(vga_slice) := 0;")
            add(f"                                if to_x01(p_{sn[vga_r]}) = '1' then vga_samp(vga_slice) := vga_samp(vga_slice) + 4; end if;")
            add(f"                                if to_x01(p_{sn[vga_g]}) = '1' then vga_samp(vga_slice) := vga_samp(vga_slice) + 2; end if;")
            add(f"                                if to_x01(p_{sn[vga_b]}) = '1' then vga_samp(vga_slice) := vga_samp(vga_slice) + 1; end if;")
            add("                                vga_slice := vga_slice + 1;")
            add("                                vga_next_t := vga_next_t + vga_step_t;")
            add("                            end if;")
            add("                            vga_htick := vga_htick + 1;")
            add("                        end if;")
            add("                        vs_prev := vs_now; hs_prev := hs_now;")
        if has_uart_tx:
            add(f"                        utx_now := to_x01(p_{sn[uart_tx_port]});")
            add("                        if utx_prev /= utx_now then")
            add("                            utx_count := utx_count + 1;")
            add("                            if utx_count <= 512 then")
            add("                                l := null;")
            add("                                write(l, string'(\"X \"));")
            add("                                write(l, integer(now / ONE_S));")
            add("                                write(l, string'(\" \"));")
            add("                                write(l, integer((now mod ONE_S) / ONE_NS));")
            add("                                write(l, string'(\" \"));")
            add("                                write(l, std_logic'image(utx_now)(2));")
            add("                                writeline(output, l);")
            add("                            end if;")
            add("                            utx_prev := utx_now;")
            add("                        end if;")
        add("                    end loop;")
        add("                end if;")
    # ----- frame emission -----
    add("                l := null;")
    add("                write(l, string'(\"F \"));")
    # Simulated time as TWO integers (seconds, ns-within-second).  A plain
    # integer(now / 1 ns) overflows the 32-bit VHDL integer once sim time
    # passes 2^31 ns (~2.147 s) — "ghdl:error: overflow detected" — killing
    # every long-running live session.  now / 1 ns stays integer-typed in
    # GHDL even through textio write(), so split it instead; the Python
    # frame reader reassembles exact nanoseconds as a double.
    add("                write(l, integer(now / ONE_S));")
    add("                write(l, string'(\" \"));")
    add("                write(l, integer((now mod ONE_S) / ONE_NS));")
    add("                writeline(output, l);")
    add("                write(l, string'(\"N \"));")
    add("                write(l, n);")
    add("                writeline(output, l);")
    for p in outputs:
        sp = pspec[p.name]
        is_meta_vec = sp["is_vec"] or sp["width"] > 1
        if not is_meta_vec:
            add(f"                write(l, string'(\"V {p.name}=\" & std_logic'image({_sb(f'p_{sn[p.name]}', p)})(2)));")
        else:
            add(f"                write(l, string'(\"V {p.name}=\" & metastr({_sl(f'p_{sn[p.name]}', p)})));")
        add("                writeline(output, l);")
    if total_bits:
        add("                if n > 0 then")
        for p in outputs:
            w = pspec[p.name]["width"]
            base = next(flat for pp, _b, flat in layout if pp is p)
            add(f"                write(l, string'(\"D {p.name} \"));")
            for b in range(w):
                idx = base + b
                add(f"                write(l, highv({idx}));" if event_mode
                    else f"                write(l, highv({idx}) * 1000 / n);")
                if b < w - 1:
                    add("                write(l, string'(\",\"));")
            add("                writeline(output, l);")
        add("                end if;")
    if has_coin:
        add("                if n > 0 then")
        add("                write(l, string'(\"C \"));")
        add("                for i in coin'range loop")
        add("                    write(l, coin(i));" if event_mode
            else "                    write(l, coin(i) * 1000 / n);")
        add(f"                    if i < {n_coin - 1} then")
        add("                        write(l, string'(\",\"));")
        add("                    end if;")
        add("                end loop;")
        add("                writeline(output, l);")
        add("                write(l, string'(\"E \"));")
        add("                write(l, dig_edges);")
        add("                writeline(output, l);")
        add("                write(l, string'(\"I \"));")
        add("                for i in inst_seg'range loop")
        add("                    write(l, inst_seg(i));")
        add(f"                    if i < {n_coin - 1} then")
        add("                        write(l, string'(\",\"));")
        add("                    end if;")
        add("                end loop;")
        add("                writeline(output, l);")
        add("                if any_ghost then")
        add("                    write(l, string'(\"H \"));")
        add("                    for i in ghost_cnt'range loop")
        add("                        if ghost_cnt(i) > 0 then")
        add("                            write(l, 180);")
        add("                        else")
        add("                            write(l, 0);")
        add("                        end if;")
        add(f"                        if i < {n_coin - 1} then")
        add("                            write(l, string'(\",\"));")
        add("                        end if;")
        add("                    end loop;")
        add("                    writeline(output, l);")
        add("                end if;")
        add("                end if;")
    if buzzer_index is not None:
        add("                write(l, string'(\"B \"));")
        add("                write(l, buzz_toggles);")
        add("                write(l, string'(\" \"));")
        add("                write(l, buzz_active);")
        add("                -- exact edge timestamps (ns before the frame end) so the")
        add("                -- UI derives pitch from edge spacing, not toggle counts")
        add("                -- B <toggles> <active> <firstAgoNs> <lastAgoNs> <edges>")
        add("                if buzz_edges > 0 and (now - buzz_t1) < 2000 ms then")
        add("                    write(l, string'(\" \"));")
        add("                    write(l, integer((now - buzz_t1) / ONE_NS));")
        add("                    write(l, string'(\" \"));")
        add("                    write(l, integer((now - buzz_t2) / ONE_NS));")
        add("                else")
        add("                    write(l, string'(\" -1 -1\"));")
        add("                end if;")
        add("                write(l, string'(\" \"));")
        add("                write(l, buzz_edges);")
        add("                writeline(output, l);")
        add("                buzz_toggles := 0;")
        add("                buzz_edges := 0;")
        add("                buzz_active := 0;")
    add("                write(l, string'(\"END\"));")
    add("                writeline(output, l);")
    add("                flush(output);")
    if has_uart_rx:
        add("            elsif l'length >= 11 and l(1) = 'U' then")
        add("                -- U<baud8><hex2>: one 8N1 frame onto the RXD pin")
        add("                nv := num(buf, 2, 8);")
        add("                if nv > 0 then")
        add("                    bit_time := (1_000_000_000 / nv) * 1 ns;")
        add("                    bval := hexbyte(buf, 10);")
        add(f"                    p_{sn[uart_rx_port]} <= '0';           -- start bit")
        add("                    wait for bit_time;")
        add("                    for b in 0 to 7 loop")
        add("                        if ((bval / 2 ** b) mod 2) = 1 then")
        add(f"                            p_{sn[uart_rx_port]} <= '1';")
        add("                        else")
        add(f"                            p_{sn[uart_rx_port]} <= '0';")
        add("                        end if;")
        add("                        wait for bit_time;")
        add("                    end loop;")
        add(f"                    p_{sn[uart_rx_port]} <= '1';           -- stop bit")
        add("                    wait for bit_time;")
        add("                    wait for bit_time;                 -- inter-frame gap")
        add("                end if;")
    if has_ps2:
        add("            elsif l'length >= 3 and l(1) = 'P' then")
        add("                -- P<hex2>: one PS/2 scancode frame (device-clocked,")
        add("                -- start + 8 data LSB-first + odd parity + stop)")
        add("                bval := hexbyte(buf, 2);")
        add("                ones := 0;")
        add("                for b in 0 to 7 loop")
        add("                    ones := ones + ((bval / 2 ** b) mod 2);")
        add("                end loop;")
        add(f"                p_{sn[ps2_data_port]} <= '0';          -- start bit")
        add("                wait for 5 us;")
        add(f"                p_{sn[ps2_clk_port]} <= '0';")
        add("                wait for 30 us;")
        add(f"                p_{sn[ps2_clk_port]} <= '1';")
        add("                wait for 30 us;")
        add("                for b in 0 to 7 loop")
        add("                    if ((bval / 2 ** b) mod 2) = 1 then")
        add(f"                        p_{sn[ps2_data_port]} <= '1';")
        add("                    else")
        add(f"                        p_{sn[ps2_data_port]} <= '0';")
        add("                    end if;")
        add("                    wait for 5 us;")
        add(f"                    p_{sn[ps2_clk_port]} <= '0';")
        add("                    wait for 30 us;")
        add(f"                    p_{sn[ps2_clk_port]} <= '1';")
        add("                    wait for 30 us;")
        add("                end loop;")
        add("                -- odd parity (total ones including parity = odd)")
        add("                if (ones mod 2) = 0 then")
        add(f"                    p_{sn[ps2_data_port]} <= '1';")
        add("                else")
        add(f"                    p_{sn[ps2_data_port]} <= '0';")
        add("                end if;")
        add("                wait for 5 us;")
        add(f"                p_{sn[ps2_clk_port]} <= '0';")
        add("                wait for 30 us;")
        add(f"                p_{sn[ps2_clk_port]} <= '1';")
        add("                wait for 30 us;")
        add("                -- stop bit")
        add(f"                p_{sn[ps2_data_port]} <= '1';")
        add("                wait for 5 us;")
        add(f"                p_{sn[ps2_clk_port]} <= '0';")
        add("                wait for 30 us;")
        add(f"                p_{sn[ps2_clk_port]} <= '1';")
        add("                wait for 30 us;")
        add("                wait for 200 us;                   -- inter-frame gap")
    if has_ir:
        add("            elsif l'length >= 5 and l(1) = 'R' then")
        add("                -- R<addr hex2><cmd hex2>: one NEC frame, active-low bursts")
        add("                ir_addr := hexbyte(buf, 2);")
        add("                ir_cmd := hexbyte(buf, 4);")
        add(f"                p_{sn[ir_port]} <= '0';")
        add("                wait for 9000 us;                  -- 9 ms leader burst")
        add(f"                p_{sn[ir_port]} <= '1';")
        add("                wait for 4500 us;                  -- 4.5 ms space")
        add("                for b in 0 to 31 loop")
        add("                    if b < 8 then ir_byte := ir_addr;")
        add("                    elsif b < 16 then ir_byte := 255 - ir_addr;")
        add("                        elsif b < 24 then ir_byte := ir_cmd;")
        add("                            else ir_byte := 255 - ir_cmd; end if;")
        add("                    pbit := (ir_byte / 2 ** (b mod 8)) mod 2;")
        add(f"                    p_{sn[ir_port]} <= '0';")
        add("                    wait for 560 us;")
        add(f"                    p_{sn[ir_port]} <= '1';")
        add("                    if pbit = 1 then")
        add("                        wait for 1690 us;")
        add("                    else")
        add("                        wait for 560 us;")
        add("                    end if;")
        add("                end loop;")
        add(f"                p_{sn[ir_port]} <= '1';")
        add("                wait for 5000 us;                  -- trailing gap")
    if i2c_wired and any(str(b.get("model", "")).lower() == "lm75" for b in i2c_wired):
        add("            elsif l'length >= 9 and l(1) = 'M' then")
        add("                -- M<sign><magnitude8>: live LM75 ambient temperature (C)")
        add("                nv := num(buf, 3, 8);")
        add("                if dig(buf, 2) = 1 then")
        add("                    nv := -nv;")
        add("                end if;")
        for _bus, amb in ambient_signals:
            add(f"                {amb} <= nv;")
        add("                wait for 1 us;")
    add("            elsif l'length >= 1 and l(1) = 'Q' then")
    add("                exit;")
    add("            end if;")
    add("        end loop;")
    add("        done <= true;")
    add("        wait;")
    add("    end process;")
    add("end architecture;")

    return {
        "vhdl": "\n".join(lines) + "\n",
        "entity": entity.name,
        "inputs": [p.name for p in inputs],
        "int_inputs": [p.name for p in int_inputs],
        "outputs": [p.name for p in outputs],
        "widths": {p.name: pspec[p.name]["width"] for p in outputs},
        "total_bits": total_bits,
        "buzzer_index": buzzer_index,
        "models": sorted(models_used),
    }
