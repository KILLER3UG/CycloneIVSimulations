//! Quartus Prime / ModelSim integration ported from `backend/quartus_tool.py`,
//! `backend/modelsim_tool.py` and the toolchain probing in
//! `backend/settings.py`.
//!
//! Nothing here requires Quartus or ModelSim to be installed: probing returns
//! a structured `{valid:false, error}` object, and the route handlers surface
//! that as clean JSON instead of failing.

use std::path::{Path, PathBuf};

use cyclone_core::process::{find_in_path, run_process, ProcessSpec};
use regex::Regex;
use serde_json::{json, Value};

const QUARTUS_BINARIES: &[&str] = &[
    "quartus_sh", "quartus_map", "quartus_fit", "quartus_asm", "quartus_sta",
    "quartus_pgm", "quartus_pgmw", "quartus", "quartus_eda",
];
const MODELSIM_BINARIES: &[&str] = &["vsim", "vcom", "vlog", "vlib", "vmap"];

fn exe_name(stem: &str) -> String {
    if cfg!(windows) { format!("{stem}.exe") } else { stem.to_owned() }
}

fn push_candidate(out: &mut Vec<String>, path: PathBuf) {
    if path.is_dir() {
        let resolved = path.canonicalize().unwrap_or(path);
        let text = resolved.to_string_lossy().into_owned();
        if !out.iter().any(|c| c.eq_ignore_ascii_case(&text)) {
            out.push(text);
        }
    }
}

/// Standard Quartus bin directories: env override, PATH, then the usual
/// per-drive Intel/Altera install roots.
pub fn discover_quartus_candidates() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(root) = std::env::var("QUARTUS_ROOTDIR") {
        let root = PathBuf::from(root);
        push_candidate(&mut out, root.join("bin64"));
        push_candidate(&mut out, root.join("bin"));
    }
    if let Some(sh) = find_in_path("quartus_sh") {
        if let Some(parent) = sh.parent() {
            push_candidate(&mut out, parent.to_path_buf());
        }
    }
    #[cfg(windows)]
    for drive in ["C:", "D:", "E:", "F:"] {
        let root = PathBuf::from(format!("{drive}\\"));
        if !root.exists() {
            continue;
        }
        for vendor in ["intelFPGA", "intelFPGA_lite", "intelFPGA_pro", "altera", "altera_lite"] {
            let Ok(entries) = std::fs::read_dir(root.join(vendor)) else { continue };
            for entry in entries.flatten() {
                for sub in ["bin64", "bin"] {
                    push_candidate(&mut out, entry.path().join("quartus").join(sub));
                }
            }
        }
    }
    out
}

pub fn discover_modelsim_candidates(quartus_bin: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(bin) = quartus_bin {
        let path = PathBuf::from(bin);
        let suite = if path.parent().map(|p| p.ends_with("quartus")).unwrap_or(false) {
            path.parent().and_then(|p| p.parent()).map(Path::to_path_buf)
        } else {
            path.parent().map(Path::to_path_buf)
        };
        if let Some(suite) = suite {
            for rel in ["modelsim_ase/win32aloem", "modelsim_ae/win32aloem", "questa_fse/win64", "modelsim_ase/linuxaloem", "modelsim_ase/bin"] {
                push_candidate(&mut out, suite.join(rel));
            }
        }
    }
    if let Some(vsim) = find_in_path("vsim") {
        if let Some(parent) = vsim.parent() {
            push_candidate(&mut out, parent.to_path_buf());
        }
    }
    #[cfg(windows)]
    for drive in ["C:", "D:", "E:", "F:"] {
        let root = PathBuf::from(format!("{drive}\\"));
        if !root.exists() {
            continue;
        }
        for vendor in ["intelFPGA", "intelFPGA_lite", "altera"] {
            let Ok(entries) = std::fs::read_dir(root.join(vendor)) else { continue };
            for entry in entries.flatten() {
                for rel in ["modelsim_ase/win32aloem", "modelsim_ae/win32aloem", "questa_fse/win64"] {
                    push_candidate(&mut out, entry.path().join(rel));
                }
            }
        }
    }
    out
}

fn probe_version(exe: &Path) -> String {
    let output = std::process::Command::new(exe).arg("--version").output();
    match output {
        Ok(out) => {
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let lines: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.to_ascii_lowercase().contains("copyright"))
                .collect();
            if lines.is_empty() { "Quartus Prime".to_owned() } else { lines.iter().take(2).copied().collect::<Vec<_>>().join(" ") }
        }
        Err(_) => String::new(),
    }
}

/// Validate a Quartus bin directory (or its parent) and list its tools.
pub fn probe_quartus(configured: Option<&str>) -> Value {
    let candidates = discover_quartus_candidates();
    let raw = configured.unwrap_or("").trim().to_owned();
    if raw.is_empty() {
        return json!({
            "valid": false, "path": "", "version": "", "binaries": {}, "candidates": candidates,
            "error": "Quartus path is not configured. Set the path to your Quartus bin64 directory (e.g. C:\\intelFPGA\\18.1\\quartus\\bin64)."
        });
    }
    let mut path = PathBuf::from(&raw);
    if path.is_dir() && !path.join(exe_name("quartus_sh")).is_file() {
        for sub in ["bin64", "bin", "quartus/bin64", "quartus/bin"] {
            let candidate = path.join(sub);
            if candidate.join(exe_name("quartus_sh")).is_file() {
                path = candidate;
                break;
            }
        }
    }
    if !path.is_dir() {
        return json!({
            "valid": false, "path": raw, "version": "", "binaries": {}, "candidates": candidates,
            "error": format!("Quartus directory does not exist: {raw}")
        });
    }
    let mut binaries = serde_json::Map::new();
    for stem in QUARTUS_BINARIES {
        let exe = path.join(exe_name(stem));
        if exe.is_file() {
            binaries.insert((*stem).to_owned(), json!(exe.to_string_lossy()));
        }
    }
    if !binaries.contains_key("quartus_sh") || !binaries.contains_key("quartus_map") {
        return json!({
            "valid": false, "path": path.to_string_lossy(), "version": "", "binaries": binaries,
            "candidates": candidates,
            "error": format!("Required Quartus tools (quartus_sh, quartus_map) were not found in {}", path.display())
        });
    }
    let version = probe_version(&path.join(exe_name("quartus_sh")));
    json!({
        "valid": true, "path": path.to_string_lossy(), "version": version,
        "binaries": binaries, "candidates": candidates, "error": ""
    })
}

/// Validate a ModelSim install directory and list its tools.
pub fn probe_modelsim(configured: Option<&str>, quartus_bin: Option<&str>) -> Value {
    let candidates = discover_modelsim_candidates(quartus_bin);
    let raw = configured.unwrap_or("").trim().to_owned();
    if raw.is_empty() {
        return json!({
            "valid": false, "path": "", "version": "", "binaries": {}, "candidates": candidates,
            "error": "ModelSim path is not configured."
        });
    }
    let mut path = PathBuf::from(&raw);
    if path.is_dir() && !path.join(exe_name("vsim")).is_file() {
        for sub in ["win32aloem", "win64", "bin", "modelsim_ase/win32aloem"] {
            let candidate = path.join(sub);
            if candidate.join(exe_name("vsim")).is_file() {
                path = candidate;
                break;
            }
        }
    }
    if !path.is_dir() {
        return json!({
            "valid": false, "path": raw, "version": "", "binaries": {}, "candidates": candidates,
            "error": format!("ModelSim directory does not exist: {raw}")
        });
    }
    let mut binaries = serde_json::Map::new();
    for stem in MODELSIM_BINARIES {
        let exe = path.join(exe_name(stem));
        if exe.is_file() {
            binaries.insert((*stem).to_owned(), json!(exe.to_string_lossy()));
        }
    }
    if !binaries.contains_key("vsim") || !binaries.contains_key("vcom") {
        return json!({
            "valid": false, "path": path.to_string_lossy(), "version": "", "binaries": binaries,
            "candidates": candidates,
            "error": format!("Required ModelSim tools (vsim, vcom) were not found in {}", path.display())
        });
    }
    let version = probe_version(&path.join(exe_name("vsim")));
    json!({
        "valid": true, "path": path.to_string_lossy(), "version": version,
        "binaries": binaries, "candidates": candidates, "error": ""
    })
}

// ---------------------------------------------------------------------------
// Project generation
// ---------------------------------------------------------------------------

pub fn sanitize_project_name(name: &str) -> String {
    let re = Regex::new(r"[^A-Za-z0-9_]").unwrap();
    let clean = re.replace_all(name.trim(), "_");
    let clean = Regex::new(r"_+").unwrap().replace_all(&clean, "_");
    let clean = clean.trim_matches('_');
    if clean.is_empty() || clean.chars().next().unwrap().is_ascii_digit() {
        format!("proj_{}", if clean.is_empty() { "design" } else { clean })
    } else {
        clean.to_owned()
    }
}

pub fn normalize_quartus_device(device: &str) -> String {
    let mut d = device.trim().to_ascii_uppercase();
    if d.is_empty() {
        d = "EP4CE6E22C8".to_owned();
    }
    if d.starts_with("EP4CE") && d.ends_with('N') {
        d.pop();
    }
    d
}

fn qsf_quote(value: &str) -> String {
    if value.chars().any(|c| c.is_whitespace() || c == ';') {
        format!("\"{value}\"")
    } else {
        value.to_owned()
    }
}

fn pin_lines(qsf_pins: &str) -> Vec<String> {
    qsf_pins
        .lines()
        .map(str::trim)
        .filter(|line| {
            let low = line.to_ascii_lowercase();
            !line.is_empty()
                && !line.starts_with('#')
                && (low.starts_with("set_location_assignment ") || low.starts_with("set_instance_assignment "))
        })
        .map(str::to_owned)
        .collect()
}

/// SDC clock period derived from the active board profile (no hardcoded 20 ns).
pub fn sdc_clock_period_ns(board: &cyclone_core::board::BoardProfile) -> f64 {
    board.clock_hz().map(|hz| 1e9 / hz).unwrap_or(20.0)
}

/// Write the uploaded HDL plus a real `.qpf`/`.qsf`/`.sdc` into `project_dir`.
#[allow(clippy::too_many_arguments)]
pub fn sync_quartus_project(
    project_dir: &Path,
    project_name: &str,
    files: &[Value],
    top_entity: &str,
    qsf_pins: &str,
    device: &str,
    family: &str,
    clock_period_ns: f64,
) -> Result<Value, String> {
    std::fs::create_dir_all(project_dir).map_err(|e| e.to_string())?;
    let project = sanitize_project_name(project_name);
    let top = if top_entity.trim().is_empty() { project.clone() } else { top_entity.trim().to_owned() };
    let device = normalize_quartus_device(device);
    let family = if family.trim().is_empty() { "Cyclone IV E" } else { family.trim() };

    let mut written = Vec::new();
    let mut hdl = Vec::new();
    for item in files {
        let Some(raw_name) = item.get("name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()) else { continue };
        let rel = PathBuf::from(raw_name.replace('\\', "/"));
        let rel = if rel.is_absolute() || rel.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            PathBuf::from(rel.file_name().unwrap_or_default())
        } else {
            rel
        };
        let target = project_dir.join(&rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let content = item
            .get("content")
            .or_else(|| item.get("vhdl"))
            .and_then(Value::as_str)
            .unwrap_or("");
        std::fs::write(&target, content).map_err(|e| e.to_string())?;
        let rel_posix = rel.to_string_lossy().replace('\\', "/");
        written.push(rel_posix.clone());
        let low = rel_posix.to_ascii_lowercase();
        if low.ends_with(".vhd") || low.ends_with(".vhdl") {
            hdl.push(format!("set_global_assignment -name VHDL_FILE {}", qsf_quote(&rel_posix)));
        } else if low.ends_with(".sv") {
            hdl.push(format!("set_global_assignment -name SYSTEMVERILOG_FILE {}", qsf_quote(&rel_posix)));
        } else if low.ends_with(".v") {
            hdl.push(format!("set_global_assignment -name VERILOG_FILE {}", qsf_quote(&rel_posix)));
        }
    }
    let qpf_path = project_dir.join(format!("{project}.qpf"));
    let qsf_path = project_dir.join(format!("{project}.qsf"));
    std::fs::write(
        &qpf_path,
        format!("QUARTUS_VERSION = \"18.1\"\n\nPROJECT_REVISION = \"{project}\"\n"),
    )
    .map_err(|e| e.to_string())?;
    let sdc_path = project_dir.join(format!("{project}.sdc"));
    if !sdc_path.exists() {
        std::fs::write(
            &sdc_path,
            format!(
                "create_clock -name clk -period {:.3} [get_ports {{clk*}}]\nderive_pll_clocks\nderive_clock_uncertainty\n",
                clock_period_ns
            ),
        )
        .map_err(|e| e.to_string())?;
    }
    let mut qsf_lines = vec![
        "# Generated by Quartus Prime Standard Edition (Cyclone IV Studio)".to_owned(),
        format!("set_global_assignment -name FAMILY \"{family}\""),
        format!("set_global_assignment -name DEVICE {device}"),
        format!("set_global_assignment -name TOP_LEVEL_ENTITY {}", qsf_quote(&top)),
        "set_global_assignment -name PROJECT_OUTPUT_DIRECTORY output_files".to_owned(),
        "set_global_assignment -name MIN_CORE_JUNCTION_TEMP 0".to_owned(),
        "set_global_assignment -name MAX_CORE_JUNCTION_TEMP 85".to_owned(),
        "set_global_assignment -name ERROR_CHECK_FREQUENCY_DIVISOR 1".to_owned(),
        "set_global_assignment -name NOMINAL_CORE_SUPPLY_VOLTAGE 1.2V".to_owned(),
        "set_global_assignment -name NUM_PARALLEL_PROCESSORS ALL".to_owned(),
        "set_global_assignment -name EDA_SIMULATION_TOOL \"ModelSim-Altera (VHDL)\"".to_owned(),
        "set_global_assignment -name EDA_TIME_SCALE \"1 ps\" -section_id eda_simulation".to_owned(),
        "set_global_assignment -name EDA_OUTPUT_DATA_FORMAT VHDL -section_id eda_simulation".to_owned(),
        "set_global_assignment -name EDA_NETLIST_WRITER_OUTPUT_DIR simulation/modelsim -section_id eda_simulation".to_owned(),
        format!("set_global_assignment -name SDC_FILE {}", qsf_quote(&sdc_path.file_name().unwrap_or_default().to_string_lossy())),
    ];
    qsf_lines.extend(hdl);
    qsf_lines.extend(pin_lines(qsf_pins));
    qsf_lines.push(String::new());
    std::fs::write(&qsf_path, qsf_lines.join("\n")).map_err(|e| e.to_string())?;

    Ok(json!({
        "projectName": project,
        "topEntity": top,
        "device": device,
        "projectDir": project_dir.to_string_lossy(),
        "qpfPath": qpf_path.to_string_lossy(),
        "qsfPath": qsf_path.to_string_lossy(),
        "files": written,
    }))
}

// ---------------------------------------------------------------------------
// Output parsing
// ---------------------------------------------------------------------------

/// Parse one Quartus output line into severity / id / message / location.
pub fn parse_quartus_line(raw: &str) -> Value {
    let line = raw.trim_end_matches(['\r', '\n']);
    let msg_re = Regex::new(r"(?i)^\s*(Critical Warning|Error|Warning|Extra Info|Info)\s*(?:\((\d+)\))?\s*:\s*(.+)$").unwrap();
    let (severity, id, text) = match msg_re.captures(line) {
        Some(caps) => {
            let kind = caps[1].to_ascii_lowercase();
            let severity = match kind.as_str() {
                "error" => "error",
                "critical warning" => "critical_warning",
                "warning" => "warning",
                _ => "info",
            };
            (severity, caps.get(2).map(|m| m.as_str()).unwrap_or("").to_owned(), caps[3].trim().to_owned())
        }
        None => {
            let text = line.trim().to_owned();
            let low = text.to_ascii_lowercase();
            let severity = if low.starts_with("error:") || low.contains("error (") {
                "error"
            } else if low.contains("critical warning") {
                "critical_warning"
            } else if low.starts_with("warning:") {
                "warning"
            } else {
                "info"
            };
            (severity, String::new(), text)
        }
    };
    let at_re = Regex::new(r"(?i)\bat\s+([^\s():]+(?:\.(?:vhd|vhdl|v|sv|qsf|sdc)))\s*\((\d+)(?:,\s*(\d+))?\)").unwrap();
    let colon_re = Regex::new(r"(?i)\b([^\s():]+(?:\.(?:vhd|vhdl|v|sv|qsf|sdc))):(\d+)(?::(\d+))?").unwrap();
    let (file, line_no, col_no) = if let Some(caps) = at_re.captures(&text) {
        (
            Some(Path::new(&caps[1]).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
            caps[2].parse::<u32>().ok(),
            caps.get(3).and_then(|m| m.as_str().parse().ok()).or(Some(1)),
        )
    } else if let Some(caps) = colon_re.captures(&text) {
        (
            Some(Path::new(&caps[1]).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
            caps[2].parse::<u32>().ok(),
            caps.get(3).and_then(|m| m.as_str().parse().ok()).or(Some(1)),
        )
    } else {
        (None, None, None)
    };
    json!({
        "severity": severity, "id": id, "message": text, "raw": line,
        "file": file, "line": line_no, "column": col_no,
    })
}

/// Resource summary from a Quartus compilation report (best effort).
pub fn parse_compilation_report(project_dir: &Path, project_name: &str) -> Value {
    let report = project_dir
        .join("output_files")
        .join(format!("{project_name}.map.rpt"));
    let text = std::fs::read_to_string(&report).unwrap_or_default();
    let mut out = serde_json::Map::new();
    let le = Regex::new(r"(?i)Total logic elements\s*:\s*([\d,]+)").unwrap();
    if let Some(caps) = le.captures(&text) {
        out.insert("logicElements".into(), json!(caps[1].replace(',', "").parse::<u64>().unwrap_or(0)));
    }
    let m9k = Regex::new(r"(?i)Total memory bits\s*:\s*([\d,]+)").unwrap();
    if let Some(caps) = m9k.captures(&text) {
        out.insert("memoryBits".into(), json!(caps[1].replace(',', "").parse::<u64>().unwrap_or(0)));
    }
    let fmax = Regex::new(r"(?i);\s*([\d.]+)\s*MHz\s*;").unwrap();
    if let Some(caps) = fmax.captures(&text) {
        out.insert("fmaxMHz".into(), json!(caps[1].parse::<f64>().unwrap_or(0.0)));
    }
    Value::Object(out)
}

// ---------------------------------------------------------------------------
// Compilation
// ---------------------------------------------------------------------------

const STAGES: &[(&str, &str, &str)] = &[
    ("analysis", "Analysis & Synthesis", "quartus_map"),
    ("fitter", "Fitter (Place & Route)", "quartus_fit"),
    ("assembler", "Assembler", "quartus_asm"),
    ("timing", "Timing Analysis", "quartus_sta"),
    ("eda", "EDA Netlist Writer", "quartus_eda"),
];

fn stage_args(stage: &str, exe: &str, project: &str) -> Vec<String> {
    match stage {
        "analysis" => vec![exe.into(), "--read_settings_files=on".into(), "--write_settings_files=off".into(), project.into(), "-c".into(), project.into()],
        "fitter" | "assembler" => vec![exe.into(), "--read_settings_files=off".into(), "--write_settings_files=off".into(), project.into(), "-c".into(), project.into()],
        "timing" => vec![exe.into(), project.into(), "-c".into(), project.into()],
        "eda" => vec![exe.into(), "--read_settings_files=on".into(), "--write_settings_files=off".into(), project.into(), "-c".into(), project.into()],
        _ => vec![exe.into(), project.into()],
    }
}

/// Run the Quartus compile flow (or one stage) and return a structured result.
pub async fn run_quartus_compile(
    quartus_bin: &str,
    project_dir: &Path,
    project_name: &str,
    stage: Option<&str>,
) -> Value {
    let info = probe_quartus(Some(quartus_bin));
    if info["valid"] != true {
        let error = info["error"].as_str().unwrap_or("Quartus not available").to_owned();
        return json!({
            "ok": false, "cancelled": false, "missingQuartus": true, "error": error,
            "quartus": info,
            "errors": [{"severity": "error", "id": "", "message": error}],
            "warnings": [],
            "counts": {"error": 1, "critical_warning": 0, "warning": 0, "info": 0},
        });
    }
    let project = sanitize_project_name(project_name);
    let binaries = info["binaries"].clone();
    let selected: Vec<&(&str, &str, &str)> = match stage {
        Some(id) => STAGES.iter().filter(|(sid, _, _)| *sid == id).collect(),
        None => STAGES.iter().collect(),
    };
    let mut counts = json!({"error": 0, "critical_warning": 0, "warning": 0, "info": 0});
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut stages_out = Vec::new();
    let mut ok = true;
    for (id, label, exe_stem) in selected {
        let Some(exe) = binaries.get(exe_stem).and_then(Value::as_str) else {
            let message = format!("{exe_stem} not found in Quartus bin directory");
            errors.push(json!({"severity": "error", "id": "", "message": message}));
            ok = false;
            break;
        };
        let args = stage_args(id, exe, &project);
        let spec = ProcessSpec::new(PathBuf::from(&args[0]))
            .args(args[1..].to_vec())
            .cwd(project_dir.to_path_buf())
            .timeout(std::time::Duration::from_secs(300));
        let output = match run_process(spec).await {
            Ok(out) => out,
            Err(err) => {
                let message = format!("{id} failed: {err}");
                errors.push(json!({"severity": "error", "id": "", "message": message}));
                ok = false;
                break;
            }
        };
        let logs = format!("{}\n{}", output.stdout, output.stderr);
        for line in logs.lines() {
            let parsed = parse_quartus_line(line);
            match parsed["severity"].as_str().unwrap_or("info") {
                "error" => errors.push(parsed),
                "critical_warning" | "warning" => warnings.push(parsed),
                _ => {}
            }
        }
        let stage_ok = output.success();
        stages_out.push(json!({"id": id, "label": label, "ok": stage_ok, "returncode": output.exit_code}));
        if !stage_ok {
            ok = false;
            break;
        }
    }
    if let Value::Object(map) = &mut counts {
        map.insert("error".into(), json!(errors.len()));
        map.insert("warning".into(), json!(warnings.len()));
    }
    json!({
        "ok": ok,
        "cancelled": false,
        "stage": stage,
        "stages": stages_out,
        "errors": errors,
        "warnings": warnings,
        "counts": counts,
        "report": parse_compilation_report(project_dir, &project),
    })
}

// ---------------------------------------------------------------------------
// GUI / programmer
// ---------------------------------------------------------------------------

fn probe_gui_exe(quartus_bin: &str, stem: &str) -> Result<PathBuf, String> {
    let info = probe_quartus(Some(quartus_bin));
    if info["valid"] != true {
        return Err(info["error"].as_str().unwrap_or("Quartus not available").to_owned());
    }
    info["binaries"]
        .get(stem)
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| format!("{stem} not found in Quartus bin directory"))
}

fn spawn_detached(exe: &Path, args: &[String], cwd: &Path) -> Result<u32, String> {
    let mut command = std::process::Command::new(exe);
    command.args(args).current_dir(cwd);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS (no CREATE_NO_WINDOW): the GUI must actually show.
        command.creation_flags(0x0000_0008);
    }
    let child = command.spawn().map_err(|e| e.to_string())?;
    Ok(child.id())
}

/// Launch the Quartus GUI on a project `.qpf` (detached).
pub fn launch_quartus_gui(qpf_path: Option<&Path>, quartus_bin: &str) -> Value {
    let exe = match probe_gui_exe(quartus_bin, "quartus") {
        Ok(exe) => exe,
        Err(error) => return json!({"ok": false, "error": error}),
    };
    let mut args = Vec::new();
    let cwd = match qpf_path {
        Some(path) if path.is_file() => {
            args.push(path.to_string_lossy().into_owned());
            path.parent().unwrap_or(Path::new(".")).to_path_buf()
        }
        _ => exe.parent().unwrap_or(Path::new(".")).to_path_buf(),
    };
    match spawn_detached(&exe, &args, &cwd) {
        Ok(pid) => json!({"ok": true, "pid": pid, "exe": exe.to_string_lossy()}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

/// Launch the Quartus Programmer GUI (detached), optionally with a `.sof`.
pub fn launch_quartus_programmer(quartus_bin: &str, sof_path: Option<&Path>) -> Value {
    let exe = match probe_gui_exe(quartus_bin, "quartus_pgmw")
        .or_else(|_| probe_gui_exe(quartus_bin, "quartus_pgm"))
    {
        Ok(exe) => exe,
        Err(error) => return json!({"ok": false, "error": error}),
    };
    let mut args = Vec::new();
    if let Some(sof) = sof_path {
        if sof.is_file() && exe.file_stem().map(|s| s.to_string_lossy().to_ascii_lowercase()) == Some("quartus_pgmw".into()) {
            args.push(sof.to_string_lossy().into_owned());
        }
    }
    let cwd = sof_path
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| exe.parent().unwrap_or(Path::new(".")).to_path_buf());
    match spawn_detached(&exe, &args, &cwd) {
        Ok(pid) => json!({"ok": true, "pid": pid, "exe": exe.to_string_lossy()}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

// ---------------------------------------------------------------------------
// ModelSim netlist simulation
// ---------------------------------------------------------------------------

fn tool_arg<'a>(binaries: &'a Value, stem: &str) -> Option<&'a str> {
    binaries.get(stem).and_then(Value::as_str)
}

/// Compile a Quartus `.vho` netlist under ModelSim and dump a VCD.
pub async fn simulate_vho(
    vho_path: &Path,
    modelsim_path: Option<&str>,
    quartus_bin: Option<&str>,
    duration_ns: f64,
) -> Value {
    if !vho_path.is_file() {
        return json!({"ok": false, "available": false, "error": format!("EDA netlist not found: {}", vho_path.display())});
    }
    let info = probe_modelsim(modelsim_path, quartus_bin);
    if info["valid"] != true {
        return json!({
            "ok": false, "available": false,
            "error": info["error"].as_str().unwrap_or("ModelSim (vsim) is not installed.")
        });
    }
    let binaries = info["binaries"].clone();
    let work_root = vho_path.parent().unwrap_or(Path::new("."));
    let lib_dir = work_root.join("_vsim_work");
    let _ = std::fs::remove_dir_all(&lib_dir);
    let vcd_path = work_root.join("vsim_dump.vcd");
    let _ = std::fs::remove_file(&vcd_path);
    let run = |args: Vec<String>, timeout: u64| {
        let spec = ProcessSpec::new(PathBuf::from(&args[0]))
            .args(args[1..].to_vec())
            .cwd(work_root.to_path_buf())
            .timeout(std::time::Duration::from_secs(timeout));
        run_process(spec)
    };
    let Some(vlib) = tool_arg(&binaries, "vlib") else {
        return json!({"ok": false, "available": true, "engine": "modelsim", "error": "vlib not found"});
    };
    match run(vec![vlib.into(), lib_dir.to_string_lossy().into_owned()], 20).await {
        Ok(out) if out.success() => {}
        Ok(out) => return json!({"ok": false, "available": true, "engine": "modelsim", "error": format!("vlib failed: {}", out.stderr.trim())}),
        Err(e) => return json!({"ok": false, "available": true, "engine": "modelsim", "error": format!("vlib failed: {e}")}),
    }
    if let Some(vmap) = tool_arg(&binaries, "vmap") {
        let _ = run(vec![vmap.into(), "work".into(), lib_dir.to_string_lossy().into_owned()], 15).await;
    }
    let Some(vcom) = tool_arg(&binaries, "vcom") else {
        return json!({"ok": false, "available": true, "engine": "modelsim", "error": "vcom not found"});
    };
    let vho_name = vho_path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    match run(vec![vcom.into(), "-93".into(), "-work".into(), lib_dir.to_string_lossy().into_owned(), vho_name], 45).await {
        Ok(out) if out.success() => {}
        Ok(out) => return json!({"ok": false, "available": true, "engine": "modelsim", "error": format!("vcom failed: {}", format!("{}{}", out.stdout, out.stderr).trim())}),
        Err(e) => return json!({"ok": false, "available": true, "engine": "modelsim", "error": format!("vcom failed: {e}")}),
    }
    let Some(vsim) = tool_arg(&binaries, "vsim") else {
        return json!({"ok": false, "available": true, "engine": "modelsim", "error": "vsim not found"});
    };
    let do_path = work_root.join("_run_vsim.do");
    let run_ps = (duration_ns.max(100.0) * 1000.0) as u64;
    let _ = std::fs::write(
        &do_path,
        format!("vcd file {}\nvcd add /*\nrun {run_ps} ps\nvcd flush\nquit -f\n", vcd_path.file_name().unwrap_or_default().to_string_lossy()),
    );
    let vsim_args = vec![
        vsim.into(), "-c".into(), "-t".into(), "1ps".into(), "-work".into(),
        lib_dir.to_string_lossy().into_owned(), "-do".into(),
        do_path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
    ];
    let vsim_out = match run(vsim_args, 45).await {
        Ok(out) => out,
        Err(e) => return json!({"ok": false, "available": true, "engine": "modelsim", "error": format!("vsim failed: {e}")}),
    };
    if !vsim_out.success() || !vcd_path.is_file() {
        return json!({
            "ok": false, "available": true, "engine": "modelsim",
            "error": format!("vsim failed (rc={:?}): {}", vsim_out.exit_code, format!("{}{}", vsim_out.stdout, vsim_out.stderr).trim()),
        });
    }
    let vcd = std::fs::read_to_string(&vcd_path).unwrap_or_default();
    let parsed = cyclone_core::vcd::parse_vcd(&vcd);
    json!({
        "ok": true,
        "available": true,
        "engine": "modelsim",
        "vcdPath": vcd_path.to_string_lossy(),
        "signals": parsed.as_ref().map(|v| v.signals.len()).unwrap_or(0),
        "durationNs": parsed.as_ref().map(|v| v.duration_ns()).unwrap_or(0.0),
        "vsimOutput": vsim_out.stdout.chars().rev().take(4000).collect::<String>().chars().rev().collect::<String>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_generation_writes_qpf_qsf_and_sources() {
        let dir = std::env::temp_dir().join(format!("cyclone_qproj_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let files = vec![json!({"name": "top.vhd", "content": "entity top is end;"})];
        let result = sync_quartus_project(
            &dir,
            "My Project",
            &files,
            "top",
            "set_location_assignment PIN_87 -to LED[1]",
            "EP4CE6E22C8N",
            "Cyclone IV E",
            20.0,
        )
        .unwrap();
        assert_eq!(result["projectName"], "My_Project");
        assert_eq!(result["device"], "EP4CE6E22C8");
        let qsf = std::fs::read_to_string(result["qsfPath"].as_str().unwrap()).unwrap();
        assert!(qsf.contains("TOP_LEVEL_ENTITY top"));
        assert!(qsf.contains("VHDL_FILE top.vhd"));
        assert!(qsf.contains("PIN_87 -to LED[1]"));
        assert!(std::path::Path::new(result["qpfPath"].as_str().unwrap()).is_file());
        let sdc = std::fs::read_to_string(dir.join("My_Project.sdc")).unwrap();
        assert!(sdc.contains("-period 20.000"), "{sdc}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sdc_clock_period_comes_from_the_board_profile() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut board = cyclone_core::board::BoardRegistry::load(&root)
            .unwrap()
            .default_board()
            .unwrap()
            .clone();
        assert!((sdc_clock_period_ns(&board) - 20.0).abs() < 1e-9, "50 MHz -> 20 ns");
        board.board.clock_hz = Some(100_000_000.0);
        assert!((sdc_clock_period_ns(&board) - 10.0).abs() < 1e-9, "100 MHz -> 10 ns");
    }

    #[test]
    fn quartus_line_parser_extracts_severity_and_location() {
        let parsed = parse_quartus_line("Error (10500): VHDL syntax error at buzzb.vhd(14) near text \";\"");
        assert_eq!(parsed["severity"], "error");
        assert_eq!(parsed["id"], "10500");
        assert_eq!(parsed["file"], "buzzb.vhd");
        assert_eq!(parsed["line"], 14);
        let warning = parse_quartus_line("Warning (18236): Number of processors has not been specified");
        assert_eq!(warning["severity"], "warning");
    }

    #[test]
    fn probes_report_invalid_cleanly_for_missing_paths() {
        let info = probe_quartus(Some("C:/definitely/not/here"));
        assert_eq!(info["valid"], false);
        assert!(info["error"].as_str().unwrap().contains("does not exist"));
        let empty = probe_quartus(None);
        assert_eq!(empty["valid"], false);
        assert!(empty["binaries"].as_object().unwrap().is_empty());
    }

    #[test]
    fn probes_detect_synthetic_bin_directories() {
        let dir = std::env::temp_dir().join(format!("cyclone_qbin_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for stem in ["quartus_sh", "quartus_map", "quartus"] {
            std::fs::write(dir.join(exe_name(stem)), b"").unwrap();
        }
        let info = probe_quartus(Some(&dir.to_string_lossy()));
        assert_eq!(info["valid"], true, "{info}");
        assert!(info["binaries"]["quartus_sh"].is_string());
        let ms = probe_modelsim(Some(&dir.to_string_lossy()), None);
        assert_eq!(ms["valid"], false);
        assert!(ms["error"].as_str().unwrap().contains("vsim"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
