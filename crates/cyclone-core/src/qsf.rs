//! Profile-driven Quartus `.qsf` parsing, validation and safe writing.
//!
//! Parsing keeps the original text untouched; validation derives every
//! package/device fact from the active [`BoardProfile`]; writing only touches
//! the directives it owns (location + IO standard, and device/family/top when
//! they are missing or inconsistent with the profile).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::board::{BoardProfile, DeviceSpec};

pub const IO_STANDARD_KEY: &str = "IO_STANDARD";
pub const TOP_LEVEL_KEY: &str = "TOP_LEVEL_ENTITY";
pub const DEVICE_KEY: &str = "DEVICE";
pub const FAMILY_KEY: &str = "FAMILY";

/// Marker written before the generated pin block.
pub const PIN_BLOCK_MARK: &str = "# --- Pin assignments (Cyclone IV Studio smart assigner) ---";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocationAssignment {
    pub pin: String,
    pub target: String,
    pub line: usize,
}

#[derive(Debug, Clone, Default)]
pub struct QsfDocument {
    /// Original physical lines, exactly as read.
    pub lines: Vec<String>,
    pub locations: Vec<LocationAssignment>,
    pub io_standards: BTreeMap<String, String>,
    pub globals: BTreeMap<String, String>,
    pub files: Vec<String>,
    /// `RESERVE_ALL_UNUSED_PINS_WEAK_PULLUP` value, e.g. "AS INPUT TRI-STATED".
    pub unused_policy: Option<String>,
    /// Number of recognised assignment commands.
    pub assignments: usize,
}

impl QsfDocument {
    pub fn top(&self) -> Option<&str> {
        self.globals.get(TOP_LEVEL_KEY).map(String::as_str)
    }

    pub fn device(&self) -> Option<&str> {
        self.globals.get(DEVICE_KEY).map(String::as_str)
    }

    pub fn family(&self) -> Option<&str> {
        self.globals.get(FAMILY_KEY).map(String::as_str)
    }

    /// `node -> pin` (last assignment wins, matching Quartus line order).
    pub fn pins(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for a in &self.locations {
            out.insert(a.target.clone(), a.pin.clone());
        }
        out
    }

    /// `base -> [pin, …]` in .qsf line order, the shape the Quartus/QA
    /// contract exposes (`{"LED": ["PIN_87", …]}`). Keeps the first-seen
    /// spelling of each base name.
    pub fn grouped_pins(&self) -> BTreeMap<String, Vec<String>> {
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut spelling: BTreeMap<String, String> = BTreeMap::new();
        for a in &self.locations {
            let (base, _) = split_node(&a.target);
            let key = base.to_ascii_uppercase();
            let display = spelling.entry(key).or_insert(base).clone();
            let list = out.entry(display).or_default();
            if !list.iter().any(|p| p.eq_ignore_ascii_case(&a.pin)) {
                list.push(a.pin.clone());
            }
        }
        out
    }

    /// `base -> {bit -> pin}` for vector nodes such as `LED[3]`.
    pub fn bit_pins(&self) -> BTreeMap<String, BTreeMap<u32, String>> {
        let mut out: BTreeMap<String, BTreeMap<u32, String>> = BTreeMap::new();
        for a in &self.locations {
            let (base, bit) = split_node(&a.target);
            if let Some(bit) = bit {
                out.entry(base).or_default().insert(bit, a.pin.clone());
            }
        }
        out
    }
}

/// Split `LED[3]` into (`LED`, Some(3)); plain names into (`name`, None).
pub fn split_node(node: &str) -> (String, Option<u32>) {
    let trimmed = node.trim();
    if let Some(open) = trimmed.rfind('[') {
        if trimmed.ends_with(']') {
            if let Ok(bit) = trimmed[open + 1..trimmed.len() - 1].trim().parse::<u32>() {
                return (trimmed[..open].to_owned(), Some(bit));
            }
        }
    }
    (trimmed.to_owned(), None)
}

/// Strip a `#`/`--` comment that is outside braces and quotes.
fn strip_inline_comment(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut in_brace = false;
    let mut in_quote = false;
    let mut i = 0;
    while i < bytes.len() {
        let ch = bytes[i] as char;
        match ch {
            '{' if !in_quote => in_brace = true,
            '}' if !in_quote => in_brace = false,
            '"' if !in_brace => in_quote = !in_quote,
            '#' | '-' if !in_brace && !in_quote && (ch == '#' || (i + 1 < bytes.len() && bytes[i + 1] == b'-')) => {
                return line[..i].to_owned();
            }
            _ => {}
        }
        i += 1;
    }
    line.to_owned()
}

/// Tcl-style tokenizer: whitespace separated, with `{...}` and `"..."` groups.
pub fn tokenize_tcl(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        match chars[i] {
            '{' => {
                i += 1;
                let start = i;
                let mut depth = 1;
                while i < chars.len() {
                    if chars[i] == '{' {
                        depth += 1;
                    } else if chars[i] == '}' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    i += 1;
                }
                tokens.push(chars[start..i.min(chars.len())].iter().collect());
                if i < chars.len() {
                    i += 1;
                }
            }
            '"' => {
                i += 1;
                let mut buf = String::new();
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        i += 1;
                    }
                    buf.push(chars[i]);
                    i += 1;
                }
                tokens.push(buf);
                if i < chars.len() {
                    i += 1;
                }
            }
            _ => {
                let start = i;
                while i < chars.len() && !chars[i].is_whitespace() {
                    i += 1;
                }
                tokens.push(chars[start..i].iter().collect());
            }
        }
    }
    tokens
}

/// Join backslash-continued lines, keeping the first physical line number.
fn logical_lines(lines: &[String]) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut acc = String::new();
    let mut start = 1;
    for (idx, raw) in lines.iter().enumerate() {
        if acc.is_empty() {
            start = idx + 1;
        }
        let trimmed = raw.trim_end();
        if let Some(stripped) = trimmed.strip_suffix('\\') {
            acc.push_str(stripped);
            acc.push(' ');
        } else {
            acc.push_str(raw);
            out.push((start, std::mem::take(&mut acc)));
        }
    }
    if !acc.is_empty() {
        out.push((start, acc));
    }
    out
}

pub fn parse_qsf_text(text: &str) -> QsfDocument {
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut doc = QsfDocument { lines: lines.clone(), ..Default::default() };
    for (line_no, raw) in logical_lines(&lines) {
        let line = strip_inline_comment(&raw).trim().to_owned();
        if line.is_empty() {
            continue;
        }
        let tokens = tokenize_tcl(&line);
        if tokens.is_empty() {
            continue;
        }
        let cmd = tokens[0].to_ascii_lowercase();
        match cmd.as_str() {
            "set_location_assignment" => {
                let mut pin = None;
                let mut target = None;
                let mut idx = 1;
                while idx < tokens.len() {
                    let tok = &tokens[idx];
                    if tok.eq_ignore_ascii_case("-to") && idx + 1 < tokens.len() {
                        target = Some(tokens[idx + 1].clone());
                        idx += 2;
                    } else if matches!(tok.to_ascii_lowercase().as_str(), "-comment" | "-section_id" | "-tag") && idx + 1 < tokens.len() {
                        idx += 2;
                    } else if !tok.starts_with('-') && pin.is_none() {
                        pin = Some(tok.clone());
                        idx += 1;
                    } else {
                        idx += 1;
                    }
                }
                if let (Some(pin), Some(target)) = (pin, target) {
                    doc.assignments += 1;
                    doc.locations.push(LocationAssignment { pin: pin.to_ascii_uppercase(), target, line: line_no });
                }
            }
            "set_instance_assignment" | "set_global_assignment" => {
                let mut name = None;
                let mut value = None;
                let mut target = None;
                let mut idx = 1;
                while idx < tokens.len() {
                    let tok = &tokens[idx];
                    if tok.eq_ignore_ascii_case("-name") && idx + 1 < tokens.len() {
                        name = Some(tokens[idx + 1].clone());
                        idx += 2;
                    } else if tok.eq_ignore_ascii_case("-to") && idx + 1 < tokens.len() {
                        target = Some(tokens[idx + 1].clone());
                        idx += 2;
                    } else if tok.eq_ignore_ascii_case("-entity") && idx + 1 < tokens.len() {
                        idx += 2;
                    } else if value.is_none() {
                        value = Some(tok.clone());
                        idx += 1;
                    } else {
                        idx += 1;
                    }
                }
                let (Some(name), Some(value)) = (name, value) else { continue };
                if let Some(target) = target {
                    if name.eq_ignore_ascii_case(IO_STANDARD_KEY) {
                        doc.assignments += 1;
                        doc.io_standards.insert(target.to_ascii_uppercase(), value);
                    }
                } else {
                    doc.assignments += 1;
                    if name.eq_ignore_ascii_case(TOP_LEVEL_KEY)
                        || name.eq_ignore_ascii_case(DEVICE_KEY)
                        || name.eq_ignore_ascii_case(FAMILY_KEY)
                    {
                        doc.globals.insert(name.to_ascii_uppercase(), value);
                    } else if name.eq_ignore_ascii_case("RESERVE_ALL_UNUSED_PINS_WEAK_PULLUP") {
                        doc.unused_policy = Some(value);
                    } else if matches!(
                        name.to_ascii_uppercase().as_str(),
                        "VHDL_FILE" | "VERILOG_FILE" | "SYSTEMVERILOG_FILE"
                    ) {
                        doc.files.push(value);
                    }
                }
            }
            _ => {}
        }
    }
    doc
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QsfIssue {
    pub line: Option<usize>,
    pub severity: String,
    pub message: String,
}

impl QsfIssue {
    pub fn error(line: Option<usize>, message: impl Into<String>) -> Self {
        QsfIssue { line, severity: "error".into(), message: message.into() }
    }
    fn warning(line: Option<usize>, message: impl Into<String>) -> Self {
        QsfIssue { line, severity: "warning".into(), message: message.into() }
    }
}

#[derive(Debug, Clone, Default)]
pub struct QsfValidation {
    pub errors: Vec<QsfIssue>,
    pub warnings: Vec<QsfIssue>,
    pub assignments: usize,
    pub pins: BTreeMap<String, String>,
    pub bit_pins: BTreeMap<String, BTreeMap<u32, String>>,
    pub top: Option<String>,
    pub device: Option<String>,
    pub family: Option<String>,
    pub files: Vec<String>,
}

impl QsfValidation {
    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }
}

fn pin_number(pin: &str) -> Option<&str> {
    pin.strip_prefix("PIN_").or_else(|| pin.strip_prefix("pin_"))
}

/// Validate a parsed QSF against the active board profile.
pub fn validate_qsf(doc: &QsfDocument, board: &BoardProfile, known_ports: Option<&BTreeSet<String>>) -> QsfValidation {
    let mut out = QsfValidation {
        assignments: doc.locations.len(),
        pins: doc.pins(),
        bit_pins: doc.bit_pins(),
        top: doc.top().map(str::to_owned),
        device: doc.device().map(str::to_owned),
        family: doc.family().map(str::to_owned),
        files: doc.files.clone(),
        ..Default::default()
    };
    let device = board.device();
    let max_pin = device.and_then(DeviceSpec::package_pin_count);
    let allow_ball = device.map(DeviceSpec::allows_ball_names).unwrap_or(false);

    let mut seen_pin_targets: BTreeMap<String, String> = BTreeMap::new();
    let mut seen_targets: BTreeMap<String, String> = BTreeMap::new();

    for a in &doc.locations {
        let Some(suffix) = pin_number(&a.pin) else {
            out.errors.push(QsfIssue::error(Some(a.line), format!("invalid pin '{}': expected PIN_<number>", a.pin)));
            continue;
        };
        if let Ok(num) = suffix.parse::<u32>() {
            if let Some(max) = max_pin {
                if num == 0 || num > max {
                    out.errors.push(QsfIssue::error(
                        Some(a.line),
                        format!("invalid pin '{}': package accepts pins 1..{max}", a.pin),
                    ));
                }
            }
        } else if !allow_ball {
            out.errors.push(QsfIssue::error(
                Some(a.line),
                format!("invalid pin '{}': ball names are not allowed by the active device package", a.pin),
            ));
        }
        if let Some(prev) = seen_pin_targets.insert(a.pin.clone(), a.target.clone()) {
            if !prev.eq_ignore_ascii_case(&a.target) {
                out.errors.push(QsfIssue::error(
                    Some(a.line),
                    format!(
                        "duplicate pin assignment: {} is used by both '{}' and '{}'",
                        a.pin, prev, a.target
                    ),
                ));
            }
        }
        if let Some(prev) = seen_targets.insert(a.target.to_ascii_lowercase(), a.pin.clone()) {
            if !prev.eq_ignore_ascii_case(&a.pin) {
                out.errors.push(QsfIssue::error(
                    Some(a.line),
                    format!(
                        "duplicate pin assignment: port '{}' assigned to both {prev} and {}",
                        a.target, a.pin
                    ),
                ));
            }
        }
        if let Some(known) = known_ports {
            let (base, _) = split_node(&a.target);
            if !known.iter().any(|p| p.eq_ignore_ascii_case(&a.target) || p.eq_ignore_ascii_case(&base)) {
                out.errors.push(QsfIssue::error(
                    Some(a.line),
                    format!("unknown port '{}' in pin assignment", a.target),
                ));
            }
        }
    }

    if let Some(dev) = doc.device() {
        if !dev.eq_ignore_ascii_case("AUTO") {
            let known = board.devices.values().any(|d| {
                d.quartus_device.as_deref().map(|x| x.eq_ignore_ascii_case(dev)).unwrap_or(false)
                    || d.part.as_deref().map(|x| x.eq_ignore_ascii_case(dev)).unwrap_or(false)
            });
            if !known {
                let fitted: Vec<String> = board
                    .devices
                    .values()
                    .filter_map(|d| d.quartus_device.clone().or_else(|| d.part.clone()))
                    .collect();
                out.errors.push(QsfIssue::error(
                    None,
                    format!(
                        "device '{dev}' does not match the fitted chip: the board carries {}",
                        if fitted.is_empty() { "an unknown device".to_owned() } else { fitted.join(" or ") }
                    ),
                ));
            }
        }
    }
    if let (Some(family), Some(dev)) = (doc.family(), device) {
        if let Some(expected) = dev.family.as_deref() {
            let norm = |s: &str| s.to_ascii_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
            if !norm(family).contains(&norm(expected)) {
                out.errors.push(QsfIssue::error(
                    None,
                    format!("family '{family}' does not match device family '{expected}'"),
                ));
            }
        }
    }
    for (target, std) in &doc.io_standards {
        if let Some(expected) = device.and_then(|d| d.io_standard.as_deref()) {
            if !std.eq_ignore_ascii_case(expected) {
                out.warnings.push(QsfIssue::warning(
                    None,
                    format!("IO_STANDARD for '{target}' is '{std}', board device specifies '{expected}'"),
                ));
            }
        }
    }
    out
}

/// Merge pin assignments into an existing QSF, profile-driven.
///
/// `only_missing = true` (the safe default) keeps every existing manual pin
/// lock and only fills nodes that have no location assignment yet.
pub fn merge_assignments(
    original: &str,
    board: &BoardProfile,
    top: &str,
    assignments: &BTreeMap<String, String>,
    only_missing: bool,
) -> String {
    let doc = parse_qsf_text(original);
    // QSF node names are case-insensitive in Quartus, so `led` must protect
    // `LED` (and vice versa) when filling missing pins.
    let existing: BTreeMap<String, String> = doc
        .pins()
        .into_iter()
        .map(|(node, pin)| (node.to_ascii_lowercase(), pin))
        .collect();
    let to_write: BTreeMap<String, String> = assignments
        .iter()
        .filter(|(node, _)| !only_missing || !existing.contains_key(&node.to_ascii_lowercase()))
        .map(|(node, pin)| (node.clone(), pin.to_ascii_uppercase()))
        .collect();
    let write_lower: BTreeSet<String> = to_write.keys().map(|n| n.to_ascii_lowercase()).collect();

    let device = board.device();
    let quartus_device = device
        .and_then(|d| d.quartus_device.clone().or_else(|| d.part.clone()))
        .unwrap_or_default();
    let family = device.and_then(|d| d.family.clone()).unwrap_or_default();
    let io_standard = device.and_then(|d| d.io_standard.clone()).unwrap_or_default();

    let mut kept: Vec<String> = Vec::new();
    let mut have_device = false;
    let mut have_family = false;
    let mut have_top = false;
    for line in &doc.lines {
        let trimmed = line.trim();
        if trimmed == PIN_BLOCK_MARK {
            continue;
        }
        let tokens = tokenize_tcl(&strip_inline_comment(trimmed));
        let cmd = tokens.first().map(|t| t.to_ascii_lowercase()).unwrap_or_default();
        if cmd == "set_location_assignment" {
            if let Some(target) = target_of(&tokens) {
                if write_lower.contains(&target.to_ascii_lowercase()) {
                    continue;
                }
            }
        } else if cmd == "set_instance_assignment" {
            if let Some(target) = target_of(&tokens) {
                if write_lower.contains(&target.to_ascii_lowercase()) && has_name(&tokens, IO_STANDARD_KEY) {
                    continue;
                }
            }
        } else if cmd == "set_global_assignment" {
            if has_name(&tokens, DEVICE_KEY) {
                have_device = true;
                if !quartus_device.is_empty() {
                    kept.push(format!("set_global_assignment -name DEVICE {quartus_device}"));
                    continue;
                }
            } else if has_name(&tokens, FAMILY_KEY) {
                have_family = true;
                if !family.is_empty() {
                    kept.push(format!("set_global_assignment -name FAMILY \"{family}\""));
                    continue;
                }
            } else if has_name(&tokens, TOP_LEVEL_KEY) {
                have_top = true;
                kept.push(format!("set_global_assignment -name TOP_LEVEL_ENTITY {top}"));
                continue;
            }
        }
        kept.push(line.clone());
    }
    while kept.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        kept.pop();
    }
    if !have_device && !quartus_device.is_empty() {
        kept.push(format!("set_global_assignment -name DEVICE {quartus_device}"));
    }
    if !have_family && !family.is_empty() {
        kept.push(format!("set_global_assignment -name FAMILY \"{family}\""));
    }
    if !have_top && !top.is_empty() {
        kept.push(format!("set_global_assignment -name TOP_LEVEL_ENTITY {top}"));
    }
    if !to_write.is_empty() {
        kept.push(String::new());
        kept.push(PIN_BLOCK_MARK.to_owned());
        for (node, pin) in &to_write {
            kept.push(format!("set_location_assignment {pin} -to {node}"));
        }
        if !io_standard.is_empty() {
            for node in to_write.keys() {
                kept.push(format!("set_instance_assignment -name IO_STANDARD \"{io_standard}\" -to {node}"));
            }
        }
    }
    let mut text = kept.join("\n");
    text.push('\n');
    text
}

fn target_of(tokens: &[String]) -> Option<String> {
    tokens
        .iter()
        .position(|t| t.eq_ignore_ascii_case("-to"))
        .and_then(|i| tokens.get(i + 1))
        .cloned()
}

fn has_name(tokens: &[String], name: &str) -> bool {
    tokens
        .iter()
        .position(|t| t.eq_ignore_ascii_case("-name"))
        .and_then(|i| tokens.get(i + 1))
        .map(|v| v.eq_ignore_ascii_case(name))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::BoardRegistry;
    use std::path::PathBuf;

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn board() -> BoardProfile {
        BoardRegistry::load(&repo_root()).unwrap().default_board().unwrap().clone()
    }

    #[test]
    fn parses_real_vendor_qsf() {
        let root = repo_root();
        let path = root.join("board/vendor/examples/ckey_led/ckey_led.qsf");
        if !path.is_file() {
            return;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let doc = parse_qsf_text(&text);
        assert!(!doc.locations.is_empty());
        assert!(doc.top().is_some());
        let val = validate_qsf(&doc, &board(), None);
        assert!(val.ok(), "{:?}", val.errors);
        assert_eq!(val.assignments, doc.locations.len());
    }

    #[test]
    fn detects_duplicate_and_invalid_pins() {
        let b = board();
        let max = b.device().and_then(DeviceSpec::package_pin_count).unwrap();
        let text = format!(
            "set_location_assignment PIN_1 -to a\nset_location_assignment PIN_1 -to b\nset_location_assignment PIN_{} -to c\n",
            max + 1
        );
        let val = validate_qsf(&parse_qsf_text(&text), &b, None);
        assert!(val.errors.iter().any(|e| e.message.contains("both")));
        assert!(val.errors.iter().any(|e| e.message.contains("package accepts")));
    }

    #[test]
    fn unknown_port_is_rejected() {
        let b = board();
        let text = "set_location_assignment PIN_1 -to mystery\n";
        let mut known = BTreeSet::new();
        known.insert("led".to_owned());
        let val = validate_qsf(&parse_qsf_text(text), &b, Some(&known));
        assert!(!val.ok());
    }

    #[test]
    fn safe_merge_keeps_manual_locks() {
        let b = board();
        let original = "set_location_assignment PIN_1 -to led\nset_global_assignment -name PROJECT_OUTPUT_DIRECTORY out\n";
        let mut assigns = BTreeMap::new();
        assigns.insert("led".to_owned(), "PIN_2".to_owned());
        assigns.insert("clk".to_owned(), "PIN_3".to_owned());
        let merged = merge_assignments(original, &b, "top", &assigns, true);
        assert!(merged.contains("PIN_1 -to led"));
        assert!(!merged.contains("PIN_2 -to led"));
        assert!(merged.contains("PIN_3 -to clk"));
        assert!(merged.contains("PROJECT_OUTPUT_DIRECTORY"));
        let force = merge_assignments(original, &b, "top", &assigns, false);
        assert!(force.contains("PIN_2 -to led"));
        assert!(!force.contains("PIN_1 -to led"));
    }

    #[test]
    fn node_matching_is_case_insensitive() {
        let b = board();
        let original = "set_location_assignment PIN_1 -to led\n";
        let mut assigns = BTreeMap::new();
        assigns.insert("LED".to_owned(), "PIN_2".to_owned());
        let merged = merge_assignments(original, &b, "top", &assigns, true);
        assert!(merged.contains("PIN_1 -to led"), "manual lock must be kept: {merged}");
        assert!(!merged.contains("PIN_2 -to LED"));
        let forced = merge_assignments(original, &b, "top", &assigns, false);
        assert!(forced.contains("PIN_2 -to LED"));
        assert!(!forced.contains("PIN_1 -to led"));
        // Validation sees led/LED as the same slot.
        let dup = "set_location_assignment PIN_1 -to led\nset_location_assignment PIN_2 -to LED\n";
        let val = validate_qsf(&parse_qsf_text(dup), &b, None);
        assert!(val.errors.iter().any(|e| e.message.contains("port 'LED' assigned to both") || e.message.contains("assigned to both")));
    }

    #[test]
    fn tokenizer_handles_braces_and_quotes() {
        let t = tokenize_tcl("set_location_assignment {PIN_1} -to \"foo[0]\" -comment {a b}");
        assert_eq!(t, vec!["set_location_assignment", "PIN_1", "-to", "foo[0]", "-comment", "a b"]);
    }

    #[test]
    fn grouped_pins_keeps_sparse_vector_indices_in_order() {
        let doc = parse_qsf_text(
            "set_location_assignment PIN_87 -to LED[1]\n\
             set_location_assignment PIN_86 -to LED[2]\n\
             set_location_assignment PIN_85 -to LED[3]\n\
             set_location_assignment PIN_84 -to LED[4]\n\
             set_location_assignment PIN_88 -to ckey[1]\n",
        );
        assert_eq!(doc.grouped_pins()["LED"], vec!["PIN_87", "PIN_86", "PIN_85", "PIN_84"]);
        assert_eq!(doc.grouped_pins()["ckey"], vec!["PIN_88"]);
        // Sparse, 1-indexed node map is preserved for the board mapper.
        assert_eq!(doc.bit_pins()["LED"][&3], "PIN_85");
        assert_eq!(doc.pins()["LED[1]"], "PIN_87");
    }

    #[test]
    fn only_hdl_file_assignments_are_sources() {
        let doc = parse_qsf_text(
            "set_global_assignment -name VHDL_FILE a.vhd\n\
             set_global_assignment -name VERILOG_FILE b.v\n\
             set_global_assignment -name MISC_FILE c.dpf\n\
             set_global_assignment -name RESERVE_ALL_UNUSED_PINS_WEAK_PULLUP \"AS INPUT TRI-STATED\"\n",
        );
        assert_eq!(doc.files, vec!["a.vhd", "b.v"]);
        assert_eq!(doc.unused_policy.as_deref(), Some("AS INPUT TRI-STATED"));
        assert_eq!(doc.assignments, 4);
    }
}
