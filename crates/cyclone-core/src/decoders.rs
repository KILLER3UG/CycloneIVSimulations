//! Physical output and peripheral decoders over VCD transitions.
//!
//! All logic-level decisions go through [`to_x01`]: weak `'H'` resolves high
//! and `'L'` low (fixing the Python `H`-reads-low behaviour), while `'U'`/`'X'`
//! stay explicitly unknown instead of being silently treated as `0`.

use std::collections::BTreeMap;

use crate::elaboration::to_x01;

pub type Transition = (f64, String);

/// Logic character of `bit` in a VCD value (vector values are MSB-first).
pub fn bit_char(value: &str, bit: usize) -> char {
    // Allocation-free: the hot 7-seg sweep calls this millions of times.
    match value.chars().count() {
        0 => 'X',
        1 => value.chars().next().unwrap_or('X'),
        _ => value.chars().rev().nth(bit).unwrap_or('X'),
    }
}

/// Width of a VCD value string (a scalar has width 1).
pub fn value_width(value: &str) -> usize {
    value.chars().count().max(1)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BitDecode {
    /// Fraction of the capture the bit was electrically high.
    pub high: f64,
    /// Fraction of the capture the bit was `U`/`X`/`Z`/`W`/`-`.
    pub unknown: f64,
    /// Final resolved level (`None` when unknown).
    pub final_level: Option<bool>,
}

/// Time-integrate one bit of a signal over `[0, duration_ns]`.
pub fn decode_bit(transitions: &[Transition], bit: usize, duration_ns: f64) -> BitDecode {
    let duration = duration_ns.max(0.0);
    if duration == 0.0 || transitions.is_empty() {
        return BitDecode { high: 0.0, unknown: 0.0, final_level: None };
    }
    let mut high = 0.0;
    let mut unknown = 0.0;
    let mut prev_t = 0.0;
    let mut current = if transitions[0].0 <= 0.0 { bit_char(&transitions[0].1, bit) } else { 'X' };
    for (t, value) in transitions {
        if *t > duration {
            break;
        }
        let t = t.max(0.0);
        if t > prev_t {
            let dt = t - prev_t;
            match to_x01(current) {
                '1' => high += dt,
                'X' => unknown += dt,
                _ => {}
            }
            prev_t = t;
        }
        current = bit_char(value, bit);
    }
    if duration > prev_t {
        match to_x01(current) {
            '1' => high += duration - prev_t,
            'X' => unknown += duration - prev_t,
            _ => {}
        }
    }
    BitDecode {
        high: (high / duration).min(1.0),
        unknown: (unknown / duration).min(1.0),
        final_level: match to_x01(current) {
            '1' => Some(true),
            '0' => Some(false),
            _ => None,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LedDecode {
    /// Fraction of the capture the LED was actually lit.
    pub duty: f64,
    pub final_on: bool,
    pub unknown: bool,
}

/// LED PWM duty with polarity from the board profile (`active_low`).
pub fn decode_led(transitions: &[Transition], bit: usize, active_low: bool, duration_ns: f64) -> LedDecode {
    let d = decode_bit(transitions, bit, duration_ns);
    let duty = if active_low { 1.0 - d.high - d.unknown } else { d.high };
    LedDecode {
        duty: duty.clamp(0.0, 1.0),
        final_on: match d.final_level {
            Some(level) => level != active_low,
            None => false,
        },
        unknown: d.unknown > 0.0,
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SevenSegDecode {
    pub digits: usize,
    pub segments: usize,
    /// Per digit×segment duty (0..1) over the whole capture.
    pub pov: Vec<f64>,
    /// Full-scan refresh rate in Hz (0 when static / no digit port).
    pub scan_hz: f64,
    /// Ghost bleed intensity per digit×segment (0..0.25).
    pub ghosts: Vec<f64>,
    pub blanked: bool,
    pub digit_enabled: Vec<bool>,
}

fn seg_lit(value: &str, seg: usize, active_low: bool) -> Option<bool> {
    match to_x01(bit_char(value, seg)) {
        '1' => Some(!active_low),
        '0' => Some(active_low),
        _ => None,
    }
}

fn dig_active(value: &str, digit: usize, active_low: bool) -> Option<bool> {
    match to_x01(bit_char(value, digit)) {
        '1' => Some(!active_low),
        '0' => Some(active_low),
        _ => None,
    }
}

/// 7-segment multiplexing decoder: digit×segment coincidence integration,
/// scan rate, POV duty and ghost detection.
pub fn decode_seven_seg(
    seg: &[Transition],
    dig: &[Transition],
    digits: usize,
    segments: usize,
    seg_active_low: bool,
    dig_active_low: bool,
    duration_ns: f64,
) -> SevenSegDecode {
    let digits = digits.max(1);
    let segments = segments.max(1);
    let duration = duration_ns.max(0.0);
    let mut out = SevenSegDecode {
        digits,
        segments,
        pov: vec![0.0; digits * segments],
        ghosts: vec![0.0; digits * segments],
        digit_enabled: vec![false; digits],
        ..Default::default()
    };
    if duration == 0.0 {
        return out;
    }
    // Single-pass O(N) two-pointer sweep: both transition lists are already in
    // time order, so no per-window `value_at` scan and no merged-time clone.
    // A static display (no digit-select port) shares the segment lines across
    // every tube; the Python reference treats all digits as enabled there.
    let static_display = dig.is_empty();
    let mut activations = 0usize;
    let mut prev_dig_index: Option<usize> = None;
    let mut seg_idx = 0usize;
    let mut dig_idx = 0usize;
    let mut seg_val = seg.first().map(|(_, v)| v.clone()).unwrap_or_else(|| "X".into());
    let mut dig_val = dig.first().map(|(_, v)| v.clone()).unwrap_or_else(|| "X".into());
    let mut t = 0.0f64;
    let mut active_digits: Vec<usize> = Vec::with_capacity(digits);
    let mut seg_on: Vec<bool> = vec![false; segments];
    let mut seg_after: Vec<bool> = vec![false; segments];
    while t < duration {
        let next_seg = seg.get(seg_idx).map(|(tt, _)| *tt).unwrap_or(f64::INFINITY);
        let next_dig = dig.get(dig_idx).map(|(tt, _)| *tt).unwrap_or(f64::INFINITY);
        let t1 = next_seg.min(next_dig).min(duration);
        if t1 > t {
            let dt = t1 - t;
            active_digits.clear();
            for d in 0..digits {
                if static_display || dig_active(&dig_val, d, dig_active_low) == Some(true) {
                    active_digits.push(d);
                }
            }
            if !active_digits.is_empty() {
                for (s, slot) in seg_on.iter_mut().enumerate() {
                    *slot = seg_lit(&seg_val, s, seg_active_low) == Some(true);
                }
                for d in &active_digits {
                    out.digit_enabled[*d] = true;
                    for (s, on) in seg_on.iter().enumerate() {
                        if *on {
                            out.pov[d * segments + s] += dt;
                        }
                    }
                }
                if !static_display && prev_dig_index != active_digits.first().copied() {
                    activations += 1;
                }
            }
            prev_dig_index = active_digits.first().copied();
            t = t1;
        }
        if t >= duration {
            break;
        }
        let mut seg_changed = false;
        let mut dig_changed = false;
        while seg_idx < seg.len() && seg[seg_idx].0 <= t {
            seg_val = seg[seg_idx].1.clone();
            seg_idx += 1;
            seg_changed = true;
        }
        while dig_idx < dig.len() && dig[dig_idx].0 <= t {
            dig_val = dig[dig_idx].1.clone();
            dig_idx += 1;
            dig_changed = true;
        }
        // Ghosting: segment and digit lines changed on the same timestamp
        // while a tube was selected (no dead-time blanking).
        if seg_changed && dig_changed {
            for (s, slot) in seg_after.iter_mut().enumerate() {
                *slot = seg_lit(&seg_val, s, seg_active_low) == Some(true);
            }
            for d in 0..digits {
                if dig_active(&dig_val, d, dig_active_low) == Some(true) {
                    for (s, on) in seg_after.iter().enumerate() {
                        if *on {
                            let cell = d * segments + s;
                            out.ghosts[cell] = (out.ghosts[cell] + 0.05).min(0.25);
                        }
                    }
                }
            }
        }
    }
    for v in &mut out.pov {
        *v = (*v / duration).clamp(0.0, 1.0);
    }
    out.blanked = !out.digit_enabled.iter().any(|e| *e);
    let cycles = activations as f64 / digits as f64;
    out.scan_hz = cycles / (duration / 1e9);
    out
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BuzzerDecode {
    pub frequency_hz: f64,
    pub duty: f64,
    pub edges: usize,
    pub active: bool,
}

fn median(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) / 2.0
    } else {
        values[mid]
    }
}

/// Buzzer frequency from edge spacing (median half period, excluding the
/// first and last partial intervals) plus active duty.
pub fn decode_buzzer(transitions: &[Transition], bit: usize, active_low: bool, duration_ns: f64) -> BuzzerDecode {
    let duration = duration_ns.max(0.0);
    let mut edge_times: Vec<f64> = Vec::new();
    let mut prev: Option<char> = None;
    let mut active_ns = 0.0;
    let mut prev_t = 0.0;
    let mut current = if transitions.first().map(|(t, _)| *t <= 0.0).unwrap_or(false) {
        to_x01(bit_char(&transitions[0].1, bit))
    } else {
        'X'
    };
    let is_active = |c: char| -> bool { matches!((c, active_low), ('0', true) | ('1', false)) };
    for (t, value) in transitions {
        if *t > duration {
            break;
        }
        let t = (*t).max(0.0);
        if t > prev_t {
            if is_active(current) {
                active_ns += t - prev_t;
            }
            prev_t = t;
        }
        let c = to_x01(bit_char(value, bit));
        if let Some(p) = prev {
            if matches!(p, '0' | '1') && matches!(c, '0' | '1') && p != c {
                edge_times.push(t);
            }
        }
        prev = Some(c);
        current = c;
    }
    if duration > prev_t && is_active(current) {
        active_ns += duration - prev_t;
    }
    let mut halves: Vec<f64> = edge_times.windows(2).map(|w| w[1] - w[0]).filter(|h| *h > 0.0).collect();
    if halves.len() >= 3 {
        halves = halves[1..halves.len() - 1].to_vec();
    }
    let half = median(&mut halves);
    let frequency_hz = if half > 0.0 { 1e9 / (2.0 * half) } else { 0.0 };
    BuzzerDecode {
        frequency_hz,
        duty: if duration > 0.0 { (active_ns / duration).clamp(0.0, 1.0) } else { 0.0 },
        edges: edge_times.len(),
        active: (20.0..=20_000.0).contains(&frequency_hz),
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UartDecode {
    pub bytes: Vec<u8>,
    pub baud: Option<u32>,
    pub frames: usize,
    pub errors: usize,
}

fn level_sequence(transitions: &[Transition], bit: usize, idle_high: bool) -> Vec<(f64, i32)> {
    let mut levels = Vec::new();
    for (t, value) in transitions {
        let resolved = to_x01(bit_char(value, bit));
        let level = match resolved {
            '1' => 1,
            '0' => 0,
            _ => continue,
        };
        let level = if idle_high { level } else { level ^ 1 };
        levels.push((*t, level));
    }
    levels
}

/// 8N1 UART TX framing decoder (port of `backend/peripherals.py:decode_uart`).
pub fn decode_uart(transitions: &[Transition], bit: usize, idle_high: bool, bit_time_ns: Option<f64>) -> UartDecode {
    let levels = level_sequence(transitions, bit, idle_high);
    if levels.len() < 2 {
        return UartDecode::default();
    }
    let deltas: Vec<f64> = levels.windows(2).map(|w| w[1].0 - w[0].0).filter(|d| *d > 0.0).collect();
    if deltas.is_empty() {
        return UartDecode::default();
    }
    let mut ordered = deltas.clone();
    let med = median(&mut ordered);
    let threshold = (med / 4.0).max(1e-9);
    let mut filtered: Vec<(f64, i32)> = vec![levels[0]];
    for item in &levels[1..] {
        let last = filtered.last_mut().unwrap();
        if item.0 - last.0 < threshold {
            *last = *item;
        } else {
            filtered.push(*item);
        }
    }
    let widths: Vec<f64> = filtered.windows(2).map(|w| w[1].0 - w[0].0).filter(|d| *d > 0.0).collect();
    if widths.is_empty() {
        return UartDecode::default();
    }
    let bit_time = match bit_time_ns {
        Some(t) if t > 0.0 => t,
        _ => widths.iter().cloned().fold(f64::INFINITY, f64::min),
    };
    if bit_time <= 0.0 {
        return UartDecode::default();
    }
    let baud = (1e9 / bit_time).round() as u32;
    let mut out = UartDecode { baud: Some(baud), ..Default::default() };
    let mut i = 0usize;
    while i < filtered.len() {
        if i > 0 && filtered[i - 1].1 == 1 && filtered[i].1 == 0 {
            let start_t = filtered[i].0;
            let mut value = 0u8;
            let mut ok = true;
            for k in 0..8 {
                let sample_t = start_t + bit_time * (1.5 + k as f64);
                let mut level: Option<i32> = None;
                for j in i..filtered.len() {
                    if filtered[j].0 > sample_t {
                        level = Some(if j > i { filtered[j - 1].1 } else { filtered[i].1 });
                        break;
                    }
                    level = Some(filtered[j].1);
                }
                match level {
                    Some(l) => value |= ((l & 1) as u8) << k,
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            let stop_t = start_t + bit_time * 9.5;
            let mut stop_level = 1;
            for j in i..filtered.len() {
                if filtered[j].0 > stop_t {
                    stop_level = if j > i { filtered[j - 1].1 } else { filtered[i].1 };
                    break;
                }
                stop_level = filtered[j].1;
            }
            if ok && stop_level == 1 {
                out.bytes.push(value);
                out.frames += 1;
                while i < filtered.len() && filtered[i].0 < stop_t {
                    i += 1;
                }
                continue;
            }
            if ok {
                out.errors += 1;
            }
        }
        i += 1;
    }
    out
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VgaDecode {
    pub lines: usize,
    pub frame: bool,
    /// Sampled column -> (r,g,b), matching the Python 32-sample summary.
    pub samples: BTreeMap<u32, (u8, u8, u8)>,
    pub hsync: usize,
}

fn levels(transitions: &[Transition], bit: usize) -> Vec<(f64, i32)> {
    transitions
        .iter()
        .filter_map(|(t, v)| match to_x01(bit_char(v, bit)) {
            '1' => Some((*t, 1)),
            '0' => Some((*t, 0)),
            _ => None,
        })
        .collect()
}

fn value_at(seq: &[(f64, i32)], t: f64) -> i32 {
    let mut last = 0;
    for (tt, vv) in seq {
        if *tt <= t {
            last = *vv;
        } else {
            break;
        }
    }
    last
}

/// Coarse VGA frame reconstruction (port of `decode_vga`).
pub fn decode_vga(
    hs: &[Transition],
    vs: &[Transition],
    r: &[Transition],
    g: &[Transition],
    b: &[Transition],
    lines_wanted: usize,
) -> VgaDecode {
    let hs_l = levels(hs, 0);
    let vs_l = levels(vs, 0);
    let r_l = levels(r, 0);
    let g_l = levels(g, 0);
    let b_l = levels(b, 0);
    let frame_starts: Vec<f64> = vs_l
        .windows(2)
        .filter(|w| w[0].1 == 1 && w[1].1 == 0)
        .map(|w| w[1].0)
        .collect();
    if frame_starts.len() < 2 {
        return VgaDecode { hsync: hs_l.len(), ..Default::default() };
    }
    let (f0, f1) = (frame_starts[0], frame_starts[1]);
    let hs_edges: Vec<f64> = hs_l.iter().filter(|(t, v)| *t >= f0 && *t < f1 && *v == 0).map(|(t, _)| *t).collect();
    if hs_edges.len() < 4 {
        return VgaDecode { hsync: hs_l.len(), ..Default::default() };
    }
    let line_count = hs_edges.len();
    let lines_wanted = lines_wanted.max(1);
    let mut samples = BTreeMap::new();
    for line in 0..lines_wanted {
        let probe = line_count * line / lines_wanted;
        if probe + 1 >= hs_edges.len() {
            continue;
        }
        let (t0, t1) = (hs_edges[probe], hs_edges[probe + 1]);
        for k in 0..16 {
            let t = t0 + (t1 - t0) * (0.1 + 0.05 * k as f64);
            let col = ((t - t0) / (t1 - t0) * 640.0) as u32;
            samples.insert(col, (value_at(&r_l, t) as u8, value_at(&g_l, t) as u8, value_at(&b_l, t) as u8));
        }
    }
    let summary: BTreeMap<u32, (u8, u8, u8)> = samples
        .into_iter()
        .filter(|(k, _)| k % 64 == 0)
        .take(32)
        .collect();
    VgaDecode { lines: line_count, frame: true, samples: summary, hsync: hs_l.len() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trans(items: &[(f64, &str)]) -> Vec<Transition> {
        items.iter().map(|(t, v)| (*t, v.to_string())).collect()
    }

    #[test]
    fn weak_h_resolves_high_and_l_low() {
        assert_eq!(to_x01('H'), '1');
        assert_eq!(to_x01('L'), '0');
        let t = trans(&[(0.0, "H"), (10.0, "L")]);
        let d = decode_bit(&t, 0, 10.0);
        assert_eq!(d.high, 1.0);
        assert_eq!(d.unknown, 0.0);
        assert_eq!(d.final_level, Some(false));
    }

    #[test]
    fn led_pwm_duty_with_active_low() {
        // Pin low (lit) for 25 ns of a 100 ns window.
        let t = trans(&[(0.0, "1"), (10.0, "0"), (35.0, "1")]);
        let led = decode_led(&t, 0, true, 100.0);
        assert!((led.duty - 0.25).abs() < 1e-9);
        assert!(!led.final_on);
        let active_high = decode_led(&t, 0, false, 100.0);
        assert!((active_high.duty - 0.75).abs() < 1e-9);
    }

    #[test]
    fn unknown_time_is_flagged() {
        let t = trans(&[(0.0, "U"), (5.0, "1")]);
        let d = decode_bit(&t, 0, 10.0);
        assert!((d.unknown - 0.5).abs() < 1e-9);
        assert!((d.high - 0.5).abs() < 1e-9);
    }

    #[test]
    fn seven_seg_multiplex_pov() {
        // 2 digits, 1 segment each, 10 ns per digit, 20 ns scan.
        let dig = trans(&[(0.0, "10"), (10.0, "01"), (20.0, "10")]);
        let seg = trans(&[(0.0, "1"), (20.0, "0")]);
        let d = decode_seven_seg(&seg, &dig, 2, 1, false, false, 20.0);
        assert!((d.pov[0] - 0.5).abs() < 1e-9);
        assert!((d.pov[1] - 0.5).abs() < 1e-9);
        assert!(d.scan_hz > 0.0);
        assert!(!d.blanked);
    }

    #[test]
    fn seven_seg_blanked_when_no_digit() {
        let dig = trans(&[(0.0, "00")]);
        let seg = trans(&[(0.0, "1")]);
        let d = decode_seven_seg(&seg, &dig, 2, 1, false, false, 100.0);
        assert!(d.blanked);
        assert_eq!(d.pov.iter().sum::<f64>(), 0.0);
    }

    #[test]
    fn buzzer_frequency_from_square_wave() {
        // 1000 ns half period -> 500 kHz? use 50 us half -> 10 kHz.
        let mut items = Vec::new();
        for i in 0..9 {
            items.push((i as f64 * 50_000.0, if i % 2 == 0 { "1" } else { "0" }));
        }
        let t = trans(&items);
        let b = decode_buzzer(&t, 0, false, 400_000.0);
        assert!((b.frequency_hz - 10_000.0).abs() < 1.0);
        assert!((b.duty - 0.5).abs() < 0.01);
        assert!(b.active);
    }

    #[test]
    fn uart_decodes_byte() {
        // 8N1 'A' = 0x41 LSB first, bit time 1000 ns, idle high.
        // start(0), 0x41 LSB first, stop(1)
        let bits = [0, 1, 0, 0, 0, 0, 0, 1, 0, 1];
        let mut items = vec![(0.0, "1")];
        for (i, bit) in bits.iter().enumerate() {
            items.push(((i as f64 + 1.0) * 1000.0, if *bit == 1 { "1" } else { "0" }));
        }
        items.push((11_000.0, "1"));
        let t = trans(&items);
        let u = decode_uart(&t, 0, true, Some(1000.0));
        assert_eq!(u.bytes, vec![0x41]);
        assert_eq!(u.frames, 1);
        assert_eq!(u.baud, Some(1_000_000));
    }

    #[test]
    fn seven_seg_sweep_is_linear_on_large_input() {
        let mut seg = Vec::new();
        let mut dig = Vec::new();
        for i in 0..100_000u64 {
            seg.push((i as f64, if i % 2 == 0 { "11111111" } else { "00000000" }.to_string()));
            dig.push((i as f64 + 0.5, format!("{:04b}", i % 4)));
        }
        let started = std::time::Instant::now();
        let decoded = decode_seven_seg(&seg, &dig, 4, 8, false, false, 100_000.0);
        let elapsed = started.elapsed();
        println!(
            "decode_seven_seg: {} events in {:?} ({:.1} ns/event)",
            seg.len() + dig.len(),
            elapsed,
            elapsed.as_nanos() as f64 / (seg.len() + dig.len()) as f64
        );
        assert_eq!(decoded.pov.len(), 32);
        assert!(elapsed.as_secs() < 20, "7-seg sweep took {elapsed:?}");
    }

    #[test]
    fn vga_frame_summary() {
        let hs = trans(&[
            (0.0, "1"), (5.0, "0"), (10.0, "1"), (15.0, "0"), (20.0, "1"), (25.0, "0"),
            (30.0, "1"), (35.0, "0"), (40.0, "1"), (45.0, "0"), (50.0, "1"),
        ]);
        let vs = trans(&[(0.0, "1"), (2.0, "0"), (40.0, "1"), (42.0, "0"), (60.0, "1")]);
        let r = trans(&[(0.0, "1")]);
        let g = trans(&[(0.0, "0")]);
        let b = trans(&[(0.0, "1")]);
        let v = decode_vga(&hs, &vs, &r, &g, &b, 4);
        assert!(v.frame);
        assert!(v.lines >= 4);
        assert!(!v.samples.is_empty());
    }
}
