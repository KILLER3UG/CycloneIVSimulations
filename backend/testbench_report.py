"""Testbench verdicts from a GHDL run log.

A practicum testbench checks the design with ``assert ... report ...
severity ...`` and narrates with ``report``.  GHDL prints one line per
message::

    tb.vhd:13:5:@51ns:(assertion error): expected 05
    tb.vhd:14:5:@51ns:(report note): TB done
    ghdl:error: bound check failure at counter.vhd:22
    simulation finished @200ns

``summarize_testbench`` turns that log into a structured verdict the UI and
CLI can show: PASS/FAIL, every message with its simulation time, and - when
the run stopped early - where and why.  Two run-time stops matter in
practice:

* ``severity failure`` - GHDL halts the simulation (exit code 1); the
  waveform up to that instant is still in the VCD and is exactly what the
  student needs to see.
* **bound/index check failures** - e.g. an ``integer range 0 to 9`` counter
  incremented to 10.  Synthesis silently wraps such a counter; simulation
  stops.  GHDL reports the file and line, which used to be dropped.

``severity error`` does *not* stop GHDL (exit code 0), so a testbench with
several failing checks reports all of them.
"""
from __future__ import annotations

import re
from typing import Any, Dict, List, Optional

_MSG_RE = re.compile(
    r"^(?P<file>.+?):(?P<line>\d+):(?P<column>\d+):@(?P<time>[0-9.]+)(?P<unit>fs|ps|ns|us|ms|sec|s|min|hr)?:"
    r"\((?P<kind>assertion|report) (?P<severity>note|warning|error|failure)\):\s?(?P<message>.*)$",
    re.IGNORECASE,
)
_CHECK_RE = re.compile(
    r"^ghdl:error:\s*(?P<what>(?:bound|index|range|overflow|length|null access)[^@]*?(?:failure|error|check))"
    r"(?:\s+at\s+(?P<file>.+?):(?P<line>\d+)(?::(?P<column>\d+))?)?\s*$",
    re.IGNORECASE,
)
_FINISHED_RE = re.compile(r"simulation (?:finished|stopped) @(?P<time>[0-9.]+)(?P<unit>fs|ps|ns|us|ms|sec|s)?",
                          re.IGNORECASE)
_LAST_TIME_RE = re.compile(r"@(?P<time>[0-9.]+)(?P<unit>fs|ps|ns|us|ms|sec|s)?:")

_TO_NS = {"fs": 1e-6, "ps": 1e-3, "ns": 1.0, "us": 1e3, "ms": 1e6, "s": 1e9, "sec": 1e9,
          "min": 60e9, "hr": 3600e9}
_MAX_MESSAGES = 200


def _ns(value: str, unit: Optional[str]) -> float:
    return round(float(value) * _TO_NS.get((unit or "fs").lower(), 1e-6), 6)


def summarize_testbench(output: str, custom_testbench: bool = False) -> Dict[str, Any]:
    """Structured verdict for one GHDL run.

    Returns ``{"status", "failed", "warnings", "notes", "stopped",
    "messages", "summary"}`` where ``status`` is ``"PASS"`` (a user
    testbench ran and no check failed), ``"FAIL"`` (a check failed or the
    run stopped on a run-time error) or ``"NONE"`` (auto testbench, nothing
    to report).  ``stopped`` is ``None`` or ``{"timeNs", "reason", "file",
    "line"}``.  Each message is ``{"timeNs", "kind", "severity", "message",
    "file", "line", "column"}`` - the same file/line keys as diagnostics, so
    the caller's file-alias rewriting applies unchanged.
    """
    messages: List[Dict[str, Any]] = []
    failed = warnings = notes = 0
    stopped: Optional[Dict[str, Any]] = None
    last_time = 0.0
    for raw in (output or "").splitlines():
        line = raw.strip()
        m = _MSG_RE.match(line)
        if m:
            sev = m.group("severity").lower()
            t = _ns(m.group("time"), m.group("unit"))
            last_time = max(last_time, t)
            if sev in ("error", "failure"):
                failed += 1
            elif sev == "warning":
                warnings += 1
            else:
                notes += 1
            if len(messages) < _MAX_MESSAGES:
                messages.append({
                    "timeNs": t,
                    "kind": m.group("kind").lower(),
                    "severity": sev,
                    "message": m.group("message").strip(),
                    "file": m.group("file").strip(),
                    "line": int(m.group("line")),
                    "column": int(m.group("column")),
                })
            if sev == "failure" and stopped is None:
                stopped = {"timeNs": t, "reason": f"severity failure: {m.group('message').strip()}",
                           "file": m.group("file").strip(), "line": int(m.group("line"))}
            continue
        c = _CHECK_RE.match(line)
        if c and stopped is None:
            what = c.group("what").strip()
            failed += 1
            stopped = {"timeNs": last_time, "reason": what,
                       "file": (c.group("file") or "").strip(), "line": int(c.group("line") or 0)}
            continue
        t = _LAST_TIME_RE.search(line)
        if t:
            last_time = max(last_time, _ns(t.group("time"), t.group("unit")))

    if failed:
        status = "FAIL"
    elif custom_testbench:
        status = "PASS"
    else:
        status = "NONE"

    if stopped and "check" in stopped["reason"].lower():
        hint = (" A constrained integer/array went out of range - e.g. a counter declared "
                "'integer range 0 to 9' was incremented to 10. Hardware would silently wrap; "
                "wrap or saturate it explicitly.")
    else:
        hint = ""
    if status == "FAIL":
        first = next((x for x in messages if x["severity"] in ("error", "failure")), None)
        where = (f"first at {first['timeNs']:g} ns: {first['message']}" if first
                 else f"{stopped['reason']} at line {stopped['line']}" if stopped else "")
        summary = f"Testbench FAILED - {failed} failing check(s); {where}.{hint}"
    elif status == "PASS":
        summary = ("Testbench PASSED - no assertion failed"
                   + (f" ({notes} report note(s))" if notes else "")
                   + ". Passing asserts are silent in VHDL; add 'report' lines to log progress.")
    else:
        summary = ""

    return {
        "status": status,
        "failed": failed,
        "warnings": warnings,
        "notes": notes,
        "stopped": stopped,
        "messages": messages,
        "summary": summary,
    }


def assertion_only_failure(result_errors: List[dict], report: Dict[str, Any]) -> bool:
    """True when a failed GHDL run failed *only* because of testbench checks.

    Then the VCD is valid up to the stop and the waveform must still be
    returned.  Anything else (crash, missing VCD, elaboration problem) stays
    a hard failure.
    """
    if report.get("failed", 0) == 0:
        return False
    for err in result_errors:
        msg = str(err.get("message", ""))
        if not msg.startswith("assertion:"):
            return False
    return True


__all__ = ["summarize_testbench", "assertion_only_failure"]
