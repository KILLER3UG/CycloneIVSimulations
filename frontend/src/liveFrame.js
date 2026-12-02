// liveFrame.js — pure translation of backend live-stepping frames into
// board-visual state. No three.js / DOM: unit-testable in vitest.
//
// A frame packet (from backend/live_session.py via the /ws "live_frame"
// message) carries:
//   values: {port: int|'U'|'X'|'Z'...}   final per-port values (meta kept)
//   duty:   {port: [permille per bit]}   exact within-frame high-duty
//   buzzer: {toggles, activeCycles}      buzzer pin counters over the frame
//   cycles: N                            clock cycles in the frame
//   timeNs / lcd / uartBytes / lcdEvents

export const META_CHARS = new Set(["U", "X", "Z", "W", "L", "H", "-"]);

/** Perceptual LED curve: duty 0..1 -> perceived brightness 0..1. */
export function ledPerceivedDuty(duty) {
    const d = Math.min(1, Math.max(0, Number(duty) || 0));
    if (d <= 0) return 0;
    // Stevens-style perceptual power law (exponent < 1): a 25 %-duty PWM LED
    // reads clearly lit (~0.53) instead of mud, 100 % saturates.
    return Math.pow(d, 0.45);
}

/** Classify one output-port value into {kind, bits, meta}. */
export function classifyValue(value, width) {
    if (typeof value === "number") {
        const bits = [];
        for (let b = 0; b < (width || 1); b += 1) bits.push((value >> b) & 1);
        return { kind: "bits", bits, meta: null };
    }
    const text = String(value ?? "").toUpperCase();
    const chars = [];
    for (let b = 0; b < (width || 1); b += 1) {
        const ch = text[b];
        // Meta strings keep their '0'/'1' characters intact — only real
        // metavalues are flagged.
        chars.push(ch && (META_CHARS.has(ch) || ch === "1") ? ch : "0");
    }
    return { kind: "meta", bits: chars.map((c) => (c === "1" ? 1 : 0)), meta: chars };
}

/**
 * Build the live board state from a frame.
 * `routes` describes the port→element binding:
 *   { leds: [{port, bit, index}], segments: [{port, bit, cell}],
 *     digits: [{port, bit, index}], buzzer: {port, bit} | null }
 */
export function frameToBoardState(frame, routes, opts = {}) {
    const out = {
        leds: [],            // {index, duty(0..1 perceived), meta}
        segments: [],        // per cell: duty 0..1 (coincidence-integrated)
        instSegments: [],    // per cell: instantaneous last-cycle 0/1 (for <60 Hz flicker)
        ghosts: [],          // per cell: 0..0.25 unblanked-mux bleed
        scanHz: Number(frame?.scanHz) || 0,
        digitMeta: [],
        buzzer: { mode: "off", freq: 0, duty: 0 },
        metas: [],           // [{port, bit, char}] for probe tooltips
        timeNs: Number(frame?.timeNs) || 0,
        cycles: Number(frame?.cycles) || 0,
    };
    if (!frame) return out;

    const values = frame.values || {};
    const duty = frame.duty || {};
    const metas = out.metas;

    // --- LEDs: duty per bit (honouring active-low polarity), meta detection ---
    for (const route of routes.leds || []) {
        const raw = values[route.port];
        const isActiveLow = route.polarity === "active-low";
        const cell = (duty[route.port] || [])[route.bit];
        let dutyPermille;
        if (typeof cell === "number") {
            dutyPermille = isActiveLow ? (1000 - cell) : cell;
        } else if (typeof raw === "number") {
            const bitVal = (raw >> (route.bit || 0)) & 1;
            const active = isActiveLow ? (1 - bitVal) : bitVal;
            dutyPermille = active ? 1000 : 0;
        } else {
            const cls = classifyValue(raw, (route.bit || 0) + 1);
            const bitVal = cls.bits[route.bit || 0] ? 1 : 0;
            const active = isActiveLow ? (1 - bitVal) : bitVal;
            dutyPermille = active ? 1000 : 0;
        }
        let meta = null;
        if (typeof raw === "string") {
            const ch = String(raw).toUpperCase()[route.bit] || "X";
            if (META_CHARS.has(ch)) meta = ch;
        }
        if (meta) {
            dutyPermille = 0; // meta outputs render in probe mode, not as lit
        }
        dutyPermille = Math.min(1000, Math.max(0, dutyPermille));
        out.leds.push({
            index: route.index,
            duty: ledPerceivedDuty(dutyPermille / 1000),
            rawDuty: dutyPermille / 1000,
            meta,
        });
    }

    // --- 7-segment: coincidence duty per (digit, segment) cell ---
    const segCells = new Map();
    for (const route of routes.segments || []) {
        const cell = (duty[route.port] || [])[route.bit];
        if (typeof cell === "number") {
            const eff = route.polarity === "active-low" ? (1000 - cell) : cell;
            segCells.set(route.cell, Math.min(1000, Math.max(0, eff)));
        }
    }
    const digCells = new Map();
    for (const route of routes.digits || []) {
        const cell = (duty[route.port] || [])[route.bit];
        if (typeof cell === "number") {
            const eff = route.polarity === "active-low" ? (1000 - cell) : cell;
            digCells.set(route.index, Math.min(1000, Math.max(0, eff)));
        }
    }
    const nDig = opts.digits ?? 4;
    const nSeg = opts.segments ?? 8;
    if (Array.isArray(frame.coin) && frame.coin.length) {
        // Exact DIG×SEG coincidence duty, integrated in the VHDL wrapper.
        for (let i = 0; i < nDig * nSeg; i += 1) {
            const v = Number(frame.coin[i]) || 0;
            out.segments.push(Math.min(1, Math.max(0, v / 1000)));
        }
    } else {
        // Fallback: only the per-port marginals are known — approximate the
        // coincidence window with the smaller of the two duties.
        for (let dig = 0; dig < nDig; dig += 1) {
            const digPermille = digCells.has(dig) ? digCells.get(dig) : 1000;
            for (let bit = 0; bit < nSeg; bit += 1) {
                const segPermille = segCells.has(bit) ? segCells.get(bit) : 1000;
                const cell = Math.min(segPermille, digPermille);
                out.segments.push(Math.min(1, Math.max(0, cell / 1000)));
            }
        }
    }

    if (Array.isArray(frame.instSeg) && frame.instSeg.length) {
        for (let i = 0; i < nDig * nSeg; i += 1) {
            out.instSegments.push(frame.instSeg[i] ? 1 : 0);
        }
    }
    if (Array.isArray(frame.ghost) && frame.ghost.length) {
        for (let i = 0; i < nDig * nSeg; i += 1) {
            out.ghosts.push(Math.min(0.25, Math.max(0, (Number(frame.ghost[i]) || 0) / 1000)));
        }
    }

    // --- Buzzer: passive tone (toggles) or steady DC drive ---
    const buzz = frame.buzzer;
    if (buzz && routes.buzzer) {
        const cycles = Math.max(1, Number(frame.cycles) || 1);
        const toggles = Number(buzz.toggles) || 0;
        const activeCycles = Number(buzz.activeCycles) || 0;
        if (toggles > 1) {
            out.buzzer = { mode: "tone", freq: toggles / 2 / (cycles * (opts.clockPeriodNs || 20) * 1e-9),
                           duty: Math.min(1, activeCycles / cycles) };
        } else if (activeCycles > cycles * 0.5) {
            out.buzzer = { mode: "dc", freq: 0, duty: activeCycles / cycles };
        } else {
            out.buzzer = { mode: "off", freq: 0, duty: 0 };
        }
    }

    // --- Meta probe list for every tracked output ---
    for (const [port, value] of Object.entries(values)) {
        if (typeof value !== "string") continue;
        const text = value.toUpperCase();
        for (let b = 0; b < text.length; b += 1) {
            if (META_CHARS.has(text[b])) metas.push({ port, bit: b, char: text[b] });
        }
    }
    return out;
}

/** Element routes derived from a Board3D-style pin index + board map. */
export function buildRoutes(pinIndex, boardMap) {
    const routes = { leds: [], segments: [], digits: [], buzzer: null };
    if (!boardMap || !pinIndex) return routes;
    const index = pinIndex.index || pinIndex;
    const ledList = boardMap.leds || [];
    let ledCursor = 0;
    for (const [port, pins] of Object.entries(boardMap.pins || {})) {
        const entries = [];
        for (let bit = 0; bit < (pins || []).length; bit += 1) {
            const pin = String(pins[bit] || "").toUpperCase();
            const entry = index.get(pin);
            if (!entry) continue;
            entries.push({ port, bit, entry });
        }
        for (const { port, bit, entry } of entries) {
            const pol = entry.polarity ? { polarity: entry.polarity } : {};
            if (entry.kind === "led") {
                const idx = typeof entry.elementIndex === "number" ? entry.elementIndex : ledCursor;
                routes.leds.push({ port, bit, index: idx, ...pol });
                ledCursor += 1;
            } else if (entry.kind === "segment") {
                routes.segments.push({ port, bit, cell: entry.elementIndex, ...pol });
            } else if (entry.kind === "digit") {
                routes.digits.push({ port, bit, index: entry.elementIndex, ...pol });
            } else if (entry.kind === "buzzer") {
                routes.buzzer = { port, bit, ...pol };
            }
        }
    }
    return routes;
}

/**
 * Reducer: accumulate the live VGA framebuffer from a frame's `vga.lines`
 * map ({lineIndex: packed8x3bit}). A line index smaller than the running
 * maximum means the design's vsync wrapped — the caller restarts the canvas.
 */
export function reduceLiveVga(state, lines) {
    const next = {
        fb: { ...(state?.fb || {}) },
        maxLine: Number(state?.maxLine) || 0,
        wraps: Number(state?.wraps) || 0,
    };
    for (const [lineStr, packed] of Object.entries(lines || {})) {
        const line = Number(lineStr);
        if (line < next.maxLine) next.wraps += 1;
        next.fb[line] = Number(packed) || 0;
        next.maxLine = Math.max(next.maxLine, line);
    }
    return next;
}

/** Reducer: append decoded live UART bytes (bounded ring). */
export function reduceUartBytes(prev, incoming, cap = 4096) {
    const merged = [...(prev || []), ...(incoming || [])].map((b) => Number(b) & 0xff);
    return merged.length > cap ? merged.slice(merged.length - cap) : merged;
}

// ---------------------------------------------------------------------------
// Simulated-time sliding POV window for 7-segment live frames.
//
// Low-latency live frames can be short (2k..60k cycles = 0.04..1.2 ms), which
// is SHORTER than one full 4-digit scan cycle (typically 200k cycles = 4 ms
// at 250 Hz, e.g. MUX_MAX = 49_999). Integrating DIG×SEG coincidence, digit
// edges, and ghost counts over a rolling ~16 ms simulated-time window (human
// eye 60 Hz persistence-of-vision window) keeps fast multiplexers rock-steady
// with all active tubes visible simultaneously, while preserving:
//   * 0-frame turn-on lag (blank -> lit flushes stale all-zero history)
//   * accurate multi-frame scanHz (detects genuine <60 Hz slow-scan flicker)
//   * clean turn-off once the display stops driving for ~16 ms sim time.
// ---------------------------------------------------------------------------
export const POV_WINDOW_NS = 16_000_000; // 16 ms simulated time (~1/60 s retina POV)
const POV_MAX_FRAMES = 256;

export function createLivePovWindow() {
    return { frames: [], totalNs: 0, totalCycles: 0 };
}

export function resetLivePovWindow(win) {
    if (!win) return;
    win.frames = [];
    win.totalNs = 0;
    win.totalCycles = 0;
}

/**
 * Feed one decoded live frame's 7-seg state into the rolling simulated-time
 * POV window and return the integrated `{ segments, instSegments, ghosts,
 * scanHz, readyForSlowScan }` for rendering.
 */
export function accumulateLivePov(win, state, rawFrame, clockPeriodNs = 20, opts = {}) {
    const windowNs = Number(opts.windowNs) > 0 ? Number(opts.windowNs) : POV_WINDOW_NS;
    const nCells = (opts.digits ?? 4) * (opts.segments ?? 8);
    const cycles = Math.max(1, Number(state?.cycles ?? rawFrame?.cycles) || 1);
    const clkNs = Number(clockPeriodNs) > 0 ? Number(clockPeriodNs) : 20;
    const simNs = cycles * clkNs;

    const segs = state?.segments || [];
    const ghosts = state?.ghosts || [];
    const inst = state?.instSegments || [];
    const digEdges = Number(rawFrame?.digEdges) || 0;

    let frameHasLit = false;
    for (let i = 0; i < nCells; i += 1) {
        if ((segs[i] || 0) > 0) { frameHasLit = true; break; }
    }

    // Blank -> lit transition: drop stale all-zero frames so pressing a key
    // lights the 7-segment display immediately on the first probe frame
    // instead of averaging 2k lit cycles against 800k prior blank cycles.
    if (frameHasLit && win.frames.length > 0) {
        const hadAnyLit = win.frames.some((f) => f.hasLit);
        if (!hadAnyLit) {
            win.frames = [];
            win.totalNs = 0;
            win.totalCycles = 0;
        }
    }

    win.frames.push({
        cycles,
        simNs,
        digEdges,
        hasLit: frameHasLit,
        segs: segs.slice(0, nCells),
        ghosts: ghosts.slice(0, nCells),
    });
    win.totalNs += simNs;
    win.totalCycles += cycles;

    // Trim oldest frames while remaining window still covers windowNs.
    while (win.frames.length > 1) {
        const oldest = win.frames[0];
        if (win.frames.length > POV_MAX_FRAMES || (win.totalNs - oldest.simNs) >= windowNs) {
            win.frames.shift();
            win.totalNs -= oldest.simNs;
            win.totalCycles -= oldest.cycles;
        } else {
            break;
        }
    }

    const segments = new Array(nCells).fill(0);
    const outGhosts = new Array(nCells).fill(0);
    let totalDigEdges = 0;
    const denom = Math.max(1, win.totalCycles);
    for (const f of win.frames) {
        totalDigEdges += f.digEdges;
        const w = f.cycles / denom;
        for (let i = 0; i < nCells; i += 1) {
            segments[i] += (f.segs[i] || 0) * w;
            outGhosts[i] += (f.ghosts[i] || 0) * w;
        }
    }
    for (let i = 0; i < nCells; i += 1) {
        segments[i] = Math.min(1, Math.max(0, segments[i]));
        outGhosts[i] = Math.min(0.25, Math.max(0, outGhosts[i]));
    }

    // Count active digits across the full integrated window for accurate scanHz.
    const nDig = opts.digits ?? 4;
    const nSeg = opts.segments ?? 8;
    let activeDigs = 0;
    for (let d = 0; d < nDig; d += 1) {
        for (let s = 0; s < nSeg; s += 1) {
            if (segments[d * nSeg + s] > 0.001) { activeDigs += 1; break; }
        }
    }
    const windowS = win.totalNs * 1e-9;
    const scanHz = (totalDigEdges > 0 && windowS > 0)
        ? Math.round(((totalDigEdges / Math.max(1, activeDigs)) / windowS) * 10) / 10
        : 0;
    // Only trust a <60 Hz slow-scan verdict once the window has observed at
    // least one full 16 ms retina frame (or >= 2 digit transitions) so short
    // startup/probe chunks never trigger false instantaneous flicker.
    const readyForSlowScan = win.totalNs >= windowNs || totalDigEdges >= 2;

    return {
        segments,
        instSegments: inst,
        ghosts: outGhosts,
        scanHz,
        readyForSlowScan,
    };
}
