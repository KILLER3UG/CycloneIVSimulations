//! Fast streaming VCD (IEEE 1364) parser for GHDL and Icarus Verilog dumps.
//!
//! Transitions are kept in raw VCD ticks plus a normalized `timescale_ns`, so
//! femtosecond dumps stay exact as `f64` nanoseconds (the Python contract).
//! Values preserve every 9-state logic character; consecutive duplicates are
//! dropped. The parser is single-pass and allocates one `String` per value
//! change only when the state actually changes.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct VcdSignal {
    pub id: String,
    pub name: String,
    pub scope: String,
    pub width: u32,
    pub kind: String,
    /// Raw range tokens from `$var ... name [7:0] $end`, if present.
    pub range: Option<String>,
    /// `(tick, value)` pairs; value is one 9-state char (scalar) or a bit
    /// string (vector/real), exactly as dumped.
    pub transitions: Vec<(u64, String)>,
}

impl VcdSignal {
    /// `scope.name` hierarchical path.
    pub fn path(&self) -> String {
        if self.scope.is_empty() {
            self.name.clone()
        } else {
            format!("{}.{}", self.scope, self.name)
        }
    }

    pub fn initial_value(&self) -> Option<&str> {
        self.transitions.first().map(|(_, v)| v.as_str())
    }

    pub fn final_value(&self) -> Option<&str> {
        self.transitions.last().map(|(_, v)| v.as_str())
    }

    /// Transitions converted to nanoseconds (`f64`, matching the Python API).
    pub fn transitions_ns(&self, timescale_ns: f64) -> Vec<(f64, String)> {
        self.transitions
            .iter()
            .map(|(t, v)| (*t as f64 * timescale_ns, v.clone()))
            .collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct VcdData {
    /// Timescale normalized to nanoseconds (`fs` = 1e-6 ns).
    pub timescale_ns: f64,
    pub signals: Vec<VcdSignal>,
    /// Last `#time` tick in the dump.
    pub duration_ticks: u64,
}

impl VcdData {
    pub fn duration_ns(&self) -> f64 {
        self.duration_ticks as f64 * self.timescale_ns
    }

    pub fn signal(&self, name: &str) -> Option<&VcdSignal> {
        self.signals
            .iter()
            .find(|s| s.path().eq_ignore_ascii_case(name) || s.name.eq_ignore_ascii_case(name))
    }

    pub fn total_transitions(&self) -> usize {
        self.signals.iter().map(|s| s.transitions.len()).sum()
    }
}

#[derive(Debug)]
pub enum VcdError {
    Io { path: String, source: std::io::Error },
    Parse { line: usize, message: String },
}

impl fmt::Display for VcdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VcdError::Io { path, source } => write!(f, "cannot read VCD {path}: {source}"),
            VcdError::Parse { line, message } => write!(f, "VCD parse error at line {line}: {message}"),
        }
    }
}

impl std::error::Error for VcdError {}

/// Timescale unit -> nanoseconds.
pub fn unit_to_ns(unit: &str) -> Option<f64> {
    match unit.to_ascii_lowercase().as_str() {
        "s" | "sec" => Some(1e9),
        "ms" => Some(1e6),
        "us" | "µs" => Some(1e3),
        "ns" => Some(1.0),
        "ps" => Some(1e-3),
        "fs" => Some(1e-6),
        _ => None,
    }
}

fn parse_timescale(text: &str) -> Option<f64> {
    let text = text.trim();
    let split = text.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(text.len());
    let number: f64 = text[..split].trim().parse().ok()?;
    let unit = text[split..].trim();
    Some(number * unit_to_ns(unit)?)
}

fn is_scalar_start(ch: char) -> bool {
    matches!(ch, '0' | '1' | 'x' | 'X' | 'z' | 'Z' | 'u' | 'U' | 'w' | 'W' | 'l' | 'L' | 'h' | 'H' | '-')
}

pub fn parse_vcd(text: &str) -> Result<VcdData, VcdError> {
    let mut data = VcdData { timescale_ns: 1.0, ..Default::default() };
    // One VCD symbol can be shared by several `$var` entries (aliases).
    let mut by_id: HashMap<String, Vec<usize>> = HashMap::new();
    let mut scope: Vec<String> = Vec::new();
    let mut current_time: u64 = 0;

    // Header command accumulator (commands can span lines).
    let mut pending: Option<(String, Vec<String>)> = None;

    let finish_var = |tokens: &[String], scope: &[String], data: &mut VcdData, by_id: &mut HashMap<String, Vec<usize>>| {
        // $var <kind> <width> <id> <name> [range...]
        if tokens.len() < 4 {
            return;
        }
        let kind = tokens[0].clone();
        let width: u32 = tokens[1].parse().unwrap_or(1);
        let id = tokens[2].clone();
        let name = tokens[3].clone();
        let range = if tokens.len() > 4 { Some(tokens[4..].join(" ")) } else { None };
        let index = data.signals.len();
        by_id.entry(id.clone()).or_default().push(index);
        data.signals.push(VcdSignal {
            id,
            name,
            scope: scope.join("."),
            width,
            kind,
            range,
            transitions: Vec::new(),
        });
    };

    for (line_no, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if pending.is_some() {
            let is_dump = matches!(
                pending.as_ref().map(|(cmd, _)| cmd.as_str()),
                Some("$dumpvars" | "$dumpall" | "$dumpon" | "$dumpoff")
            );
            if is_dump {
                if line == "$end" {
                    pending = None;
                } else {
                    apply_changes_str(line, &by_id, &mut data, current_time);
                }
                continue;
            }
            let (cmd, tokens) = pending.as_mut().unwrap();
            if line == "$end" {
                let (cmd, tokens) = (cmd.clone(), std::mem::take(tokens));
                pending = None;
                match cmd.as_str() {
                    "$timescale" => {
                        if let Some(ns) = parse_timescale(&tokens.join(" ")) {
                            data.timescale_ns = ns;
                        }
                    }
                    "$scope" => {
                        // $scope <type> <identifier> $end
                        if let Some(name) = tokens.get(1) {
                            scope.push(name.clone());
                        } else if let Some(name) = tokens.first() {
                            scope.push(name.clone());
                        }
                    }
                    "$upscope" => {
                        scope.pop();
                    }
                    "$var" => finish_var(&tokens, &scope, &mut data, &mut by_id),
                    // $dumpvars / $dumpall / $dumpon / $dumpoff content is
                    // handled by the value-change branches below.
                    _ => {}
                }
                continue;
            }
            tokens.extend(line.split_whitespace().map(str::to_owned));
            continue;
        }

        if let Some(rest) = line.strip_prefix('$') {
            let mut parts = rest.split_whitespace();
            let cmd = format!("${}", parts.next().unwrap_or_default());
            let tokens: Vec<String> = parts.map(str::to_owned).collect();
            if cmd == "$comment" {
                // A single-line `$comment ... $end` must NOT enter the pending
                // state, or it would swallow every following line.
                if !tokens.iter().any(|t| t == "$end") {
                    pending = Some((cmd, tokens));
                }
                continue;
            }
            if matches!(cmd.as_str(), "$end" | "$enddefinitions") {
                continue;
            }
            if cmd == "$dumpvars" || cmd == "$dumpall" || cmd == "$dumpon" || cmd == "$dumpoff" {
                // Inline content on the same line, e.g. `$dumpvars b1010 ! $end`.
                if let Some(pos) = tokens.iter().position(|t| t == "$end") {
                    apply_changes_str(&tokens[..pos].join(" "), &by_id, &mut data, current_time);
                } else {
                    pending = Some((cmd, tokens));
                }
                continue;
            }
            if tokens.iter().any(|t| t == "$end") {
                // Fully inline header command.
                let end = tokens.iter().position(|t| t == "$end").unwrap();
                let inline = &tokens[..end];
                match cmd.as_str() {
                    "$timescale" => {
                        if let Some(ns) = parse_timescale(&inline.join(" ")) {
                            data.timescale_ns = ns;
                        }
                    }
                    "$scope" => {
                        if let Some(name) = inline.get(1).or_else(|| inline.first()) {
                            scope.push(name.clone());
                        }
                    }
                    "$upscope" => {
                        scope.pop();
                    }
                    "$var" => finish_var(inline, &scope, &mut data, &mut by_id),
                    _ => {}
                }
                continue;
            }
            pending = Some((cmd, tokens));
            continue;
        }

        if let Some(time) = line.strip_prefix('#') {
            if let Ok(t) = time.trim().parse::<u64>() {
                current_time = t;
                data.duration_ticks = data.duration_ticks.max(t);
            } else {
                return Err(VcdError::Parse { line: line_no + 1, message: format!("invalid time '{line}'") });
            }
            continue;
        }

        // Value change: scalar (`0!`) or vector (`b1010 !`).
        apply_changes_str(line, &by_id, &mut data, current_time);
    }
    Ok(data)
}

/// Apply one or more whitespace-separated value changes in `text`.
fn apply_changes_str(text: &str, by_id: &HashMap<String, Vec<usize>>, data: &mut VcdData, time: u64) {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        let first = tok.chars().next().unwrap_or(' ');
        if matches!(first, 'b' | 'B' | 'r' | 'R') {
            if i + 1 < tokens.len() {
                apply_change(&format!("{tok} {}", tokens[i + 1]), by_id, data, time);
                i += 2;
            } else {
                i += 1;
            }
        } else if is_scalar_start(first) {
            apply_change(tok, by_id, data, time);
            i += 1;
        } else {
            i += 1;
        }
    }
}

fn apply_change(line: &str, by_id: &HashMap<String, Vec<usize>>, data: &mut VcdData, time: u64) {
    let mut chars = line.chars();
    let Some(first) = chars.next() else { return };
    let (value, id) = if matches!(first, 'b' | 'B' | 'r' | 'R') {
        let rest: String = chars.collect();
        let mut parts = rest.split_whitespace();
        let value = parts.next().unwrap_or_default().to_owned();
        let id = parts.next().unwrap_or_default().to_owned();
        (value, id)
    } else if is_scalar_start(first) {
        let id: String = chars.collect();
        (first.to_string(), id.trim().to_owned())
    } else {
        return;
    };
    if id.is_empty() || value.is_empty() {
        return;
    }
    if let Some(indexes) = by_id.get(&id) {
        for index in indexes {
            let signal = &mut data.signals[*index];
            let changed = signal.transitions.last().map(|(_, last)| last != &value).unwrap_or(true);
            if changed {
                signal.transitions.push((time, value.clone()));
            }
        }
    }
}

pub fn parse_vcd_file(path: &Path) -> Result<VcdData, VcdError> {
    let text = fs::read_to_string(path).map_err(|source| VcdError::Io {
        path: path.display().to_string(),
        source,
    })?;
    parse_vcd(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GHDL_VCD: &str = "\
$date today $end
$version GHDL $end
$timescale 1 ns $end
$scope module tb_counter $end
$var wire 1 ! clk $end
$var wire 4 \" led [3:0] $end
$var reg 1 # rst_n $end
$upscope $end
$enddefinitions $end
$dumpvars
0!
b0000 \"
1 #
$end
#10
1!
#20
0!
b1010 \"
#30
1!
b1011 \"
0 #
#40
0!
";

    #[test]
    fn parses_ghdl_style_dump() {
        let data = parse_vcd(GHDL_VCD).unwrap();
        assert_eq!(data.timescale_ns, 1.0);
        assert_eq!(data.duration_ticks, 40);
        assert!((data.duration_ns() - 40.0).abs() < 1e-12);
        assert_eq!(data.signals.len(), 3);
        let led = data.signal("LED").unwrap();
        assert_eq!(led.width, 4);
        assert_eq!(led.range.as_deref(), Some("[3:0]"));
        assert_eq!(led.final_value(), Some("1011"));
        assert_eq!(led.transitions.len(), 3); // 0000, 1010, 1011
        assert_eq!(led.scope, "tb_counter");
    }

    #[test]
    fn parses_icarus_picosecond_dump() {
        let text = "\
$timescale 1ps $end
$scope module top $end
$var wire 1 a clk $end
$upscope $end
$enddefinitions $end
#0
0a
#500
1a
#1000
0a
";
        let data = parse_vcd(text).unwrap();
        assert_eq!(data.timescale_ns, 1e-3);
        assert!((data.duration_ns() - 1.0).abs() < 1e-12);
        let sig = &data.signals[0];
        assert_eq!(sig.transitions_ns(data.timescale_ns), vec![(0.0, "0".into()), (0.5, "1".into()), (1.0, "0".into())]);
    }

    #[test]
    fn keeps_nine_state_values_and_dedupes() {
        let text = "\
$timescale 1ns $end
$scope module m $end
$var wire 1 a q $end
$upscope $end
$enddefinitions $end
#0
ua
#1
xa
#2
xa
#3
Ha
#4
La
#5
Wa
#6
Za
#7
-a
#8
0a
#9
1a
";
        let data = parse_vcd(text).unwrap();
        let values: Vec<&str> = data.signals[0].transitions.iter().map(|(_, v)| v.as_str()).collect();
        assert_eq!(values, vec!["u", "x", "H", "L", "W", "Z", "-", "0", "1"], "{:?}", data.signals);
    }

    #[test]
    fn femtosecond_timescale() {
        let text = "$timescale 10 fs $end\n$scope module m $end\n$var wire 1 a q $end\n$upscope $end\n$enddefinitions $end\n#5\n0\n";
        let data = parse_vcd(text).unwrap();
        assert!((data.timescale_ns - 1e-5).abs() < 1e-18);
        assert!((data.duration_ns() - 5e-5).abs() < 1e-18);
    }

    #[test]
    fn aliased_vcd_ids_share_transitions() {
        let text = "$timescale 1ns $end\n$scope module m $end\n$var wire 1 ! a $end\n$var wire 1 ! b $end\n$upscope $end\n$enddefinitions $end\n#0\n0!\n#5\n1!\n";
        let data = parse_vcd(text).unwrap();
        assert_eq!(data.signals.len(), 2);
        for signal in &data.signals {
            assert_eq!(
                signal.transitions,
                vec![(0, "0".to_owned()), (5, "1".to_owned())],
                "{} lost transitions",
                signal.name
            );
        }
    }

    #[test]
    fn single_line_comment_does_not_swallow_following_lines() {
        let text = "$timescale 1ns $end\n$comment hello $end\n$scope module m $end\n$var wire 1 a q $end\n$upscope $end\n$enddefinitions $end\n#0\n0a\n#1\n1a\n";
        let data = parse_vcd(text).unwrap();
        assert_eq!(data.signals.len(), 1);
        assert_eq!(data.signals[0].transitions.len(), 2);
    }

    #[test]
    fn inline_dumpvars_vector_is_applied() {
        let text = "$timescale 1ns $end\n$scope module m $end\n$var wire 4 ! led $end\n$upscope $end\n$enddefinitions $end\n$dumpvars b1010 ! $end\n#5\nb1111 !\n";
        let data = parse_vcd(text).unwrap();
        assert_eq!(data.signals[0].transitions[0], (0, "1010".to_owned()));
        assert_eq!(data.signals[0].final_value(), Some("1111"));
    }

    #[test]
    fn large_synthetic_vcd_benchmark() {
        let mut text = String::from("$timescale 1ns $end\n$scope module bench $end\n");
        for i in 0..8 {
            text.push_str(&format!("$var wire 8 id{i} bus{i} [7:0] $end\n"));
        }
        text.push_str("$upscope $end\n$enddefinitions $end\n#0\n");
        for i in 0..8 {
            text.push_str(&format!("b{:08b} id{i}\n", i));
        }
        for t in 1..=25_000u64 {
            text.push_str(&format!("#{t}\n"));
            text.push_str(&format!("{}id{}\n", (t / 8) % 2, t % 8));
        }
        let started = std::time::Instant::now();
        let data = parse_vcd(&text).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(data.signals.len(), 8);
        assert!(
            data.total_transitions() > 25_000,
            "{:?}",
            data.signals.iter().map(|s| (&s.id, s.transitions.len())).collect::<Vec<_>>()
        );
        println!("large_synthetic_vcd_benchmark: {} transitions in {:?}", data.total_transitions(), elapsed);
        assert!(elapsed.as_secs() < 20, "parse took {elapsed:?}");
    }
}
