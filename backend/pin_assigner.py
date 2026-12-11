"""Smart pin auto-assigner: maps a design's top-level ports to board pins.

Names are only a tie-breaker.  Each port's *role* is inferred from what the
HDL code actually does with it, the way an instructor reads a design:

* input used in ``rising_edge(x)`` / ``x'event`` / ``posedge x``   -> clock
* input tested before the clock edge (``if x = '0'`` / ``!x``) and
  clearing registers, or in a Verilog sensitivity list next to the
  clock                                                             -> reset
* 7/8-bit output assigned several bit patterns (``"1000000"``…)      -> SEG
* 2..4-bit output cycling one-hot/one-cold codes (``"1110"``…) in a
  design that also drives segments                                  -> DIG
* 1-bit output toggled (``x <= not x``) by a counter at audio rate  -> buzzer
* 1-bit output toggled by a slow counter, or plain logic            -> LED
* everything else falls back to the remaining LEDs / KEYs, with the
  confidence lowered so the UI flags it for review.

The result also explains every decision (``reason``) so users (and terminal
agents) can see *why* a pin was chosen.  ``apply_to_qsf`` merges the
assignments into the project's ``.qsf`` (the format Quartus itself uses),
which the app live-reloads into the Pin Planner.
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Dict, Iterable, List, Optional, Sequence, Tuple

IO_STANDARD = "3.3-V LVTTL"
QSF_MARK = "# --- Pin assignments (Cyclone IV Studio smart assigner) ---"

# ----------------------------------------------------------------- ports --


@dataclass
class PortInfo:
    name: str
    direction: str  # in | out | inout
    width: int = 1
    left: Optional[int] = None
    right: Optional[int] = None
    downto: bool = True

    @property
    def is_vector(self) -> bool:
        return self.left is not None and self.right is not None

    def nodes(self) -> List[Tuple[str, int]]:
        """[(qsf node name, bit offset from the low index)] low bit first."""
        if not self.is_vector:
            return [(self.name, 0)]
        lo, hi = min(self.left, self.right), max(self.left, self.right)
        return [(f"{self.name}[{b}]", b - lo) for b in range(lo, hi + 1)]


@dataclass
class EntityInfo:
    name: str
    ports: List[PortInfo] = field(default_factory=list)


def _norm_dir(d: str) -> str:
    d = (d or "").lower()
    if d in ("in", "input"):
        return "in"
    if d in ("inout",):
        return "inout"
    return "out"


def _vhdl_entities(name: str, code: str) -> List[EntityInfo]:
    from .vhdl_parser import VHDLParser

    try:
        design = VHDLParser().parse(code)
    except Exception:
        return []
    out = []
    for ent in design.entities:
        ports = []
        for p in ent.ports:
            vec = p.left is not None and p.right is not None and "vector" in (p.type_text or "").lower() \
                or bool(re.search(r"\(\s*\w+\s+(?:downto|to)\s+\w+\s*\)", p.type_text or "", re.I))
            ports.append(PortInfo(
                name=p.name, direction=_norm_dir(p.direction), width=max(1, p.width or 1),
                left=p.left if vec else None, right=p.right if vec else None, downto=p.downto,
            ))
        out.append(EntityInfo(ent.name, ports))
    return out


def _verilog_entities(name: str, code: str) -> List[EntityInfo]:
    try:
        from .verilog_support import parse_verilog_design
        design = parse_verilog_design(code, name)
    except Exception:
        return []
    out = []
    for ent in design.entities:
        ports = []
        for p in ent.ports:
            vec = (p.width or 1) > 1 or p.left is not None and p.left != p.right
            ports.append(PortInfo(
                name=p.name, direction=_norm_dir(p.direction), width=max(1, p.width or 1),
                left=(p.left if p.left is not None else (p.width or 1) - 1) if vec else None,
                right=(p.right if p.right is not None else 0) if vec else None, downto=p.downto,
            ))
        out.append(EntityInfo(ent.name, ports))
    return out


def _is_verilog(name: str) -> bool:
    return name.lower().endswith((".v", ".sv"))


def _strip_comments(code: str, verilog: bool) -> str:
    if verilog:
        code = re.sub(r"/\*.*?\*/", " ", code, flags=re.S)
        return re.sub(r"//[^\n]*", "", code)
    return re.sub(r"--[^\n]*", "", code)


def pick_top(entities: Sequence[EntityInfo], code_lc: str, top: Optional[str]) -> Optional[EntityInfo]:
    if not entities:
        return None
    if top:
        for e in entities:
            if e.name.lower() == top.lower():
                return e
    # The top is the entity nobody instantiates; prefer one with a clock.
    candidates = []
    for e in entities:
        n = re.escape(e.name.lower())
        inst = re.search(rf"(?:entity\s+work\.{n}\b|:\s*{n}\s+(?:generic|port)\s+map|^\s*{n}\s+(?:#\s*\(|\w+\s*\())", code_lc, re.M)
        if not inst:
            candidates.append(e)
    pool = candidates or list(entities)
    return pool[-1]

# --------------------------------------------------------------- analysis --


_LIT_VHDL = re.compile(r'(?<![\w\'])([box]?)"([0-9a-f_]+)"', re.I)
_LIT_VLOG = re.compile(r"(\d+)\s*'\s*([bhd])\s*([0-9a-fxz_]+)", re.I)
_INT = re.compile(r"(?<![\w.'\"])(\d[\d_]*)(?![\w.'\"])")
_IDENT = re.compile(r"[a-z_]\w*")
_KEYWORDS = {
    "if", "then", "else", "elsif", "end", "process", "begin", "case", "when", "others", "and", "or",
    "not", "xor", "nand", "nor", "rising_edge", "falling_edge", "to_unsigned", "unsigned", "signed",
    "std_logic_vector", "integer", "natural", "range", "downto", "to", "is", "of", "for", "loop",
    "assign", "always", "posedge", "negedge", "reg", "wire", "module", "endmodule", "to_integer",
    "resize", "conv_std_logic_vector", "conv_integer", "select", "with", "null", "generate",
}


def _bits_from_literal(prefix: str, digits: str) -> str:
    digits = digits.replace("_", "").lower()
    p = (prefix or "b").lower()
    if p == "x":
        return "".join(format(int(c, 16), "04b") for c in digits if c in "0123456789abcdef")
    if p == "o":
        return "".join(format(int(c, 8), "03b") for c in digits if c in "01234567")
    return "".join(c for c in digits if c in "01")


def _vlog_bits(width: str, base: str, digits: str) -> str:
    w = int(width)
    digits = digits.replace("_", "").lower()
    try:
        if base.lower() == "b":
            v = int(digits.replace("x", "0").replace("z", "0"), 2)
        elif base.lower() == "h":
            v = int(digits.replace("x", "0").replace("z", "0"), 16)
        else:
            v = int(digits)
    except ValueError:
        return ""
    return format(v, f"0{w}b")[-w:]


def _literals(expr: str, verilog: bool) -> List[str]:
    if verilog:
        return [b for b in (_vlog_bits(*m.groups()) for m in _LIT_VLOG.finditer(expr)) if b]
    return [b for b in (_bits_from_literal(*m.groups()) for m in _LIT_VHDL.finditer(expr)) if b]


def _parse_int(text: str) -> Optional[int]:
    try:
        return int(text.replace("_", ""))
    except ValueError:
        return None


class _Analysis:
    """Lightweight statement-level view of the architecture/module bodies."""

    def __init__(self, sources: Sequence[Tuple[str, str]], clock_hz: float):
        self.clock_hz = clock_hz
        self.assigns: Dict[str, List[str]] = {}     # target -> RHS expressions
        self.assign_blocks: Dict[str, List[int]] = {}  # target -> block ids
        self.blocks: List[str] = []                 # process / always bodies
        self.consts: Dict[str, int] = {}
        self.text = ""
        self.verilog_any = False
        for name, code in sources:
            vl = _is_verilog(name)
            self.verilog_any |= vl
            clean = _strip_comments(code, vl).lower()
            self.text += "\n" + clean
            self._collect_consts(clean, vl)
            self._collect_blocks_and_assigns(clean, vl)

    # constants / parameters / integer defaults
    def _collect_consts(self, t: str, vl: bool) -> None:
        if vl:
            for m in re.finditer(r"\b(?:parameter|localparam)\s+(?:\w+\s+)?(?:\[[^\]]*\]\s*)?(\w+)\s*=\s*(\d[\d_]*)", t):
                v = _parse_int(m.group(2))
                if v is not None:
                    self.consts[m.group(1)] = v
        else:
            for m in re.finditer(r"\b(?:constant|generic)?\s*(\w+)\s*:\s*(?:integer|natural|positive)[^;:=]*:=\s*(\d[\d_]*)", t):
                v = _parse_int(m.group(2))
                if v is not None:
                    self.consts.setdefault(m.group(1), v)

    def _collect_blocks_and_assigns(self, t: str, vl: bool) -> None:
        if vl:
            parts = re.split(r"\b(?=always\b|assign\b|initial\b)", t)
        else:
            parts = re.split(r"\bend\s+process\b[^;]*;", t)
        for part in parts:
            bid = len(self.blocks)
            if vl:
                body = part.split("endmodule")[0]
            else:
                pm = re.search(r"\bprocess\b", part)
                body = part[pm.start():] if pm else part
                # Concurrent statements before the process belong to no block.
                pre = part[:pm.start()] if pm else ""
                if pre:
                    self._statements(pre, vl, -1)
            self.blocks.append(body)
            self._statements(body, vl, bid)

    def _statements(self, body: str, vl: bool, bid: int) -> None:
        if vl:
            chunks = re.split(r";|\bbegin\b|\bend\b|\belse\b", body)
        else:
            chunks = re.split(r";|\bthen\b|\bbegin\b|\belse\b|\bloop\b|\bis\b", body)
        for st in chunks:
            st = st.strip()
            if not st:
                continue
            if vl:
                st = re.sub(r"^(?:if|else\s+if|always\s*@\s*\([^)]*\)|always\s*@\*|assign)\s*", "", st)
                if st.startswith("("):
                    depth = 0
                    for i, ch in enumerate(st):
                        depth += ch == "("
                        depth -= ch == ")"
                        if depth == 0:
                            st = st[i + 1:].strip()
                            break
                st = re.sub(r"^[\w'\s,]+:(?!=)\s*", "", st)  # case item label
                m = re.search(r"\b([a-z_]\w*)\s*(?:\[[^\]]*\])?\s*(<=|=)(?!=)\s*(.+)$", st, re.S)
            else:
                if re.match(r"^(?:if|elsif|while|until|wait|case|return)\b", st):
                    continue
                m = re.search(r"\b([a-z_]\w*)\s*(?:\([^()]*\))?\s*(<=)\s*(.+)$", st, re.S)
            if not m:
                continue
            tgt, rhs = m.group(1), m.group(3).strip()
            if tgt in _KEYWORDS:
                continue
            self.assigns.setdefault(tgt, []).append(rhs)
            self.assign_blocks.setdefault(tgt, []).append(bid)

    # ------------------------------------------------------------ queries --
    def sources_of(self, name: str, depth: int = 3, deps: bool = False) -> List[str]:
        """``name`` plus identifiers it is a plain alias of (x <= sig / ~sig).

        With ``deps`` every identifier on the right-hand side counts (used
        for 1-bit outputs such as ``buzzer <= tone or not enable``).
        """
        seen = [name]
        frontier = [name]
        for _ in range(depth):
            nxt = []
            for n in frontier:
                for rhs in self.assigns.get(n, []):
                    if deps:
                        found = [t for t in _IDENT.findall(rhs) if t not in _KEYWORDS and t not in self.consts]
                    else:
                        mm = re.fullmatch(r"\(?\s*(?:not\s+|~\s*|!\s*)?([a-z_]\w*)\s*\)?", rhs.strip())
                        found = [mm.group(1)] if mm and mm.group(1) not in _KEYWORDS else []
                    for t in found:
                        if t not in seen:
                            seen.append(t)
                            nxt.append(t)
            frontier = nxt
        return seen

    def literals_for(self, name: str, width: int) -> List[str]:
        lits: List[str] = []
        vl = self.verilog_any
        for n in self.sources_of(name):
            for rhs in self.assigns.get(n, []):
                for b in _literals(rhs, vl) + (_literals(rhs, not vl)):
                    if len(b) == width:
                        lits.append(b)
        return lits

    def toggle_blocks(self, name: str) -> List[int]:
        out = []
        for n in self.sources_of(name, depth=2, deps=True):
            for rhs, bid in zip(self.assigns.get(n, []), self.assign_blocks.get(n, [])):
                if re.fullmatch(rf"\(?\s*(?:not\s+|~\s*|!\s*){re.escape(n)}\s*\)?", rhs.strip()):
                    out.append(bid)
        return out

    def block_counts(self, bid: int) -> List[int]:
        """Integer limits a toggle's block compares against (incl. constants)."""
        if bid < 0 or bid >= len(self.blocks):
            return []
        body = self.blocks[bid]
        vals: List[int] = []
        for m in _INT.finditer(body):
            v = _parse_int(m.group(1))
            if v is not None and v >= 2:
                vals.append(v)
        for ident in set(_IDENT.findall(body)):
            if ident in self.consts:
                vals.append(self.consts[ident])
            # one level of signal indirection: limit <= TONE_500HZ;
            for rhs in self.assigns.get(ident, []):
                for tok in _IDENT.findall(rhs):
                    if tok in self.consts:
                        vals.append(self.consts[tok])
                for m in _INT.finditer(rhs):
                    v = _parse_int(m.group(1))
                    if v is not None and v >= 2:
                        vals.append(v)
        return [v for v in vals if v >= 2]

    def toggle_rate(self, name: str) -> Optional[str]:
        """'audio' / 'slow' / None for an output toggled by a counter."""
        bids = self.toggle_blocks(name)
        if not bids:
            return None
        freqs = []
        for bid in bids:
            for n in self.block_counts(bid):
                freqs.append(self.clock_hz / (2.0 * (n + 1)))
        if any(20.0 <= f <= 20000.0 for f in freqs):
            return "audio"
        if freqs and all(f < 20.0 for f in freqs):
            return "slow"
        return "toggle"

    def edge_uses(self, name: str) -> int:
        n = re.escape(name)
        pats = [rf"\brising_edge\s*\(\s*{n}\s*\)", rf"\bfalling_edge\s*\(\s*{n}\s*\)",
                rf"\b{n}\s*'\s*event\b", rf"\bposedge\s+{n}\b", rf"\bnegedge\s+{n}\b"]
        return sum(len(re.findall(p, self.text)) for p in pats)

    def vhdl_clock_edges(self, name: str) -> int:
        n = re.escape(name)
        return len(re.findall(rf"\b(?:rising_edge|falling_edge)\s*\(\s*{n}\s*\)|\b{n}\s*'\s*event\b", self.text))

    def reset_polarity(self, name: str) -> Optional[str]:
        """'low' / 'high' when ``name`` gates register clears like a reset."""
        n = re.escape(name)
        lo = re.search(rf"\bif\s*\(?\s*{n}\s*=\s*'0'\s*\)?\s*then|\bif\s*\(\s*(?:!|~)\s*{n}\s*\)|\bif\s*\(\s*{n}\s*==\s*(?:1'b)?0\s*\)", self.text)
        hi = re.search(rf"\bif\s*\(?\s*{n}\s*=\s*'1'\s*\)?\s*then|\bif\s*\(\s*{n}\s*\)|\bif\s*\(\s*{n}\s*==\s*(?:1'b)?1\s*\)", self.text)
        # Must be next to a clocked construct and clear something.
        near = None
        for m in (lo, hi):
            if not m:
                continue
            window = self.text[m.start(): m.start() + 400]
            clears = re.search(r"<=\s*(?:\(\s*others\s*=>\s*'0'\s*\)|'0'|0\b|\"0+\"|\d+'[bdh]0+\b)|=\s*(?:\d+'[bdh]0+|0)\s*;", window)
            clocked = re.search(r"rising_edge|falling_edge|'event|posedge|negedge", self.text[max(0, m.start() - 300): m.start() + 600])
            if clears and clocked:
                near = "low" if m is lo else "high"
                break
        return near

    def async_reset(self, name: str) -> bool:
        """VHDL ``if x = '0' then ... elsif rising_edge(clk)`` (async reset)."""
        n = re.escape(name)
        return bool(re.search(
            rf"\bif\s*\(?\s*{n}\s*=\s*'[01]'\s*\)?\s*then(?:(?!\bend\s+if\b).){{0,600}}?\belsif\s*\(?\s*(?:rising_edge|falling_edge|\w+\s*'\s*event)",
            self.text, re.S))

    def in_sensitivity_with_edge(self, name: str) -> bool:
        n = re.escape(name)
        return bool(re.search(rf"@\s*\([^)]*(?:posedge|negedge)\s+{n}\b[^)]*\bor\b|@\s*\([^)]*\bor\s+(?:posedge|negedge)\s+{n}\b", self.text))

    def used_in_logic(self, name: str) -> bool:
        return bool(re.search(rf"\b{re.escape(name)}\b", self.text))

# ------------------------------------------------------------ name hints --


def _tokens(name: str) -> List[str]:
    s = re.sub(r"([a-z])([A-Z])", r"\1_\2", name)
    return [t for t in re.split(r"[_\d]+", s.lower()) if t]


_HINTS = {
    "clock": {"clk", "clock", "osc", "sysclk", "mclk", "clkin"},
    "reset": {"rst", "reset", "nrst", "rstn", "nreset", "resetn", "clr", "clear", "rst_n"},
    "segment": {"seg", "segs", "segment", "segments", "seven", "sseg", "hex", "ssd", "display", "disp", "led7", "abcdefg"},
    "digit": {"dig", "digit", "digits", "dtube", "tube", "an", "anode", "anodes", "sel", "com", "scan", "en", "enable"},
    "buzzer": {"buzz", "buzzer", "buzzerb", "beep", "beeper", "spk", "speaker", "sound", "tone", "audio", "piezo", "bz", "alarm"},
    "led": {"led", "leds", "light", "lights", "lamp", "out", "y", "q", "z", "f"},
    "button": {"key", "keys", "btn", "btns", "button", "buttons", "sw", "switch", "switches", "pb", "s", "k", "dip", "ckey", "in", "a", "b", "c", "d", "x"},
    "uart_tx": {"tx", "txd", "uart", "serial"},
    "uart_rx": {"rx", "rxd"},
    "vga": {"vga", "hsync", "vsync", "hs", "vs", "red", "green", "blue"},
    "lcd": {"lcd", "rs", "rw", "lcd_e", "lcd_en", "db", "data"},
    "ir": {"ir", "irda", "infrared"},
    "ps2": {"ps", "kbd", "keyboard"},
    "i2c": {"scl", "sda", "i2c", "iic"},
}


def _hint(name: str, role: str) -> bool:
    toks = _tokens(name)
    hints = _HINTS.get(role, set())
    if name.lower() in hints:
        return True
    strong = [t for t in toks if t in hints]
    if role in ("led", "button"):
        # one-letter hints only count when the whole name is short (s1, k2, q)
        return any(len(t) > 1 for t in strong) or (len(name) <= 3 and bool(strong))
    return bool(strong)


def _trailing_index(name: str) -> Optional[int]:
    m = re.search(r"(\d+)$", name)
    return int(m.group(1)) if m else None

# --------------------------------------------------------------- assigner --


@dataclass
class _Decision:
    port: PortInfo
    role: str
    confidence: str  # high | medium | low
    reason: str
    pins: List[Tuple[str, str, str]] = field(default_factory=list)  # (node, pin, label)


def _board_pins(board: dict) -> Dict[str, List[Tuple[str, str]]]:
    """role -> [(pin, label)] in board order (taken from the active board)."""
    b = board or {}
    disp = b.get("displays") or {}
    seg_names = ["a", "b", "c", "d", "e", "f", "g", "dp"]
    pins: Dict[str, List[Tuple[str, str]]] = {
        "clock": [(b["clockPin"], "FPGA_CLK (50 MHz)")] if b.get("clockPin") else [],
        "reset": [(b["resetPin"], "RESET button")] if b.get("resetPin") else [],
        "led": [(p, f"led{i + 1}") for i, p in enumerate((b.get("leds") or {}).get("pins") or [])],
        "button": [(p, f"KEY{i + 1}") for i, p in enumerate((b.get("buttons") or {}).get("pins") or [])],
        "segment": [(p, f"SEG{i} ({seg_names[i] if i < 8 else i})") for i, p in enumerate((disp.get("pins") or {}).get("SEG") or [])],
        "digit": [(p, f"DIG{i + 1}") for i, p in enumerate((disp.get("pins") or {}).get("DIG") or [])],
        "buzzer": [((b.get("buzzer") or {}).get("pin"), "beep (buzzer)")] if (b.get("buzzer") or {}).get("pin") else [],
    }
    uart = (b.get("uart") or {}).get("pins") or {}
    pins["uart_tx"] = [(uart["UART_TXD"], "UART_TXD")] if uart.get("UART_TXD") else []
    pins["uart_rx"] = [(uart["UART_RXD"], "UART_RXD")] if uart.get("UART_RXD") else []
    pins["vga"] = [(p, s) for s, p in ((b.get("vga") or {}).get("pins") or {}).items()]
    pins["lcd"] = [(p, s) for s, p in ((b.get("lcd") or {}).get("pins") or {}).items()]
    pins["ir"] = [((b.get("infrared") or {}).get("pin"), "IR")] if (b.get("infrared") or {}).get("pin") else []
    pins["ps2"] = [(p, s) for s, p in ((b.get("ps2") or {}).get("pins") or {}).items()]
    i2c = []
    for bus in (b.get("i2c") or {}).get("buses") or []:
        if bus.get("scl"):
            i2c.append((bus["scl"], f"{bus.get('name', 'I2C')} SCL"))
        if bus.get("sda"):
            i2c.append((bus["sda"], f"{bus.get('name', 'I2C')} SDA"))
    pins["i2c"] = i2c
    return pins


def board_pin_table(board: dict) -> List[Dict[str, str]]:
    """Flat [{role, label, pin}] table of the active board's user pins."""
    rows = []
    for role, lst in _board_pins(board).items():
        for pin, label in lst:
            if pin:
                rows.append({"role": role, "label": label, "pin": pin})
    return rows


def auto_assign(
    sources: Sequence[Tuple[str, str]],
    board: dict,
    top: Optional[str] = None,
    existing: Optional[Dict[str, str]] = None,
) -> Dict[str, Any]:
    """Infer every top-level port's role and pick board pins for it.

    ``sources`` = [(file name, code)].  ``existing`` = {node: pin} already
    fixed by the user; those nodes and pins are kept and not reused.
    """
    hdl = [(n, c) for n, c in sources if re.search(r"\.(vhd|vhdl|v|sv)$", n, re.I)]
    entities: List[EntityInfo] = []
    for n, c in hdl:
        entities.extend(_verilog_entities(n, c) if _is_verilog(n) else _vhdl_entities(n, c))
    clock_hz = float((board or {}).get("clockHz") or 50e6)
    an = _Analysis(hdl, clock_hz)
    ent = pick_top(entities, an.text, top)
    if ent is None:
        return {"ok": False, "error": "No entity/module with ports found in the sources.", "assignments": {}, "ports": []}

    board_pins = _board_pins(board)
    existing = {k: v for k, v in (existing or {}).items() if v}
    used_pins = {v.upper() for v in existing.values()}
    decisions: List[_Decision] = []
    warnings: List[str] = []

    ins = [p for p in ent.ports if p.direction == "in"]
    outs = [p for p in ent.ports if p.direction == "out"]
    inouts = [p for p in ent.ports if p.direction == "inout"]
    decided: Dict[str, _Decision] = {}

    def decide(p: PortInfo, role: str, conf: str, reason: str) -> None:
        decided[p.name] = _Decision(p, role, conf, reason)

    # ---- clock: strongest evidence is an edge in the code --------------
    edge = {p.name: an.edge_uses(p.name) for p in ins if p.width == 1}
    vhdl_edge = {p.name: an.vhdl_clock_edges(p.name) for p in ins if p.width == 1}
    clock_cands = sorted((n for n, c in edge.items() if c), key=lambda n: (-vhdl_edge[n], -edge[n]))
    resets_seen = set()
    for p in ins:
        if p.width == 1 and an.in_sensitivity_with_edge(p.name) and an.reset_polarity(p.name):
            resets_seen.add(p.name)
    clock_name = next((n for n in clock_cands if n not in resets_seen), None)
    if clock_name:
        cp = next(p for p in ins if p.name == clock_name)
        decide(cp, "clock", "high", f"used as the clock edge (rising_edge/posedge {clock_name}) in the code")
    else:
        for p in ins:
            if p.width == 1 and _hint(p.name, "clock"):
                decide(p, "clock", "medium", "named like a clock (no clock edge found in the code)")
                break

    # ---- reset ----------------------------------------------------------
    for p in ins:
        if p.name in decided or p.width != 1:
            continue
        pol = an.reset_polarity(p.name)
        structural = p.name in resets_seen or an.async_reset(p.name)
        if pol and (structural or _hint(p.name, "reset")):
            if pol == "low":
                how = "async reset before the clock edge" if structural else "named like a reset"
                decide(p, "reset", "high" if structural else "medium",
                       f"clears registers when '0' (active-low, {how}), matching the board RESET button")
            else:
                decide(p, "reset", "medium", "clears registers when '1' (active-high reset)")
                warnings.append(
                    f"'{p.name}' is an active-high reset, but every button on this board is active-low "
                    f"(reads '1' when released), so on real hardware the design stays in reset until "
                    f"RESET is pressed. Use 'if {p.name} = '0'' (active-low) to match the board.")
            break
    if not any(d.role == "reset" for d in decided.values()):
        for p in ins:
            if p.name not in decided and p.width == 1 and _hint(p.name, "reset"):
                decide(p, "reset", "medium", "named like a reset")
                break

    # ---- outputs from code behaviour -------------------------------------
    seg_ports, dig_ports = [], []
    for p in outs:
        lits = an.literals_for(p.name, p.width)
        distinct = set(lits)
        if p.width in (7, 8) and (len(distinct) >= 3 or (_hint(p.name, "segment") and distinct)):
            seg_ports.append(p)
            decide(p, "segment", "high",
                   f"{p.width}-bit output assigned {len(distinct)} different segment patterns (e.g. \"{sorted(distinct)[0]}\")")
        elif p.width in (7, 8) and _hint(p.name, "segment"):
            seg_ports.append(p)
            decide(p, "segment", "medium", f"{p.width}-bit output named like a 7-segment bus")
    for p in outs:
        if p.name in decided or not 2 <= p.width <= 4:
            continue
        lits = set(an.literals_for(p.name, p.width))
        onehot = {b for b in lits if b.count("0") == 1 or b.count("1") == 1}
        if seg_ports and len(onehot) >= 2:
            dig_ports.append(p)
            decide(p, "digit", "high",
                   f"{p.width}-bit output cycling one-hot digit-select codes ({', '.join(sorted(onehot)[:4])}) next to the segment bus")
        elif seg_ports and _hint(p.name, "digit"):
            dig_ports.append(p)
            decide(p, "digit", "medium", "named like a digit select next to the segment bus")

    for p in outs:
        if p.name in decided or p.width != 1:
            continue
        rate = an.toggle_rate(p.name)
        if rate == "audio":
            decide(p, "buzzer", "high", "toggled by a counter at an audible frequency (20 Hz-20 kHz) -> passive buzzer")
        elif _hint(p.name, "buzzer"):
            decide(p, "buzzer", "medium" if rate != "slow" else "low", "named like a buzzer/beeper")
        elif _hint(p.name, "uart_tx") and re.search(r"\b(?:434|217|868|1302|2604|5208|10416)\b", an.text):
            decide(p, "uart_tx", "high", "serial output with a UART baud-rate divider in the code")
        elif _hint(p.name, "uart_tx"):
            decide(p, "uart_tx", "medium", "named like a UART transmit line")
        elif rate == "slow":
            decide(p, "led", "high", "toggled by a slow counter (visible blink) -> LED")

    # name-led peripherals (VGA / LCD / IR / PS2 / I2C / UART RX)
    for p in ins + outs + inouts:
        if p.name in decided:
            continue
        for role in ("vga", "lcd", "uart_rx", "ir", "ps2", "i2c"):
            if role == "uart_rx" and p.direction != "in":
                continue
            if _hint(p.name, role):
                decide(p, role, "medium", f"named like a {role.upper().replace('_', ' ')} signal")
                break

    # ---- by elimination ---------------------------------------------------
    for p in outs:
        if p.name not in decided:
            if _hint(p.name, "led"):
                decide(p, "led", "medium", "output named like an LED")
            else:
                decide(p, "led", "low", "plain logic output - shown on an LED (check this)")
    for p in ins:
        if p.name not in decided:
            if _hint(p.name, "button"):
                decide(p, "button", "medium", "input read by the logic, named like a key/switch")
            else:
                decide(p, "button", "low", "input read by the logic - wired to a KEY (check this)")
    for p in inouts:
        if p.name not in decided:
            decide(p, "io", "low", "bidirectional port with no matching peripheral - assign it manually")

    # ---- pick pins --------------------------------------------------------
    def take(role: str, want: Optional[int] = None, match_label: Optional[str] = None) -> Optional[Tuple[str, str]]:
        pool = board_pins.get(role, [])
        if match_label is not None:
            for pin, label in pool:
                if pin and pin.upper() not in used_pins and match_label in label.lower():
                    used_pins.add(pin.upper())
                    return pin, label
            return None
        if want is not None and 0 <= want < len(pool):
            pin, label = pool[want]
            if pin and pin.upper() not in used_pins:
                used_pins.add(pin.upper())
                return pin, label
        for pin, label in pool:
            if pin and pin.upper() not in used_pins:
                used_pins.add(pin.upper())
                return pin, label
        return None

    def index_base(ports: Iterable[PortInfo]) -> int:
        idx = [_trailing_index(p.name) for p in ports if p.width == 1]
        idx = [i for i in idx if i is not None]
        return 0 if idx and min(idx) == 0 else 1

    order = {name: i for i, name in enumerate(p.name for p in ent.ports)}
    ordered = sorted(decided.values(), key=lambda d: order[d.port.name])
    led_base = index_base(d.port for d in ordered if d.role == "led")
    key_base = index_base(d.port for d in ordered if d.role == "button")

    # Numbered ports first so led3 lands on led3 even if declared out of order.
    def prio(d: _Decision) -> Tuple[int, int]:
        return (0 if _trailing_index(d.port.name) is not None and d.port.width == 1 else 1, order[d.port.name])

    unassigned: List[Dict[str, str]] = []
    for d in sorted(ordered, key=prio):
        for node, off in d.port.nodes():
            if node in existing:
                d.pins.append((node, existing[node].upper(), "kept (already assigned)"))
                continue
            got = None
            if d.role in ("led", "button") and d.port.width == 1:
                ti = _trailing_index(d.port.name)
                base = led_base if d.role == "led" else key_base
                got = take(d.role, (ti - base) if ti is not None else None)
            elif d.role in ("segment", "digit", "led", "button"):
                got = take(d.role, off)
            elif d.role == "vga":
                n = d.port.name.lower()
                key = ("hsync" if re.search(r"h(?:s|sync)", n) else "vsync" if re.search(r"v(?:s|sync)", n)
                       else "vga_r" if re.search(r"(?:^|_)r(?:ed)?$", n) else "vga_g" if re.search(r"(?:^|_)g(?:reen)?$", n)
                       else "vga_b" if re.search(r"(?:^|_)b(?:lue)?$", n) else None)
                got = take("vga", match_label=key) if key else None
            elif d.role == "lcd":
                n = d.port.name.lower()
                if d.port.width > 1:
                    got = take("lcd", match_label=f"lcd_d{off}")
                else:
                    key = "lcd_rs" if n.endswith("rs") else "lcd_rw" if n.endswith("rw") else \
                        "lcd_e" if re.search(r"(?:^|_)e(?:n)?$", n) else None
                    got = take("lcd", match_label=key) if key else None
            elif d.role == "i2c":
                got = take("i2c", match_label="scl" if "scl" in d.port.name.lower() else "sda")
            elif d.role in board_pins:
                got = take(d.role)
            if got:
                d.pins.append((node, got[0], got[1]))
            else:
                unassigned.append({"node": node, "port": d.port.name, "role": d.role,
                                   "reason": f"no free board pin left for role '{d.role}'"})

    ports_out = []
    assignments: Dict[str, str] = {}
    for d in ordered:
        for node, pin, _label in d.pins:
            assignments[node] = pin
        ports_out.append({
            "port": d.port.name, "direction": d.port.direction, "width": d.port.width,
            "role": d.role, "confidence": d.confidence, "reason": d.reason,
            "pins": [{"node": n, "pin": p, "label": lb} for n, p, lb in d.pins],
        })
    if unassigned:
        warnings.append(f"{len(unassigned)} node(s) could not be placed - the board has no free pin for them.")
    return {
        "ok": True,
        "top": ent.name,
        "ports": ports_out,
        "assignments": assignments,
        "unassigned": unassigned,
        "warnings": warnings,
        "needsReview": [p["port"] for p in ports_out if p["confidence"] == "low"],
    }

# ------------------------------------------------------------------- qsf --


def _choose_qsf(project_dir: Path, top: str) -> Path:
    qsfs = sorted(project_dir.glob("*.qsf"))
    for q in qsfs:
        try:
            txt = q.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        m = re.search(r"set_global_assignment\s+-name\s+TOP_LEVEL_ENTITY\s+\"?([^\s\"]+)", txt, re.I)
        if m and m.group(1).lower() == top.lower():
            return q
    named = project_dir / f"{top}.qsf"
    if named.exists() or not qsfs:
        return named
    return qsfs[0] if len(qsfs) == 1 else named


def apply_to_qsf(project_dir: str | Path, top: str, assignments: Dict[str, str],
                 device: str = "EP4CE6E22C8", family: str = "Cyclone IV E") -> Path:
    """Merge ``{node: PIN_n}`` into the project's ``.qsf`` (creating it if needed).

    Existing location / IO_STANDARD lines for those nodes are replaced; every
    other line of the user's ``.qsf`` is kept untouched.
    """
    root = Path(project_dir)
    qsf = _choose_qsf(root, top)
    lines: List[str] = []
    if qsf.exists():
        lines = qsf.read_text(encoding="utf-8", errors="replace").splitlines()
    else:
        lines = [
            f'set_global_assignment -name FAMILY "{family}"',
            f"set_global_assignment -name DEVICE {device}",
            f"set_global_assignment -name TOP_LEVEL_ENTITY {top}",
        ]
    targets = {n.lower() for n in assignments}

    def node_of(line: str) -> Optional[str]:
        m = re.search(r"-to\s+\"?([^\s\"]+)\"?\s*$", line.strip())
        return m.group(1).lower() if m else None

    kept = []
    for ln in lines:
        s = ln.strip()
        if s == QSF_MARK:
            continue
        if (s.startswith("set_location_assignment") or ("IO_STANDARD" in s and s.startswith("set_instance_assignment"))) \
                and node_of(s) in targets:
            continue
        kept.append(ln)
    while kept and not kept[-1].strip():
        kept.pop()
    block = ["", QSF_MARK]
    for node, pin in assignments.items():
        block.append(f"set_location_assignment {pin.upper()} -to {node}")
    for node in assignments:
        block.append(f'set_instance_assignment -name IO_STANDARD "{IO_STANDARD}" -to {node}')
    qsf.write_text("\n".join(kept + block) + "\n", encoding="utf-8")
    return qsf


def read_qsf_assignments(project_dir: str | Path, top: str) -> Dict[str, str]:
    qsf = _choose_qsf(Path(project_dir), top)
    if not qsf.exists():
        return {}
    out = {}
    for ln in qsf.read_text(encoding="utf-8", errors="replace").splitlines():
        m = re.match(r"\s*set_location_assignment\s+(PIN_\w+)\s+-to\s+\"?([^\s\"]+)", ln, re.I)
        if m:
            out[m.group(2)] = m.group(1).upper()
    return out


def format_report(result: Dict[str, Any]) -> str:
    """Human/agent-readable table of the assignment result."""
    if not result.get("ok"):
        return f"error: {result.get('error')}"
    rows = [f"Top-level entity: {result['top']}", ""]
    for p in result["ports"]:
        pins = ", ".join(f"{x['node']}->{x['pin']}" for x in p["pins"]) or "(none)"
        rows.append(f"[{p['confidence']:<6}] {p['port']:<16} {p['role']:<9} {pins}")
        rows.append(f"           why: {p['reason']}")
    for w in result.get("warnings", []):
        rows.append(f"warning: {w}")
    if result.get("needsReview"):
        rows.append("review: " + ", ".join(result["needsReview"]) + " (low confidence - check in Pin Planner)")
    return "\n".join(rows)
