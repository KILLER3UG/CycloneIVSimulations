import { describe, expect, it } from "vitest";
import {
    accumulateBuzzerFreq,
    createBuzzerFreqWindow,
    resetBuzzerFreqWindow,
    stepLiveBuzzer,
    windowBuzzerFreq,
} from "./buzzerFreq.js";

const CLK = 20; // ns — 50 MHz studio clock

// Toggle counts a 200k-cycle frame produces for a steady tone.
function framesFor(freqHz, count, cycles = 200_000) {
    // toggles per frame = 2 * freq * cycles * T  (exact rational)
    const exact = 2 * freqHz * cycles * (CLK * 1e-9);
    const out = [];
    let acc = 0;
    for (let i = 0; i < count; i += 1) {
        acc += exact;
        const t = Math.floor(acc);
        acc -= t;
        out.push(t);
    }
    return out;
}

describe("buzzerFreq window", () => {
    it("is exact for steady tones that quantize badly per frame", () => {
        // 1600 Hz: 12.8 toggles/frame — per-frame estimates flicker 1500/1625.
        const win = createBuzzerFreqWindow();
        let freq = 0;
        for (const t of framesFor(1600, 24)) {
            freq = accumulateBuzzerFreq(win, t, 200_000, CLK);
        }
        expect(freq).toBeGreaterThan(1600 * 0.98);
        expect(freq).toBeLessThan(1600 * 1.02);
    });

    it("stays within ±2% across the audible range, low tones included", () => {
        for (const hz of [100, 200, 500, 800, 1000, 1600, 5000]) {
            const win = createBuzzerFreqWindow();
            let freq = 0;
            for (const t of framesFor(hz, 150)) {
                freq = accumulateBuzzerFreq(win, t, 200_000, CLK);
            }
            expect(Math.abs(freq - hz)).toBeLessThanOrEqual(hz * 0.02);
        }
    });

    it("follows a mid-hold tone switch within a few frames", () => {
        const win = createBuzzerFreqWindow();
        for (const t of framesFor(500, 12)) accumulateBuzzerFreq(win, t, 200_000, CLK);
        expect(windowBuzzerFreq(win, CLK)).toBeCloseTo(500, -1);
        // Design switches to 800 Hz: 16 toggles per 200k-cycle frame.
        let freq = 0;
        for (const t of framesFor(800, 4)) {
            freq = accumulateBuzzerFreq(win, t, 200_000, CLK);
        }
        expect(Math.abs(freq - 800)).toBeLessThanOrEqual(800 * 0.02);
    });

    it("reports 0 for an empty window and survives silence resets", () => {
        const win = createBuzzerFreqWindow();
        expect(windowBuzzerFreq(win, CLK)).toBe(0);
        accumulateBuzzerFreq(win, 20, 200_000, CLK);
        resetBuzzerFreqWindow(win);
        expect(windowBuzzerFreq(win, CLK)).toBe(0);
        expect(win.samples).toHaveLength(0);
    });

    it("ignores single-frame deviations (quantization, not a switch)", () => {
        const win = createBuzzerFreqWindow();
        for (const t of framesFor(1600, 12)) accumulateBuzzerFreq(win, t, 200_000, CLK);
        // one wildly-off frame (6 toggles instead of ~13) must not reset the
        // window — only a SUSTAINED deviation indicates a tone switch
        accumulateBuzzerFreq(win, 6, 200_000, CLK);
        expect(win.samples.length).toBe(12);
        const after = windowBuzzerFreq(win, CLK);
        expect(after).toBeGreaterThan(1600 * 0.9);
        expect(after).toBeLessThan(1600 * 1.1);
    });

    it("stepLiveBuzzer stays stutter-free and exact on short low-latency frames (3000 Hz & 500 Hz)", () => {
        // 3000 Hz on 16k-cycle frames (toggles alternates 1 / 2 — previously stuttered!)
        const win3k = createBuzzerFreqWindow();
        const t3k = framesFor(3000, 40, 16_000);
        let res = { active: false, freq: 0, duty: 0 };
        for (let i = 0; i < t3k.length; i += 1) {
            res = stepLiveBuzzer(win3k, { toggles: t3k[i], activeCycles: 8_000 }, 16_000, CLK);
            if (i >= 2) expect(res.active).toBe(true);
        }
        expect(res.freq).toBeGreaterThan(3000 * 0.97);
        expect(res.freq).toBeLessThan(3000 * 1.03);

        // 500 Hz on 16k-cycle frames (many frames have 0 toggles, some have 1!)
        const win500 = createBuzzerFreqWindow();
        const t500 = framesFor(500, 120, 16_000);
        for (let i = 0; i < t500.length; i += 1) {
            res = stepLiveBuzzer(win500, { toggles: t500[i], activeCycles: 8_000 }, 16_000, CLK);
            if (i >= 10) expect(res.active).toBe(true);
        }
        expect(res.freq).toBeGreaterThan(500 * 0.96);
        expect(res.freq).toBeLessThan(500 * 1.04);

        // When tone stops (simulated silence > cutoff), buzzer cuts off cleanly
        for (let i = 0; i < 20; i += 1) {
            res = stepLiveBuzzer(win500, { toggles: 0, activeCycles: 0 }, 16_000, CLK);
        }
        expect(res.active).toBe(false);
        expect(res.freq).toBe(0);
    });
});

// ---------------------------------------------------------------------------
// Edge-timestamp path (engine reports first/last edge per frame)
// ---------------------------------------------------------------------------

/** Slice a wave (list of absolute edge times, ns) into live frames. */
function edgeFrames(edges, frameCycles, totalNs, startNs = 0) {
    const frameNs = frameCycles * CLK;
    const out = [];
    let i = 0;
    for (let start = startNs; start < totalNs; start += frameNs) {
        const end = start + frameNs;
        const inFrame = [];
        while (i < edges.length && edges[i] < end) {
            if (edges[i] >= start) inFrame.push(edges[i]);
            i += 1;
        }
        const bz = { toggles: inFrame.length, edges: inFrame.length, activeCycles: frameCycles / 2 };
        if (inFrame.length) {
            bz.firstAgoNs = end - inFrame[0];
            bz.lastAgoNs = end - inFrame[inFrame.length - 1];
        }
        out.push({ bz, end });
    }
    return out;
}

function squareEdges(freqHz, fromNs, toNs, duty = 0.5) {
    const period = 1e9 / freqHz;
    const edges = [];
    for (let t = fromNs; t < toNs; t += period) {
        edges.push(Math.round(t), Math.round(t + period * duty));
    }
    return edges.filter((t) => t < toNs);
}

describe("buzzerFreq edge-timestamp path", () => {
    it("is exact on short frames across the audible range", () => {
        for (const hz of [100, 440, 1000, 1600, 5000]) {
            for (const frameCycles of [2_000, 16_000, 120_000]) {
                const win = createBuzzerFreqWindow();
                const edges = squareEdges(hz, 1000, 60e6);
                let res = null;
                for (const f of edgeFrames(edges, frameCycles, 60e6)) {
                    res = stepLiveBuzzer(win, f.bz, frameCycles, CLK, f.end);
                }
                expect(res.active).toBe(true);
                expect(Math.abs(res.freq - hz)).toBeLessThanOrEqual(hz * 0.005);
            }
        }
    });

    it("starts at the right pitch after a long silence (no low growl)", () => {
        const win = createBuzzerFreqWindow();
        // 20 ms of silence, then a 1 kHz tone starts.
        const edges = squareEdges(1000, 20e6, 40e6);
        for (const f of edgeFrames(edges, 4_000, 40e6)) {
            const res = stepLiveBuzzer(win, f.bz, 4_000, CLK, f.end);
            if (res.active) expect(Math.abs(res.freq - 1000)).toBeLessThanOrEqual(10);
        }
    });

    it("ignores asymmetric duty (25 %) and follows a tone switch immediately", () => {
        const win = createBuzzerFreqWindow();
        const edges = [...squareEdges(800, 0, 30e6, 0.25), ...squareEdges(1600, 30e6, 60e6, 0.25)];
        const frames = edgeFrames(edges, 8_000, 60e6);
        let res = null;
        for (const f of frames) {
            res = stepLiveBuzzer(win, f.bz, 8_000, CLK, f.end);
            if (f.end > 4e6 && f.end < 30e6) expect(Math.abs(res.freq - 800)).toBeLessThanOrEqual(8);
            if (f.end > 33e6) expect(Math.abs(res.freq - 1600)).toBeLessThanOrEqual(16);
        }
        expect(res.active).toBe(true);
    });

    it("cuts off cleanly once the edges stop", () => {
        const win = createBuzzerFreqWindow();
        const edges = squareEdges(500, 0, 10e6);
        let res = null;
        for (const f of edgeFrames(edges, 16_000, 20e6)) {
            res = stepLiveBuzzer(win, f.bz, 16_000, CLK, f.end);
        }
        expect(res.active).toBe(false);
        expect(res.freq).toBe(0);
    });
});
