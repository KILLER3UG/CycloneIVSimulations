//! Static lint passes GHDL does not perform, plus the user-facing rewrites of
//! GHDL's synthesis-check diagnostics.
//!
//! Ported from `backend/lint.py` and the warning helpers in
//! `backend/simulator.py`: combinational loops, simulation-only constructs,
//! textio path escapes and latch / multiple-driver synthesis warnings.

use regex::Regex;
use serde::Serialize;

/// One user-facing lint finding. Serializes to the Python warning dict shape
/// (`file`, `line`, `column`, `severity`, `message`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LintDiagnostic {
    pub file: String,
    pub line: u32,
    pub column: u32,
    pub severity: String,
    pub message: String,
}

impl LintDiagnostic {
    fn warning(file: &str, line: u32, column: u32, message: impl Into<String>) -> Self {
        LintDiagnostic {
            file: file.to_owned(),
            line,
            column,
            severity: "warning".into(),
            message: message.into(),
        }
    }

    fn error(file: &str, line: u32, column: u32, message: impl Into<String>) -> Self {
        LintDiagnostic {
            file: file.to_owned(),
            line,
            column,
            severity: "error".into(),
            message: message.into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Comment stripping (line numbers survive)
// ---------------------------------------------------------------------------

fn strip_vhdl_comments_keep_lines(source: &str) -> String {
    let line_comments = Regex::new(r"--[^\n]*").unwrap();
    let clean = line_comments.replace_all(source, "");
    let block = Regex::new(r"(?s)/\*.*?\*/").unwrap();
    block
        .replace_all(&clean, |caps: &regex::Captures| "\n".repeat(caps[0].matches('\n').count()))
        .into_owned()
}

fn line_of(text: &str, offset: usize) -> u32 {
    text[..offset].matches('\n').count() as u32 + 1
}

// ---------------------------------------------------------------------------
// textio path pre-scan (audit N7 / ENG-07 mitigation)
// ---------------------------------------------------------------------------

/// Patterns that mark a textio external name as an escape out of the
/// simulation work directory: drive letters, UNC shares, absolute POSIX
/// paths, `..` segments and %ENV% tokens.
fn textio_escape_label(text: &str) -> Option<&'static str> {
    let patterns: [(&'static str, &str); 5] = [
        ("a drive-letter path", r"[A-Za-z]:[\\/]"),
        ("a UNC network path", r"\\\\"),
        ("an absolute POSIX path", r"^/"),
        ("a parent-directory (..) segment", r"(?:^|[\\/])\.\.(?:[\\/]|$)"),
        ("an %ENV% style token", r"%[A-Za-z_][A-Za-z0-9_]*%"),
    ];
    for (label, pattern) in patterns {
        if Regex::new(pattern).unwrap().is_match(text) {
            return Some(label);
        }
    }
    None
}

/// Scan textio external names for literal paths that escape the workdir.
///
/// Only string literals directly adjacent to `file_open(...)` calls and
/// `file ... : ... is "..."` declarations are inspected, so ordinary string
/// constants in the design never trigger a false rejection.
pub fn textio_escape_errors(sources: &[(String, String)]) -> Vec<LintDiagnostic> {
    let open_re = Regex::new(r"(?i)\bfile_open\s*\(").unwrap();
    let decl_re = Regex::new(r"(?i)\bfile\s+[A-Za-z_]\w*\s*:[^;]*?\bis\b").unwrap();
    let string_re = Regex::new(r#""(?:[^"]|"")*""#).unwrap();
    let mut errors = Vec::new();
    for (filename, content) in sources {
        let clean = strip_vhdl_comments_keep_lines(content);
        let mut regions: Vec<(usize, usize)> = Vec::new();
        for found in open_re.find_iter(&clean) {
            let mut depth = 1i32;
            let mut pos = found.end();
            let bytes: Vec<char> = clean[pos..].chars().collect();
            let mut consumed = 0usize;
            for ch in bytes {
                consumed += ch.len_utf8();
                match ch {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            pos += consumed;
            regions.push((found.end(), pos));
        }
        for found in decl_re.find_iter(&clean) {
            let close = clean[found.end()..]
                .find(';')
                .map(|i| found.end() + i)
                .unwrap_or(clean.len());
            regions.push((found.end(), close));
        }
        for (start, end) in regions {
            for literal in string_re.find_iter(&clean[start..end]) {
                let text = literal.as_str()[1..literal.as_str().len() - 1].replace("\"\"", "\"");
                let line = line_of(&clean, start + literal.start());
                if let Some(label) = textio_escape_label(&text) {
                    errors.push(LintDiagnostic::error(
                        filename,
                        line,
                        1,
                        format!(
                            "textio file path '{text}' on line {line} is {label} outside the \
                             simulation work directory; uploaded HDL may only use relative \
                             paths inside the throw-away work directory (ENG-07)"
                        ),
                    ));
                }
            }
        }
    }
    errors
}

// ---------------------------------------------------------------------------
// Simulation-only constructs (non-synthesizable)
// ---------------------------------------------------------------------------

/// Warn about simulation-only constructs in user HDL: GHDL executes them,
/// but Quartus ignores or rejects them. Custom testbenches are not passed in.
pub fn nonsynth_warnings(sources: &[(String, String)]) -> Vec<LintDiagnostic> {
    let nonsynth_re = Regex::new(r"(?i)\b(wait\s+for|wait\s*;|after|assert|report)\b").unwrap();
    let string_re = Regex::new(r#""(?:[^"]|"")*""#).unwrap();
    let mut warnings = Vec::new();
    for (filename, content) in sources {
        let clean = strip_vhdl_comments_keep_lines(content);
        let clean = string_re.replace_all(&clean, "\"\"");
        let mut seen = std::collections::BTreeSet::new();
        for found in nonsynth_re.find_iter(&clean) {
            let line = line_of(&clean, found.start());
            if !seen.insert(line) {
                continue;
            }
            let matched = found.as_str();
            warnings.push(LintDiagnostic::warning(
                filename,
                line,
                1,
                format!(
                    "'{matched}' is a simulation/testbench construct and is not \
                     synthesizable on a Cyclone IV; Quartus will ignore or reject it"
                ),
            ));
        }
    }
    warnings
}

// ---------------------------------------------------------------------------
// Combinational loops
// ---------------------------------------------------------------------------

/// Concurrent self-referential assignments (`a <= not a;`). A clocked
/// `q <= q + 1` inside a process is a register, not a loop.
pub fn combinational_loops(sources: &[(String, String)]) -> Vec<LintDiagnostic> {
    let vhdl_assign = Regex::new(r"^\s*([A-Za-z_]\w*)\s*<=\s*(.+?)\s*;?\s*$").unwrap();
    let process_start = Regex::new(r"(?i)^\s*(?:\w+\s*:\s*)?process\b").unwrap();
    let process_end = Regex::new(r"(?i)^\s*end\s+process\b").unwrap();
    let vlog_assign = Regex::new(r"^\s*assign\s+([A-Za-z_]\w*)\s*=\s*(.+?)\s*;\s*$").unwrap();
    let mut out = Vec::new();
    for (name, source) in sources {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".vhd") || lower.ends_with(".vhdl") {
            let mut depth = 0i32;
            for (index, raw) in source.lines().enumerate() {
                let line = raw.split("--").next().unwrap_or("");
                if process_start.is_match(line) {
                    depth += 1;
                    continue;
                }
                if process_end.is_match(line) {
                    depth = (depth - 1).max(0);
                    continue;
                }
                if depth > 0 {
                    continue;
                }
                let Some(caps) = vhdl_assign.captures(line) else { continue };
                let (lhs, rhs) = (&caps[1], &caps[2]);
                let self_ref = Regex::new(&format!(r"\b{}\b", regex::escape(lhs)))
                    .unwrap()
                    .is_match(rhs);
                if self_ref {
                    out.push(LintDiagnostic::warning(
                        name,
                        index as u32 + 1,
                        1,
                        format!(
                            "Combinational loop: '{lhs}' depends on itself \
                             (concurrent assignment with no register)"
                        ),
                    ));
                }
            }
        } else if lower.ends_with(".v") || lower.ends_with(".sv") {
            for (index, raw) in source.lines().enumerate() {
                let line = raw.split("//").next().unwrap_or("");
                let Some(caps) = vlog_assign.captures(line) else { continue };
                let (lhs, rhs) = (&caps[1], &caps[2]);
                if Regex::new(&format!(r"\b{}\b", regex::escape(lhs))).unwrap().is_match(rhs) {
                    out.push(LintDiagnostic::warning(
                        name,
                        index as u32 + 1,
                        1,
                        format!("Combinational loop: '{lhs}' depends on itself (continuous assign)"),
                    ));
                }
            }
        }
    }
    out
}

/// All static passes applied to design sources.
pub fn check_sources(sources: &[(String, String)]) -> Vec<LintDiagnostic> {
    let mut out = combinational_loops(sources);
    out.extend(nonsynth_warnings(sources));
    out
}

// ---------------------------------------------------------------------------
// GHDL synthesis diagnostics -> user-facing warnings
// ---------------------------------------------------------------------------

/// Rewrite GHDL `--synth` diagnostics (`latch infered`, `multiple assignments`)
/// into actionable warnings. Input tuples are `(file, line, column, message)`.
pub fn synthesis_warnings(diagnostics: &[(String, Option<u32>, Option<u32>, String)]) -> Vec<LintDiagnostic> {
    let mut warnings = Vec::new();
    for (file, line, column, message) in diagnostics {
        let lower = message.to_ascii_lowercase();
        let text = if lower.contains("latch infered") || lower.contains("latch inferred") {
            "latch inferred: this is not synthesizable as pure combinational \
             logic on a Cyclone IV (Quartus will implement it as a latch or reject it)"
        } else if lower.contains("multiple assignments") {
            "multiple drivers: a signal is assigned from more than one source; \
             Quartus synthesis would report a conflict"
        } else {
            continue;
        };
        warnings.push(LintDiagnostic::warning(file, line.unwrap_or(1), column.unwrap_or(1), text));
    }
    warnings
}

// ---------------------------------------------------------------------------
// Profile-driven resource estimates
// ---------------------------------------------------------------------------

/// Bit count of a literal range like `15 downto 0` (0 when unknown).
fn range_bits(text: &str) -> u64 {
    let re = Regex::new(r"(?i)([+-]?\d+)\s+(downto|to)\s+([+-]?\d+)").unwrap();
    let Some(caps) = re.captures(text) else { return 0 };
    let left: i64 = caps[1].parse().unwrap_or(0);
    let right: i64 = caps[3].parse().unwrap_or(0);
    (left - right).unsigned_abs() + 1
}

/// `*` operators, ignoring `**` (exponentiation is not a multiplier).
fn count_multipliers(text: &str) -> u64 {
    let chars: Vec<char> = text.chars().collect();
    let mut count = 0u64;
    for (index, ch) in chars.iter().enumerate() {
        if *ch == '*' && chars.get(index + 1) != Some(&'*') && (index == 0 || chars[index - 1] != '*') {
            count += 1;
        }
    }
    count
}

fn device_label(device: &crate::board::DeviceSpec) -> String {
    device
        .part
        .clone()
        .or_else(|| device.quartus_device.clone())
        .unwrap_or_else(|| "the fitted device".to_owned())
}

/// Source-level lower-bound resource estimates compared against the fitted
/// device. Every limit comes from `BoardProfile::device()` (board.json);
/// Quartus fitting remains authoritative.
pub fn resource_warnings(sources: &[(String, String)], board: &crate::board::BoardProfile) -> Vec<LintDiagnostic> {
    let Some(device) = board.device() else { return Vec::new() };
    let combined = sources.iter().map(|(_, c)| c.as_str()).collect::<Vec<_>>().join("\n");
    let clean = strip_vhdl_comments_keep_lines(&combined);
    let strings = Regex::new(r#""(?:[^"]|"")*""#).unwrap();
    let clean = strings.replace_all(&clean, "\"\"");
    let part = device_label(device);
    let mut out = Vec::new();

    if let Some(limit) = device.multipliers18x18 {
        let count = count_multipliers(&clean);
        if count > limit {
            out.push(LintDiagnostic::warning(
                "design.vhd",
                1,
                1,
                format!(
                    "design performs about {count} multiply operations, which exceeds the \
                     {limit} 18x18 multipliers on the {part}; Quartus fitting is authoritative"
                ),
            ));
        }
    }

    if let Some(limit) = device.m9k_blocks {
        let arrays = Regex::new(
            r"(?i)type\s+\w+\s+is\s+array\s*\(([^)]*)\)\s*of\s*(?:std_logic_vector|unsigned|signed|bit_vector)\s*\(([^)]*)\)",
        )
        .unwrap();
        let memory_bits: u64 = arrays
            .captures_iter(&clean)
            .map(|caps| range_bits(&caps[1]) * range_bits(&caps[2]))
            .sum();
        if memory_bits > 0 {
            // Derive bits-per-M9K from the profile (memoryKbit / M9K count)
            // instead of hardcoding the architecture's 9216 bits.
            let per_block = match device.memory_kbit {
                Some(kbit) if limit > 0 && kbit > 0 => kbit * 1024 / limit,
                _ => 9216,
            };
            let blocks = memory_bits.div_ceil(per_block);
            if blocks > limit {
                let kbit = device.memory_kbit.map(|k| format!(" ({k} Kbit)")).unwrap_or_default();
                out.push(LintDiagnostic::warning(
                    "design.vhd",
                    1,
                    1,
                    format!(
                        "design infers about {blocks} M9K blocks ({memory_bits} bits), which \
                         exceeds the {limit} M9K blocks{kbit} on the {part}; Quartus fitting \
                         is authoritative"
                    ),
                ));
            }
        }
    }

    if let Some(limit) = device.logic_elements {
        let vectors = Regex::new(
            r"(?i)\bsignal\s+\w+\s*:\s*(?:std_logic_vector|unsigned|signed|bit_vector)\s*\(([^)]*)\)",
        )
        .unwrap();
        let scalars = Regex::new(r"(?i)\bsignal\s+\w+\s*:\s*(?:std_logic|bit)\b").unwrap();
        let register_bits: u64 = vectors.captures_iter(&clean).map(|caps| range_bits(&caps[1])).sum::<u64>()
            + scalars.find_iter(&clean).count() as u64;
        if register_bits > limit {
            out.push(LintDiagnostic::warning(
                "design.vhd",
                1,
                1,
                format!(
                    "design declares about {register_bits} register bits, which exceeds the \
                     {limit} logic elements on the {part}; Quartus fitting is authoritative"
                ),
            ));
        }
    }

    if let Some(limit) = device.plls {
        let component = Regex::new(r"(?i)\bcomponent\s+altpll\b[\s\S]*?\bend\s+component\b[^;]*;").unwrap();
        let name = Regex::new(r"(?i)\baltpll\b").unwrap();
        let without_decls = component.replace_all(&clean, " ");
        let count = name.find_iter(&without_decls).count() as u64;
        if count > limit {
            out.push(LintDiagnostic::warning(
                "design.vhd",
                1,
                1,
                format!(
                    "design instantiates about {count} ALTPLL PLLs, which exceeds the {limit} \
                     PLLs on the {part}; Quartus fitting is authoritative"
                ),
            ));
        }
    }

    out
}

/// Top-level port bits versus the device's user I/O count.
pub fn io_warnings(entity: &crate::elaboration::ElaboratedEntity, board: &crate::board::BoardProfile) -> Vec<LintDiagnostic> {
    let Some(device) = board.device() else { return Vec::new() };
    let Some(limit) = device.user_io else { return Vec::new() };
    let total: u64 = entity
        .ports
        .iter()
        .map(|port| port.width.unwrap_or(1).max(0) as u64)
        .sum();
    if total <= limit {
        return Vec::new();
    }
    let part = device_label(device);
    let package = device.package.clone().unwrap_or_default();
    vec![LintDiagnostic::warning(
        "design.vhd",
        1,
        1,
        format!(
            "design uses {total} user I/O pins, which exceeds the {limit} available on the \
             {part} ({package})"
        ),
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items.iter().map(|(n, c)| ((*n).to_owned(), (*c).to_owned())).collect()
    }

    #[test]
    fn textio_escape_detects_absolute_and_traversal_paths() {
        let found = textio_escape_errors(&sources(&[(
            "design.vhd",
            "file f : text;\nfile_open(f, \"C:/tmp/x.txt\", write_mode);\nfile_open(f, \"../x.txt\", read_mode);",
        )]));
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].line, 2);
        assert!(found[0].message.contains("outside the simulation work directory"));
        assert_eq!(found[1].line, 3);
    }

    #[test]
    fn textio_relative_path_is_allowed() {
        let found = textio_escape_errors(&sources(&[(
            "design.vhd",
            "file_open(f, \"out.txt\", write_mode);",
        )]));
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn nonsynth_flags_after_and_wait_for_only_outside_comments() {
        let found = nonsynth_warnings(&sources(&[(
            "design.vhd",
            "-- s <= '1' after 5 ns;  (comment, ignored)\n\
             s <= '1' after 5 ns;\n\
             process begin wait for 10 ns; end process;",
        )]));
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].message.contains("'after'"));
        assert!(found[1].message.contains("'wait for'"));
        assert!(found.iter().all(|d| d.message.contains("not synthesizable")));
    }

    fn board() -> crate::board::BoardProfile {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        crate::board::BoardRegistry::load(&root).unwrap().default_board().unwrap().clone()
    }

    fn first_device_mut(board: &mut crate::board::BoardProfile) -> &mut crate::board::DeviceSpec {
        let key = board
            .device()
            .and_then(|d| d.part.clone().or_else(|| d.quartus_device.clone()))
            .unwrap_or_default();
        let index = board
            .devices
            .iter()
            .position(|(_, d)| {
                d.part.as_deref() == Some(key.as_str()) || d.quartus_device.as_deref() == Some(key.as_str())
            })
            .unwrap_or(0);
        board.devices.values_mut().nth(index).unwrap()
    }

    #[test]
    fn logic_element_limit_comes_from_the_board_profile() {
        let mut board = board();
        let sources = sources(&[("design.vhd", "signal shift : std_logic_vector(15 downto 0);")]);
        // 16 register bits fit the real EP4CE6 profile (6272 LEs).
        assert!(!resource_warnings(&sources, &board).iter().any(|w| w.message.contains("register bits")));
        // Shrink the profile limit: the SAME design now warns naming it.
        first_device_mut(&mut board).logic_elements = Some(10);
        let warnings = resource_warnings(&sources, &board);
        assert!(
            warnings.iter().any(|w| w.message.contains("10 logic elements")),
            "{warnings:?}"
        );
    }

    #[test]
    fn m9k_limit_comes_from_the_board_profile() {
        let mut board = board();
        let sources = sources(&[(
            "design.vhd",
            "type mem_t is array (0 to 20479) of std_logic_vector(15 downto 0);",
        )]);
        assert!(resource_warnings(&sources, &board).iter().any(|w| w.message.to_lowercase().contains("m9k")));
        {
            // A larger device profile: 100 M9K blocks x 9 Kbit each.
            let device = first_device_mut(&mut board);
            device.m9k_blocks = Some(100);
            device.memory_kbit = Some(900);
        }
        assert!(!resource_warnings(&sources, &board).iter().any(|w| w.message.to_lowercase().contains("m9k")));
    }

    #[test]
    fn pll_limit_comes_from_the_board_profile() {
        let mut board = board();
        let sources = sources(&[(
            "design.vhd",
            "u1: altpll port map (inclk0 => clk, c0 => c0);\n\
             u2: altpll port map (inclk0 => clk, c0 => c1);\n\
             u3: altpll port map (inclk0 => clk, c0 => c2);",
        )]);
        assert!(resource_warnings(&sources, &board).iter().any(|w| w.message.contains("ALTPLL")));
        first_device_mut(&mut board).plls = Some(5);
        assert!(!resource_warnings(&sources, &board).iter().any(|w| w.message.contains("ALTPLL")));
    }

    #[test]
    fn combinational_loop_and_synthesis_warnings() {
        let loops = combinational_loops(&sources(&[(
            "design.vhd",
            "a <= not a;\nprocess (clk) begin if rising_edge(clk) then q <= q + 1; end if; end process;",
        )]));
        assert_eq!(loops.len(), 1, "{loops:?}");
        assert!(loops[0].message.contains("Combinational loop"));

        let synth = synthesis_warnings(&[
            ("design.vhd".into(), Some(7), Some(11), "latch infered for net \"q\"".into()),
            ("design.vhd".into(), Some(38), Some(11), "multiple assignments for \"y\"".into()),
        ]);
        assert_eq!(synth.len(), 2);
        assert!(synth[0].message.contains("latch inferred"));
        assert!(synth[1].message.contains("multiple drivers"));
    }
}
