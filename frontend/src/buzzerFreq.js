// buzzerFreq.js — exact live buzzer frequency from per-frame toggle counts.
//
// One live frame spans ~200k cycles, so a 1600 Hz tone toggles only ~12.8
// times per frame: a per-frame estimate flickers ±6% (1500/1625 Hz). The
// studio contract is ±2%, so toggles and cycles accumulate over a sliding
// window of frames. The window is toggle-aware: it keeps at least
// MIN_FRAMES frames (fast response for high tones) and grows until it holds
// MIN_TOGGLES counts (±1 toggle then stays inside ±2% for low tones), capped
// at MAX_FRAMES. A sustained per-frame deviation resets the window so a tone
// switch is heard within ~2 frames instead of smearing across the window.

export const BUZZER_MIN_FRAMES = 12;
export const BUZZER_MAX_FRAMES = 120;
export const BUZZER_MIN_TOGGLES = 64;
export const BUZZER_SWITCH_DEVIATION = 0.15;

export function createBuzzerFreqWindow() {
    return {
        samples: [],
        overshoots: 0,
        silentNs: 0,
        pendingSilentCycles: 0,
        pendingActiveCycles: 0,
        lastFreq: 0,
        lastDuty: 0.5,
    };
}

/** Drop the window (silence, pause, stop, tone loss). */
export function resetBuzzerFreqWindow(win) {
    if (!win) return;
    win.samples = [];
    win.overshoots = 0;
    win.silentNs = 0;
    win.pendingSilentCycles = 0;
    win.pendingActiveCycles = 0;
    win.lastFreq = 0;
    win.lastDuty = 0.5;
}

/**
 * Step the live buzzer tracker with EVERY frame (including short low-latency
 * frames with 0 or 1 toggles). Accumulates toggles and cycles across frames
 * so low tones (e.g. 500 Hz) and short 2k-16k cycle frames never stutter or
 * drop out, while silencing cleanly as soon as simulated silence exceeds the
 * tone's expected half-period gap.
 */
export function stepLiveBuzzer(win, bz, cycles, clockPeriodNs = 20) {
    if (!win) return { active: false, freq: 0, duty: 0 };
    const safeCycles = Math.max(1, Number(cycles) || 1);
    const clkNs = Number(clockPeriodNs) > 0 ? Number(clockPeriodNs) : 20;
    const frameNs = safeCycles * clkNs;
    const toggles = Math.max(0, Number(bz?.toggles) || 0);
    const activeCycles = Math.max(0, Number(bz?.activeCycles) || 0);

    if (toggles > 0) {
        const mergedCycles = safeCycles + (win.pendingSilentCycles || 0);
        const mergedActive = activeCycles + (win.pendingActiveCycles || 0);
        win.silentNs = 0;
        win.pendingSilentCycles = 0;
        win.pendingActiveCycles = 0;

        accumulateBuzzerFreq(win, toggles, mergedCycles, clkNs);
        // Attach activeCycles to the newest sample for windowed duty accuracy.
        const newest = win.samples[win.samples.length - 1];
        if (newest) newest.activeCycles = mergedActive;

        let totToggles = 0;
        let totCycles = 0;
        let totActive = 0;
        for (const s of win.samples) {
            totToggles += s.toggles;
            totCycles += s.cycles;
            totActive += (s.activeCycles ?? s.cycles * 0.5);
        }
        const freq = windowBuzzerFreq(win, clkNs);
        const duty = Math.min(1, Math.max(0, totActive / Math.max(1, totCycles)));
        if (totToggles >= 2 && freq >= 20 && freq <= 20_000) {
            win.lastFreq = freq;
            win.lastDuty = duty;
            return { active: true, freq, duty };
        }
        if (win.lastFreq >= 20 && win.lastFreq <= 20_000) {
            return { active: true, freq: win.lastFreq, duty: win.lastDuty };
        }
        return { active: false, freq: 0, duty: 0 };
    }

    // No toggles in this frame: hold active tone briefly across short frames
    // (e.g. between half-periods of a 500 Hz tone), then cut cleanly once the
    // simulated silence exceeds the expected half-period + safety margin.
    win.silentNs = (win.silentNs || 0) + frameNs;
    win.pendingSilentCycles = (win.pendingSilentCycles || 0) + safeCycles;
    win.pendingActiveCycles = (win.pendingActiveCycles || 0) + activeCycles;

    const tracked = win.lastFreq || 0;
    if (tracked <= 0) {
        if (win.samples.length === 0 || win.silentNs >= 25_000_000) {
            resetBuzzerFreqWindow(win);
        }
        return { active: false, freq: 0, duty: 0 };
    }
    const halfPeriodNs = 0.5e9 / tracked;
    const cutoffNs = Math.min(30_000_000, Math.max(2_000_000, halfPeriodNs * 2.2));

    if (win.silentNs >= cutoffNs) {
        resetBuzzerFreqWindow(win);
        return { active: false, freq: 0, duty: 0 };
    }
    return { active: true, freq: tracked, duty: win.lastDuty || 0.5 };
}

/** Frequency implied by the window totals (0 while empty/silent). */
export function windowBuzzerFreq(win, clockPeriodNs) {
    let toggles = 0;
    let cycles = 0;
    for (const s of win.samples) {
        toggles += s.toggles;
        cycles += s.cycles;
    }
    if (cycles <= 0 || toggles <= 0) return 0;
    return toggles / (2 * cycles * (clockPeriodNs * 1e-9));
}

/**
 * Feed one frame's buzzer counters; returns the windowed frequency.
 * `toggles`/`cycles` come from the frame's decoded B line, `clockPeriodNs`
 * from the active simulation clock period.
 */
export function accumulateBuzzerFreq(win, toggles, cycles, clockPeriodNs) {
    const safeCycles = Math.max(1, Number(cycles) || 1);
    const frameFreq = toggles > 3
        ? toggles / (2 * safeCycles * (clockPeriodNs * 1e-9))
        : null; // too few toggles to trust a single frame
    const current = windowBuzzerFreq(win, clockPeriodNs);
    if (frameFreq !== null && current > 0
            && Math.abs(frameFreq - current) > current * BUZZER_SWITCH_DEVIATION) {
        win.overshoots += 1;
    } else {
        win.overshoots = 0;
    }
    if (win.overshoots >= 2) {
        win.samples = [];
        win.overshoots = 0;
    }
    win.samples.push({ toggles, cycles: safeCycles });

    // Trim the oldest frames while the REMAINING window still satisfies the
    // freshness/count budgets: at most MAX_FRAMES frames, at least MIN_FRAMES
    // frames, and at least MIN_TOGGLES toggle counts for the ±2% contract.
    let total = 0;
    for (const s of win.samples) total += s.toggles;
    while (win.samples.length > 1) {
        const oldest = win.samples[0];
        if (win.samples.length <= BUZZER_MIN_FRAMES) break;
        if (win.samples.length > BUZZER_MAX_FRAMES
                || total - oldest.toggles >= BUZZER_MIN_TOGGLES) {
            win.samples.shift();
            total -= oldest.toggles;
        } else {
            break;
        }
    }
    return windowBuzzerFreq(win, clockPeriodNs);
}
