"""Run the existing 236-case QA harness against the Rust cyclone-server.

The harness cases are imported unchanged and their `harness.simulator()` is
backed by a shim that shells out to the compiled Rust binary. A case is counted
as RUST-backed only when the shim was actually called; everything else is
reported as UNPORTED (it would otherwise pass against the Python modules and
prove nothing about the Rust core).

Usage:
    python tests/run_rust_qa.py [--exe path] [--json path] [--filter ID]
"""
from __future__ import annotations

import argparse
import importlib
import json
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tests" / "qa"))

import harness  # noqa: E402

MODULES = [
    "test_baseline", "test_inputs_outputs", "test_hdl_coverage", "test_blocks",
    "test_engine_ui", "test_fidelity", "test_spec_fidelity", "test_audit_board",
    "test_audit_polarity", "test_audit_qsf", "test_audit_open_drain",
    "test_audit_protocols", "test_audit_robustness", "test_audit_e2e",
    "test_qa_semantics", "test_qa_pinmap", "test_qa_peripherals",
    "test_qa_protocols", "test_qa_scaling", "test_qa_determinism",
    "test_quartus_differential", "test_qa_robustness", "test_qa_differential",
    "test_qa_qsf",
]


def _binary() -> Path:
    name = "cyclone-server.exe" if sys.platform == "win32" else "cyclone-server"
    return ROOT / "src-tauri" / "target" / "release" / name


class RustSimulator:
    """`Simulator` shim backed by ONE persistent cyclone-server HTTP instance."""

    def __init__(self, base_url: str):
        self.base_url = base_url.rstrip("/")
        self.calls = 0
        self.last_error = ""

    def _post(self, path: str, payload: dict) -> dict:
        data = json.dumps(payload).encode("utf-8")
        request = urllib.request.Request(
            self.base_url + path, data=data, headers={"Content-Type": "application/json"}, method="POST"
        )
        try:
            with urllib.request.urlopen(request, timeout=300) as response:
                return json.loads(response.read().decode("utf-8") or "{}")
        except urllib.error.HTTPError as exc:
            body = exc.read().decode("utf-8", "replace")
            try:
                return json.loads(body)
            except json.JSONDecodeError:
                self.last_error = body[-2000:]
                return {"ok": False, "errors": [{"message": body[-2000:]}]}

    def _payload(self, request) -> dict:
        payload = {
            "vhdl": getattr(request, "vhdl", "") or "",
            "files": list(getattr(request, "files", None) or []),
            "top": getattr(request, "top", None),
            "testbench": getattr(request, "testbench", None),
            "qsf": getattr(request, "qsf", None),
            "generics": getattr(request, "generics", None) or {},
            "durationNs": getattr(request, "duration", None),
            "clockPeriodNs": getattr(request, "clock_period", None),
            "resetCycles": getattr(request, "reset_cycles", None),
            "resetActiveHigh": getattr(request, "reset_active_high", None),
            "resetPort": getattr(request, "reset_port", None),
            "clockPort": getattr(request, "clock_port", None),
            "stimuli": [s.as_dict() for s in (getattr(request, "stimuli", None) or [])],
            "constantInputs": getattr(request, "constant_inputs", None) or {},
            "strictPins": bool(getattr(request, "strict_pins", False)),
            "maxCycles": getattr(request, "max_cycles", None),
            "compactBoard": bool(getattr(request, "compact_board", False)),
            "includeStimulusMap": bool(getattr(request, "include_stimulus_map", False)),
        }
        memory = getattr(request, "memory_init_file", None)
        if memory:
            payload["memoryInit"] = memory
        return {k: v for k, v in payload.items() if v is not None}

    def simulate(self, request) -> dict:
        self.calls += 1
        return self._post("/api/simulate", self._payload(request))

    def compile_source(self, vhdl, top=None, files=None, qsf=None, strict_pins=False) -> dict:
        self.calls += 1
        payload = {"vhdl": vhdl or "", "files": list(files or []), "top": top, "qsf": qsf,
                   "strictPins": bool(strict_pins)}
        return self._post("/api/compile", {k: v for k, v in payload.items() if v is not None})

    def health(self) -> dict:
        return {"ok": True, "engine": "rust", "ghdl": "ghdl", "version": "6.0.0"}

    def cancel(self, token=None) -> bool:
        return False

    def warm(self) -> bool:
        return True

    def clear_request_cache(self) -> None:
        return None


def main(argv=None) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe", type=Path, default=None)
    parser.add_argument("--json", type=Path, default=None)
    parser.add_argument("--filter", default="")
    args = parser.parse_args(argv)

    exe = args.exe or _binary()
    if not exe.exists():
        print(f"missing Rust binary: {exe} (cargo build --release -p cyclone-server)", file=sys.stderr)
        return 2
    # ONE persistent server for the whole run (no per-case process spawn).
    server = subprocess.Popen(
        [str(exe), "--root", str(ROOT), "serve", "--port", "0"],
        cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        line = server.stdout.readline() if server.stdout else ""
        try:
            info = json.loads(line)
        except json.JSONDecodeError:
            stderr = server.stderr.read() if server.stderr else ""
            print(f"cyclone-server did not report a URL: {line!r} {stderr[-1500:]}", file=sys.stderr)
            return 2
        shim = RustSimulator(info["url"])
        harness._SIMULATOR = shim

        for module in MODULES:
            try:
                importlib.import_module(module)
            except Exception as exc:  # a module that cannot import is simply not runnable
                print(f"[skip module] {module}: {type(exc).__name__}: {exc}", file=sys.stderr)

        cases = [c for c in harness.CASES if not args.filter or args.filter in c.id]
        results = []
        for case in cases:
            before = shim.calls
            started = time.perf_counter()
            try:
                actual = str(case.fn())[:400]
                passed, error = True, ""
            except Exception as exc:  # noqa: BLE001 - the harness reports every failure
                actual, passed = str(exc)[:400], False
                error = f"{type(exc).__name__}: {exc}"[:400]
            seconds = time.perf_counter() - started
            rust_backed = shim.calls > before
            results.append({
                "id": case.id,
                "section": case.section,
                "rust": rust_backed,
                "passed": passed,
                "error": error,
                "actual": actual,
                "seconds": round(seconds, 3),
            })
            print(f"{case.id:<10} {'RUST' if rust_backed else 'UNPORTED':<9} {'PASS' if passed else 'FAIL':<5} {seconds:6.2f}s {case.description[:60]}")

        by_section: dict[str, dict[str, int]] = {}
        for item in results:
            bucket = by_section.setdefault(item["section"], {"pass": 0, "fail": 0, "unported": 0})
            if not item["rust"]:
                bucket["unported"] += 1
            elif item["passed"]:
                bucket["pass"] += 1
            else:
                bucket["fail"] += 1
        total = {
            "cases": len(results),
            "rust_pass": sum(1 for r in results if r["rust"] and r["passed"]),
            "rust_fail": sum(1 for r in results if r["rust"] and not r["passed"]),
            "unported": sum(1 for r in results if not r["rust"]),
        }
        print("\n=== scorecard ===")
        print(f"{'section':<28}{'PASS':>6}{'FAIL':>6}{'UNPORTED':>10}")
        for section, counts in sorted(by_section.items()):
            print(f"{section:<28}{counts['pass']:>6}{counts['fail']:>6}{counts['unported']:>10}")
        print(f"{'TOTAL':<28}{total['rust_pass']:>6}{total['rust_fail']:>6}{total['unported']:>10}")

        if args.json:
            args.json.write_text(json.dumps({"total": total, "sections": by_section, "cases": results}, indent=2), encoding="utf-8")
        return 0
    finally:
        server.terminate()
        try:
            server.wait(timeout=10)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait(timeout=10)


if __name__ == "__main__":
    raise SystemExit(main())
