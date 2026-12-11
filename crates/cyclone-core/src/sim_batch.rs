//! Dual-engine batch simulator: GHDL (VHDL-2008) and Icarus Verilog
//! (Verilog-2001), feeding one shared VCD -> board map -> decoder pipeline.
//!
//! The VHDL path elaborates with [`crate::elaboration`], generates an automatic
//! testbench around the selected top entity, attaches the `board/models/*.vhd`
//! device models that the design's ports require, caches GHDL analysis by
//! content hash and runs `ghdl -a/-e/-r` through [`crate::process`].
//!
//! The Verilog path extracts ANSI/non-ANSI module ports and parameters,
//! generates a `$dumpvars` testbench and runs `iverilog -g2005` + `vvp`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::board::BoardProfile;
use crate::board_map::{map_board, BoardMap};
use crate::decoders::{
    decode_buzzer, decode_led, decode_seven_seg, decode_uart, decode_vga, Transition,
};
use crate::elaboration::{
    detect_clock, detect_reset, elaborate, ElaboratedEntity, ElaboratedPort, ElaborationOptions,
    PortDirection,
};
use crate::process::{find_in_path, run_process, ProcessError, ProcessSpec};
use crate::qsf::{parse_qsf_text, validate_qsf};
use crate::vcd::{parse_vcd, VcdData, VcdSignal};

pub const DEFAULT_DURATION_NS: f64 = 1000.0;
pub const MAX_DURATION_NS: f64 = 1.0e9;
pub const DEFAULT_RESET_CYCLES: u32 = 2;
const GHDL_TIMEOUT_SECS: u64 = 180;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SourceFile {
    pub name: String,
    pub content: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Stimulus {
    pub port: String,
    pub kind: String,
    pub value: i64,
    pub values: Vec<i64>,
    pub period_cycles: u32,
    pub pulse_cycles: u32,
    /// `pulse_once` hold time; Python's `holdCycles` falls back to pulseCycles.
    #[serde(alias = "holdCycles")]
    pub hold_cycles: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SimulationRequest {
    pub vhdl: String,
    pub files: Vec<SourceFile>,
    pub top: Option<String>,
    pub testbench: Option<String>,
    pub qsf: Option<String>,
    pub generics: BTreeMap<String, i64>,
    #[serde(alias = "duration")]
    pub duration_ns: Option<f64>,
    #[serde(alias = "clockPeriod")]
    pub clock_period_ns: Option<f64>,
    pub reset_cycles: Option<u32>,
    pub reset_active_high: Option<bool>,
    pub reset_port: Option<String>,
    pub clock_port: Option<String>,
    pub stimuli: Vec<Stimulus>,
    pub constant_inputs: BTreeMap<String, i64>,
    pub strict_pins: bool,
    pub board_id: Option<String>,
    pub max_cycles: Option<usize>,
    pub cache_dir: Option<String>,
    pub ghdl_path: Option<String>,
    #[serde(alias = "memory_init", alias = "memory_init_file")]
    pub memory_init: Option<Value>,
}

impl SimulationRequest {
    pub fn sources(&self) -> Vec<(String, String)> {
        if !self.files.is_empty() {
            return self
                .files
                .iter()
                .map(|f| (f.name.clone(), f.content.clone()))
                .collect();
        }
        if self.vhdl.trim().is_empty() {
            Vec::new()
        } else {
            // The REST payload can carry Verilog in the `vhdl` field; name it
            // by content so the language detector routes it correctly.
            let lower = self.vhdl.to_ascii_lowercase();
            let verilog = lower.contains("module ") && lower.contains("endmodule");
            vec![(if verilog { "design.v".to_owned() } else { "design.vhd".to_owned() }, self.vhdl.clone())]
        }
    }

    pub fn duration(&self) -> f64 {
        self.duration_ns
            .unwrap_or(DEFAULT_DURATION_NS)
            .clamp(1.0, MAX_DURATION_NS)
    }

    pub fn reset_cycles(&self) -> u32 {
        self.reset_cycles.unwrap_or(DEFAULT_RESET_CYCLES)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ToolPaths {
    pub ghdl: Option<PathBuf>,
    pub iverilog: Option<PathBuf>,
    pub vvp: Option<PathBuf>,
    /// Directory containing the `board/models/*.vhd` device models.
    pub models_dir: Option<PathBuf>,
}

impl ToolPaths {
    pub fn detect() -> Self {
        ToolPaths {
            ghdl: find_in_path("ghdl"),
            iverilog: find_in_path("iverilog"),
            vvp: find_in_path("vvp"),
            models_dir: None,
        }
    }

    pub fn with_models_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.models_dir = Some(dir.into());
        self
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorInfo {
    pub severity: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
}

impl ErrorInfo {
    pub fn error(message: impl Into<String>) -> Self {
        ErrorInfo { severity: "error".into(), message: message.into(), ..Default::default() }
    }
}

/// One user-facing warning, matching the Python warning dict shape.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WarningInfo {
    pub severity: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
}

impl WarningInfo {
    pub fn new(message: impl Into<String>) -> Self {
        WarningInfo { severity: "warning".into(), message: message.into(), ..Default::default() }
    }
}

impl From<crate::lint::LintDiagnostic> for WarningInfo {
    fn from(d: crate::lint::LintDiagnostic) -> Self {
        WarningInfo {
            severity: d.severity,
            message: d.message,
            file: Some(d.file),
            line: Some(d.line),
            column: Some(d.column),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SimulationResult {
    pub ok: bool,
    pub top: Option<String>,
    pub entity: Value,
    pub entities: Vec<String>,
    pub board: Value,
    pub qsf: Value,
    pub time_scale: Value,
    pub duration_ns: f64,
    /// Python-contract alias of `durationNs`.
    pub duration: f64,
    pub waveforms: Value,
    pub board_image: Value,
    pub peripherals: Value,
    pub warnings: Vec<WarningInfo>,
    pub errors: Vec<ErrorInfo>,
    pub diagnostics: Vec<String>,
    pub engine: String,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logs: Option<String>,
    /// Persisted VCD artifact path (the Python `keep` contract's `vcd` key).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vcd: Option<String>,
}

impl SimulationResult {
    fn failure(engine: &str, message: impl Into<String>, elapsed_ms: u64) -> Self {
        SimulationResult {
            ok: false,
            top: None,
            entity: Value::Null,
            entities: Vec::new(),
            board: json!({}),
            qsf: Value::Null,
            time_scale: json!({}),
            duration_ns: 0.0,
            duration: 0.0,
            waveforms: json!({}),
            board_image: json!({}),
            peripherals: json!({}),
            warnings: Vec::new(),
            errors: vec![ErrorInfo::error(message)],
            diagnostics: Vec::new(),
            engine: engine.into(),
            elapsed_ms,
            logs: None,
            vcd: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Language {
    Vhdl,
    Verilog,
    Mixed,
}

fn looks_like_qsf(text: &str) -> bool {
    Regex::new(
        r"(?im)^\s*(?:set_location_assignment|set_global_assignment|set_instance_assignment|define_global_assignment)\b",
    )
    .unwrap()
    .is_match(text)
}

/// Port names (and vector bits) a .qsf pin assignment may legally target.
fn known_qsf_ports(entity: &ElaboratedEntity) -> BTreeSet<String> {
    let mut known = BTreeSet::new();
    for port in &entity.ports {
        known.insert(port.name.to_ascii_uppercase());
        if let (Some(right), Some(width)) = (port.right, port.width) {
            for bit in 0..width.max(0) {
                let index = if port.downto { right + bit } else { right - bit };
                known.insert(format!("{}[{}]", port.name.to_ascii_uppercase(), index));
            }
        }
    }
    known
}

/// .qsf source files that are not among the uploaded sources.
fn qsf_missing_files(doc: &crate::qsf::QsfDocument, sources: &[(String, String)]) -> Vec<String> {
    let have: BTreeSet<String> = sources
        .iter()
        .map(|(name, _)| {
            Path::new(name)
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_else(|| name.to_ascii_lowercase())
        })
        .collect();
    doc.files
        .iter()
        .filter(|name| {
            let base = Path::new(name)
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_else(|| name.to_ascii_lowercase());
            !have.contains(&base)
        })
        .cloned()
        .collect()
}

/// Compile-only path when the payload is a bare .qsf: parse + validate it,
/// report every problem, and never hand Tcl to GHDL.
fn compile_qsf_only(
    request: &SimulationRequest,
    sources: &[(String, String)],
    board: &BoardProfile,
) -> SimulationResult {
    let doc = parse_qsf_text(&request.vhdl);
    let known = if sources.is_empty() {
        None
    } else {
        let elaborated = elaborate(
            sources,
            &ElaborationOptions {
                generics: request.generics.clone(),
                top: request.top.clone(),
                board: Some(board.clone()),
            },
        );
        elaborated.entities.first().map(known_qsf_ports)
    };
    let mut validation = validate_qsf(&doc, board, known.as_ref());
    for name in qsf_missing_files(&doc, sources) {
        validation.errors.push(crate::qsf::QsfIssue::error(
            Some(1),
            format!("the .qsf references source files that were not uploaded: {name}"),
        ));
    }
    let qsf_info = json!({
        "top": doc.top(),
        "device": doc.device(),
        "family": doc.family(),
        "pins": doc.grouped_pins(),
        "bitPins": doc.bit_pins(),
        "ioStandards": doc.io_standards,
        "files": doc.files,
        "unusedPolicy": doc.unused_policy,
        "assignments": doc.assignments,
    });
    let mut res = SimulationResult::failure("ghdl", "QSF-only upload", 0);
    res.ok = validation.ok();
    res.qsf = qsf_info;
    res.errors = validation
        .errors
        .iter()
        .map(|e| ErrorInfo {
            severity: "error".into(),
            message: e.message.clone(),
            file: Some("project.qsf".into()),
            line: e.line.map(|l| l as u32),
            column: Some(1),
        })
        .collect();
    res.warnings = validation
        .warnings
        .iter()
        .map(|w| WarningInfo {
            severity: "warning".into(),
            message: w.message.clone(),
            file: Some("project.qsf".into()),
            line: w.line.map(|l| l as u32),
            column: Some(1),
        })
        .collect();
    res
}

/// A Verilog module header, even when the module is incomplete (IN-10).
fn looks_like_verilog(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start();
        line.strip_prefix("module ")
            .or_else(|| line.strip_prefix("module\t"))
            .map(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_'))
            .unwrap_or(false)
    })
}

fn detect_language(sources: &[(String, String)]) -> Language {
    let mut vhdl = false;
    let mut verilog = false;
    for (name, _) in sources {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".vhd") || lower.ends_with(".vhdl") {
            vhdl = true;
        } else if lower.ends_with(".v") || lower.ends_with(".sv") {
            verilog = true;
        }
    }
    match (vhdl, verilog) {
        (true, true) => Language::Mixed,
        (_, true) => Language::Verilog,
        _ => Language::Vhdl,
    }
}

/// Run one batch simulation through the appropriate engine.
pub async fn simulate(request: SimulationRequest, board: &BoardProfile, tools: &ToolPaths) -> SimulationResult {
    let started = Instant::now();
    let sources = request.sources();
    if sources.is_empty() {
        return SimulationResult::failure("rust", "No entity declaration found in the VHDL source", 0);
    }
    if let Some(rejected) = textio_escape_failure(&request, &sources) {
        return rejected;
    }
    let result = match detect_language(&sources) {
        Language::Mixed => SimulationResult::failure(
            "rust",
            "Mixed VHDL/Verilog projects are not supported by the Rust batch engine yet; split the sources",
            0,
        ),
        Language::Verilog => simulate_verilog(&request, &sources, board, tools).await,
        Language::Vhdl => simulate_vhdl(&request, &sources, board, tools).await,
    };
    let mut result = result;
    result.elapsed_ms = started.elapsed().as_millis() as u64;
    result
}

/// Reject literal textio paths that escape the workdir before GHDL runs.
/// Both design sources and a custom testbench are untrusted user HDL.
fn textio_escape_failure(
    request: &SimulationRequest,
    sources: &[(String, String)],
) -> Option<SimulationResult> {
    let mut scanned = sources.to_vec();
    if let Some(tb) = request.testbench.as_ref().filter(|t| !t.trim().is_empty()) {
        scanned.push(("user_tb.vhd".to_owned(), tb.clone()));
    }
    let escapes = crate::lint::textio_escape_errors(&scanned);
    if escapes.is_empty() {
        return None;
    }
    let mut res = SimulationResult::failure("rust", escapes[0].message.clone(), 0);
    res.errors = escapes
        .into_iter()
        .map(|d| ErrorInfo {
            severity: d.severity,
            message: d.message,
            file: Some(d.file),
            line: Some(d.line),
            column: Some(d.column),
        })
        .collect();
    Some(res)
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn safe_file_name(name: &str) -> String {
    Path::new(name)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "design.vhd".to_owned())
}

/// Point the source records of a GHDL `work-obj08.cf` at `dir`.
///
/// GHDL has two layouts for a source record:
/// `file "<dir>" "<name>" "<hash>" "<mtime>":` and
/// `file / "<absolute path>" "<hash>" "<mtime>":`.
pub(crate) fn rewrite_library_paths(cf: &Path, dir: &Path) {
    let Ok(text) = fs::read_to_string(cf) else { return };
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        if let Some(rewritten) = rewrite_cf_line(line, dir) {
            out.push_str(&rewritten);
            out.push('\n');
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    let _ = fs::write(cf, out);
}

fn rewrite_cf_line(line: &str, dir: &Path) -> Option<String> {
    let rest = line.strip_prefix("file ")?;
    let colon = rest.rfind(':')?;
    let head = &rest[..colon];
    // Quoted tokens: directory/path, optional name, then hash and mtime.
    let quoted: Vec<&str> = {
        let mut tokens = Vec::new();
        let mut chars = head.char_indices().peekable();
        while let Some((i, ch)) = chars.next() {
            if ch != '"' {
                continue;
            }
            let start = i + 1;
            let mut end = None;
            for (j, cj) in chars.by_ref() {
                if cj == '"' {
                    end = Some(j);
                    break;
                }
            }
            let end = end?;
            tokens.push(&head[start..end]);
        }
        tokens
    };
    if quoted.len() < 3 {
        return None;
    }
    let hash = quoted[quoted.len() - 2];
    let mtime = quoted[quoted.len() - 1];
    let path_parts = &quoted[..quoted.len() - 2];
    let joined: String = if path_parts.len() == 1 {
        path_parts[0].to_owned()
    } else {
        let mut s = path_parts[0].to_owned();
        for part in &path_parts[1..] {
            if !s.ends_with('\\') && !s.ends_with('/') {
                s.push(std::path::MAIN_SEPARATOR);
            }
            s.push_str(part);
        }
        s
    };
    let name = Path::new(&joined).file_name()?.to_string_lossy().into_owned();
    let new_path = dir.join(name);
    Some(format!("file / \"{}\" \"{}\" \"{}\":", new_path.display(), hash, mtime))
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Parse GHDL diagnostics (`file:line:col: error: message`) into structured
/// errors, rewriting generated file names back to the user's names.
pub fn parse_ghdl_diagnostics(text: &str, aliases: &[(String, String)]) -> Vec<ErrorInfo> {
    let re = Regex::new(r"^(?P<file>.+?):(?P<line>\d+):(?P<col>\d+):\s*(?P<rest>.*)$").unwrap();
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        let Some(cap) = re.captures(line) else { continue };
        let mut file = cap["file"].to_owned();
        for (generated, original) in aliases {
            if file.contains(generated) {
                file = file.replace(generated, original);
            }
        }
        // Never leak the throw-away workdir path into the user-facing error.
        if let Some(base) = file.rsplit(['/', '\\']).next() {
            if !base.is_empty() {
                file = base.to_owned();
            }
        }
        let rest = cap["rest"].trim();
        // Assertion/report lines are handled by parse_simulation_diagnostics;
        // skipping them here avoids a duplicate severity="info" entry.
        if rest.starts_with('@') {
            continue;
        }
        let severity = if rest.to_ascii_lowercase().starts_with("error") {
            "error"
        } else if rest.to_ascii_lowercase().starts_with("warning") {
            "warning"
        } else {
            "info"
        };
        let message = rest
            .split_once(':')
            .map(|(_, message)| message)
            .unwrap_or(rest)
            .trim()
            .to_owned();
        out.push(ErrorInfo {
            severity: severity.into(),
            message,
            file: Some(file),
            line: cap["line"].parse().ok(),
            column: cap["col"].parse().ok(),
        });
    }
    out
}

/// Parse GHDL run-time diagnostics, including the assertion/report format
/// `file:line:col:@5ns:(assertion failure): message` that the compile-time
/// parser does not recognise.
pub fn parse_simulation_diagnostics(text: &str, aliases: &[(String, String)]) -> Vec<ErrorInfo> {
    let assert_re = Regex::new(
        r"^(?P<file>.+?):(?P<line>\d+):(?P<col>\d+):@[^:]+:\((?P<kind>assertion failure|assertion error|report note|report warning)\):\s*(?P<msg>.*)$",
    )
    .unwrap();
    let mut out = parse_ghdl_diagnostics(text, aliases);
    for line in text.lines() {
        let line = line.trim_end_matches('\r').trim();
        let Some(cap) = assert_re.captures(line) else { continue };
        let mut file = cap["file"].to_owned();
        for (generated, original) in aliases {
            if file.contains(generated) {
                file = file.replace(generated, original);
            }
        }
        let kind = cap["kind"].to_ascii_lowercase();
        let severity = if kind.starts_with("assertion") { "error" } else { "info" };
        let file = file.rsplit(['/', '\\']).next().unwrap_or(&file).to_owned();
        out.push(ErrorInfo {
            severity: severity.into(),
            message: format!("assertion: {}", cap["msg"].trim()),
            file: Some(file),
            line: cap["line"].parse().ok(),
            column: cap["col"].parse().ok(),
        });
    }
    out
}

fn aliases_for(written: &[PathBuf], sources: &[(String, String)]) -> Vec<(String, String)> {
    written
        .iter()
        .enumerate()
        .filter_map(|(idx, path)| {
            let original = sources.get(idx).map(|(name, _)| name.clone())?;
            Some((path.file_name()?.to_string_lossy().into_owned(), original))
        })
        .collect()
}

fn entity_summary(entity: &ElaboratedEntity) -> Value {
    json!({
        "name": entity.name,
        "ports": entity.ports.iter().map(|p| json!({
            "name": p.name,
            "direction": p.direction,
            "type": p.type_text,
            "typeName": p.type_name,
            "width": p.width,
            "isVector": p.is_vector,
            "left": p.left,
            "right": p.right,
        })).collect::<Vec<_>>(),
        "generics": entity.generics,
    })
}

/// Compile-only path: elaboration + QSF validation + `ghdl -a`.
pub async fn compile_source(
    request: &SimulationRequest,
    board: &BoardProfile,
    tools: &ToolPaths,
) -> SimulationResult {
    let sources = request.sources();
    if sources.is_empty() {
        return SimulationResult::failure("ghdl", "No entity declaration found in the VHDL source", 0);
    }
    if let Some(rejected) = textio_escape_failure(request, &sources) {
        return rejected;
    }
    // The REST field `vhdl` may carry a bare Quartus .qsf (the vendor upload
    // flow). Parse/validate it instead of feeding Tcl to GHDL (IN-05B/IN-05C).
    if request.qsf.is_none() && looks_like_qsf(&request.vhdl) {
        return compile_qsf_only(request, &sources, board);
    }
    // A Verilog module header (even without `endmodule`) is not VHDL; report
    // the Verilog extractor's structured diagnostics instead of handing it
    // to `ghdl -a` (IN-10).
    if sources.iter().any(|(_, content)| looks_like_verilog(content)) {
        let extraction = extract_verilog(&sources);
        if !extraction.errors.is_empty() {
            let mut res = SimulationResult::failure("icarus", "Verilog syntax error", 0);
            res.errors = if extraction.diagnostics.is_empty() {
                extraction.errors.iter().map(|e| ErrorInfo::error(e.clone())).collect()
            } else {
                extraction.diagnostics
            };
            return res;
        }
    }
    let Some(ghdl) = tools.ghdl.clone() else {
        return SimulationResult::failure("ghdl", "GHDL not found on PATH", 0);
    };
    let prepared = match prepare_vhdl(request, &sources, board) {
        Ok(p) => p,
        Err(res) => return *res,
    };
    let workdir = match tempfile::Builder::new().prefix("cyclone_rust_compile_").tempdir() {
        Ok(dir) => dir,
        Err(e) => return SimulationResult::failure("ghdl", format!("cannot create temp dir: {e}"), 0),
    };
    let root = workdir.path();
    let work = root.join("wk");
    let _ = fs::create_dir_all(&work);
    let mut written = Vec::new();
    for (idx, (name, content)) in sources.iter().enumerate() {
        let path = root.join(format!("{idx}_{}", safe_file_name(name)));
        if fs::write(&path, content).is_err() {
            return SimulationResult::failure("ghdl", "cannot write source", 0);
        }
        written.push(path);
    }
    let legacy = sources.iter().any(|(_, content)| {
        let lower = content.to_ascii_lowercase();
        lower.contains("std_logic_unsigned") || lower.contains("std_logic_arith") || lower.contains("std_logic_signed")
    });
    let mut args: Vec<String> = vec!["-a".into(), "--std=08".into()];
    if legacy {
        args.push("-fsynopsys".into());
    }
    args.push("-Werror=binding".into());
    args.push(format!("--workdir={}", work.display()));
    args.extend(written.iter().map(|p| p.display().to_string()));
    let spec = ProcessSpec::new(ghdl)
        .args(args)
        .cwd(root.to_path_buf())
        .timeout(std::time::Duration::from_secs(GHDL_TIMEOUT_SECS));
    let mut result = SimulationResult {
        ok: true,
        top: Some(prepared.entity.name.clone()),
        entity: entity_summary(&prepared.entity),
        entities: prepared.entities.clone(),
        board: prepared.board_map.as_json(),
        qsf: prepared.qsf_info.clone(),
        duration_ns: 0.0,
        duration: 0.0,
        waveforms: json!({}),
        board_image: json!({}),
        peripherals: json!({}),
        warnings: Vec::new(),
        errors: Vec::new(),
        diagnostics: Vec::new(),
        engine: "ghdl".into(),
        elapsed_ms: 0,
        logs: None,
        vcd: None,
        time_scale: json!({}),
    };
    match run_process(spec).await {
        Ok(out) if !out.success() => {
            let logs = format!("{}\n{}", out.stdout, out.stderr);
            let aliases = aliases_for(&written, &sources);
            result.errors = parse_ghdl_diagnostics(&logs, &aliases);
            if result.errors.is_empty() {
                result.errors.push(ErrorInfo::error(logs.chars().take(2000).collect::<String>()));
            }
            result.ok = false;
            result.logs = Some(logs);
        }
        Err(err) => {
            result.ok = false;
            result.errors.push(ErrorInfo::error(err.to_string()));
        }
        Ok(out) => {
            let logs = format!("{}\n{}", out.stdout, out.stderr);
            if !logs.trim().is_empty() {
                result.logs = Some(logs);
            }
        }
    }
    result
}

fn process_failure(engine: &str, tool: &str, err: &ProcessError, started: Instant) -> SimulationResult {
    let (mut out, mut err_text) = (String::new(), String::new());
    if let ProcessError::Timeout(o) = err {
        out = o.stdout.clone();
        err_text = o.stderr.clone();
    }
    let logs = format!("{out}\n{err_text}");
    let mut res = SimulationResult::failure(
        engine,
        format!("{tool} failed: {err}"),
        started.elapsed().as_millis() as u64,
    );
    res.logs = Some(logs);
    res
}

// ---------------------------------------------------------------------------
// VHDL / GHDL path
// ---------------------------------------------------------------------------

struct PreparedVhdl {
    entity: ElaboratedEntity,
    board_map: BoardMap,
    clock: Option<String>,
    reset: Option<String>,
    reset_active_high: bool,
    clock_period_ns: f64,
    entities: Vec<String>,
    qsf_info: Value,
}

fn prepare_vhdl(request: &SimulationRequest, sources: &[(String, String)], board: &BoardProfile) -> Result<PreparedVhdl, Box<SimulationResult>> {
    let qsf_doc = request.qsf.as_ref().map(|text| parse_qsf_text(text));
    // A QSF TOP_LEVEL_ENTITY applies when the caller did not pass `top`.
    let effective_top = request
        .top
        .clone()
        .or_else(|| qsf_doc.as_ref().and_then(|d| d.top().map(str::to_owned)));
    let options = ElaborationOptions {
        generics: request.generics.clone(),
        top: effective_top,
        board: Some(board.clone()),
    };
    let elaborated = elaborate(sources, &options);
    if !elaborated.diagnostics.is_empty() {
        let mut res = SimulationResult::failure("ghdl", "VHDL parse/elaboration failed", 0);
        // Keep the real vhdl_lang source positions: a bare "parse failed"
        // error with no file/line is useless to the user (IN-09/IN-10).
        res.errors = elaborated
            .diagnostic_details
            .iter()
            .map(|d| ErrorInfo {
                severity: "error".into(),
                message: d.message.clone(),
                file: Some(
                    d.file
                        .rsplit(['/', '\\'])
                        .next()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&d.file)
                        .to_owned(),
                ),
                line: Some(d.line),
                column: Some(d.column),
            })
            .collect();
        if res.errors.is_empty() {
            res.errors.push(ErrorInfo::error("VHDL parse/elaboration failed"));
        }
        res.diagnostics = elaborated.diagnostics;
        return Err(Box::new(res));
    }
    let top_name = elaborated.top.clone();
    let entity = top_name
        .as_ref()
        .and_then(|name| elaborated.entities.iter().find(|e| e.name == *name))
        .or_else(|| elaborated.entities.first())
        .cloned()
        .ok_or_else(|| Box::new(SimulationResult::failure("ghdl", "No entity found in VHDL source", 0)))?;

    // Unsupported vendor megafunctions: no GHDL library/model provides them,
    // so fail early with the same wording GHDL uses instead of elaborating a
    // half-bound design. Only the SELECTED top's own instances count: other
    // entities in the same file must not poison an unrelated top (BLK-14).
    for megafunction in ["altsyncram", "lpm_ram_dq", "lpm_rom", "lpm_mult", "lpm_add_sub", "lpm_counter"] {
        let instantiated = entity
            .instantiates
            .iter()
            .any(|name| name.eq_ignore_ascii_case(megafunction));
        if instantiated {
            let mut res = SimulationResult::failure(
                "ghdl",
                format!("instance of component \"{megafunction}\" is not bound"),
                0,
            );
            res.errors[0].severity = "error".into();
            return Err(Box::new(res));
        }
    }

    let mut qsf_info = Value::Null;
    if let Some(doc) = &qsf_doc {
        let known = known_qsf_ports(&entity);
        let mut validation = validate_qsf(doc, board, Some(&known));
        // A .qsf naming sources that were not uploaded can never build.
        let missing = qsf_missing_files(doc, sources);
        if !missing.is_empty() {
            validation.errors.push(crate::qsf::QsfIssue::error(
                Some(1),
                format!(
                    "the .qsf references source files that were not uploaded: {}",
                    missing.join(", ")
                ),
            ));
        }
        qsf_info = json!({
            "top": doc.top(),
            "device": doc.device(),
            "family": doc.family(),
            "pins": doc.grouped_pins(),
            "bitPins": doc.bit_pins(),
            "ioStandards": doc.io_standards,
            "files": doc.files,
            "unusedPolicy": doc.unused_policy,
            "assignments": doc.assignments,
        });
        if !validation.ok() {
            let mut res = SimulationResult::failure("ghdl", "QSF validation failed", 0);
            res.errors = validation
                .errors
                .iter()
                .map(|e| ErrorInfo {
                    severity: "error".into(),
                    message: e.message.clone(),
                    file: Some("project.qsf".into()),
                    line: e.line.map(|l| l as u32),
                    column: Some(1),
                })
                .collect();
            res.warnings = validation
                .warnings
                .iter()
                .map(|w| WarningInfo {
                    severity: "warning".into(),
                    message: w.message.clone(),
                    file: Some("project.qsf".into()),
                    line: w.line.map(|l| l as u32),
                    column: Some(1),
                })
                .collect();
            res.qsf = qsf_info;
            return Err(Box::new(res));
        }
    }
    let board_map = map_board(&entity, qsf_doc.as_ref(), board, request.strict_pins);

    let clock = request
        .clock_port
        .clone()
        .or_else(|| board_map.clock.clone())
        .or_else(|| detect_clock(&entity).map(|p| p.name.clone()));
    let reset_info = detect_reset(&entity, Some(board));
    let reset = request
        .reset_port
        .clone()
        .or_else(|| board_map.reset.clone())
        .or_else(|| reset_info.as_ref().map(|(p, _)| p.name.clone()));
    // An explicit resetPort makes resetActiveHigh authoritative. Otherwise
    // the design's detected polarity wins: SimulationRequest::from_dict
    // defaults resetActiveHigh to true, which must not force an active-low
    // `rst_n` design into permanent reset.
    let reset_active_high = match (&request.reset_port, &reset_info) {
        (Some(_), _) => request.reset_active_high.unwrap_or(true),
        (None, Some((_, active_high))) => *active_high,
        _ => request.reset_active_high.unwrap_or(!board.reset_active_low()),
    };

    let clock_period_ns = match request.clock_period_ns {
        Some(period) if period > 0.0 => period,
        _ => board
            .clock_hz()
            .map(|hz| 1e9 / hz)
            .ok_or_else(|| Box::new(SimulationResult::failure("ghdl", "Board profile has no clockHz", 0)))?,
    };

    Ok(PreparedVhdl {
        entity,
        board_map,
        clock,
        reset,
        reset_active_high,
        clock_period_ns,
        entities: elaborated.entities.iter().map(|e| e.name.clone()).collect(),
        qsf_info,
    })
}

async fn simulate_vhdl(
    request: &SimulationRequest,
    sources: &[(String, String)],
    board: &BoardProfile,
    tools: &ToolPaths,
) -> SimulationResult {
    let started = Instant::now();
    let Some(ghdl) = tools.ghdl.clone().or_else(|| request.ghdl_path.as_ref().map(PathBuf::from)) else {
        return SimulationResult::failure("ghdl", "GHDL not found on PATH", 0);
    };
    // A user-provided testbench is simulated as the top entity itself.
    let custom_tb = request.testbench.clone().filter(|t| !t.trim().is_empty());
    let mut all_sources: Vec<(String, String)> = sources.to_vec();
    if let Some(user_tb) = &custom_tb {
        all_sources.push(("user_tb.vhd".to_owned(), user_tb.clone()));
    }
    let mut prepared = match prepare_vhdl(request, &all_sources, board) {
        Ok(p) => p,
        Err(res) => return *res,
    };
    if custom_tb.is_some() {
        // The board view belongs to the DUT, not to the user testbench.
        let dut = elaborate(
            sources,
            &ElaborationOptions {
                generics: request.generics.clone(),
                top: None,
                board: Some(board.clone()),
            },
        );
        // Prefer the entity the user testbench actually instantiates.
        let instantiated = prepared
            .entity
            .instantiates
            .iter()
            .find_map(|name| dut.entities.iter().find(|e| e.name.eq_ignore_ascii_case(name)));
        let entity = instantiated
            .or_else(|| dut.top.as_ref().and_then(|name| dut.entities.iter().find(|e| &e.name == name)))
            .or_else(|| dut.entities.first());
        if let Some(entity) = entity {
            prepared.board_map = map_board(entity, None, board, false);
        }
    }
    let duration_ns = request.duration();
    let models_root = tools
        .models_dir
        .clone()
        .or_else(|| {
            board
                .source_path
                .parent()
                .map(|p| p.join("models"))
                .filter(|p| p.is_dir())
        })
        .unwrap_or_else(|| PathBuf::from("board/models"));
    let needs_altpll = all_sources.iter().any(|(_, content)| content.to_ascii_lowercase().contains("altpll"));
    let (tb, models, mut model_warnings, sim_top) = match &custom_tb {
        Some(_) => {
            let combined = all_sources
                .iter()
                .map(|(_, content)| content.to_ascii_lowercase())
                .collect::<String>();
            let models: Vec<String> = ["at24c08", "hd44780", "lm75", "hy57v641620", "ps2_keyboard", "ir_nec", "altpll"]
                .iter()
                .filter(|model| combined.contains(**model))
                .map(|model| (*model).to_owned())
                .collect();
            (String::new(), models, Vec::new(), prepared.entity.name.clone())
        }
        None => match generate_vhdl_tb(request, &prepared, board, needs_altpll) {
            Ok((tb, models, warnings)) => (tb, models, warnings, "tb_cyclone_auto".to_owned()),
            Err(message) => return SimulationResult::failure("ghdl", message, 0),
        },
    };
    for model in &models {
        if !models_root.join(format!("{model}.vhd")).is_file() {
            model_warnings.push(format!(
                "board model '{model}.vhd' is required by the design but missing from {}",
                models_root.display()
            ));
        }
    }

    let workdir = match tempfile::Builder::new().prefix("cyclone_rust_sim_").tempdir() {
        Ok(dir) => dir,
        Err(e) => return SimulationResult::failure("ghdl", format!("cannot create temp dir: {e}"), 0),
    };
    let root = workdir.path();
    let work = root.join("wk");
    if let Err(e) = fs::create_dir_all(&work) {
        return SimulationResult::failure("ghdl", format!("cannot create work dir: {e}"), 0);
    }

    let mut written: Vec<PathBuf> = Vec::new();
    for (idx, (name, content)) in all_sources.iter().enumerate() {
        let file_name = format!("{}_{}", idx, safe_file_name(name));
        let path = root.join(file_name);
        if let Err(e) = fs::write(&path, content) {
            return SimulationResult::failure("ghdl", format!("cannot write source: {e}"), 0);
        }
        written.push(path);
    }
    let mut model_paths = Vec::new();
    for model in &models {
        let src = models_root.join(format!("{model}.vhd"));
        if !src.is_file() {
            continue;
        }
        let dst = root.join(format!("model_{model}.vhd"));
        if let Err(e) = fs::copy(&src, &dst) {
            return SimulationResult::failure("ghdl", format!("cannot copy model {model}: {e}"), 0);
        }
        model_paths.push(dst);
    }
    let tb_path = root.join("tb_cyclone_auto.vhd");
    if !tb.is_empty() {
        if let Err(e) = fs::write(&tb_path, &tb) {
            return SimulationResult::failure("ghdl", format!("cannot write testbench: {e}"), 0);
        }
    }
    // Memory initialization file read by the design at elaboration time.
    if let Some(memory) = &request.memory_init {
        let (name, content) = match memory {
            Value::String(content) => ("rom.mif".to_owned(), content.clone()),
            Value::Object(map) => (
                map.get("name").and_then(Value::as_str).unwrap_or("rom.mif").to_owned(),
                map.get("content").and_then(Value::as_str).unwrap_or("").to_owned(),
            ),
            _ => ("rom.mif".to_owned(), String::new()),
        };
        if let Err(e) = fs::write(root.join(safe_file_name(&name)), content) {
            return SimulationResult::failure("ghdl", format!("cannot write memory init file: {e}"), 0);
        }
    }

    let legacy_libs = all_sources.iter().any(|(_, content)| {
        let lower = content.to_ascii_lowercase();
        lower.contains("std_logic_unsigned") || lower.contains("std_logic_arith") || lower.contains("std_logic_signed")
    });
    let syn_flags: Vec<String> = if legacy_libs { vec!["-fsynopsys".into()] } else { Vec::new() };

    // Content-addressed analysis cache.
    let cache_root = request
        .cache_dir
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("cyclone_rust_ghdl_cache"));
    let mut hasher = Sha256::new();
    hasher.update(ghdl.to_string_lossy().as_bytes());
    hasher.update(b"--std=08");
    for flag in &syn_flags {
        hasher.update(flag.as_bytes());
    }
    // The auto-testbench is deliberately NOT part of the design cache key:
    // changing duration/stimuli must only re-analyze the tiny TB.
    for (name, content) in &all_sources {
        hasher.update(name.as_bytes());
        hasher.update(content.as_bytes());
    }
    for model in &models {
        let src = models_root.join(format!("{model}.vhd"));
        if let Ok(content) = fs::read(&src) {
            hasher.update(&content);
        }
    }
    let key: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let cache_entry = cache_root.join(&key);
    let work_obj = work.join("work-obj08.cf");
    let mut cache_hit = false;
    if cache_entry.join("work-obj08.cf").is_file() && copy_dir(&cache_entry, &work).is_ok() {
        // The cached library file records the absolute source directory of
        // the run that created it. Rewrite it to this run's directory (the
        // file names are deterministic), otherwise GHDL cannot load the
        // units at elaboration.
        rewrite_library_paths(&work.join("work-obj08.cf"), root);
        cache_hit = true;
    }

    if !cache_hit {
        let mut analyze_args: Vec<String> = vec!["-a".into(), "--std=08".into()];
        analyze_args.extend(syn_flags.clone());
        // An unbound port is a warning by default; the Python engine treats
        // it as an error so a half-bound design never runs (FID-07).
        analyze_args.push("-Werror=binding".into());
        analyze_args.push(format!("--workdir={}", work.display()));
        for p in model_paths.iter().chain(written.iter()) {
            analyze_args.push(p.display().to_string());
        }
        let spec = ProcessSpec::new(ghdl.clone())
            .args(analyze_args)
            .cwd(root.to_path_buf())
            .timeout(std::time::Duration::from_secs(GHDL_TIMEOUT_SECS));
        match run_process(spec).await {
            Ok(out) if !out.success() => {
                let logs = format!("{}\n{}", out.stdout, out.stderr);
                let mut res = SimulationResult::failure("ghdl", "GHDL analysis failed", 0);
                res.errors = parse_ghdl_diagnostics(&logs, &aliases_for(&written, &all_sources));
                if res.errors.is_empty() {
                    res.errors.push(ErrorInfo::error(logs.chars().take(2000).collect::<String>()));
                }
                res.logs = Some(logs);
                return res;
            }
            Err(err) => return process_failure("ghdl", "ghdl -a", &err, started),
            Ok(_) => {}
        }
        if work_obj.is_file() {
            let _ = fs::create_dir_all(&cache_entry);
            let _ = copy_dir(&work, &cache_entry);
        }
    }

    // Static lints over the DESIGN sources only: a custom testbench is
    // allowed to use simulation-only constructs (HDL-31/34).
    let static_lints: Vec<WarningInfo> = crate::lint::check_sources(sources)
        .into_iter()
        .chain(crate::lint::resource_warnings(sources, board))
        .chain(crate::lint::io_warnings(&prepared.entity, board))
        .map(WarningInfo::from)
        .collect();

    // Synthesis check as a lint pass: GHDL reports latch inference and
    // multiple drivers that the simulator itself happily executes.
    let mut synth_lints: Vec<WarningInfo> = Vec::new();
    if custom_tb.is_none() {
        let mut synth_args: Vec<String> = vec!["--synth".into(), "--std=08".into()];
        synth_args.extend(syn_flags.clone());
        synth_args.push(format!("--workdir={}", work.display()));
        for path in written.iter().take(sources.len()) {
            synth_args.push(path.display().to_string());
        }
        synth_args.push("-e".into());
        synth_args.push(prepared.entity.name.clone());
        let spec = ProcessSpec::new(ghdl.clone())
            .args(synth_args)
            .cwd(root.to_path_buf())
            .timeout(std::time::Duration::from_secs(GHDL_TIMEOUT_SECS));
        if let Ok(out) = run_process(spec).await {
            let logs = format!("{}\n{}", out.stdout, out.stderr);
            let diagnostics = parse_ghdl_diagnostics(&logs, &aliases_for(&written, &all_sources));
            let tuples: Vec<(String, Option<u32>, Option<u32>, String)> = diagnostics
                .iter()
                .map(|d| (d.file.clone().unwrap_or_default(), d.line, d.column, d.message.clone()))
                .collect();
            synth_lints = crate::lint::synthesis_warnings(&tuples)
                .into_iter()
                .map(WarningInfo::from)
                .collect();
        }
    }

    // Analyze the (tiny) auto-testbench against the cached design. A user
    // testbench is already part of `written` above.
    if !tb.is_empty() {
    let mut tb_args: Vec<String> = vec!["-a".into(), "--std=08".into()];
    tb_args.extend(syn_flags.clone());
    tb_args.push("-Werror=binding".into());
    tb_args.push(format!("--workdir={}", work.display()));
    tb_args.push(tb_path.display().to_string());
    let spec = ProcessSpec::new(ghdl.clone())
        .args(tb_args)
        .cwd(root.to_path_buf())
        .timeout(std::time::Duration::from_secs(GHDL_TIMEOUT_SECS));
    match run_process(spec).await {
        Ok(out) if !out.success() => {
            let mut res = SimulationResult::failure("ghdl", "GHDL testbench analysis failed", 0);
            res.logs = Some(format!("{}\n{}", out.stdout, out.stderr));
            return res;
        }
        Err(err) => return process_failure("ghdl", "ghdl -a (testbench)", &err, started),
        Ok(_) => {}
    }
    }

    // The testbench (auto or user-provided) is the simulation top.
    let mut elaborate_args: Vec<String> = vec!["-e".into(), "--std=08".into()];
    elaborate_args.extend(syn_flags.clone());
    elaborate_args.push("-Werror=binding".into());
    elaborate_args.push(format!("--workdir={}", work.display()));
    elaborate_args.push(sim_top.clone());
    let spec = ProcessSpec::new(ghdl.clone())
        .args(elaborate_args)
        .cwd(root.to_path_buf())
        .timeout(std::time::Duration::from_secs(GHDL_TIMEOUT_SECS));
    match run_process(spec).await {
        Ok(out) if !out.success() => {
            let logs = format!("{}\n{}", out.stdout, out.stderr);
            let mut res = SimulationResult::failure("ghdl", "GHDL elaboration failed", 0);
            res.errors = parse_ghdl_diagnostics(&logs, &aliases_for(&written, &all_sources));
            if res.errors.is_empty() {
                res.errors.push(ErrorInfo::error(logs.chars().take(2000).collect::<String>()));
            }
            res.logs = Some(logs);
            return res;
        }
        Err(err) => return process_failure("ghdl", "ghdl -e", &err, started),
        Ok(_) => {}
    }

    let vcd_path = root.join("wave.vcd");
    let mut run_args: Vec<String> = vec!["-r".into(), "--std=08".into()];
    run_args.extend(syn_flags);
    run_args.push(format!("--workdir={}", work.display()));
    run_args.push(sim_top);
    run_args.push(format!("--vcd={}", vcd_path.display()));
    // Match the Python engine: integer nanometres and a small tail after the
    // requested duration so the last clock edge is observed.
    let stop_ns = (duration_ns + 2.0 * prepared.clock_period_ns).max(1.0).round() as u64;
    run_args.push(format!("--stop-time={stop_ns}ns"));
    let spec = ProcessSpec::new(ghdl)
        .args(run_args)
        .cwd(root.to_path_buf())
        .timeout(scaled_run_timeout(duration_ns));
    let run_output = match run_process(spec).await {
        Ok(out) => out,
        Err(err) => {
            let mut res = process_failure("ghdl", "ghdl -r", &err, started);
            if matches!(err, ProcessError::Timeout(_)) {
                res.warnings.push(WarningInfo::new(
                    "infinite loop: GHDL timed out of wall time - possible runaway design \
                     (an infinite loop without a wait statement?) or a simulation budget \
                     that is too small",
                ));
            }
            return res;
        }
    };
    if !vcd_path.is_file() {
        let mut res = SimulationResult::failure("ghdl", "GHDL produced no VCD", 0);
        res.logs = Some(format!("{}\n{}", run_output.stdout, run_output.stderr));
        return res;
    }
    if !run_output.success() {
        let logs = format!("{}\n{}", run_output.stdout, run_output.stderr);
        let mut res = SimulationResult::failure("ghdl", "GHDL simulation reported an error", 0);
        res.errors = parse_simulation_diagnostics(&logs, &aliases_for(&written, &all_sources));
        if res.errors.is_empty() {
            res.errors.push(ErrorInfo::error(logs.chars().take(2000).collect::<String>()));
        }
        res.logs = Some(logs);
        return res;
    }
    let vcd = match parse_vcd(&fs::read_to_string(&vcd_path).unwrap_or_default()) {
        Ok(v) => v,
        Err(e) => return SimulationResult::failure("ghdl", format!("VCD parse failed: {e}"), 0),
    };
    let mut result = build_result("ghdl", &prepared.entity, &prepared.board_map, board, &vcd, duration_ns, request.max_cycles.unwrap_or(256));
    result.warnings.extend(model_warnings.into_iter().map(WarningInfo::new));
    result.warnings.extend(static_lints);
    result.warnings.extend(synth_lints);
    result.entities = prepared.entities.clone();
    result.qsf = prepared.qsf_info.clone();
    result.board = prepared.board_map.as_json();
    result.time_scale = time_scale(board, prepared.clock_period_ns);
    // Peripheral model dumps (HD44780 LCD / AT24C08 EEPROM / LM75).
    for (file, key) in [("eeprom_dump.txt", "eeprom"), ("lcd_state.txt", "lcd")] {
        if let Ok(text) = fs::read_to_string(root.join(file)) {
            if let Value::Object(map) = &mut result.peripherals {
                map.insert(key.to_owned(), json!(text));
            }
        }
    }
    let logs = format!("{}\n{}", run_output.stdout, run_output.stderr);
    if !logs.trim().is_empty() {
        result.logs = Some(logs);
    }
    result.vcd = persist_vcd(&vcd_path);
    result
}

/// Copy `wave.vcd` out of the throw-away workdir into a content-addressed
/// artifact directory and return its absolute path. The REST server is a
/// separate process, so it cannot see a client-side `CYCLESIM_KEEP_DIR`
/// change made after startup; persisting unconditionally keeps the Python
/// `keep` contract's `vcd` key available.
fn persist_vcd(vcd_path: &Path) -> Option<String> {
    let bytes = fs::read(vcd_path).ok()?;
    let hash: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    let dir = std::env::temp_dir().join("cyclone_rust_artifacts");
    fs::create_dir_all(&dir).ok()?;
    let target = dir.join(format!("{hash}.vcd"));
    if !target.is_file() {
        fs::write(&target, &bytes).ok()?;
    }
    Some(target.display().to_string())
}

/// Wall-clock budget for one simulation run, scaled like the Python engine
/// (2 s per simulated millisecond, 60 s floor, 900 s ceiling). A zero-delay
/// runaway design never reaches `--stop-time`, so the timeout is what stops it.
fn scaled_run_timeout(duration_ns: f64) -> std::time::Duration {
    let simulated_ms = (duration_ns / 1e6).max(0.0);
    std::time::Duration::from_secs_f64((simulated_ms * 2.0 + 30.0).clamp(60.0, 900.0))
}

fn time_scale(board: &BoardProfile, clock_period_ns: f64) -> Value {
    let board_hz = board.clock_hz().unwrap_or(0.0);
    let sim_hz = if clock_period_ns > 0.0 { 1e9 / clock_period_ns } else { 0.0 };
    json!({
        "boardClockHz": board_hz as i64,
        "simClockHz": sim_hz.round() as i64,
        "scale": if board_hz > 0.0 { json!((sim_hz / board_hz * 1e6).round() / 1e6) } else { Value::Null },
        "note": "simClockHz is the simulated clock rate; wall-clock effects scale by simClockHz / boardClockHz",
    })
}

pub(crate) fn vhdl_type(port: &ElaboratedPort) -> Option<String> {
    let t = port.type_name.to_ascii_lowercase();
    let bounds = match (port.left, port.right) {
        (Some(l), Some(r)) => Some(format!("{l} {} {r}", if port.downto { "downto" } else { "to" })),
        _ => None,
    };
    match t.as_str() {
        "std_logic" | "std_ulogic" | "bit" | "boolean" => Some(t),
        "integer" | "natural" | "positive" => Some(port.type_text.clone()),
        "std_logic_vector" | "std_ulogic_vector" | "unsigned" | "signed" | "bit_vector" => {
            match bounds {
                Some(b) => Some(format!("{t}({b})")),
                None => Some(port.type_text.clone()),
            }
        }
        _ => Some(port.type_text.clone()),
    }
}

pub(crate) fn init_value(port: &ElaboratedPort, idle_high: bool) -> String {
    let t = port.type_name.to_ascii_lowercase();
    if matches!(t.as_str(), "std_logic" | "std_ulogic" | "bit") {
        if idle_high { "'1'".into() } else { "'0'".into() }
    } else if matches!(t.as_str(), "integer" | "natural" | "positive") {
        "0".into()
    } else {
        if idle_high { "(others => '1')".into() } else { "(others => '0')".into() }
    }
}

pub(crate) fn drive_expr(port: &ElaboratedPort, value: i64) -> Option<String> {
    let t = port.type_name.to_ascii_lowercase();
    let width = port.width.unwrap_or(1).max(1);
    match t.as_str() {
        "std_logic" | "std_ulogic" | "bit" => {
            Some(if value != 0 { "'1'".into() } else { "'0'".into() })
        }
        "integer" | "natural" | "positive" => Some(value.to_string()),
        "std_logic_vector" | "std_ulogic_vector" => {
            let inner = if value < 0 {
                format!("std_logic_vector(to_signed({value}, {width}))")
            } else {
                format!("std_logic_vector(to_unsigned({value}, {width}))")
            };
            if t == "std_ulogic_vector" {
                Some(format!("std_ulogic_vector({inner})"))
            } else {
                Some(inner)
            }
        }
        "unsigned" => {
            if value < 0 {
                None // negative value cannot be represented in an unsigned port
            } else {
                Some(format!("to_unsigned({value}, {width})"))
            }
        }
        "signed" => Some(format!("to_signed({value}, {width})")),
        "bit_vector" => {
            let inner = if value < 0 {
                format!("std_logic_vector(to_signed({value}, {width}))")
            } else {
                format!("std_logic_vector(to_unsigned({value}, {width}))")
            };
            Some(format!("to_bitvector({inner})"))
        }
        _ => None,
    }
}

/// Python `_increment_statement`: vectors count up, scalars toggle.
fn increment_statement(port: &ElaboratedPort, signal: &str) -> String {
    match port.type_name.to_ascii_lowercase().as_str() {
        "std_logic_vector" => format!("{signal} <= std_logic_vector(unsigned({signal}) + 1);"),
        "unsigned" | "signed" | "integer" | "natural" | "positive" => {
            format!("{signal} <= {signal} + 1;")
        }
        _ => format!("{signal} <= not {signal};"),
    }
}

fn generate_vhdl_tb(
    request: &SimulationRequest,
    prepared: &PreparedVhdl,
    board: &BoardProfile,
    needs_altpll: bool,
) -> Result<(String, Vec<String>, Vec<String>), String> {
    let entity = &prepared.entity;
    let mut lines: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let wiring = model_wiring(entity, board, needs_altpll);
    lines.push("library ieee;".into());
    lines.push("use ieee.std_logic_1164.all;".into());
    lines.push("use ieee.numeric_std.all;".into());
    lines.push("".into());
    lines.push("entity tb_cyclone_auto is".into());
    lines.push("end entity;".into());
    lines.push("".into());
    lines.push("architecture sim of tb_cyclone_auto is".into());
    lines.push(format!("    constant CLK_PER : time := {} ns;", prepared.clock_period_ns));
    lines.push(format!("    constant DURATION : time := {} ns;", request.duration()));
    for generic in &entity.generics {
        let value = request
            .generics
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&generic.name))
            .map(|(_, v)| v.to_string())
            .or_else(|| generic.default_value.map(|v| v.to_string()))
            .or_else(|| generic.default_expr.clone())
            .unwrap_or_else(|| "0".into());
        // The constant keeps the generic's DECLARED type: a `time` generic
        // rendered as `integer := 5 us` cannot be analysed by GHDL.
        let ty = if generic.type_name.trim().is_empty() {
            "integer".to_owned()
        } else {
            generic.type_name.clone()
        };
        lines.push(format!("    constant {} : {} := {};", generic.name, ty, value));
    }
    if let Some(clock) = &prepared.clock {
        let port = prepared.entity.port(clock);
        let ty = port.and_then(vhdl_type).unwrap_or_else(|| "std_logic".into());
        let init: String = port.map(|p| init_value(p, false)).unwrap_or_else(|| "'0'".into());
        lines.push(format!("    signal p_{} : {} := {};", sanitize(clock), ty, init));
    }
    if let Some(reset) = &prepared.reset {
        let port = prepared.entity.port(reset);
        let ty = port.and_then(vhdl_type).unwrap_or_else(|| "std_logic".into());
        let active = if prepared.reset_active_high { "'1'" } else { "'0'" };
        let init: String = if port.map(|p| p.is_vector).unwrap_or(false) {
            if prepared.reset_active_high { "(others => '1')".into() } else { "(others => '0')".into() }
        } else {
            active.into()
        };
        lines.push(format!("    signal p_{} : {} := {};", sanitize(reset), ty, init));
    }
    for port in &entity.ports {
        if Some(port.name.as_str()) == prepared.clock.as_deref() || Some(port.name.as_str()) == prepared.reset.as_deref() {
            continue;
        }
        let Some(ty) = vhdl_type(port) else {
            warnings.push(format!("port '{}' has an unsupported type; left unconnected", port.name));
            continue;
        };
        // Python's auto-TB initializes unbound inputs to '0' (not the
        // active-low idle level); stimuli/constantInputs override this.
        let idle_high = false;
        // Open-drain/inout buses idle at the weak pull-up; `constantInputs`
        // overrides the idle default for every other port.
        let init = if port.direction == PortDirection::InOut {
            if port.is_vector || port.width.unwrap_or(1) > 1 { "(others => 'H')".into() } else { "'H'".into() }
        } else {
            request
                .constant_inputs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&port.name))
                .and_then(|(_, v)| drive_expr(port, *v))
                .unwrap_or_else(|| init_value(port, idle_high))
        };
        lines.push(format!("    signal p_{} : {} := {};", sanitize(&port.name), ty, init));
    }
    // Model-side bus signals live next to the port signals.
    lines.extend(wiring.decls.iter().cloned());
    lines.push("begin".into());
    // Weak pull-up DRIVER (not just an initial value) for open-drain nets.
    for port in &entity.ports {
        // Only real open-drain I2C nets get a weak pull-up driver; a general
        // tri-state inout bus must keep 'Z' release semantics.
        let open_drain = prepared
            .board_map
            .ports
            .iter()
            .any(|p| p.port.eq_ignore_ascii_case(&port.name) && p.role == "i2c");
        if open_drain {
            if port.is_vector || port.width.unwrap_or(1) > 1 {
                lines.push(format!("    p_{} <= (others => 'H');", sanitize(&port.name)));
            } else {
                lines.push(format!("    p_{} <= 'H';", sanitize(&port.name)));
            }
        }
    }
    let has_stimulus = |port: &str| request.stimuli.iter().any(|s| s.port.eq_ignore_ascii_case(port));
    // Drive EVERY detected clock (a second undriven clock freezes its whole
    // domain). The explicitly selected clock is included even when its name
    // is not one the heuristic recognises.
    let mut clocks: Vec<String> = crate::elaboration::detect_clocks(entity)
        .iter()
        .map(|p| p.name.clone())
        .collect();
    if let Some(clock) = &prepared.clock {
        if !clocks.iter().any(|c| c.eq_ignore_ascii_case(clock)) {
            clocks.insert(0, clock.clone());
        }
    }
    for clock in &clocks {
        // An explicit stimulus owns the clock port; never drive it twice.
        if !has_stimulus(clock) {
            lines.push(format!("    p_{} <= not p_{} after CLK_PER / 2;", sanitize(clock), sanitize(clock)));
        }
    }
    if let Some(reset) = &prepared.reset {
        if !has_stimulus(reset) {
            let port = entity.port(reset);
            let vector = port.map(|p| p.is_vector).unwrap_or(false);
            let level = |high: bool| {
                if vector {
                    if high { "(others => '1')".to_owned() } else { "(others => '0')".to_owned() }
                } else if high {
                    "'1'".to_owned()
                } else {
                    "'0'".to_owned()
                }
            };
            let active = level(prepared.reset_active_high);
            let idle = level(!prepared.reset_active_high);
            // A process (not a concurrent assignment) so resetCycles=0 still
            // advances a delta cycle instead of scheduling two transactions
            // at the same time ("transactions not in ascending order").
            let sig = format!("p_{}", sanitize(reset));
            lines.push("    reset_proc : process begin".into());
            lines.push(format!("        {sig} <= {active};"));
            lines.push(format!("        wait for CLK_PER * {};", request.reset_cycles()));
            lines.push(format!("        {sig} <= {idle};"));
            lines.push("        wait;".into());
            lines.push("    end process;".into());
        }
    }
    // DUT instantiation.
    lines.push(format!("    uut : entity work.{}", entity.name));
    // Mirror the Python generator: the entity's OWN defaults stay in effect
    // unless the request overrides them, so only explicitly requested
    // generics are mapped onto the instance.
    let explicit_generics: Vec<String> = entity
        .generics
        .iter()
        .filter(|g| request.generics.keys().any(|k| k.eq_ignore_ascii_case(&g.name)))
        .map(|g| format!("{} => {}", g.name, g.name))
        .collect();
    if !explicit_generics.is_empty() {
        lines.push(format!("        generic map ({})", explicit_generics.join(", ")));
    }
    let port_maps: Vec<String> = entity
        .ports
        .iter()
        .map(|p| {
            let target = wiring
                .overrides
                .get(&p.name.to_ascii_lowercase())
                .cloned()
                .unwrap_or_else(|| signal_ref(p));
            format!("{} => {}", p.name, target)
        })
        .collect();
    if !port_maps.is_empty() {
        lines.push(format!("        port map ({})", port_maps.join(", ")));
    }
    lines.push("        ;".into());
    // Pull-up drivers and board-device instances.
    lines.extend(wiring.insts.iter().cloned());
    // Stimulus processes.
    for stim in &request.stimuli {
        let Some(port) = entity.ports.iter().find(|p| p.name.eq_ignore_ascii_case(&stim.port)) else {
            warnings.push(format!("stimulus port '{}' not found", stim.port));
            continue;
        };
        let Some(first) = drive_expr(port, stim.value) else {
            warnings.push(format!("stimulus on unsupported port type '{}'", stim.port));
            continue;
        };
        let sig = wiring
            .overrides
            .get(&port.name.to_ascii_lowercase())
            .cloned()
            .unwrap_or_else(|| signal_ref(port));
        let period = stim.period_cycles.max(1);
        let pulse = stim.pulse_cycles.clamp(1, period);
        let kind = stim.kind.to_ascii_lowercase();
        lines.push(format!("    stim_{} : process begin", sanitize(&port.name)));
        lines.push(format!("        {sig} <= {first};"));
        match kind.as_str() {
            "toggle" => {
                lines.push(format!("        wait for CLK_PER * {period};"));
                lines.push("        loop".into());
                lines.push(format!("            {}", increment_statement(port, &sig)));
                lines.push(format!("            wait for CLK_PER * {period};"));
                lines.push("        end loop;".into());
            }
            "pulse" => {
                let inactive = drive_expr(port, 0).unwrap_or_else(|| "'0'".into());
                let active = drive_expr(port, if stim.value == 0 { 1 } else { stim.value }).unwrap_or_else(|| "'1'".into());
                lines.push("        loop".into());
                lines.push(format!("            {sig} <= {active}; wait for CLK_PER * {pulse};"));
                lines.push(format!("            {sig} <= {inactive}; wait for CLK_PER * {};", period - pulse));
                lines.push("        end loop;".into());
            }
            "sequence" => {
                lines.push("        loop".into());
                for value in &stim.values {
                    if let Some(expr) = drive_expr(port, *value) {
                        lines.push(format!("            {sig} <= {expr}; wait for CLK_PER * {period};"));
                    }
                }
                lines.push("        end loop;".into());
            }
            "pulse_once" => {
                let second = stim.values.get(1).copied().unwrap_or(0);
                let second = drive_expr(port, second).unwrap_or_else(|| "'0'".into());
                lines.push(format!("        wait for CLK_PER * {};", stim.hold_cycles.max(1)));
                lines.push(format!("        {sig} <= {second};"));
                lines.push("        wait;".into());
            }
            _ => {
                lines.push("        wait;".into());
            }
        }
        lines.push("    end process;".into());
    }

    lines.push("end architecture;".into());
    Ok((lines.join("\n") + "\n", wiring.models, warnings))
}

pub(crate) fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .collect()
}

/// Recursively find a boolean field in the board profile's peripheral JSON.
fn json_find_bool(value: &Value, key: &str) -> Option<bool> {
    match value {
        Value::Object(map) => map
            .get(key)
            .and_then(Value::as_bool)
            .or_else(|| map.values().find_map(|v| json_find_bool(v, key))),
        Value::Array(items) => items.iter().find_map(|v| json_find_bool(v, key)),
        _ => None,
    }
}

fn json_find_f64(value: &Value, key: &str) -> Option<f64> {
    match value {
        Value::Object(map) => map
            .get(key)
            .and_then(Value::as_f64)
            .or_else(|| map.values().find_map(|v| json_find_f64(v, key))),
        Value::Array(items) => items.iter().find_map(|v| json_find_f64(v, key)),
        _ => None,
    }
}

fn i2c_field<'a>(board: &'a BoardProfile, key: &str) -> Option<&'a Value> {
    board.board.i2c.as_ref().and_then(|spec| spec.get(key))
}

/// WP pin level from the board profile (`i2c...writeProtected`), never a
/// literal: the A2.2 ties U8 pin 7 to VCC.
pub(crate) fn eeprom_write_protected(board: &BoardProfile) -> bool {
    i2c_field(board, "buses")
        .and_then(|v| json_find_bool(v, "writeProtected"))
        .or_else(|| i2c_field(board, "legacyFlatKeys").and_then(|v| json_find_bool(v, "writeProtected")))
        .unwrap_or(true)
}

/// Ambient temperature from the board profile, defaulting to the documented
/// classroom value (LM75 power-up 25.0 C).
pub(crate) fn lm75_temperature(board: &BoardProfile) -> f64 {
    i2c_field(board, "buses")
        .and_then(|v| json_find_f64(v, "temperatureC"))
        .or_else(|| i2c_field(board, "legacyFlatKeys").and_then(|v| json_find_f64(v, "temperatureC")))
        .unwrap_or(25.0)
}

/// Everything an attached board model contributes to the auto-testbench.
#[derive(Default)]
struct ModelWiring {
    /// Signal declarations (declarative region, before `begin`).
    decls: Vec<String>,
    /// Concurrent statements: pull-up drivers and model instances.
    insts: Vec<String>,
    /// Model VHDL files that must be analysed.
    models: Vec<String>,
    /// Design port (lowercase) -> testbench signal actually connected.
    overrides: BTreeMap<String, String>,
    /// Design ports driven by a model (no testbench stimulus allowed).
    driven: BTreeSet<String>,
}

fn port_named<'a>(entity: &'a ElaboratedEntity, names: &[&str]) -> Option<&'a ElaboratedPort> {
    entity
        .ports
        .iter()
        .find(|p| names.iter().any(|n| p.name.eq_ignore_ascii_case(n)))
}

fn signal_ref(port: &ElaboratedPort) -> String {
    format!("p_{}", sanitize(&port.name))
}

/// Attach the board's device models exactly like the Python generator:
/// model-side bus signals with pull-ups, and the design ports routed to
/// those buses. The pin map (board.json) decides which devices exist.
fn model_wiring(entity: &ElaboratedEntity, board: &BoardProfile, needs_altpll: bool) -> ModelWiring {
    let mut wiring = ModelWiring::default();
    if needs_altpll {
        wiring.models.push("altpll".to_owned());
    }
    let has_pins = |key: &str| !board.pins_for(key).is_empty() || !board.bus_pins(key).is_empty();

    // I2C EEPROM on I2C_SCL/I2C_SDA (generic SCL/SDA is the vendor's name for
    // the same bus).
    if has_pins("I2C_SCL") || has_pins("I2C_SDA") {
        if let (Some(scl), Some(sda)) = (
            port_named(entity, &["I2C_SCL", "SCL"]),
            port_named(entity, &["I2C_SDA", "SDA"]),
        ) {
            if !scl.name.eq_ignore_ascii_case(&sda.name) {
                let scl_b = format!("{}_bus", scl.name);
                let sda_b = format!("{}_bus", sda.name);
                let wp = if eeprom_write_protected(board) { '1' } else { '0' };
                wiring.models.push("at24c08".to_owned());
                wiring.decls.push(format!("    signal {scl_b} : std_logic := 'H';"));
                wiring.decls.push(format!("    signal {sda_b} : std_logic := 'H';"));
                wiring.insts.push(format!("    {scl_b} <= 'H';   -- EEPROM bus pull-ups"));
                wiring.insts.push(format!("    {sda_b} <= 'H';"));
                wiring.insts.push(format!(
                    "    u_eeprom : entity work.at24c08 port map (scl => {scl_b}, sda => {sda_b}, wp => '{wp}');"
                ));
                wiring.overrides.insert(scl.name.to_ascii_lowercase(), scl_b);
                wiring.overrides.insert(sda.name.to_ascii_lowercase(), sda_b);
                wiring.driven.insert(scl.name.to_ascii_lowercase());
                wiring.driven.insert(sda.name.to_ascii_lowercase());
            }
        }
    }

    // LM75 temperature sensor on FPGA_SCL/FPGA_SDA.
    if has_pins("FPGA_SCL") || has_pins("FPGA_SDA") {
        if let (Some(scl), Some(sda)) = (
            port_named(entity, &["FPGA_SCL"]),
            port_named(entity, &["FPGA_SDA"]),
        ) {
            if !scl.name.eq_ignore_ascii_case(&sda.name) {
                let scl_b = format!("{}_bus", scl.name);
                let sda_b = format!("{}_bus", sda.name);
                let temperature = lm75_temperature(board);
                // `TEMPERATURE` is a real generic: an integer literal is not
                // compatible, so always render a decimal point.
                let temperature_literal = if temperature.fract() == 0.0 {
                    format!("{temperature:.1}")
                } else {
                    temperature.to_string()
                };
                wiring.models.push("lm75".to_owned());
                wiring.decls.push(format!("    signal {scl_b} : std_logic := 'H';"));
                wiring.decls.push(format!("    signal {sda_b} : std_logic := 'H';"));
                wiring.insts.push(format!("    {scl_b} <= 'H';   -- LM75 bus pull-ups"));
                wiring.insts.push(format!("    {sda_b} <= 'H';"));
                wiring.insts.push(format!(
                    "    u_lm75 : entity work.lm75 generic map (TEMPERATURE => {temperature_literal}) \
                     port map (scl => {scl_b}, sda => {sda_b}, ambient_c => {});",
                    temperature as i64
                ));
                wiring.overrides.insert(scl.name.to_ascii_lowercase(), scl_b);
                wiring.overrides.insert(sda.name.to_ascii_lowercase(), sda_b);
                wiring.driven.insert(scl.name.to_ascii_lowercase());
                wiring.driven.insert(sda.name.to_ascii_lowercase());
            }
        }
    }

    // PS/2 keyboard: open collector, TB supplies the pull-ups.
    if has_pins("PS_CLOCK") || has_pins("PS_DATA") {
        if let (Some(clock), Some(data)) = (
            port_named(entity, &["PS_CLOCK", "PS_CLK"]),
            port_named(entity, &["PS_DATA"]),
        ) {
            if !clock.name.eq_ignore_ascii_case(&data.name) {
                let clk_b = format!("{}_bus", clock.name);
                let dat_b = format!("{}_bus", data.name);
                wiring.models.push("ps2_keyboard".to_owned());
                wiring.decls.push(format!("    signal {clk_b} : std_logic := 'Z';"));
                wiring.decls.push(format!("    signal {dat_b} : std_logic := 'Z';"));
                wiring.insts.push(format!("    {clk_b} <= 'H';   -- PS/2 pull-ups"));
                wiring.insts.push(format!("    {dat_b} <= 'H';"));
                wiring.insts.push(format!(
                    "    u_ps2 : entity work.ps2_keyboard port map (ps_clock => {clk_b}, ps_data => {dat_b});"
                ));
                for port in [clock, data] {
                    wiring.overrides.insert(port.name.to_ascii_lowercase(), format!("{}_bus", port.name));
                    wiring.driven.insert(port.name.to_ascii_lowercase());
                }
            }
        }
    }

    // HD44780 character LCD.
    if has_pins("LCD_RS") || has_pins("LCD_E") {
        if let (Some(rs), Some(rw), Some(en), Some(data)) = (
            port_named(entity, &["LCD_RS", "RS"]),
            port_named(entity, &["LCD_RW", "RW"]),
            port_named(entity, &["LCD_E", "E"]),
            port_named(entity, &["LCD_D", "LCD_D0"]),
        ) {
            let d_b = format!("{}_bus", data.name);
            let width = data.width.unwrap_or(8).max(1);
            wiring.models.push("hd44780".to_owned());
            wiring.decls.push(format!(
                "    signal {d_b} : std_logic_vector({} downto 0) := (others => 'Z');",
                width - 1
            ));
            wiring.insts.push(format!(
                "    u_lcd : entity work.hd44780 port map (lcd_rs => {}, lcd_rw => {}, lcd_e => {}, lcd_d => {d_b});",
                signal_ref(rs),
                signal_ref(rw),
                signal_ref(en)
            ));
            wiring.overrides.insert(data.name.to_ascii_lowercase(), d_b);
            for port in [rs, rw, en, data] {
                wiring.driven.insert(port.name.to_ascii_lowercase());
            }
        }
    }

    // IR receiver: open collector output idles high.
    if has_pins("IR") {
        if let Some(ir) = port_named(entity, &["IR"]) {
            let ir_b = format!("{}_bus", ir.name);
            wiring.models.push("ir_nec".to_owned());
            wiring.decls.push(format!("    signal {ir_b} : std_logic := 'Z';"));
            wiring.insts.push(format!("    {ir_b} <= 'H';   -- IR receiver idles high"));
            wiring.insts.push(format!("    u_ir : entity work.ir_nec port map (ir => {ir_b});"));
            wiring.overrides.insert(ir.name.to_ascii_lowercase(), ir_b);
            wiring.driven.insert(ir.name.to_ascii_lowercase());
        }
    }

    // SDRAM: data bus is tri-state, control/address come from the design.
    if has_pins("SDRAM_CLK") {
        if let (Some(clk), Some(cs), Some(ras), Some(cas), Some(we), Some(ba), Some(addr), Some(dq)) = (
            port_named(entity, &["SDRAM_CLK", "DRAM_CLK", "SD_CLK"]),
            port_named(entity, &["SDRAM_CS_N", "SDRAM_CS", "DRAM_CS_N", "SD_CS_N"]),
            port_named(entity, &["SDRAM_RAS_N", "SDRAM_RAS", "DRAM_RAS_N", "SD_RAS_N"]),
            port_named(entity, &["SDRAM_CAS_N", "SDRAM_CAS", "DRAM_CAS_N", "SD_CAS_N"]),
            port_named(entity, &["SDRAM_WE_N", "SDRAM_WE", "DRAM_WE_N", "SD_WE_N"]),
            port_named(entity, &["SDRAM_BA", "SDRAM_BS", "DRAM_BA", "SD_BA"]),
            port_named(entity, &["SDRAM_ADDR", "SDRAM_A", "DRAM_ADDR", "SD_ADDR"]),
            port_named(entity, &["SDRAM_DQ", "DRAM_DQ", "SD_DQ"]),
        ) {
            let dq_b = format!("{}_bus", dq.name);
            let width = dq.width.unwrap_or(16).max(1);
            let cke = port_named(entity, &["SDRAM_CKE", "DRAM_CKE", "SD_CKE"])
                .map(signal_ref)
                .unwrap_or_else(|| "'1'".to_owned());
            let ldqm = port_named(entity, &["SDRAM_LDQM", "DRAM_LDQM", "SD_LDQM"])
                .map(signal_ref)
                .unwrap_or_else(|| "'0'".to_owned());
            let udqm = port_named(entity, &["SDRAM_UDQM", "DRAM_UDQM", "SD_UDQM"])
                .map(signal_ref)
                .unwrap_or_else(|| "'0'".to_owned());
            wiring.models.push("hy57v641620".to_owned());
            wiring.decls.push(format!(
                "    signal {dq_b} : std_logic_vector({} downto 0) := (others => 'Z');",
                width - 1
            ));
            wiring.insts.push(format!(
                "    u_sdram : entity work.hy57v641620 port map (clk => {}, cke => {cke}, cs_n => {}, \
                 ras_n => {}, cas_n => {}, we_n => {}, ba => {}, addr => {}, ldqm => {ldqm}, \
                 udqm => {udqm}, dq => {dq_b});",
                signal_ref(clk),
                signal_ref(cs),
                signal_ref(ras),
                signal_ref(cas),
                signal_ref(we),
                signal_ref(ba),
                signal_ref(addr)
            ));
            wiring.overrides.insert(dq.name.to_ascii_lowercase(), dq_b);
            wiring.driven.insert(dq.name.to_ascii_lowercase());
        }
    }

    wiring
}

fn design_bits_for_pins(map: &BoardMap, pins: &[String]) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for pin in pins {
        let wanted = pin.to_ascii_uppercase();
        for (port, plist) in &map.pins {
            for (bit, p) in plist.iter().enumerate() {
                if let Some(p) = p {
                    if p.eq_ignore_ascii_case(&wanted) {
                        out.push((port.clone(), bit));
                    }
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Result assembly (shared by GHDL and Icarus)
// ---------------------------------------------------------------------------

fn transition_list(signal: &VcdSignal, timescale_ns: f64) -> Vec<Transition> {
    signal.transitions_ns(timescale_ns)
}

fn vcd_base_name(name: &str) -> String {
    name.split('[').next().unwrap_or(name).to_owned()
}

/// Python `_normalize_value`: binary vectors become ints, meta values stay
/// uppercase strings.
fn python_vcd_value(value: &str) -> Value {
    let text = value.trim();
    if !text.is_empty() && text.chars().all(|c| c == '0' || c == '1') {
        if text.len() == 1 {
            return json!(text.parse::<u8>().unwrap_or(0));
        }
        if let Ok(number) = u64::from_str_radix(text, 2) {
            return json!(number);
        }
        if let Ok(number) = u128::from_str_radix(text, 2) {
            return json!(number.to_string());
        }
    }
    json!(text.to_ascii_uppercase())
}

/// One user-facing signal per base name, preferring the DUT (`uut`) scope
/// over testbench `p_*` signals and stripping GHDL's range suffix.
fn normalized_signals<'a>(vcd: &'a VcdData, entity: &ElaboratedEntity) -> Vec<(String, &'a VcdSignal)> {
    let mut groups: BTreeMap<String, Vec<&VcdSignal>> = BTreeMap::new();
    for signal in &vcd.signals {
        // Only the AUTO-TB wrapper's own signals are hidden. A DUT port that
        // happens to be called `p_*` (inside the uut scope) is user-facing.
        let name_lower = signal.name.to_ascii_lowercase();
        let scope_lower = signal.scope.to_ascii_lowercase();
        if name_lower.starts_with("p_")
            && (scope_lower == "tb_cyclone_auto" || scope_lower.is_empty())
        {
            continue;
        }
        groups
            .entry(vcd_base_name(&signal.name).to_ascii_lowercase())
            .or_default()
            .push(signal);
    }
    groups
        .into_values()
        .filter_map(|list| {
            let best = list.into_iter().max_by_key(|s| {
                let scope = s.scope.to_ascii_lowercase();
                let exact_uut = scope == "tb_cyclone_auto.uut";
                let in_uut = scope.ends_with("uut") || scope.contains(".uut.");
                let wrapper = s.name.to_ascii_lowercase().starts_with("p_");
                (exact_uut as u8, in_uut as u8, !wrapper as u8, s.transitions.len())
            })?;
            let base = vcd_base_name(&best.name);
            // Use the entity's declared casing (`LED`, not GHDL's `led`).
            let display = entity
                .port(&base)
                .map(|p| p.name.clone())
                .unwrap_or(base);
            Some((display, best))
        })
        .collect()
}

/// Rising-edge cycle samples for the UI/QA `cycles` contract.
fn sample_cycles(
    normalized: &[(String, &VcdSignal)],
    clock: Option<&str>,
    timescale_ns: f64,
    max_cycles: usize,
    duration_cap_ns: f64,
) -> Vec<Value> {
    let Some(clock) = clock else { return Vec::new() };
    let Some((_, clock_sig)) = normalized
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(clock))
    else {
        return Vec::new();
    };
    let mut previous = 'X';
    let mut edges: Vec<u64> = Vec::new();
    for (tick, value) in &clock_sig.transitions {
        let current = value.chars().next().unwrap_or('X');
        if matches!(previous, '0' | 'L') && matches!(current, '1' | 'H') {
            // The run continues a short tail past the requested duration so
            // the last edge is observed; the UI/QA contract stops at duration.
            if *tick as f64 * timescale_ns > duration_cap_ns + 1e-9 {
                break;
            }
            edges.push(*tick);
            if edges.len() >= max_cycles {
                break;
            }
        }
        previous = current;
    }
    edges
        .iter()
        .enumerate()
        .map(|(cycle, tick)| {
            let mut values = serde_json::Map::new();
            for (name, signal) in normalized {
                let value = signal
                    .transitions
                    .iter()
                    .rev()
                    .find(|(t, _)| t <= tick)
                    .map(|(_, v)| v.as_str())
                    .unwrap_or("U");
                values.insert(name.clone(), python_vcd_value(value));
            }
            json!({
                "cycle": cycle,
                "time": *tick as f64 * timescale_ns,
                "values": values,
            })
        })
        .collect()
}

/// One place for user-facing port value formatting: signed ports render as
/// two's-complement integers, everything else follows the Python normalizer.
fn format_port_value(entity: &ElaboratedEntity, name: &str, raw: &str) -> Value {
    let signed = entity
        .port(name)
        .map(|p| p.type_name.eq_ignore_ascii_case("signed"))
        .unwrap_or(false);
    if signed {
        if let Ok(bits) = i128::from_str_radix(raw.trim(), 2) {
            let width = raw.trim().len() as u32;
            if width > 0 && (bits & (1i128 << (width - 1))) != 0 {
                return json!(bits - (1i128 << width));
            }
            return json!(bits);
        }
    }
    python_vcd_value(raw)
}

fn find_signal<'a>(vcd: &'a VcdData, name: &str) -> Option<&'a VcdSignal> {
    if let Some(exact) = vcd
        .signals
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(name) || s.path().eq_ignore_ascii_case(name))
    {
        return Some(exact);
    }
    // GHDL names vectors with their range suffix, e.g. `seven_seg[6:0]`.
    let base = name.split('[').next().unwrap_or(name);
    let matches: Vec<&VcdSignal> = vcd
        .signals
        .iter()
        .filter(|s| {
            s.name
                .split('[')
                .next()
                .map(|n| n.eq_ignore_ascii_case(base))
                .unwrap_or(false)
        })
        .collect();
    // Prefer the DUT scope (`...uut...`) over the TB-level signal of the same
    // base name.
    if let Some(scoped) = matches.iter().find(|s| {
        let scope = s.scope.to_ascii_lowercase();
        scope.ends_with("uut") || scope.contains(".uut.") || scope.contains("uut")
    }) {
        return Some(scoped);
    }
    if matches.len() == 1 {
        return Some(matches[0]);
    }
    None
}

fn build_result(
    engine: &str,
    entity: &ElaboratedEntity,
    map: &BoardMap,
    board: &BoardProfile,
    vcd: &VcdData,
    duration_ns: f64,
    max_cycles: usize,
) -> SimulationResult {
    let duration = if duration_ns > 0.0 { duration_ns } else { vcd.duration_ns() };
    let ts = vcd.timescale_ns;

    let normalized = normalized_signals(vcd, entity);
    let cycles = sample_cycles(&normalized, map.clock.as_deref(), ts, max_cycles.max(1), duration);
    // Python `_clip`: transitions past the requested duration are dropped
    // (the GHDL run itself continues a small tail), keeping final values and
    // the per-cycle samples time-consistent.
    let clip = |transitions: &[(u64, String)]| -> Vec<(u64, String)> {
        let mut clipped: Vec<(u64, String)> = transitions
            .iter()
            .filter(|(t, _)| *t as f64 * ts <= duration + 1e-9)
            .cloned()
            .collect();
        if clipped.is_empty() {
            if let Some(first) = transitions.first() {
                clipped.push(first.clone());
            }
        }
        clipped
    };
    let signals: Vec<Value> = normalized
        .iter()
        .map(|(name, s)| {
            let transitions = clip(&s.transitions);
            let final_raw = transitions.last().map(|(_, v)| v.as_str()).unwrap_or("U");
            json!({
                "name": name,
                "path": s.path(),
                "width": s.width,
                "type": s.kind,
                "range": s.range,
                "transitions": transitions.iter()
                    .map(|(t, v)| json!([*t as f64 * ts, format_port_value(entity, name, v)]))
                    .collect::<Vec<_>>(),
                "final": format_port_value(entity, name, final_raw),
            })
        })
        .collect();
    let final_values: serde_json::Map<String, Value> = normalized
        .iter()
        .map(|(name, s)| {
            let final_raw = clip(&s.transitions)
                .last()
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| "U".to_owned());
            (name.clone(), format_port_value(entity, name, &final_raw))
        })
        .collect();

    // LED duty / final states for every physical LED pin.
    let led_pins = board.bus_pins("LED");
    let led_active_low = board.active_low("leds").unwrap_or(true);
    let mut leds = Vec::new();
    for pin in &led_pins {
        let bits = design_bits_for_pins(map, std::slice::from_ref(pin));
        let mut entry = json!({"pin": pin, "duty": 0.0, "final": 0, "unknown": false});
        if let Some((port, bit)) = bits.first() {
            if let Some(sig) = find_signal(vcd, port) {
                let decoded = decode_led(&transition_list(sig, ts), *bit, led_active_low, duration);
                entry = json!({
                    "pin": pin, "port": port, "bit": bit,
                    "duty": round4(decoded.duty),
                    "final": if decoded.final_on { 1 } else { 0 },
                    "unknown": decoded.unknown,
                });
            }
        }
        leds.push(entry);
    }

    // 7-segment POV.
    let mut seg_signal = None;
    let mut dig_signal = None;
    for mp in &map.ports {
        if mp.role == "segment" && seg_signal.is_none() {
            seg_signal = find_signal(vcd, &mp.port);
        }
        if mp.role == "digit" && dig_signal.is_none() {
            dig_signal = find_signal(vcd, &mp.port);
        }
    }
    let n_dig = board
        .board
        .displays
        .as_ref()
        .and_then(|d| d.count)
        .map(|c| c as usize)
        .unwrap_or_else(|| board.bus_pins("DIG").len().max(1));
    let n_seg = board
        .board
        .displays
        .as_ref()
        .and_then(|d| d.segments_per_digit)
        .map(|c| c as usize)
        .unwrap_or_else(|| board.bus_pins("SEG").len().max(1));
    let seg_active_low = board.board.displays.as_ref().and_then(|d| d.segment_active_low).unwrap_or(true);
    let dig_active_low = board.board.displays.as_ref().and_then(|d| d.digit_active_low).unwrap_or(true);
    let display = match (seg_signal, dig_signal) {
        (Some(seg), Some(dig)) => decode_seven_seg(
            &transition_list(seg, ts),
            &transition_list(dig, ts),
            n_dig,
            n_seg,
            seg_active_low,
            dig_active_low,
            duration,
        ),
        (Some(seg), None) => decode_seven_seg(
            &transition_list(seg, ts),
            &[],
            n_dig,
            n_seg,
            seg_active_low,
            dig_active_low,
            duration,
        ),
        _ => crate::decoders::SevenSegDecode {
            digits: n_dig,
            segments: n_seg,
            pov: vec![0.0; n_dig * n_seg],
            ghosts: vec![0.0; n_dig * n_seg],
            digit_enabled: vec![false; n_dig],
            ..Default::default()
        },
    };

    // Buzzer.
    let buzzer_active_low = board.board.buzzer.as_ref().and_then(|b| b.active_low).unwrap_or(true);
    let mut buzzer = json!({"frequency": 0.0, "tone": false, "duty": 0.0, "edges": 0, "active": false});
    if let Some(mp) = map.ports.iter().find(|p| p.role == "buzzer") {
        if let Some(sig) = find_signal(vcd, &mp.port) {
            let decoded = decode_buzzer(&transition_list(sig, ts), 0, buzzer_active_low, duration);
            buzzer = json!({
                "frequency": round4(decoded.frequency_hz),
                "tone": decoded.active,
                "duty": round4(decoded.duty),
                "edges": decoded.edges,
                "active": decoded.active,
            });
        }
    }

    // UART.
    let mut uart = json!({"bytes": [], "baud": null, "frames": 0, "errors": 0});
    if let Some(mp) = map.ports.iter().find(|p| p.role == "uart_tx") {
        if let Some(sig) = find_signal(vcd, &mp.port) {
            let decoded = decode_uart(&transition_list(sig, ts), 0, true, None);
            uart = json!({
                "bytes": decoded.bytes, "baud": decoded.baud,
                "frames": decoded.frames, "errors": decoded.errors,
            });
        }
    }

    // VGA.
    // VGA: resolve HSYNC/VSYNC/RGB through BoardMap + BoardProfile pins, with
    // a name-based fallback only for boards without a VGA pin map.
    let mut vga_sigs: BTreeMap<String, &VcdSignal> = BTreeMap::new();
    if let Some(vga_spec) = &board.board.vga {
        if let Some(Value::Object(pins)) = vga_spec.get("pins") {
            for (key, value) in pins {
                let Some(pin) = value.as_str() else { continue };
                if let Some(mapped) = map.ports.iter().find(|p| {
                    p.role == "vga" && p.pins.iter().flatten().any(|x| x.eq_ignore_ascii_case(pin))
                }) {
                    if let Some(sig) = find_signal(vcd, &mapped.port) {
                        vga_sigs.insert(key.to_ascii_uppercase(), sig);
                    }
                }
            }
        }
    }
    let by_name = |names: &[&str]| names.iter().find_map(|n| find_signal(vcd, n));
    let hs = vga_sigs.get("VGA_HSYNC").copied().or_else(|| by_name(&["hsync", "vga_hsync", "hs"]));
    let vs = vga_sigs.get("VGA_VSYNC").copied().or_else(|| by_name(&["vsync", "vga_vsync", "vs"]));
    let vga = match (hs, vs) {
        (Some(hs), Some(vs)) => {
            let empty: Vec<Transition> = Vec::new();
            let rgb = |key: &str, names: &[&str]| {
                vga_sigs
                    .get(key)
                    .copied()
                    .or_else(|| by_name(names))
                    .map(|s| transition_list(s, ts))
                    .unwrap_or_else(|| empty.clone())
            };
            let r = rgb("VGA_R", &["vga_r", "red"]);
            let g = rgb("VGA_G", &["vga_g", "green"]);
            let b = rgb("VGA_B", &["vga_b", "blue"]);
            let decoded = decode_vga(&transition_list(hs, ts), &transition_list(vs, ts), &r, &g, &b, 240);
            json!({
                "lines": decoded.lines,
                "frame": decoded.frame,
                "samples": decoded.samples.iter().map(|(k, v)| (k.to_string(), json!([v.0, v.1, v.2]))).collect::<BTreeMap<_, _>>(),
            })
        }
        _ => json!({"lines": 0, "frame": false, "samples": {}}),
    };

    let pov_bits: Vec<u8> = display.pov.iter().map(|v| if *v > 0.0 { 1 } else { 0 }).collect();
    let board_image = json!({
        "pov": display.pov.iter().map(|v| round4(*v)).collect::<Vec<_>>(),
        "povBits": pov_bits,
        "scanHz": round4(display.scan_hz),
        "ghosts": display.ghosts.iter().map(|v| round4(*v)).collect::<Vec<_>>(),
        "digits": display.digit_enabled.iter().map(|e| if *e { 1 } else { 0 }).collect::<Vec<_>>(),
        "leds": leds.iter().map(|l| l["final"].clone()).collect::<Vec<_>>(),
        "ledDetail": leds,
        "buzzer": if buzzer["active"] == true { 1 } else { 0 },
    });

    let entity_summary = json!({
        "name": entity.name,
        "ports": entity.ports.iter().map(|p| json!({
            "name": p.name,
            "direction": p.direction,
            "type": p.type_text,
            "typeName": p.type_name,
            "width": p.width,
            "isVector": p.is_vector,
            "left": p.left,
            "right": p.right,
        })).collect::<Vec<_>>(),
        "generics": entity.generics,
    });

    SimulationResult {
        ok: true,
        top: Some(entity.name.clone()),
        entity: entity_summary,
        entities: vec![entity.name.clone()],
        board: map.as_json(),
        qsf: Value::Null,
        time_scale: json!({}),
        duration_ns: duration,
        duration,
        waveforms: json!({
            "duration": duration,
            "timescaleNs": ts,
            "signals": signals,
            "cycles": cycles,
            "final": final_values,
            "board": map.as_json(),
            // Mirrored for frontend/QA consumers that read the Python layout.
            "boardImage": board_image.clone(),
        }),
        board_image,
        peripherals: json!({"uart": uart, "buzzer": buzzer, "vga": vga}),
        warnings: Vec::new(),
        errors: Vec::new(),
        diagnostics: Vec::new(),
        engine: engine.into(),
        elapsed_ms: 0,
        logs: None,
        vcd: None,
    }
}

fn round4(value: f64) -> f64 {
    if value.is_finite() {
        (value * 10_000.0).round() / 10_000.0
    } else {
        0.0
    }
}

// ---------------------------------------------------------------------------
// Verilog / Icarus path
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct VerilogPort {
    pub name: String,
    pub direction: String, // input | output | inout
    pub left: i64,
    pub right: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VerilogModule {
    pub name: String,
    pub ports: Vec<VerilogPort>,
    pub params: BTreeMap<String, i64>,
}

fn strip_verilog_comments(src: &str) -> String {
    let no_block = regex_lite_replace_block_comments(src);
    no_block
        .lines()
        .map(|line| match line.find("//") {
            Some(pos) => &line[..pos],
            None => line,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn regex_lite_replace_block_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

fn parse_range_with_params(text: &str, params: &BTreeMap<String, i64>) -> Option<(i64, i64)> {
    let inner = text.trim().trim_start_matches('[').trim_end_matches(']');
    if let Some((a, b)) = inner.split_once(':') {
        Some((eval_verilog_expr(a, params)?, eval_verilog_expr(b, params)?))
    } else {
        let w = eval_verilog_expr(inner, params)?;
        Some((w - 1, 0))
    }
}

fn tokenize_verilog_expr(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
        } else if ch.is_ascii_alphanumeric() || ch == '_' || ch == '\'' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '\'') {
                i += 1;
            }
            out.push(chars[start..i].iter().collect());
        } else if ch == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            out.push("**".into());
            i += 2;
        } else {
            out.push(ch.to_string());
            i += 1;
        }
    }
    out
}

struct VExpr<'a> {
    tokens: Vec<String>,
    pos: usize,
    params: &'a BTreeMap<String, i64>,
}

impl VExpr<'_> {
    fn peek(&self) -> Option<&str> {
        self.tokens.get(self.pos).map(String::as_str)
    }

    fn next(&mut self) -> Option<String> {
        let tok = self.tokens.get(self.pos).cloned();
        self.pos += 1;
        tok
    }

    fn primary(&mut self) -> Option<i64> {
        match self.next()? {
            tok if tok == "(" => {
                let value = self.sum()?;
                if self.next()? != ")" {
                    return None;
                }
                Some(value)
            }
            tok if tok.starts_with(|c: char| c.is_ascii_digit()) => parse_verilog_number(&tok),
            tok => self.params.get(&tok).copied(),
        }
    }

    fn power(&mut self) -> Option<i64> {
        let base = self.primary()?;
        if self.peek() == Some("**") {
            self.pos += 1;
            let exp = self.power()?;
            if exp < 0 || exp > u32::MAX as i64 {
                return None;
            }
            return base.checked_pow(exp as u32);
        }
        Some(base)
    }

    fn unary(&mut self) -> Option<i64> {
        match self.peek() {
            Some("-") => {
                self.pos += 1;
                self.unary()?.checked_neg()
            }
            Some("+") => {
                self.pos += 1;
                self.unary()
            }
            _ => self.power(),
        }
    }

    fn mul(&mut self) -> Option<i64> {
        let mut value = self.unary()?;
        loop {
            match self.peek() {
                Some("*") => {
                    self.pos += 1;
                    value = value.checked_mul(self.unary()?)?;
                }
                Some("/") => {
                    self.pos += 1;
                    value = value.checked_div(self.unary()?)?;
                }
                Some("%") => {
                    self.pos += 1;
                    value = value.checked_rem(self.unary()?)?;
                }
                _ => return Some(value),
            }
        }
    }

    fn sum(&mut self) -> Option<i64> {
        let mut value = self.mul()?;
        loop {
            match self.peek() {
                Some("+") => {
                    self.pos += 1;
                    value = value.checked_add(self.mul()?)?;
                }
                Some("-") => {
                    self.pos += 1;
                    value = value.checked_sub(self.mul()?)?;
                }
                _ => return Some(value),
            }
        }
    }
}

fn parse_verilog_number(tok: &str) -> Option<i64> {
    if let Some((_size, rest)) = tok.split_once('\'') {
        let radix = rest.chars().next()?;
        let digits = &rest[1..].replace('_', "");
        return match radix.to_ascii_lowercase() {
            'd' => digits.parse().ok(),
            'h' => i64::from_str_radix(digits, 16).ok(),
            'b' => i64::from_str_radix(digits, 2).ok(),
            'o' => i64::from_str_radix(digits, 8).ok(),
            _ => None,
        };
    }
    tok.replace('_', "").parse().ok()
}

fn eval_verilog_expr(text: &str, params: &BTreeMap<String, i64>) -> Option<i64> {
    let mut parser = VExpr { tokens: tokenize_verilog_expr(text), pos: 0, params };
    let value = parser.sum()?;
    if parser.pos != parser.tokens.len() {
        return None;
    }
    Some(value)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VTok {
    Word(String),
    Number(String),
    Str(String),
    Punct(char),
}

fn tokenize_verilog(src: &str) -> Vec<VTok> {
    let clean = strip_verilog_comments(src);
    let chars: Vec<char> = clean.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '"' {
            let start = i + 1;
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                i += 1;
            }
            out.push(VTok::Str(chars[start..i].iter().collect()));
            if i < chars.len() {
                i += 1;
            }
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                i += 1;
            }
            out.push(VTok::Word(chars[start..i].iter().collect()));
        } else if c.is_ascii_digit() {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || matches!(chars[i], '_' | '\'' | '.'))
            {
                i += 1;
            }
            out.push(VTok::Number(chars[start..i].iter().collect()));
        } else {
            out.push(VTok::Punct(c));
            i += 1;
        }
    }
    out
}

fn vtok_text(tokens: &[VTok]) -> String {
    tokens
        .iter()
        .map(|t| match t {
            VTok::Word(w) | VTok::Number(w) => w.clone(),
            VTok::Str(s) => format!("\"{s}\""),
            VTok::Punct(c) => c.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_punct(token: &VTok, ch: char) -> bool {
    matches!(token, VTok::Punct(c) if *c == ch)
}

fn is_word(token: &VTok, word: &str) -> bool {
    matches!(token, VTok::Word(w) if w == word)
}

/// Tokens inside a balanced `(...)`, plus the index just after the closing `)`.
fn balanced(tokens: &[VTok], open: usize) -> (&[VTok], usize) {
    let mut depth = 0usize;
    let mut i = open;
    while i < tokens.len() {
        if is_punct(&tokens[i], '(') {
            depth += 1;
        } else if is_punct(&tokens[i], ')') {
            depth -= 1;
            if depth == 0 {
                return (&tokens[open + 1..i], i + 1);
            }
        }
        i += 1;
    }
    (&tokens[open + 1..], tokens.len())
}

fn split_top_level(tokens: &[VTok], sep: char) -> Vec<Vec<VTok>> {
    let mut out = Vec::new();
    let mut current = Vec::new();
    let mut depth = 0i32;
    for token in tokens {
        match token {
            VTok::Punct(c) if *c == '(' || *c == '[' || *c == '{' => depth += 1,
            VTok::Punct(c) if *c == ')' || *c == ']' || *c == '}' => depth -= 1,
            VTok::Punct(c) if *c == sep && depth == 0 => {
                out.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(token.clone());
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

#[derive(Debug, Clone, Default)]
pub struct VerilogExtraction {
    pub modules: Vec<VerilogModule>,
    pub errors: Vec<String>,
    /// Structured form of `errors` (file/line/column where known).
    pub diagnostics: Vec<ErrorInfo>,
}

const VERILOG_KEYWORDS: &[&str] = &[
    "wire", "reg", "logic", "signed", "unsigned", "integer", "input", "output", "inout",
    "parameter", "localparam", "assign", "always", "initial", "begin", "end",
];

fn range_in(tokens: &[VTok], params: &BTreeMap<String, i64>) -> Option<(i64, i64)> {
    let open = tokens.iter().position(|t| is_punct(t, '['))?;
    let close = tokens.iter().rposition(|t| is_punct(t, ']'))?;
    if close <= open {
        return None;
    }
    let text = format!("[{}]", vtok_text(&tokens[open + 1..close]));
    parse_range_with_params(&text, params)
}

fn names_in(tokens: &[VTok]) -> Vec<String> {
    let after_range = match tokens.iter().position(|t| is_punct(t, ']')) {
        Some(i) => &tokens[i + 1..],
        None => tokens,
    };
    let mut names = Vec::new();
    for token in after_range {
        if let VTok::Word(word) = token {
            let lower = word.to_ascii_lowercase();
            if VERILOG_KEYWORDS.contains(&lower.as_str()) || lower == "parameter" || lower == "localparam" {
                continue;
            }
            if !names.contains(word) {
                names.push(word.clone());
            }
        }
        if is_punct(token, '=') {
            break;
        }
    }
    names
}

fn parse_parameter_items(items: &[Vec<VTok>], params: &mut BTreeMap<String, i64>) {
    for item in items {
        let Some(eq) = item.iter().position(|t| is_punct(t, '=')) else { continue };
        let name = item[..eq]
            .iter()
            .rev()
            .find_map(|t| match t {
                VTok::Word(w) if !VERILOG_KEYWORDS.contains(&w.to_ascii_lowercase().as_str()) => Some(w.clone()),
                _ => None,
            });
        let Some(name) = name else { continue };
        let expr = &item[eq + 1..];
        if let Some(value) = eval_verilog_expr(&vtok_text(expr), params) {
            params.insert(name, value);
        }
    }
}

fn parse_body_parameters(body: &[VTok], params: &mut BTreeMap<String, i64>) {
    let mut i = 0;
    while i < body.len() {
        if is_word(&body[i], "parameter") || is_word(&body[i], "localparam") {
            let start = i;
            while i < body.len() && !is_punct(&body[i], ';') {
                i += 1;
            }
            let item = &body[start..i];
            // Drop the keyword itself; the rest is a comma-separated list.
            let rest = &item[1..];
            for piece in split_top_level(rest, ',') {
                parse_parameter_items(std::slice::from_ref(&piece), params);
            }
        }
        i += 1;
    }
}

fn parse_body_declarations(body: &[VTok], params: &BTreeMap<String, i64>, decls: &mut BTreeMap<String, (String, i64, i64)>) {
    let mut i = 0;
    while i < body.len() {
        let direction = match &body[i] {
            VTok::Word(w) if w == "input" => Some("input"),
            VTok::Word(w) if w == "output" => Some("output"),
            VTok::Word(w) if w == "inout" => Some("inout"),
            _ => None,
        };
        let Some(direction) = direction else {
            i += 1;
            continue;
        };
        let start = i;
        while i < body.len() && !is_punct(&body[i], ';') {
            i += 1;
        }
        let item = &body[start..i];
        let range = range_in(item, params).unwrap_or((0, 0));
        for name in names_in(item) {
            decls.insert(name, (direction.to_owned(), range.0, range.1));
        }
        i += 1;
    }
}

fn parse_one_verilog(file: &str, raw: &str, tokens: &[VTok], extraction: &mut VerilogExtraction) {
    let mut i = 0;
    while i < tokens.len() {
        if !is_word(&tokens[i], "module") {
            i += 1;
            continue;
        }
        i += 1;
        let Some(VTok::Word(name)) = tokens.get(i) else { break };
        let name = name.clone();
        i += 1;
        let mut params: BTreeMap<String, i64> = BTreeMap::new();
        if tokens.get(i).map(|t| is_punct(t, '#')).unwrap_or(false) {
            i += 1;
            if tokens.get(i).map(|t| is_punct(t, '(')).unwrap_or(false) {
                let (inner, next) = balanced(tokens, i);
                let items = split_top_level(inner, ',');
                parse_parameter_items(&items, &mut params);
                i = next;
            }
        }
        let mut header_items: Vec<Vec<VTok>> = Vec::new();
        if tokens.get(i).map(|t| is_punct(t, '(')).unwrap_or(false) {
            let (inner, next) = balanced(tokens, i);
            header_items = split_top_level(inner, ',');
            i = next;
        }
        while i < tokens.len() && !is_punct(&tokens[i], ';') {
            i += 1;
        }
        i += 1;
        let body_start = i;
        let mut depth = 0i32;
        let mut closed = false;
        while i < tokens.len() {
            if is_word(&tokens[i], "module") {
                depth += 1;
            } else if is_word(&tokens[i], "endmodule") {
                if depth == 0 {
                    closed = true;
                    break;
                }
                depth -= 1;
            }
            i += 1;
        }
        let body = &tokens[body_start..i.min(tokens.len())];
        if i < tokens.len() {
            i += 1;
        }
        if !closed {
            let line = raw
                .lines()
                .enumerate()
                .find(|(_, text)| {
                    let text = text.trim_start();
                    text.starts_with("module") && text.contains(&name)
                })
                .map(|(idx, _)| idx as u32 + 1)
                .unwrap_or(1);
            let message = format!("Missing 'endmodule' for module '{name}'");
            extraction.errors.push(message.clone());
            extraction.diagnostics.push(ErrorInfo {
                severity: "error".into(),
                message,
                file: Some(file.to_owned()),
                line: Some(line),
                column: Some(1),
            });
        }

        if body
            .iter()
            .chain(header_items.iter().flatten())
            .any(|t| is_word(t, "generate") || is_word(t, "genvar"))
        {
            extraction.errors.push(format!(
                "Verilog 'generate' blocks are not supported (module {name}); rewrite them as explicit instances"
            ));
            continue;
        }

        parse_body_parameters(body, &mut params);

        let mut decls: BTreeMap<String, (String, i64, i64)> = BTreeMap::new();
        // ANSI header declarations (direction may be inherited).
        let mut last_dir: Option<String> = None;
        let mut last_range = (0i64, 0i64);
        for item in &header_items {
            let dir = item.iter().find_map(|t| match t {
                VTok::Word(w) if matches!(w.as_str(), "input" | "output" | "inout") => Some(w.clone()),
                _ => None,
            });
            if let Some(dir) = dir {
                last_dir = Some(dir);
                if let Some(range) = range_in(item, &params) {
                    last_range = range;
                } else {
                    last_range = (0, 0);
                }
            } else if let Some(range) = range_in(item, &params) {
                last_range = range;
            }
            if let Some(dir) = &last_dir {
                for name in names_in(item) {
                    decls.insert(name, (dir.clone(), last_range.0, last_range.1));
                }
            }
        }
        // Non-ANSI body declarations.
        parse_body_declarations(body, &params, &mut decls);

        // Ordered port names from the header.
        let mut names: Vec<String> = Vec::new();
        for item in &header_items {
            for name in names_in(item) {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        let mut ports = Vec::new();
        for name in names {
            if let Some((direction, left, right)) = decls.get(&name) {
                ports.push(VerilogPort {
                    name: name.clone(),
                    direction: direction.clone(),
                    left: *left,
                    right: *right,
                });
            }
        }
        extraction.modules.push(VerilogModule { name, ports, params });
    }
}

/// Extract modules, ports and parameters from Verilog-2001 sources.
pub fn extract_verilog(sources: &[(String, String)]) -> VerilogExtraction {
    let mut extraction = VerilogExtraction::default();
    for (name, raw) in sources {
        parse_one_verilog(name, raw, &tokenize_verilog(raw), &mut extraction);
    }
    extraction
}

/// Backwards-compatible module-only view.
pub fn extract_verilog_modules(sources: &[(String, String)]) -> Vec<VerilogModule> {
    extract_verilog(sources).modules
}


fn verilog_default(port: &VerilogPort) -> String {
    if port.left == 0 && port.right == 0 {
        "1'b0".into()
    } else {
        format!("{}'b0", port.left - port.right + 1)
    }
}

fn verilog_drive(port: &VerilogPort, value: i64) -> String {
    if port.left == 0 && port.right == 0 {
        if value != 0 { "1'b1".into() } else { "1'b0".into() }
    } else {
        format!("{}'d{}", port.left - port.right + 1, value)
    }
}

/// Generate the Icarus testbench (always testable, no external tools).
pub fn generate_verilog_tb(
    module: &VerilogModule,
    clock: Option<&str>,
    reset: Option<&str>,
    reset_active_low: bool,
    clock_period_ns: f64,
    duration_ns: f64,
    stimuli: &[Stimulus],
) -> String {
    let mut lines = vec![
        "`timescale 1ns / 1ps".to_owned(),
        "module tb_cyclone_auto;".to_owned(),
        format!("  localparam CLK_PER = {};", clock_period_ns),
        format!("  localparam DURATION = {};", duration_ns),
    ];
    for port in &module.ports {
        let width = (port.left - port.right + 1).max(1);
        let range = if port.left == 0 && port.right == 0 { String::new() } else { format!("[{}:{}] ", port.left, port.right) };
        let _ = width;
        match port.direction.as_str() {
            "input" => lines.push(format!("  reg {range}{} = {};", port.name, verilog_default(port))),
            "inout" => lines.push(format!("  wire {range}{};", port.name)),
            _ => lines.push(format!("  wire {range}{};", port.name)),
        }
    }
    if let Some(clock) = clock {
        lines.push(format!("  always #(CLK_PER/2) {clock} = ~{clock};"));
    }
    if let Some(reset) = reset {
        let active = if reset_active_low { "1'b0" } else { "1'b1" };
        let idle = if reset_active_low { "1'b1" } else { "1'b0" };
        lines.push(format!("  initial begin {reset} = {active}; #(CLK_PER*3) {reset} = {idle}; end"));
    }
    for stim in stimuli {
        if let Some(port) = module.ports.iter().find(|p| p.name.eq_ignore_ascii_case(&stim.port)) {
            if port.direction != "input" {
                continue;
            }
            let period = stim.period_cycles.max(1);
            match stim.kind.to_ascii_lowercase().as_str() {
                "toggle" => lines.push(format!(
                    "  initial begin forever begin #(CLK_PER*{period}) {} = ~{}; end end",
                    port.name, port.name
                )),
                "pulse" => lines.push(format!(
                    "  initial begin forever begin {} = 1'b1; #(CLK_PER*{}); {} = 1'b0; #(CLK_PER*{}); end end",
                    port.name,
                    stim.pulse_cycles.max(1),
                    port.name,
                    period.saturating_sub(stim.pulse_cycles.max(1))
                )),
                "sequence" => {
                    let steps: Vec<String> = stim
                        .values
                        .iter()
                        .map(|v| format!("{} = {}; #(CLK_PER*{});", port.name, verilog_drive(port, *v), period))
                        .collect();
                    lines.push(format!("  initial begin forever begin {} end end", steps.join(" ")));
                }
                _ => {
                    lines.push(format!("  initial {} = {};", port.name, verilog_drive(port, stim.value)));
                }
            }
        }
    }
    let params: Vec<String> = module
        .params
        .iter()
        .map(|(k, v)| format!(".{}({})", k, v))
        .collect();
    let param_map = if params.is_empty() { String::new() } else { format!("#({})", params.join(", ")) };
    let connections: Vec<String> = module
        .ports
        .iter()
        .map(|p| format!(".{}({})", p.name, p.name))
        .collect();
    lines.push(format!("  {} dut {} ( {} );", module.name, param_map, connections.join(", ")));
    lines.push("  initial begin".to_owned());
    lines.push("    $dumpfile(\"wave.vcd\");".to_owned());
    lines.push("    $dumpvars(0, tb_cyclone_auto);".to_owned());
    lines.push("    #(DURATION);".to_owned());
    lines.push("    $finish;".to_owned());
    lines.push("  end".to_owned());
    lines.push("endmodule".to_owned());
    lines.join("\n") + "\n"
}

async fn simulate_verilog(
    request: &SimulationRequest,
    sources: &[(String, String)],
    board: &BoardProfile,
    tools: &ToolPaths,
) -> SimulationResult {
    let started = Instant::now();
    let extraction = extract_verilog(sources);
    if !extraction.errors.is_empty() {
        let mut res = SimulationResult::failure("icarus", extraction.errors.join("; "), 0);
        if !extraction.diagnostics.is_empty() {
            res.errors = extraction.diagnostics;
        }
        return res;
    }
    let modules = extraction.modules;
    let Some(module) = modules.iter().find(|m| request.top.as_ref().map(|t| t.eq_ignore_ascii_case(&m.name)).unwrap_or(false))
        .or_else(|| modules.first())
    else {
        return SimulationResult::failure("icarus", "No Verilog module found", 0);
    };
    let (Some(iverilog), Some(vvp)) = (tools.iverilog.clone(), tools.vvp.clone()) else {
        return SimulationResult::failure("icarus", "Icarus Verilog (iverilog/vvp) not found on PATH", 0);
    };
    let clock = request
        .clock_port
        .clone()
        .or_else(|| module.ports.iter().find(|p| p.direction == "input" && (p.name.to_ascii_lowercase().contains("clk") || p.name.to_ascii_lowercase().contains("clock"))).map(|p| p.name.clone()));
    let reset = request
        .reset_port
        .clone()
        .or_else(|| module.ports.iter().find(|p| p.direction == "input" && (p.name.to_ascii_lowercase().contains("rst") || p.name.to_ascii_lowercase().contains("reset"))).map(|p| p.name.clone()));
    let reset_active_low = !request.reset_active_high.unwrap_or(!board.reset_active_low());
    let clock_period = request
        .clock_period_ns
        .filter(|p| *p > 0.0)
        .or_else(|| board.clock_hz().map(|hz| 1e9 / hz))
        .unwrap_or(10.0);
    let tb = generate_verilog_tb(
        module,
        clock.as_deref(),
        reset.as_deref(),
        reset_active_low,
        clock_period,
        request.duration(),
        &request.stimuli,
    );
    let workdir = match tempfile::Builder::new().prefix("cyclone_rust_iverilog_").tempdir() {
        Ok(dir) => dir,
        Err(e) => return SimulationResult::failure("icarus", format!("cannot create temp dir: {e}"), 0),
    };
    let root = workdir.path();
    let tb_path = root.join("tb_cyclone_auto.v");
    let _ = fs::write(&tb_path, &tb);
    let mut source_paths = Vec::new();
    for (idx, (name, content)) in sources.iter().enumerate() {
        let path = root.join(format!("{idx}_{}", safe_file_name(name)));
        let _ = fs::write(&path, content);
        source_paths.push(path);
    }
    let sim_out = root.join("sim.vvp");
    let mut compile_args = vec!["-g2005".to_owned(), "-o".to_owned(), sim_out.display().to_string(), tb_path.display().to_string()];
    compile_args.extend(source_paths.iter().map(|p| p.display().to_string()));
    let spec = ProcessSpec::new(iverilog)
        .args(compile_args)
        .cwd(root.to_path_buf())
        .timeout(std::time::Duration::from_secs(120));
    match run_process(spec).await {
        Ok(out) if !out.success() => {
            let mut res = SimulationResult::failure("icarus", "iverilog compilation failed", 0);
            res.logs = Some(format!("{}\n{}", out.stdout, out.stderr));
            return res;
        }
        Err(err) => return process_failure("icarus", "iverilog", &err, started),
        Ok(_) => {}
    }
    let spec = ProcessSpec::new(vvp)
        .args([sim_out.display().to_string()])
        .cwd(root.to_path_buf())
        .timeout(std::time::Duration::from_secs(120));
    match run_process(spec).await {
        Ok(out) if !out.success() => {
            let mut res = SimulationResult::failure("icarus", "vvp simulation failed", 0);
            res.logs = Some(format!("{}\n{}", out.stdout, out.stderr));
            return res;
        }
        Err(err) => return process_failure("icarus", "vvp", &err, started),
        Ok(_) => {}
    }
    let vcd_path = root.join("wave.vcd");
    if !vcd_path.is_file() {
        return SimulationResult::failure("icarus", "Icarus produced no VCD", 0);
    }
    let vcd = match parse_vcd(&fs::read_to_string(&vcd_path).unwrap_or_default()) {
        Ok(v) => v,
        Err(e) => return SimulationResult::failure("icarus", format!("VCD parse failed: {e}"), 0),
    };
    // Board mapping from the Verilog module interface directly.
    let entity = verilog_entity(module);
    let map = map_board(&entity, None, board, request.strict_pins);
    let mut result = build_result("icarus", &entity, &map, board, &vcd, request.duration(), request.max_cycles.unwrap_or(256));
    result.entities = vec![module.name.clone()];
    result.board = map.as_json();
    result.time_scale = time_scale(board, clock_period);
    result
}

/// Project a Verilog module interface into the shared entity view.
pub fn verilog_entity(module: &VerilogModule) -> ElaboratedEntity {
    let ports = module
        .ports
        .iter()
        .map(|p| {
            let is_vec = p.left != p.right;
            let width = p.left - p.right + 1;
            ElaboratedPort {
                name: p.name.clone(),
                direction: match p.direction.as_str() {
                    "input" => crate::elaboration::PortDirection::In,
                    "output" => crate::elaboration::PortDirection::Out,
                    "inout" => crate::elaboration::PortDirection::InOut,
                    _ => crate::elaboration::PortDirection::In,
                },
                type_name: if is_vec { "std_logic_vector".into() } else { "std_logic".into() },
                type_text: if is_vec {
                    format!("std_logic_vector({} downto {})", p.left, p.right)
                } else {
                    "std_logic".into()
                },
                left: if is_vec { Some(p.left) } else { None },
                right: if is_vec { Some(p.right) } else { None },
                downto: true,
                width: Some(width.max(1)),
                is_vector: is_vec,
                resolved: true,
                warning: None,
            }
        })
        .collect();
    ElaboratedEntity {
        name: module.name.clone(),
        file: "verilog".into(),
        ports,
        generics: Vec::new(),
        instantiates: BTreeSet::new(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn request_parses_testbench_and_aliases() {
        let req: crate::sim_batch::SimulationRequest = serde_json::from_value(serde_json::json!({
            "testbench": "tb_x",
            "duration": 5,
            "clockPeriod": 10,
            "resetCycles": 0,
        }))
        .unwrap();
        assert_eq!(req.testbench.as_deref(), Some("tb_x"));
        assert_eq!(req.duration_ns, Some(5.0));
        assert_eq!(req.clock_period_ns, Some(10.0));
    }

    use super::*;
    use crate::board::BoardRegistry;
    use crate::process::tool_available;

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn board() -> BoardProfile {
        BoardRegistry::load(&repo_root()).unwrap().default_board().unwrap().clone()
    }

    fn tools() -> ToolPaths {
        ToolPaths::detect().with_models_dir(repo_root().join("board/models"))
    }

    #[tokio::test]
    async fn custom_testbench_runs_as_top_and_exposes_internal_signals() {
        if !tool_available("ghdl") {
            return;
        }
        let tb = r#"
library ieee; use ieee.std_logic_1164.all;
entity tb_self is end;
architecture sim of tb_self is
  signal result : std_logic_vector(5 downto 0) := "000000";
begin
  process begin result <= "111111"; wait; end process;
end;
"#;
        let dummy = "library ieee; use ieee.std_logic_1164.all; entity dummy is end; architecture sim of dummy is begin end;";
        let req = SimulationRequest {
            vhdl: dummy.into(),
            testbench: Some(tb.into()),
            top: Some("tb_self".into()),
            duration_ns: Some(100.0),
            clock_period_ns: Some(10.0),
            ..Default::default()
        };
        let res = simulate(req, &board(), &tools()).await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
        assert_eq!(res.top.as_deref(), Some("tb_self"));
        assert!(res.waveforms["final"].get("result").is_some(), "final={}", res.waveforms["final"]);
    }

    #[tokio::test]
    async fn design_reset_polarity_beats_default_reset_active_high() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity dffn is port(clk, rst_n, d: in std_logic; q: out std_logic); end;
architecture rtl of dffn is begin process(clk, rst_n) begin
  if rst_n = '0' then q <= '0'; elsif rising_edge(clk) then q <= d; end if;
end process; end;
"#;
        let req = SimulationRequest {
            vhdl: src.into(),
            top: Some("dffn".into()),
            duration_ns: Some(50.0),
            clock_period_ns: Some(10.0),
            reset_cycles: Some(2),
            // SimulationRequest::from_dict's default; must NOT force rst_n high.
            reset_active_high: Some(true),
            constant_inputs: BTreeMap::from([("d".to_owned(), 1)]),
            ..Default::default()
        };
        let res = simulate(req, &board(), &tools()).await;
        assert!(res.ok, "{:?}", res.errors);
        let q = &res.waveforms["final"]["q"];
        let q = q.as_i64().or_else(|| q.as_str().and_then(|s| s.parse().ok())).unwrap_or(0);
        assert_eq!(q, 1, "rst_n must be released despite resetActiveHigh default");
    }

    #[tokio::test]
    async fn ghdl_counter_end_to_end() {
        if !tool_available("ghdl") {
            return;
        }
        let src = std::fs::read_to_string(repo_root().join("examples/counter.vhd")).unwrap();
        let req = SimulationRequest {
            vhdl: src,
            clock_period_ns: Some(10.0),
            duration_ns: Some(300.0),
            ..Default::default()
        };
        let res = simulate(req, &board(), &tools()).await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
        assert_eq!(res.top.as_deref(), Some("counter"));
        assert!(res.waveforms["signals"].as_array().unwrap().len() >= 3);
        assert!(!res.board_image["ledDetail"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ghdl_multiplexed_display_pov() {
        if !tool_available("ghdl") {
            return;
        }
        let root = repo_root();
        let path = root.join("examples/sevseg_4tube.vhd");
        if !path.is_file() {
            return;
        }
        let req = SimulationRequest {
            vhdl: std::fs::read_to_string(path).unwrap(),
            clock_period_ns: Some(20.0),
            duration_ns: Some(1_000_000.0),
            ..Default::default()
        };
        let b = board();
        let res = simulate(req, &b, &tools()).await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
        let pov = res.board_image["pov"].as_array().unwrap();
        let n_dig = b.board.displays.as_ref().and_then(|d| d.count).unwrap_or(4) as usize;
        let n_seg = b.board.displays.as_ref().and_then(|d| d.segments_per_digit).unwrap_or(8) as usize;
        let signal_names: Vec<&str> = res.waveforms["signals"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["name"].as_str())
            .collect();
        assert_eq!(pov.len(), n_dig * n_seg, "signals={signal_names:?} board={}", res.waveforms["board"]);
        assert!(res.board_image["scanHz"].as_f64().unwrap() > 0.0);
    }

    #[tokio::test]
    async fn ghdl_buzzer_tone_decoded() {
        if !tool_available("ghdl") {
            return;
        }
        let path = repo_root().join("examples/buzz1.vhd");
        if !path.is_file() {
            return;
        }
        let req = SimulationRequest {
            vhdl: std::fs::read_to_string(path).unwrap(),
            clock_period_ns: Some(20.0),
            duration_ns: Some(2_000_000.0),
            stimuli: vec![Stimulus {
                port: "btn1".into(),
                kind: "constant".into(),
                value: 0,
                ..Default::default()
            }],
            ..Default::default()
        };
        let res = simulate(req, &board(), &tools()).await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
        let freq = res.peripherals["buzzer"]["frequency"].as_f64().unwrap();
        let signal_names: Vec<&str> = res.waveforms["signals"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["name"].as_str())
            .collect();
        assert!(freq > 20.0, "buzzer frequency {freq} signals={signal_names:?} board={}", res.waveforms["board"]);
    }

    #[tokio::test]
    async fn ghdl_counter_entity_summary_and_no_false_model_warnings() {
        if !tool_available("ghdl") {
            return;
        }
        let src = std::fs::read_to_string(repo_root().join("examples/counter.vhd")).unwrap();
        let res = simulate(
            SimulationRequest { vhdl: src, clock_period_ns: Some(10.0), duration_ns: Some(200.0), ..Default::default() },
            &board(),
            &tools(),
        )
        .await;
        assert!(res.ok, "{:?}", res.errors);
        assert_eq!(res.entity["name"], "counter");
        assert!(res.entity["ports"].as_array().unwrap().len() >= 3);
        assert!(
            !res.warnings.iter().any(|w| w.message.contains("board model")),
            "false model warnings: {:?}",
            res.warnings
        );
        assert!(res.waveforms["boardImage"]["pov"].is_array(), "boardImage must be mirrored inside waveforms");
    }

    #[tokio::test]
    async fn ghdl_bit_ulogic_clock_and_negative_signed_stimulus() {
        if !tool_available("ghdl") {
            return;
        }
        let b = board();
        let t = tools();
        let bit_src = r#"
entity bitclk is port(clk: in bit; q: out bit); end;
architecture rtl of bitclk is signal s: bit := '0'; begin
  process(clk) begin if rising_edge(clk) then s <= not s; end if; end process; q <= s;
end;
"#;
        let res = simulate(
            SimulationRequest { vhdl: bit_src.into(), clock_period_ns: Some(10.0), duration_ns: Some(200.0), ..Default::default() },
            &b,
            &t,
        )
        .await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);

        let ul_src = r#"
library ieee; use ieee.std_logic_1164.all;
entity ulclk is port(clk: in std_ulogic; q: out std_ulogic); end;
architecture rtl of ulclk is signal s: std_ulogic := '0'; begin
  process(clk) begin if rising_edge(clk) then s <= not s; end if; end process; q <= s;
end;
"#;
        let res = simulate(
            SimulationRequest { vhdl: ul_src.into(), clock_period_ns: Some(10.0), duration_ns: Some(200.0), ..Default::default() },
            &b,
            &t,
        )
        .await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);

        let neg_src = r#"
library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;
entity negstim is port(clk: in std_logic; d: in signed(7 downto 0); q: out signed(7 downto 0)); end;
architecture rtl of negstim is begin q <= d; end;
"#;
        let res = simulate(
            SimulationRequest {
                vhdl: neg_src.into(),
                clock_period_ns: Some(10.0),
                duration_ns: Some(100.0),
                stimuli: vec![Stimulus { port: "d".into(), kind: "constant".into(), value: -1, ..Default::default() }],
                ..Default::default()
            },
            &b,
            &t,
        )
        .await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
    }

    #[tokio::test]
    async fn ghdl_altpll_model_is_attached() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity pll_demo is port(clk: in std_logic; rst: in std_logic; c0: out std_logic; locked: out std_logic); end;
architecture rtl of pll_demo is
  component altpll port(inclk0: in std_logic; areset: in std_logic; c0: out std_logic; locked: out std_logic); end component;
  signal c0_i, locked_i: std_logic;
begin
  u: altpll port map(inclk0 => clk, areset => rst, c0 => c0_i, locked => locked_i);
  c0 <= c0_i; locked <= locked_i;
end;
"#;
        let res = simulate(
            SimulationRequest { vhdl: src.into(), clock_period_ns: Some(10.0), duration_ns: Some(500.0), ..Default::default() },
            &board(),
            &tools(),
        )
        .await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
        assert!(
            !res.warnings.iter().any(|w| w.message.contains("altpll.vhd")),
            "altpll model missing: {:?}",
            res.warnings
        );
        // One instance only: no 'X' contention on the PLL outputs.
        for name in ["c0", "locked"] {
            let raw = &res.waveforms["final"][name];
            let value = raw
                .as_str()
                .map(str::to_owned)
                .or_else(|| raw.as_i64().map(|v| v.to_string()))
                .unwrap_or_default();
            assert!(value == "0" || value == "1", "{name} resolved to {value:?} (contention)");
        }
    }

    #[tokio::test]
    async fn ghdl_attaches_lcd_model_when_ports_map() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity lcd_demo is port(
  clk: in std_logic;
  LCD_RS: out std_logic; LCD_RW: out std_logic; LCD_E: out std_logic;
  LCD_D: out std_logic_vector(7 downto 0)); end;
architecture rtl of lcd_demo is begin
  LCD_RS <= '0'; LCD_RW <= '0'; LCD_E <= '0'; LCD_D <= (others => '0');
end;
"#;
        let req = SimulationRequest {
            vhdl: src.into(),
            clock_period_ns: Some(20.0),
            duration_ns: Some(1000.0),
            ..Default::default()
        };
        let res = simulate(req, &board(), &tools()).await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
        assert!(
            !res.warnings.iter().any(|w| w.message.contains("hd44780")),
            "hd44780 not attached: {:?}",
            res.warnings
        );
    }

    #[test]
    fn verilog_extractor_ansi_and_nonansi() {
        let ansi = r#"
module top #(parameter WIDTH = 8) (
  input wire clk,
  input [WIDTH-1:0] din,
  output reg [3:0] q
);
endmodule
"#;
        let modules = extract_verilog_modules(&[("top.v".into(), ansi.into())]);
        let m = &modules[0];
        assert_eq!(m.name, "top");
        assert_eq!(m.params.get("WIDTH"), Some(&8));
        let names: Vec<&str> = m.ports.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["clk", "din", "q"]);
        assert_eq!(m.ports[1].left, 7);
        assert_eq!(m.ports[2].left, 3);

        let nonansi = r#"
module legacy(a, b, y);
  input a;
  input [3:0] b;
  output y;
  reg y;
endmodule
"#;
        let m = &extract_verilog_modules(&[("legacy.v".into(), nonansi.into())])[0];
        assert_eq!(m.ports.len(), 3);
        assert_eq!(m.ports[1].left, 3);
    }

    #[test]
    fn verilog_single_line_ansi_header() {
        let src = "module top(input clk, input rst, output [3:0] q); endmodule";
        let m = &extract_verilog_modules(&[("top.v".into(), src.into())])[0];
        let got: Vec<(&str, &str, i64)> = m
            .ports
            .iter()
            .map(|p| (p.name.as_str(), p.direction.as_str(), p.left - p.right + 1))
            .collect();
        assert_eq!(
            got,
            vec![("clk", "input", 1), ("rst", "input", 1), ("q", "output", 4)]
        );
    }

    #[test]
    fn verilog_module_word_boundary_and_submodule() {
        let src = r#"
// submodule is not a module keyword
module real_top(input a);
  submodule u_sub (.x(a));
endmodule
"#;
        let extraction = extract_verilog(&[("real.v".into(), src.into())]);
        assert_eq!(extraction.modules.len(), 1);
        assert_eq!(extraction.modules[0].name, "real_top");
    }

    #[test]
    fn verilog_computed_localparam_widths() {
        let src = r#"
module calc #(parameter W = 8) (
  input [W-1:0] d,
  output [W:0] o
);
  localparam HI = W - 1;
endmodule
"#;
        let m = &extract_verilog_modules(&[("calc.v".into(), src.into())])[0];
        assert_eq!(m.params.get("W"), Some(&8));
        assert_eq!(m.params.get("HI"), Some(&7));
        assert_eq!(m.ports[0].left, 7);
        assert_eq!(m.ports[1].left, 8);
    }

    #[test]
    fn verilog_generate_is_rejected_with_a_diagnostic() {
        let src = "module gen(input a); generate if (1) begin wire b; end endgenerate endmodule";
        let extraction = extract_verilog(&[("gen.v".into(), src.into())]);
        assert!(!extraction.errors.is_empty());
        assert!(extraction.errors[0].contains("generate"), "{:?}", extraction.errors);
    }

    #[test]
    fn verilog_tb_contains_dump_and_clock() {
        let src = "module top(input clk, input rst, output [3:0] q); endmodule";
        let m = &extract_verilog_modules(&[("top.v".into(), src.into())])[0];
        let tb = generate_verilog_tb(m, Some("clk"), Some("rst"), true, 20.0, 1000.0, &[]);
        assert!(tb.contains("$dumpfile(\"wave.vcd\")"));
        assert!(tb.contains("always #(CLK_PER/2) clk"));
        assert!(tb.contains("dut"));
    }

    #[tokio::test]
    async fn verilog_generate_returns_structured_error() {
        let req = SimulationRequest {
            vhdl: "module gen(input a); generate if (1) begin end endgenerate endmodule".into(),
            ..Default::default()
        };
        let res = simulate(req, &board(), &tools()).await;
        assert!(!res.ok);
        assert!(res.errors[0].message.contains("generate"), "{:?}", res.errors);
    }

    #[tokio::test]
    async fn verilog_without_tools_is_a_structured_error() {
        if tool_available("iverilog") {
            return;
        }
        let req = SimulationRequest { vhdl: "module top(input a); endmodule".into(), ..Default::default() };
        let mut t = tools();
        t.iverilog = None;
        t.vvp = None;
        let res = simulate(req, &board(), &t).await;
        assert!(!res.ok);
        assert!(res.errors[0].message.contains("Icarus Verilog"));
    }

    fn rising_edges(result: &SimulationResult, name: &str) -> usize {
        result.waveforms["signals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name)))
            .unwrap_or_else(|| panic!("{name} not captured"))["transitions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t[1].as_i64() == Some(1) || t[1].as_str() == Some("1"))
            .count()
    }

    #[tokio::test]
    async fn ghdl_drives_every_detected_clock_and_honours_tb_periods() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;
entity two_clk is port (clk_a, clk_b: in std_logic;
                        qa, qb: out std_logic_vector(7 downto 0)); end;
architecture rtl of two_clk is
  signal ca, cb: unsigned(7 downto 0) := (others => '0');
begin
  process(clk_a) begin if rising_edge(clk_a) then ca <= ca + 1; end if; end process;
  process(clk_b) begin if rising_edge(clk_b) then cb <= cb + 1; end if; end process;
  qa <= std_logic_vector(ca); qb <= std_logic_vector(cb);
end;
"#;
        let res = simulate(
            SimulationRequest {
                vhdl: src.into(),
                clock_period_ns: Some(10.0),
                duration_ns: Some(600.0),
                reset_cycles: Some(0),
                ..Default::default()
            },
            &board(),
            &tools(),
        )
        .await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
        // The auto testbench drives BOTH detected clocks (Python uses the
        // same configured period for each), so neither domain is frozen.
        assert_eq!(rising_edges(&res, "clk_a"), 60);
        assert_eq!(rising_edges(&res, "clk_b"), 60);
        for name in ["qa", "qb"] {
            let value = res.waveforms["final"][name].as_i64().unwrap_or(0);
            assert!(value > 0, "{name} counter did not advance: {value}");
        }

        // A custom testbench keeps independent periods: clk_a 10 ns, clk_b 30 ns.
        let tb = r#"
library ieee; use ieee.std_logic_1164.all;
entity tb_two_clk is end;
architecture sim of tb_two_clk is
  signal clk_a : std_logic := '0';
  signal clk_b : std_logic := '0';
  signal qa, qb : std_logic_vector(7 downto 0);
begin
  uut : entity work.two_clk port map (clk_a => clk_a, clk_b => clk_b, qa => qa, qb => qb);
  clk_a <= not clk_a after 5 ns;
  clk_b <= not clk_b after 15 ns;
end;
"#;
        let res = simulate(
            SimulationRequest {
                vhdl: src.into(),
                testbench: Some(tb.into()),
                top: Some("tb_two_clk".into()),
                clock_period_ns: Some(10.0),
                duration_ns: Some(600.0),
                reset_cycles: Some(0),
                ..Default::default()
            },
            &board(),
            &tools(),
        )
        .await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
        assert_eq!(rising_edges(&res, "clk_a"), 60);
        assert_eq!(rising_edges(&res, "clk_b"), 20);
    }

    #[tokio::test]
    async fn ghdl_persists_vcd_artifact_on_disk() {
        if !tool_available("ghdl") {
            return;
        }
        let src = std::fs::read_to_string(repo_root().join("examples/counter.vhd")).unwrap();
        let res = simulate(
            SimulationRequest {
                vhdl: src,
                clock_period_ns: Some(10.0),
                duration_ns: Some(300.0),
                ..Default::default()
            },
            &board(),
            &tools(),
        )
        .await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
        let path = res.vcd.expect("vcd path missing from the result");
        assert!(Path::new(&path).exists(), "persisted VCD does not exist: {path}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("$timescale") && text.contains("$var"), "not a VCD: {path}");
    }

    #[tokio::test]
    async fn ghdl_time_generic_and_eeprom_model_compile() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity i2c_idle is
  generic (HALFPERIOD : time := 5 us);
  port (I2C_SCL : inout std_logic; I2C_SDA : inout std_logic; done : out std_logic);
end;
architecture rtl of i2c_idle is begin
  I2C_SCL <= 'Z'; I2C_SDA <= 'Z'; done <= '1';
end;
"#;
        let res = simulate(
            SimulationRequest {
                vhdl: src.into(),
                clock_period_ns: Some(10.0),
                duration_ns: Some(1000.0),
                reset_cycles: Some(0),
                ..Default::default()
            },
            &board(),
            &tools(),
        )
        .await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
        assert!(
            !res.warnings.iter().any(|w| w.message.contains("at24c08")),
            "EEPROM model not attached: {:?}",
            res.warnings
        );
        let names: Vec<&str> = res.waveforms["signals"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["name"].as_str())
            .collect();
        assert!(names.iter().any(|n| n.eq_ignore_ascii_case("I2C_SCL_bus")), "signals={names:?}");
    }

    #[tokio::test]
    async fn compile_syntax_error_has_clean_file_and_line() {
        if !tool_available("ghdl") {
            return;
        }
        let req = SimulationRequest {
            vhdl: "entity broken is\n  port (a : in std_logic;\nend entity broken;\n".into(),
            ..Default::default()
        };
        let res = compile_source(&req, &board(), &tools()).await;
        assert!(!res.ok);
        let first = res.errors.first().expect("syntax error without an ErrorInfo");
        assert_eq!(first.file.as_deref(), Some("design.vhd"), "{first:?}");
        assert!(first.line.unwrap_or(0) >= 1, "{first:?}");
    }

    #[tokio::test]
    async fn empty_input_reports_no_entity_error() {
        let res = simulate(
            SimulationRequest { vhdl: String::new(), ..Default::default() },
            &board(),
            &tools(),
        )
        .await;
        assert!(!res.ok);
        let text = res.errors.iter().map(|e| e.message.to_lowercase()).collect::<Vec<_>>().join(" ");
        assert!(text.contains("entity"), "unclear empty-input error: {text}");
    }

    #[tokio::test]
    async fn textio_absolute_path_is_rejected_before_ghdl() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all; use std.textio.all;
entity escape is port (clk : in std_logic); end;
architecture rtl of escape is begin
  process (clk) file f : text; variable l : line; begin
    if rising_edge(clk) then file_open(f, "C:/tmp/escape.txt", write_mode); end if;
  end process;
end;
"#;
        let res = simulate(
            SimulationRequest { vhdl: src.into(), ..Default::default() },
            &board(),
            &tools(),
        )
        .await;
        assert!(!res.ok);
        assert!(
            res.errors.iter().any(|e| e.message.contains("outside the simulation work directory")),
            "{:?}",
            res.errors
        );
        assert_eq!(res.waveforms, json!({}), "a rejected design must not produce waveforms");
    }

    #[tokio::test]
    async fn custom_testbench_wait_for_is_not_flagged() {
        if !tool_available("ghdl") {
            return;
        }
        let design = r#"
library ieee; use ieee.std_logic_1164.all;
entity passthrough is port (clk : in std_logic; q : out std_logic); end;
architecture rtl of passthrough is begin q <= clk; end;
"#;
        let tb = r#"
library ieee; use ieee.std_logic_1164.all;
entity tb is end;
architecture sim of tb is
  signal clk : std_logic := '0';
  signal q : std_logic;
begin
  uut : entity work.passthrough port map (clk => clk, q => q);
  clk <= not clk after 5 ns;
end;
"#;
        let res = simulate(
            SimulationRequest {
                vhdl: design.into(),
                testbench: Some(tb.into()),
                top: Some("tb".into()),
                duration_ns: Some(100.0),
                ..Default::default()
            },
            &board(),
            &tools(),
        )
        .await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
        let flagged = res.warnings.iter().any(|w| {
            let m = w.message.to_lowercase();
            m.contains("wait for") || m.contains("'after'")
        });
        assert!(!flagged, "custom testbench was linted: {:?}", res.warnings);
    }

    #[tokio::test]
    async fn synthesis_lint_reports_latch_and_multiple_drivers() {
        if !tool_available("ghdl") {
            return;
        }
        let latch = r#"
library ieee; use ieee.std_logic_1164.all;
entity latch_demo is port (e, d : in std_logic; q : out std_logic); end;
architecture rtl of latch_demo is begin
  process (e) begin if e = '1' then q <= d; end if; end process;
end;
"#;
        let res = simulate(
            SimulationRequest { vhdl: latch.into(), duration_ns: Some(10.0), ..Default::default() },
            &board(),
            &tools(),
        )
        .await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
        assert!(
            res.warnings.iter().any(|w| w.message.to_lowercase().contains("latch")),
            "no latch warning: {:?}",
            res.warnings
        );

        let multi = r#"
library ieee; use ieee.std_logic_1164.all;
entity multi_demo is port (y : out std_logic); end;
architecture rtl of multi_demo is begin y <= '0'; y <= '1'; end;
"#;
        let res = simulate(
            SimulationRequest { vhdl: multi.into(), duration_ns: Some(10.0), ..Default::default() },
            &board(),
            &tools(),
        )
        .await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
        assert!(
            res.warnings.iter().any(|w| w.message.to_lowercase().contains("multiple drivers")),
            "no multiple-driver warning: {:?}",
            res.warnings
        );
    }

    #[tokio::test]
    async fn qsf_only_payload_is_validated() {
        let qsf = "set_location_assignment PIN_999 -to LED[1]\n\
                   set_global_assignment -name DEVICE EP4CE55F23C8\n";
        let design = r#"
library ieee; use ieee.std_logic_1164.all;
entity ckey_led is port (LED : out std_logic_vector(4 downto 1)); end;
architecture rtl of ckey_led is begin LED <= (others => '0'); end;
"#;
        let req = SimulationRequest {
            vhdl: qsf.into(),
            files: vec![SourceFile { name: "ckey_led.vhd".into(), content: design.into() }],
            ..Default::default()
        };
        let res = compile_source(&req, &board(), &tools()).await;
        assert!(!res.ok, "invalid QSF accepted: {:?}", res.qsf);
        let joined = res.errors.iter().map(|e| e.message.to_lowercase()).collect::<Vec<_>>().join(" ");
        assert!(joined.contains("pin_999"), "{joined}");
        assert!(joined.contains("does not match the fitted chip"), "{joined}");
    }

    #[tokio::test]
    async fn qsf_missing_file_is_rejected() {
        if !tool_available("ghdl") {
            return;
        }
        let design = r#"
library ieee; use ieee.std_logic_1164.all;
entity qe_top is port (clk : in std_logic; q : out std_logic); end;
architecture rtl of qe_top is begin q <= clk; end;
"#;
        let qsf = "set_global_assignment -name TOP_LEVEL_ENTITY qe_top\n\
                   set_instance_assignment -name IO_STANDARD \"2.5 V\" -to q\n\
                   set_global_assignment -name VHDL_FILE missing_file.vhd\n";
        let req = SimulationRequest { vhdl: design.into(), qsf: Some(qsf.into()), ..Default::default() };
        let res = compile_source(&req, &board(), &tools()).await;
        assert!(!res.ok, "missing-file .qsf accepted");
        let text = res.errors.iter().map(|e| e.message.to_lowercase()).collect::<Vec<_>>().join(" ");
        assert!(text.contains("missing_file.vhd"), "{text}");
        assert!(
            res.warnings.iter().any(|w| w.message.contains("IO_STANDARD")),
            "IO_STANDARD mismatch not warned: {:?}",
            res.warnings
        );
    }

    #[tokio::test]
    async fn unbound_megafunction_names_the_component() {
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity ram_top is port (clk : in std_logic; q : out std_logic); end;
architecture rtl of ram_top is
    component altsyncram port (clock0 : in std_logic; q_a : out std_logic); end component;
begin
    u : altsyncram port map (clock0 => clk, q_a => q);
end;
"#;
        let req = SimulationRequest { vhdl: src.into(), ..Default::default() };
        let err = match prepare_vhdl(&req, &[("design.vhd".into(), src.into())], &board()) {
            Ok(_) => panic!("unbound altsyncram was accepted"),
            Err(err) => err,
        };
        let message = &err.errors[0].message;
        assert!(message.contains("altsyncram") && message.contains("bound"), "{message}");
    }

    #[tokio::test]
    async fn verilog_real_iverilog_when_available() {
        if !tool_available("iverilog") || !tool_available("vvp") {
            return; // auto-skip cleanly
        }
        let src = r#"
module blinker(input clk, input rst, output reg [3:0] q);
  always @(posedge clk or posedge rst)
    if (rst) q <= 0; else q <= q + 1;
endmodule
"#;
        let req = SimulationRequest {
            vhdl: src.into(),
            top: Some("blinker".into()),
            clock_period_ns: Some(20.0),
            duration_ns: Some(1000.0),
            ..Default::default()
        };
        let res = simulate(req, &board(), &tools()).await;
        assert!(res.ok, "{:?} {:?}", res.errors, res.logs);
        assert_eq!(res.top.as_deref(), Some("blinker"));
    }
}
