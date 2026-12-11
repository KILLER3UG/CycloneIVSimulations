"""Board-reality design-rule checks for practicum designs.

GHDL simulates an *ideal* circuit: a key press arrives exactly between two
clock edges, every derived clock is perfectly aligned, and a reset port does
whatever the testbench drives.  On the RZ-EasyFPGA A2.2 several classic
student designs therefore simulate "correctly" and still misbehave on the
real Cyclone IV.  This module finds those patterns statically, at Compile
time, and explains the physical reason next to the fix:

* ``PRAC-SYNC``  — a top-level input (key / DIP / UART RX ...) is used
  directly in clocked logic.  Every board input is asynchronous to
  CLOCK_50, so the flip-flops that sample it can go metastable or disagree
  with each other (half the FSM sees the press, the other half does not).
* ``PRAC-CLK``   — an internal signal is used as a clock (``rising_edge``
  on a divider output, or a divider output wired to a ``clk`` port).  This
  is a ripple/derived clock: Quartus reports it, TimeQuest cannot constrain
  it, and the skew between the two clock domains causes glitches.
* ``PRAC-RST``   — the reset port is pinned to an active-low board net (the
  RESET key, PIN_25, or KEY1..4) but the design checks ``reset = '1'``:
  the pull-up keeps the line at '1', so the design sits in reset forever
  and only runs while the key is held.

The checks are heuristics over comment-stripped source text (like
``lint.py``); every warning carries file and line so the Problems pane can
jump to it.  They never block compilation.
"""
from __future__ import annotations

import re
from dataclasses import dataclass, field
from typing import Dict, Iterable, List, Optional, Sequence, Set, Tuple

_IDENT = r"[A-Za-z_]\w*"
_EDGE_RE = re.compile(rf"\b(?:rising_edge|falling_edge)\s*\(\s*({_IDENT})\s*\)|\b({_IDENT})\s*'\s*event\b",
                      re.IGNORECASE)
_ARCH_RE = re.compile(rf"\barchitecture\s+({_IDENT})\s+of\s+({_IDENT})\s+is\b", re.IGNORECASE)
_ENTITY_RE = re.compile(rf"\bentity\s+({_IDENT})\s+is\b", re.IGNORECASE)
_PROCESS_RE = re.compile(rf"(?:\b{_IDENT}\s*:\s*)?\bprocess\b", re.IGNORECASE)
_END_PROCESS_RE = re.compile(r"\bend\s+process\b(?:\s+\w+)?\s*;?", re.IGNORECASE)
_ASSIGN_RE = re.compile(rf"({_IDENT})\s*(?:\([^;]*?\))?\s*<=", re.IGNORECASE)
_WITH_SELECT_RE = re.compile(rf"\bselect\s+({_IDENT})\s*(?:\([^;]*?\))?\s*<=", re.IGNORECASE)
_PORT_MAP_RE = re.compile(r"\bport\s+map\s*\(", re.IGNORECASE)
_CLK_FORMAL_RE = re.compile(rf"\b({_IDENT})\s*=>\s*({_IDENT})\b", re.IGNORECASE)
_CLOCK_NAME_RE = re.compile(r"(?:^|_)(clk|clock)(?:_|$|\d)|^clk|clk$|clock", re.IGNORECASE)
_PLAIN_COPY_RE = re.compile(
    rf"^\s*({_IDENT})\s*(?:\([^;]*\))?\s*<=\s*(?:not\s+)?\(?\s*({_IDENT})\s*(?:\([^;]*\))?\s*\)?\s*;\s*$",
    re.IGNORECASE)
_RESET_HIGH_RE_T = r"\b{name}\s*=\s*'1'"
_KEYWORDS = {
    "if", "then", "else", "elsif", "end", "case", "when", "others", "and", "or", "not", "xor", "nand",
    "nor", "xnor", "process", "begin", "is", "of", "to", "downto", "rising_edge", "falling_edge",
    "event", "select", "with", "null", "signal", "variable", "constant", "loop", "for", "while",
    "std_logic", "std_logic_vector", "unsigned", "signed", "integer", "range", "others", "wait",
    "until", "on", "open", "map", "port", "generic", "entity", "work", "all", "abs", "mod", "rem",
    "sll", "srl", "true", "false", "to_unsigned", "to_integer", "resize", "return", "function",
}


def _strip_comments(source: str) -> str:
    """Blank out ``--`` comments while keeping every line (and column) in place."""
    out: List[str] = []
    for line in source.splitlines():
        idx = line.find("--")
        out.append(line if idx < 0 else line[:idx] + " " * (len(line) - idx))
    return "\n".join(out)


def _line_of(text: str, pos: int) -> int:
    return text.count("\n", 0, pos) + 1


def _idents(text: str) -> Set[str]:
    return {m.lower() for m in re.findall(_IDENT, text)} - _KEYWORDS


@dataclass
class _Process:
    start: int  # absolute offset in the stripped source
    end: int
    text: str
    clocked: bool
    clocks: Set[str] = field(default_factory=set)


@dataclass
class _Arch:
    entity: str
    start: int
    body_start: int  # offset just after the architecture's ``begin``
    end: int
    text: str


def _architectures(src: str) -> List[_Arch]:
    """Split a stripped source into architecture bodies."""
    matches = list(_ARCH_RE.finditer(src))
    archs: List[_Arch] = []
    for i, m in enumerate(matches):
        stop = matches[i + 1].start() if i + 1 < len(matches) else len(src)
        # an entity declaration after this architecture also ends it
        nxt = _ENTITY_RE.search(src, m.end(), stop)
        if nxt:
            stop = nxt.start()
        text = src[m.start():stop]
        # the architecture's own ``begin`` is the first one at nesting depth 0
        # that is not inside a function/procedure declaration.
        body_rel = _arch_begin(text)
        archs.append(_Arch(m.group(2).lower(), m.start(), m.start() + body_rel, stop, text))
    return archs


_SUBPROG_RE = re.compile(r"\b(?:function|procedure)\b", re.IGNORECASE)
_BEGIN_RE = re.compile(r"\bbegin\b", re.IGNORECASE)
_END_RE = re.compile(r"\bend\b(\s+(?:if|case|loop|generate|record|units|protected)\b)?", re.IGNORECASE)


def _arch_begin(text: str) -> int:
    """Offset just after the architecture's own ``begin``.

    Function/procedure *bodies* in the declarative region have their own
    ``begin``; they are skipped up to their closing ``end`` (an ``end`` that is
    not ``end if/case/loop/...``, which are the only nested ends a subprogram
    body can contain).
    """
    pos = 0
    while True:
        b = _BEGIN_RE.search(text, pos)
        s = _SUBPROG_RE.search(text, pos)
        if not b:
            return len(text)
        if s and s.start() < b.start():
            semi = text.find(";", s.end())
            is_kw = re.search(r"\bis\b", text[s.end():semi if semi >= 0 else len(text)], re.IGNORECASE)
            if not is_kw:  # a bare declaration: function f(x : t) return t;
                pos = semi + 1 if semi >= 0 else len(text)
                continue
            body = _BEGIN_RE.search(text, s.end())
            if not body:
                return len(text)
            cur = body.end()
            while True:
                e = _END_RE.search(text, cur)
                if not e:
                    return len(text)
                cur = e.end()
                if not e.group(1):
                    break
            semi = text.find(";", cur)
            pos = semi + 1 if semi >= 0 else len(text)
            continue
        return b.end()


def _processes(src: str, start: int, end: int) -> List[_Process]:
    procs: List[_Process] = []
    pos = start
    while True:
        m = _PROCESS_RE.search(src, pos, end)
        if not m:
            break
        e = _END_PROCESS_RE.search(src, m.end(), end)
        if not e:
            break
        text = src[m.start():e.end()]
        clocks = {(g1 or g2).lower() for g1, g2 in _EDGE_RE.findall(text)}
        procs.append(_Process(m.start(), e.end(), text, bool(clocks), clocks))
        pos = e.end()
    return procs


def _concurrent_statements(src: str, arch: _Arch, procs: Sequence[_Process]) -> List[Tuple[int, str]]:
    """``(offset, statement)`` for every ';'-terminated statement outside processes."""
    chunks: List[Tuple[int, str]] = []
    cursor = arch.body_start
    for p in sorted(procs, key=lambda p: p.start):
        if p.start >= arch.body_start:
            chunks.append((cursor, src[cursor:p.start]))
            cursor = p.end
    chunks.append((cursor, src[cursor:arch.end]))
    out: List[Tuple[int, str]] = []
    for base, chunk in chunks:
        offset = 0
        for stmt in chunk.split(";"):
            if stmt.strip():
                lead = len(stmt) - len(stmt.lstrip())
                out.append((base + offset + lead, stmt.strip()))
            offset += len(stmt) + 1
    return out


def _lhs_of(stmt: str) -> Optional[str]:
    m = _WITH_SELECT_RE.search(stmt)
    if m:
        return m.group(1).lower()
    m = _ASSIGN_RE.match(stmt.strip())
    if m:
        return m.group(1).lower()
    return None


def _taint(inputs: Set[str], stmts: List[Tuple[int, str]], comb_procs: List[_Process]) -> Dict[str, Set[str]]:
    """Map every combinationally-derived signal to the board inputs it depends on."""
    taint: Dict[str, Set[str]] = {name: {name} for name in inputs}
    edges: List[Tuple[Set[str], Set[str]]] = []  # (lhs set, rhs idents)
    for _, stmt in stmts:
        if _PORT_MAP_RE.search(stmt):
            continue
        lhs = _lhs_of(stmt)
        if lhs:
            rhs = stmt.split("<=", 1)[1]
            edges.append(({lhs}, _idents(rhs) | (_idents(stmt.split("select", 1)[0]) if
                                                  re.search(r"\bselect\b", stmt, re.IGNORECASE) else set())))
    for p in comb_procs:
        lhs_set = {m.lower() for m in _ASSIGN_RE.findall(p.text)}
        edges.append((lhs_set, _idents(p.text) - lhs_set))
    changed = True
    while changed:
        changed = False
        for lhs_set, rhs in edges:
            roots: Set[str] = set()
            for ident in rhs:
                roots |= taint.get(ident, set())
            if not roots:
                continue
            for lhs in lhs_set:
                cur = taint.setdefault(lhs, set())
                if not roots <= cur:
                    cur |= roots
                    changed = True
    return taint


def _first_unsynced_use(proc: _Process, src: str, tainted: Dict[str, Set[str]],
                        ignore: Set[str]) -> Optional[Tuple[int, Set[str]]]:
    """First line of ``proc`` that *uses* a tainted signal in logic.

    A plain register copy (``s1 <= key;`` / ``s1 <= not key;``) is the first
    stage of a synchronizer and is allowed; the clock-edge and reset lines are
    skipped.  Returns the first offending line and *all* inputs used
    unsynchronized anywhere in the process.
    """
    first: Optional[int] = None
    all_roots: Set[str] = set()
    for rel_line, line in enumerate(proc.text.split("\n")):
        stripped = line.strip()
        if not stripped or _EDGE_RE.search(stripped) or _PROCESS_RE.match(stripped):
            continue
        if _PLAIN_COPY_RE.match(stripped):
            continue
        # Everything except assignment *targets* is a use: this keeps the
        # condition of a one-line `if x = '1' then r <= y; end if;`.
        idents = _idents(_ASSIGN_RE.sub(" ", stripped)) - ignore
        roots: Set[str] = set()
        for ident in idents:
            roots |= tainted.get(ident, set())
        if roots:
            if first is None:
                first = _line_of(src, proc.start) + rel_line
            all_roots |= roots
    return (first, all_roots) if first is not None else None


def _warn(file: str, line: int, code: str, message: str) -> dict:
    return {"file": file, "line": line, "column": 1, "severity": "warning",
            "code": code, "message": f"[{code}] {message}"}


def lint_practicum(
    sources: Iterable[Tuple[str, str]],
    top_entity,
    board_map=None,
    board_profile: Optional[dict] = None,
) -> List[dict]:
    """Return board-reality warnings for the top-level design.

    ``top_entity`` is the parsed :class:`~backend.vhdl_parser.Entity` of the
    top level; ``board_map`` (a :class:`~backend.waveform.BoardMap`) supplies
    the detected clock/reset ports and their pins; ``board_profile`` is the
    active ``BOARD`` dict (reset pin, key pins, polarities).
    """
    if top_entity is None:
        return []
    top = top_entity.name.lower()
    port_dirs = {p.name.lower(): p.direction.lower() for p in top_entity.ports}
    clock_port = (getattr(board_map, "clock", None) or "").lower()
    reset_port = (getattr(board_map, "reset", None) or "").lower()
    out: List[dict] = []
    vhdl = [(n, c) for n, c in sources if n.lower().endswith((".vhd", ".vhdl"))]

    # Every input of every entity (a submodule's clk port is a legitimate clock
    # inside that submodule; the parent is checked at its port map instead).
    entity_inputs: Dict[str, Set[str]] = {}
    for name, content in vhdl:
        src = _strip_comments(content)
        for m in _ENTITY_RE.finditer(src):
            end = re.search(r"\bend\b(?:\s+entity)?(?:\s+\w+)?\s*;", src[m.end():], re.IGNORECASE)
            block = src[m.end(): m.end() + (end.end() if end else 0)]
            ins = set()
            for decl in re.finditer(rf"((?:{_IDENT}\s*,\s*)*{_IDENT})\s*:\s*(in|inout)\b", block, re.IGNORECASE):
                ins |= {n.strip().lower() for n in decl.group(1).split(",")}
            entity_inputs[m.group(1).lower()] = ins

    for name, content in vhdl:
        src = _strip_comments(content)
        for arch in _architectures(src):
            procs = _processes(src, arch.body_start, arch.end)
            own_inputs = entity_inputs.get(arch.entity, set())

            # -- PRAC-CLK: internal signal used as a clock --------------------
            for p in procs:
                for clk in sorted(p.clocks):
                    if clk not in own_inputs:
                        m = re.search(rf"\b{re.escape(clk)}\b", p.text, re.IGNORECASE)
                        edge = _EDGE_RE.search(p.text)
                        pos = p.start + (edge.start() if edge else (m.start() if m else 0))
                        out.append(_warn(name, _line_of(src, pos), "PRAC-CLK",
                            f"'{clk}' is generated by logic but used as a clock (derived/ripple clock). "
                            "On the Cyclone IV it is not on a global clock network: it adds skew, "
                            "glitches and an unconstrained clock domain (Quartus: 'found clock-sensitive "
                            "... ripple clock'). Keep every register on the board clock and use a one-cycle "
                            "clock-enable pulse instead: if rising_edge(clk) then if tick = '1' then ..."))
            for pm in _PORT_MAP_RE.finditer(src, arch.body_start, arch.end):
                close = src.find(");", pm.end(), arch.end)
                assoc = src[pm.end(): close if close > 0 else arch.end]
                for formal, actual in _CLK_FORMAL_RE.findall(assoc):
                    if _CLOCK_NAME_RE.search(formal) and actual.lower() not in own_inputs \
                            and actual.lower() not in ("open",):
                        pos = pm.start() + assoc.find(formal)
                        out.append(_warn(name, _line_of(src, pos + len("port map(")), "PRAC-CLK",
                            f"Clock port '{formal}' is driven by internal signal '{actual}' "
                            "(derived clock). Pass the board clock to every submodule and a "
                            "clock-enable 'tick' for the slow rate instead."))

            if arch.entity != top:
                continue

            # -- PRAC-SYNC: asynchronous board inputs in clocked logic --------
            clocks_here = set().union(*(p.clocks for p in procs)) if procs else set()
            async_inputs = {n for n, d in port_dirs.items()
                            if d in ("in", "inout") and n not in clocks_here
                            and n != clock_port and n != reset_port}
            if async_inputs:
                stmts = _concurrent_statements(src, arch, procs)
                comb = [p for p in procs if not p.clocked]
                tainted = _taint(async_inputs, stmts, comb)
                reported: Set[str] = set()
                for p in procs:
                    if not p.clocked:
                        continue
                    hit = _first_unsynced_use(p, src, tainted, ignore=clocks_here | {reset_port})
                    if not hit:
                        continue
                    line, roots = hit
                    roots = roots - reported
                    if not roots:
                        continue
                    reported |= roots
                    names = ", ".join(sorted(roots))
                    out.append(_warn(name, line, "PRAC-SYNC",
                        f"Board input(s) {names} reach clocked logic without a synchronizer. "
                        "Keys, DIP switches and serial lines change at random times relative to "
                        "CLOCK_50; a flip-flop sampling them during its setup/hold window can go "
                        "metastable, and different registers may see different values in the same "
                        "cycle. Register each input twice first (s1 <= key; s2 <= s1;) and use s2 - "
                        "and debounce mechanical keys (~10-20 ms) before edge-detecting them."))

            # -- PRAC-RST: active-high reset test on an active-low board net ---
            if reset_port and board_profile:
                low_pins = set()
                if board_profile.get("resetActiveLow") and board_profile.get("resetPin"):
                    low_pins.add(str(board_profile["resetPin"]).upper())
                for group in ("buttons", "switches"):
                    g = board_profile.get(group) or {}
                    if g.get("activeLow"):
                        low_pins |= {str(p).upper() for p in g.get("pins") or []}
                pins = {str(p).upper() for p in (getattr(board_map, "pins", {}) or {}).get(
                    next((k for k in (getattr(board_map, "pins", {}) or {}) if k.lower() == reset_port), ""), [])}
                body = src[arch.body_start:arch.end]
                m = re.search(_RESET_HIGH_RE_T.format(name=re.escape(reset_port)), body, re.IGNORECASE)
                if pins & low_pins and m:
                    pin = sorted(pins & low_pins)[0]
                    out.append(_warn(name, _line_of(src, arch.body_start + m.start()), "PRAC-RST",
                        f"'{reset_port}' is pinned to {pin}, an active-low board net (10 kohm pull-up: "
                        "it reads '1' while the key is NOT pressed), but the design tests "
                        f"{reset_port} = '1'. On the real board the design stays in reset and only runs "
                        f"while the key is held. Test {reset_port} = '0' (or invert it: rst <= not "
                        f"{reset_port};)."))
    return out


__all__ = ["lint_practicum"]
