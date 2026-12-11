//! Async, deadlock-free live-stepping session around a persistent `ghdl -r`.
//!
//! Reuses the exact batch preparation pipeline ([`crate::elaboration`] +
//! [`crate::board_map`]) and the wrapper generator
//! ([`crate::live_wrapper`]). `stderr` is drained on a background task into a
//! bounded [`ByteRing`]; frames are sequence-tracked with a bounded per-step
//! timeout so a lost frame recovers instead of stalling forever.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, ChildStderr};
use tokio::sync::mpsc;

use crate::board::BoardProfile;
use crate::board_map::map_board;
use crate::elaboration::{detect_clock, detect_reset, elaborate, ElaborationOptions};
use crate::live_wrapper::{build_live_wrapper, LiveWrapper, LiveWrapperOptions};
use crate::process::{run_process, ByteRing, ProcessSpec};

#[derive(Debug)]
pub enum LiveError {
    Build(String),
    Io(String),
    Timeout(String),
    Unsupported(String),
}

impl std::fmt::Display for LiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LiveError::Build(m) => write!(f, "live build failed: {m}"),
            LiveError::Io(m) => write!(f, "live I/O failed: {m}"),
            LiveError::Timeout(m) => write!(f, "live timeout: {m}"),
            LiveError::Unsupported(m) => write!(f, "unsupported: {m}"),
        }
    }
}

impl std::error::Error for LiveError {}

#[derive(Debug, Clone)]
pub struct LiveConfig {
    pub ghdl: PathBuf,
    pub models_dir: PathBuf,
    pub clock_period_ns: Option<f64>,
    pub clock_port: Option<String>,
    pub reset_port: Option<String>,
    pub reset_active_high: Option<bool>,
    pub reset_cycles: Option<u32>,
    pub generics: BTreeMap<String, i64>,
    pub top: Option<String>,
    pub qsf: Option<String>,
    pub strict_pins: bool,
    pub workdir: Option<PathBuf>,
    pub stderr_cap: usize,
    pub step_timeout: Duration,
}

impl Default for LiveConfig {
    fn default() -> Self {
        LiveConfig {
            ghdl: PathBuf::from("ghdl"),
            models_dir: PathBuf::from("board/models"),
            clock_period_ns: None,
            clock_port: None,
            reset_port: None,
            reset_active_high: None,
            reset_cycles: None,
            generics: BTreeMap::new(),
            top: None,
            qsf: None,
            strict_pins: false,
            workdir: None,
            stderr_cap: 64 * 1024,
            step_timeout: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BuzzerFrame {
    pub toggles: u64,
    pub active_cycles: u64,
    pub first_ago_ns: Option<u64>,
    pub last_ago_ns: Option<u64>,
    pub edges: u64,
}

impl BuzzerFrame {
    /// Frequency from exact edge spacing (whole spans only).
    pub fn frequency_hz(&self) -> f64 {
        match (self.first_ago_ns, self.last_ago_ns) {
            (Some(first), Some(last)) if self.edges >= 2 && first > last => {
                (self.edges - 1) as f64 / (2.0 * (first - last) as f64 * 1e-9)
            }
            _ => 0.0,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveFrame {
    pub time_ns: f64,
    pub cycles: u64,
    pub values: BTreeMap<String, String>,
    pub duty: BTreeMap<String, Vec<u32>>,
    pub coin: Vec<u32>,
    pub dig_edges: u32,
    pub inst_seg: Vec<u32>,
    pub buzzer: Option<BuzzerFrame>,
    /// Unblanked-mux bleed per (digit, segment) cell, permille.
    pub ghost: Vec<u32>,
    /// UART TXD transitions `[time_ns, level]` seen inside the frame.
    pub uart_transitions: Vec<(f64, u8)>,
    /// VGA `[line, packed_rgb]` samples.
    pub vga_lines: Vec<(u32, u32)>,
    /// HD44780 bus events `[rs, rw, data]` on E falling edges.
    pub lcd_events: Vec<(u32, u32, u32)>,
    /// GHDL report/diagnostic lines emitted in this frame.
    pub log: Vec<String>,
}

/// Decoded HD44780 state for the UI (two visible rows).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LcdFrame {
    pub lines: Vec<String>,
    pub cursor: usize,
    pub events: u64,
}

/// Incremental HD44780 decoder fed by the wrapper's `L <rs> <rw> <db>` events.
#[derive(Debug, Clone)]
pub struct LcdState {
    ddram: Vec<u8>,
    addr: usize,
    events: u64,
}

impl Default for LcdState {
    fn default() -> Self {
        LcdState { ddram: vec![0x20; 80], addr: 0, events: 0 }
    }
}

impl LcdState {
    /// Apply this frame's events; `None` when there were none.
    pub fn apply(&mut self, events: &[(u32, u32, u32)]) -> Option<LcdFrame> {
        if events.is_empty() {
            return None;
        }
        for (rs, rw, db) in events {
            self.events += 1;
            if *rw != 0 {
                continue; // busy-flag reads do not change state
            }
            let byte = (*db & 0xFF) as u8;
            if *rs == 0 {
                match byte {
                    0x01 => {
                        self.ddram = vec![0x20; 80];
                        self.addr = 0;
                    }
                    0x02 | 0x03 => self.addr = 0,
                    0x80..=0xFF => {
                        let a = (byte - 0x80) as usize;
                        self.addr = if a < 40 || (64..104).contains(&a) {
                            a
                        } else if a >= 104 {
                            0
                        } else {
                            64
                        };
                    }
                    _ => {}
                }
            } else {
                self.ddram[self.addr % 80] = byte;
                self.addr = (self.addr + 1) % 80;
            }
        }
        let row = |base: usize| -> String {
            (0..16)
                .map(|i| {
                    let c = self.ddram[base + i];
                    if (32..127).contains(&c) { c as char } else { ' ' }
                })
                .collect()
        };
        Some(LcdFrame { lines: vec![row(0), row(64)], cursor: self.addr, events: self.events })
    }
}

fn parse_time_ns(text: &str) -> f64 {
    let mut parts = text.split_whitespace();
    match (parts.next(), parts.next()) {
        (Some(sec), Some(ns)) => {
            let sec: f64 = sec.parse().unwrap_or(0.0);
            let ns: f64 = ns.parse().unwrap_or(0.0);
            sec * 1e9 + ns
        }
        (Some(single), None) => single.parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

async fn drain_stderr(mut stderr: ChildStderr, ring: Arc<Mutex<ByteRing>>) {
    let mut buf = [0u8; 4096];
    loop {
        match stderr.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                if let Ok(mut ring) = ring.lock() {
                    ring.extend(&buf[..n]);
                }
            }
            Err(_) => break,
        }
    }
}

async fn read_frames(
    stdout: ChildStdout,
    tx: mpsc::UnboundedSender<LiveFrame>,
    parsed: Arc<AtomicUsize>,
    alive: Arc<AtomicBool>,
) {
    let mut reader = BufReader::new(stdout);
    let mut raw: Vec<u8> = Vec::new();
    let mut frame = LiveFrame::default();
    // Event lines (X/G/L) are emitted DURING the step, i.e. before the frame's
    // own "F" line; buffer them and attach them to the frame that starts next.
    let mut pending_uart: Vec<(f64, u8)> = Vec::new();
    let mut pending_vga: Vec<(u32, u32)> = Vec::new();
    let mut pending_lcd: Vec<(u32, u32, u32)> = Vec::new();
    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw).await {
            Ok(0) => break,
            Err(_) => break,
            Ok(_) => {
                // Non-UTF-8 bytes in GHDL output must never abort frame reading.
                let line = String::from_utf8_lossy(&raw);
                let line = line.trim_end_matches(['\r', '\n']);
                if let Some(rest) = line.strip_prefix("F ") {
                    frame = LiveFrame::default();
                    frame.time_ns = parse_time_ns(rest);
                    frame.uart_transitions = std::mem::take(&mut pending_uart);
                    frame.vga_lines = std::mem::take(&mut pending_vga);
                    frame.lcd_events = std::mem::take(&mut pending_lcd);
                } else if let Some(rest) = line.strip_prefix("N ") {
                    frame.cycles = rest.trim().parse().unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("V ") {
                    if let Some((port, value)) = rest.split_once('=') {
                        frame.values.insert(port.to_owned(), value.to_owned());
                    }
                } else if let Some(rest) = line.strip_prefix("D ") {
                    if let Some((port, values)) = rest.split_once(' ') {
                        frame.duty.insert(
                            port.to_owned(),
                            values.split(',').filter_map(|v| v.parse().ok()).collect(),
                        );
                    }
                } else if let Some(rest) = line.strip_prefix("C ") {
                    frame.coin = rest.split(',').filter_map(|v| v.parse().ok()).collect();
                } else if let Some(rest) = line.strip_prefix("E ") {
                    frame.dig_edges = rest.trim().parse().unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("I ") {
                    frame.inst_seg = rest.split(',').filter_map(|v| v.parse().ok()).collect();
                } else if let Some(rest) = line.strip_prefix("B ") {
                    let parts: Vec<&str> = rest.split_whitespace().collect();
                    let mut bz = BuzzerFrame {
                        toggles: parts.first().and_then(|v| v.parse().ok()).unwrap_or(0),
                        active_cycles: parts.get(1).and_then(|v| v.parse().ok()).unwrap_or(0),
                        ..Default::default()
                    };
                    if parts.len() >= 5 {
                        bz.edges = parts[4].parse().unwrap_or(0);
                        if bz.edges > 0 {
                            bz.first_ago_ns = parts[2].parse().ok();
                            bz.last_ago_ns = parts[3].parse().ok();
                        }
                    }
                    frame.buzzer = Some(bz);
                } else if let Some(rest) = line.strip_prefix("H ") {
                    frame.ghost = rest.split(',').filter_map(|v| v.parse().ok()).collect();
                } else if let Some(rest) = line.strip_prefix("X ") {
                    // "X <sec> <ns> <level>" or legacy "X <time> <level>".
                    let parts: Vec<&str> = rest.split_whitespace().collect();
                    let (time, level) = if parts.len() >= 3 {
                        (
                            parse_time_ns(&format!("{} {}", parts[0], parts[1])),
                            parts[2],
                        )
                    } else if parts.len() == 2 {
                        (parse_time_ns(parts[0]), parts[1])
                    } else {
                        continue;
                    };
                    pending_uart.push((time, if level.trim() == "1" { 1 } else { 0 }));
                } else if let Some(rest) = line.strip_prefix("G ") {
                    let mut parts = rest.split_whitespace();
                    if let (Some(line_no), Some(packed)) = (parts.next(), parts.next()) {
                        pending_vga.push((
                            line_no.parse().unwrap_or(0),
                            packed.parse().unwrap_or(0),
                        ));
                    }
                } else if let Some(rest) = line.strip_prefix("L ") {
                    let values: Vec<u32> = rest.split_whitespace().filter_map(|v| v.parse().ok()).collect();
                    if values.len() == 3 {
                        pending_lcd.push((values[0], values[1], values[2]));
                    }
                } else if line.trim() == "END" {
                    parsed.fetch_add(1, Ordering::SeqCst);
                    let _ = tx.send(std::mem::take(&mut frame));
                } else if !line.trim().is_empty() {
                    // GHDL diagnostics / report lines.
                    frame.log.push(line.to_owned());
                }
            }
        }
    }
    alive.store(false, Ordering::SeqCst);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pace {
    Single,
    Hz1,
    Hz100,
    Hz10k,
    Max,
}

impl Pace {
    pub fn parse(value: &str) -> Option<Pace> {
        match value.to_ascii_lowercase().as_str() {
            "single" => Some(Pace::Single),
            "1hz" | "1" => Some(Pace::Hz1),
            "100hz" | "100" => Some(Pace::Hz100),
            "10khz" | "10000" => Some(Pace::Hz10k),
            "max" | "live" => Some(Pace::Max),
            _ => None,
        }
    }

    pub fn hz(self) -> Option<f64> {
        match self {
            Pace::Single => None,
            Pace::Hz1 => Some(1.0),
            Pace::Hz100 => Some(100.0),
            Pace::Hz10k => Some(10_000.0),
            Pace::Max => None,
        }
    }
}

/// Adaptive frame budget shared by the server pacing loop.
#[derive(Debug, Clone)]
pub struct Pacer {
    pub pace: Pace,
    pub clock_period_ns: f64,
    pub adaptive_cycles: u64,
    pub frame_target_s: f64,
}

impl Pacer {
    pub fn new(clock_period_ns: f64) -> Self {
        Pacer {
            pace: Pace::Max,
            clock_period_ns: clock_period_ns.max(1e-3),
            adaptive_cycles: 16_000,
            frame_target_s: 0.033,
        }
    }

    pub fn cycles_for_tick(&self, wall_s: f64) -> u64 {
        match self.pace {
            Pace::Single => 0,
            Pace::Max => self.adaptive_cycles,
            other => {
                // `hz` is already simulated cycles per second.
                let hz = other.hz().unwrap_or(1.0);
                let cycles = (wall_s * hz).round();
                (cycles as u64).clamp(1, 9_999_999)
            }
        }
    }

    pub fn observe_frame(&mut self, cycles: u64, elapsed: Duration) {
        if self.pace != Pace::Max || cycles == 0 || elapsed.as_secs_f64() < 0.002 {
            return;
        }
        let ratio = (self.frame_target_s / elapsed.as_secs_f64()).clamp(0.5, 1.8);
        self.adaptive_cycles = ((self.adaptive_cycles as f64 * ratio) as u64).clamp(2_000, 600_000);
    }
}

pub struct LiveSession {
    child: Child,
    stdin: Option<ChildStdin>,
    frames: mpsc::UnboundedReceiver<LiveFrame>,
    sent: Arc<AtomicUsize>,
    parsed: Arc<AtomicUsize>,
    alive: Arc<AtomicBool>,
    stderr_ring: Arc<Mutex<ByteRing>>,
    wrapper: LiveWrapper,
    workdir: PathBuf,
    owns_workdir: bool,
    #[cfg(windows)]
    job: Option<crate::process::JobGuard>,
}

impl LiveSession {
    /// Prepare, analyze, elaborate and spawn one live GHDL process.
    pub async fn start(
        board: &BoardProfile,
        sources: &[(String, String)],
        config: &LiveConfig,
    ) -> Result<LiveSession, LiveError> {
        let options = ElaborationOptions {
            generics: config.generics.clone(),
            top: config.top.clone(),
            board: Some(board.clone()),
        };
        let elaborated = elaborate(sources, &options);
        if !elaborated.diagnostics.is_empty() {
            return Err(LiveError::Build(elaborated.diagnostics.join("\n")));
        }
        let top = elaborated
            .top
            .clone()
            .and_then(|t| elaborated.entities.iter().find(|e| e.name == t))
            .or_else(|| elaborated.entities.first())
            .cloned()
            .ok_or_else(|| LiveError::Build("no entity found".into()))?;
        let qsf = config.qsf.as_ref().map(|t| crate::qsf::parse_qsf_text(t));
        let map = map_board(&top, qsf.as_ref(), board, config.strict_pins);
        let clock = config
            .clock_port
            .clone()
            .or_else(|| map.clock.clone())
            .or_else(|| detect_clock(&top).map(|p| p.name.clone()));
        let reset_info = detect_reset(&top, Some(board));
        let reset = config
            .reset_port
            .clone()
            .or_else(|| map.reset.clone())
            .or_else(|| reset_info.as_ref().map(|(p, _)| p.name.clone()));
        // The design's own polarity wins when the port was detected in the
        // HDL; the board polarity applies only when the port is the board key.
        let detected_active_high = match (&reset, &reset_info) {
            (Some(port), Some((detected, active_high))) if port.eq_ignore_ascii_case(&detected.name) => Some(*active_high),
            _ => None,
        };
        let reset_active_high = config
            .reset_active_high
            .or(detected_active_high)
            .unwrap_or_else(|| !board.reset_active_low());
        let reset_cycles = config
            .reset_cycles
            .unwrap_or(if clock.is_some() { 2 } else { 0 });
        let clock_period = config
            .clock_period_ns
            .or_else(|| board.clock_hz().map(|hz| 1e9 / hz))
            .ok_or_else(|| LiveError::Build("board profile has no clockHz".into()))?;
        let needs_altpll = sources.iter().any(|(_, c)| c.to_ascii_lowercase().contains("altpll"));
        let wrapper = build_live_wrapper(
            &top,
            board,
            &map,
            &LiveWrapperOptions {
                generics: config.generics.clone(),
                clock_port: clock.clone(),
                clock_period_ns: clock_period,
                reset_port: reset.clone(),
                reset_active_high,
                reset_cycles,
                needs_altpll,
            },
        )
        .map_err(LiveError::Build)?;

        static NEXT_WORKDIR: AtomicUsize = AtomicUsize::new(0);
        let owns_workdir = config.workdir.is_none();
        let workdir = config.workdir.clone().unwrap_or_else(|| {
            std::env::temp_dir().join(format!(
                "cyclone_live_{}_{}",
                std::process::id(),
                NEXT_WORKDIR.fetch_add(1, Ordering::SeqCst)
            ))
        });
        std::fs::create_dir_all(&workdir).map_err(|e| LiveError::Io(e.to_string()))?;
        let work = workdir.join("wk");
        std::fs::create_dir_all(&work).map_err(|e| LiveError::Io(e.to_string()))?;

        let mut design_paths: Vec<PathBuf> = Vec::new();
        for model in &wrapper.models {
            let src = config.models_dir.join(format!("{model}.vhd"));
            if src.is_file() {
                let dst = workdir.join(format!("model_{model}.vhd"));
                std::fs::copy(&src, &dst).map_err(|e| LiveError::Io(e.to_string()))?;
                design_paths.push(dst);
            }
        }
        for (idx, (name, content)) in sources.iter().enumerate() {
            let dst = workdir.join(format!("{idx}_{}", Path::new(name).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "design.vhd".into())));
            std::fs::write(&dst, content).map_err(|e| LiveError::Io(e.to_string()))?;
            design_paths.push(dst);
        }
        let wrapper_path = workdir.join("live_wrapper.vhd");
        std::fs::write(&wrapper_path, &wrapper.vhdl).map_err(|e| LiveError::Io(e.to_string()))?;

        let synopsys = sources.iter().any(|(_, c)| {
            let lower = c.to_ascii_lowercase();
            lower.contains("ieee.std_logic_arith") || lower.contains("ieee.std_logic_unsigned") || lower.contains("ieee.std_logic_signed")
        });
        let mut base: Vec<String> = vec!["--std=08".into()];
        if synopsys {
            base.push("-fsynopsys".into());
        }

        // Content-addressed design (sources + models) analysis cache. The
        // wrapper is always re-analyzed; changing generics/pins only touches it.
        let cache_root = std::env::temp_dir().join("cyclone_rust_live_cache");
        let mut hasher = sha2::Sha256::new();
        use sha2::Digest;
        hasher.update(config.ghdl.to_string_lossy().as_bytes());
        for flag in &base {
            hasher.update(flag.as_bytes());
        }
        for path in &design_paths {
            if let Ok(content) = std::fs::read(path) {
                hasher.update(&content);
            }
        }
        let key: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let cache_entry = cache_root.join(&key);
        let mut cache_hit = false;
        if cache_entry.join("work-obj08.cf").is_file() && copy_dir(&cache_entry, &work).is_ok() {
            crate::sim_batch::rewrite_library_paths(&work.join("work-obj08.cf"), &workdir);
            cache_hit = true;
        }
        if !cache_hit {
            let mut args: Vec<String> = vec!["-a".into()];
            args.extend(base.clone());
            args.push(format!("--workdir={}", work.display()));
            args.extend(design_paths.iter().map(|p| p.display().to_string()));
            let spec = ProcessSpec::new(config.ghdl.clone())
                .args(args)
                .cwd(workdir.clone())
                .timeout(Duration::from_secs(300));
            match run_process(spec).await {
                Ok(out) if !out.success() => {
                    return Err(LiveError::Build(format!("ghdl -a failed:\n{}\n{}", out.stdout, out.stderr)));
                }
                Err(e) => return Err(LiveError::Build(format!("ghdl -a failed: {e}"))),
                Ok(_) => {}
            }
            let _ = std::fs::create_dir_all(&cache_entry);
            let _ = copy_dir(&work, &cache_entry);
        }
        // Analyze the (small) wrapper against the cached design.
        let mut args: Vec<String> = vec!["-a".into()];
        args.extend(base.clone());
        args.push(format!("--workdir={}", work.display()));
        args.push(wrapper_path.display().to_string());
        let spec = ProcessSpec::new(config.ghdl.clone())
            .args(args)
            .cwd(workdir.clone())
            .timeout(Duration::from_secs(300));
        match run_process(spec).await {
            Ok(out) if !out.success() => {
                return Err(LiveError::Build(format!("ghdl -a (wrapper) failed:\n{}\n{}", out.stdout, out.stderr)));
            }
            Err(e) => return Err(LiveError::Build(format!("ghdl -a (wrapper) failed: {e}"))),
            Ok(_) => {}
        }
        let mut args: Vec<String> = vec!["-e".into()];
        args.extend(base.clone());
        args.push(format!("--workdir={}", work.display()));
        args.push(format!("live_{}", wrapper.entity.to_ascii_lowercase()));
        let spec = ProcessSpec::new(config.ghdl.clone())
            .args(args)
            .cwd(workdir.clone())
            .timeout(Duration::from_secs(300));
        match run_process(spec).await {
            Ok(out) if !out.success() => {
                return Err(LiveError::Build(format!("ghdl -e failed:\n{}\n{}", out.stdout, out.stderr)));
            }
            Err(e) => return Err(LiveError::Build(format!("ghdl -e failed: {e}"))),
            Ok(_) => {}
        }

        let mut command = tokio::process::Command::new(&config.ghdl);
        command
            .arg("-r")
            .args(&base)
            .arg(format!("--workdir={}", work.display()))
            .arg(format!("live_{}", wrapper.entity.to_ascii_lowercase()))
            .current_dir(&workdir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = command.spawn().map_err(|e| LiveError::Io(e.to_string()))?;

        #[cfg(windows)]
        let job = crate::process::JobGuard::new();
        #[cfg(windows)]
        if let Some(job) = &job {
            job.assign(&child);
        }

        let stdin = child.stdin.take();
        let stdout: ChildStdout = child.stdout.take().ok_or_else(|| LiveError::Io("no stdout".into()))?;
        let stderr: ChildStderr = child.stderr.take().ok_or_else(|| LiveError::Io("no stderr".into()))?;
        let stderr_ring = Arc::new(Mutex::new(ByteRing::new(config.stderr_cap)));
        let ring = stderr_ring.clone();
        tokio::spawn(drain_stderr(stderr, ring));
        let (tx, frames) = mpsc::unbounded_channel();
        let parsed = Arc::new(AtomicUsize::new(0));
        let alive = Arc::new(AtomicBool::new(true));
        tokio::spawn(read_frames(stdout, tx, parsed.clone(), alive.clone()));

        Ok(LiveSession {
            child,
            stdin,
            frames,
            sent: Arc::new(AtomicUsize::new(0)),
            parsed,
            alive,
            stderr_ring,
            wrapper,
            workdir,
            owns_workdir,
            #[cfg(windows)]
            job,
        })
    }

    pub fn wrapper(&self) -> &LiveWrapper {
        &self.wrapper
    }

    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn pending_frames(&self) -> usize {
        self.sent.load(Ordering::SeqCst).saturating_sub(self.parsed.load(Ordering::SeqCst))
    }

    pub fn stderr_text(&self) -> String {
        self.stderr_ring.lock().map(|r| r.to_string_lossy()).unwrap_or_default()
    }

    async fn send(&mut self, command: &str) -> Result<(), LiveError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(LiveError::Io("stdin closed".into()));
        };
        stdin
            .write_all(format!("{command}\n").as_bytes())
            .await
            .map_err(|e| LiveError::Io(e.to_string()))?;
        stdin.flush().await.map_err(|e| LiveError::Io(e.to_string()))?;
        Ok(())
    }

    pub async fn set_input_bit(&mut self, index: u32, bit: u32, value: bool) -> Result<(), LiveError> {
        self.send(&format!("S{index:03}{bit:02}{}", u8::from(value))).await
    }

    pub async fn set_int_input(&mut self, index: u32, value: i64) -> Result<(), LiveError> {
        let sign = u8::from(value < 0);
        let magnitude = value.unsigned_abs() % 100_000_000;
        self.send(&format!("I{index:03}{sign}{magnitude:08}")).await
    }

    /// Inject one 8N1 byte onto the DUT's UART RX pin.
    pub async fn uart_tx(&mut self, byte: u8, baud: u32) -> Result<(), LiveError> {
        let baud = baud.clamp(50, 20_000_000);
        self.send(&format!("U{baud:08}{byte:02X}")).await
    }

    /// Inject one PS/2 scancode frame (device-clocked).
    pub async fn ps2_inject(&mut self, byte: u8) -> Result<(), LiveError> {
        self.send(&format!("P{byte:02X}")).await
    }

    /// Fire one NEC IR frame.
    pub async fn ir_trigger(&mut self, address: u8, command: u8) -> Result<(), LiveError> {
        self.send(&format!("R{address:02X}{command:02X}")).await
    }

    /// Update the live LM75 ambient temperature (integer °C).
    pub async fn set_temperature_c(&mut self, celsius: i32) -> Result<(), LiveError> {
        let sign = u8::from(celsius < 0);
        let magnitude = celsius.unsigned_abs() % 100_000_000;
        self.send(&format!("M{sign}{magnitude:08}")).await
    }

    /// Queue one `T<n>` step; returns the sequence number of that step.
    pub async fn step(&mut self, cycles: u64) -> Result<u64, LiveError> {
        let cycles = cycles.clamp(1, 9_999_999);
        self.send(&format!("T{cycles:07}")).await?;
        let seq = self.sent.fetch_add(1, Ordering::SeqCst) as u64 + 1;
        Ok(seq)
    }

    /// Wait for the next telemetry frame. NON-destructive: a timeout never
    /// changes the pending counter (the caller decides whether to recover).
    pub async fn recv_frame(&mut self, timeout: Duration) -> Option<LiveFrame> {
        tokio::time::timeout(timeout, self.frames.recv()).await.ok().flatten()
    }

    /// Backwards-compatible alias for [`LiveSession::recv_frame`].
    pub async fn next_frame(&mut self, timeout: Duration) -> Option<LiveFrame> {
        self.recv_frame(timeout).await
    }

    pub fn try_next_frame(&mut self) -> Option<LiveFrame> {
        self.frames.try_recv().ok()
    }

    /// Await the next frame with no timeout (for `tokio::select!`; the caller
    /// arms its own watchdog).
    pub async fn recv_frame_wait(&mut self) -> Option<LiveFrame> {
        self.frames.recv().await
    }

    /// Explicit stall recovery, called only when an in-flight step exceeds a
    /// real stall deadline (the server uses 5 seconds).
    pub fn recover_stalled(&mut self) {
        self.sent.store(self.parsed.load(Ordering::SeqCst), Ordering::SeqCst);
    }

    pub async fn close(mut self) {
        let _ = self.send("Q").await;
        self.stdin.take();
        #[cfg(windows)]
        {
            self.job.take();
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        let _ = self.child.kill().await;
        self.alive.store(false, Ordering::SeqCst);
        if self.owns_workdir {
            let _ = std::fs::remove_dir_all(&self.workdir);
        }
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        #[cfg(windows)]
        {
            self.job.take();
        }
        self.alive.store(false, Ordering::SeqCst);
        if self.owns_workdir {
            let _ = std::fs::remove_dir_all(&self.workdir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::BoardRegistry;
    use crate::process::tool_available;
    use std::path::PathBuf;

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn board() -> BoardProfile {
        BoardRegistry::load(&repo_root()).unwrap().default_board().unwrap().clone()
    }

    fn config() -> LiveConfig {
        LiveConfig {
            ghdl: PathBuf::from("ghdl"),
            models_dir: repo_root().join("board/models"),
            clock_period_ns: Some(20.0),
            step_timeout: Duration::from_secs(10),
            ..Default::default()
        }
    }

    const COUNTER: &str = r#"
library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;
entity counter is port(clk: in std_logic; reset: in std_logic; led: out std_logic_vector(7 downto 0)); end;
architecture rtl of counter is signal c: unsigned(7 downto 0) := (others=>'0');
begin process(clk, reset) begin if reset='1' then c <= (others=>'0'); elsif rising_edge(clk) then c <= c + 1; end if; end process; led <= std_logic_vector(c); end;
"#;

    #[test]
    fn pacer_cycle_math() {
        let mut pacer = Pacer::new(20.0);
        pacer.pace = Pace::Hz1;
        assert_eq!(pacer.cycles_for_tick(1.0), 1);
        pacer.pace = Pace::Hz100;
        assert_eq!(pacer.cycles_for_tick(0.1), 10);
        pacer.pace = Pace::Hz10k;
        assert_eq!(pacer.cycles_for_tick(0.01), 100);
        pacer.pace = Pace::Single;
        assert_eq!(pacer.cycles_for_tick(1.0), 0);
    }

    #[tokio::test]
    async fn starts_steps_and_reads_a_frame() {
        if !tool_available("ghdl") {
            return;
        }
        let b = board();
        let mut session = LiveSession::start(&b, &[("counter.vhd".into(), COUNTER.into())], &config())
            .await
            .expect("live start");
        assert!(session.wrapper().outputs.iter().any(|p| p.eq_ignore_ascii_case("led")));
        session.step(1_000).await.unwrap();
        let frame = match session.next_frame(Duration::from_secs(20)).await {
            Some(frame) => frame,
            None => panic!("no frame; alive={} stderr={}", session.alive(), session.stderr_text()),
        };
        assert!(frame.time_ns >= 20_000.0);
        assert!(frame.values.keys().any(|k| k.eq_ignore_ascii_case("led")));
        assert!(frame.duty.keys().any(|k| k.eq_ignore_ascii_case("led")));
        session.close().await;
    }

    #[tokio::test]
    async fn input_toggle_reaches_the_design() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity passthru is port(clk: in std_logic; key: in std_logic; led: out std_logic); end;
architecture rtl of passthru is begin led <= key; end;
"#;
        let b = board();
        let mut session = LiveSession::start(&b, &[("passthru.vhd".into(), src.into())], &config())
            .await
            .expect("live start");
        let key_index = session.wrapper().inputs.iter().position(|p| p == "key").unwrap() as u32;
        session.set_input_bit(key_index, 0, true).await.unwrap();
        session.step(1_000).await.unwrap();
        let frame = session.next_frame(Duration::from_secs(20)).await.expect("frame");
        let duty = frame.duty.get("led").cloned().unwrap_or_default();
        assert_eq!(duty.first().copied(), Some(1000), "LED should be fully high: {frame:?}");
        session.close().await;
    }

    #[tokio::test]
    async fn steps_past_2pow31_ns_without_overflow() {
        if !tool_available("ghdl") {
            return;
        }
        let b = board();
        let mut cfg = config();
        cfg.clock_period_ns = Some(1_000_000.0); // 1 ms per cycle
        let mut session = LiveSession::start(&b, &[("counter.vhd".into(), COUNTER.into())], &cfg)
            .await
            .expect("live start");
        session.step(3_000).await.unwrap(); // 3 s of simulated time
        let frame = session.next_frame(Duration::from_secs(30)).await.expect("frame");
        assert!(frame.time_ns > 2_147_483_647.0, "time {}", frame.time_ns);
        session.close().await;
    }

    #[tokio::test]
    async fn huge_report_burst_does_not_deadlock() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity noisy is port(clk: in std_logic); end;
architecture rtl of noisy is begin
  process begin
    for i in 1 to 2500 loop
      report "this is a deliberately long GHDL report line 0123456789012345678901234567890123456789";
    end loop;
    wait;
  end process;
end;
"#;
        let b = board();
        let mut session = LiveSession::start(&b, &[("noisy.vhd".into(), src.into())], &config())
            .await
            .expect("live start");
        session.step(10).await.unwrap();
        // GHDL 6 writes `report` notes to stdout (measured: 445 KB for this
        // design). If the pipe were not drained the child would block before
        // producing the frame, so receiving it proves the drain.
        let frame = session.next_frame(Duration::from_secs(20)).await;
        assert!(frame.is_some(), "session must survive a >150 KB report burst");
        assert!(session.alive());
        session.close().await;
    }

    #[tokio::test]
    async fn close_exits_process() {
        if !tool_available("ghdl") {
            return;
        }
        let b = board();
        let session = LiveSession::start(&b, &[("counter.vhd".into(), COUNTER.into())], &config())
            .await
            .expect("live start");
        session.close().await;
    }

    #[tokio::test]
    async fn live_sevseg_4tube_produces_coincidence_and_edges() {
        if !tool_available("ghdl") {
            return;
        }
        let src = std::fs::read_to_string(repo_root().join("examples/sevseg_4tube.vhd")).unwrap();
        let b = board();
        let mut session = LiveSession::start(&b, &[("sevseg.vhd".into(), src)], &config())
            .await
            .expect("live start");
        session.step(200_000).await.unwrap();
        let frame = session.recv_frame(Duration::from_secs(30)).await.expect("frame");
        assert!(frame.coin.iter().any(|v| *v > 0), "coin all zero: {:?}", frame.coin);
        assert!(frame.dig_edges > 0, "dig_edges = {}", frame.dig_edges);
        session.close().await;
    }

    #[tokio::test]
    async fn live_buzz1_decodes_audible_frequency() {
        if !tool_available("ghdl") {
            return;
        }
        let src = std::fs::read_to_string(repo_root().join("examples/buzz1.vhd")).unwrap();
        let b = board();
        let mut session = LiveSession::start(&b, &[("buzz1.vhd".into(), src)], &config())
            .await
            .expect("live start");
        let index = session.wrapper().inputs.iter().position(|p| p == "btn1").expect("btn1") as u32;
        session.set_input_bit(index, 0, false).await.unwrap(); // pressed (active-low)
        session.step(100_000).await.unwrap();
        let frame = session.recv_frame(Duration::from_secs(30)).await.expect("frame");
        let bz = frame.buzzer.expect("buzzer telemetry");
        assert!(bz.frequency_hz() > 20.0, "buzzer {bz:?}");
        session.close().await;
    }

    #[tokio::test]
    async fn live_integer_input_positive_and_negative() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity intio is port(clk: in std_logic; x: in integer; y: out integer); end;
architecture rtl of intio is begin y <= x; end;
"#;
        let b = board();
        let mut session = LiveSession::start(&b, &[("intio.vhd".into(), src.into())], &config())
            .await
            .expect("live start");
        session.set_int_input(0, 42).await.unwrap();
        session.step(10).await.unwrap();
        let frame = session.recv_frame(Duration::from_secs(20)).await.expect("frame");
        assert_eq!(frame.values.get("y").map(|v| v.trim()), Some("42"));
        session.set_int_input(0, -17).await.unwrap();
        session.step(10).await.unwrap();
        let frame = session.recv_frame(Duration::from_secs(20)).await.expect("frame");
        assert_eq!(frame.values.get("y").map(|v| v.trim()), Some("-17"));
        session.close().await;
    }

    #[tokio::test]
    async fn live_combinational_design_without_clock() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity comb is port(a: in std_logic; y: out std_logic); end;
architecture rtl of comb is begin y <= not a; end;
"#;
        let b = board();
        let mut session = LiveSession::start(&b, &[("comb.vhd".into(), src.into())], &config())
            .await
            .expect("live start");
        let index = session.wrapper().inputs.iter().position(|p| p == "a").expect("a") as u32;
        session.set_input_bit(index, 0, true).await.unwrap();
        session.step(10).await.unwrap();
        let frame = session.recv_frame(Duration::from_secs(20)).await.expect("frame");
        assert_eq!(frame.values.get("y").map(String::as_str), Some("0"));
        session.set_input_bit(index, 0, false).await.unwrap();
        session.step(10).await.unwrap();
        let frame = session.recv_frame(Duration::from_secs(20)).await.expect("frame");
        assert_eq!(frame.values.get("y").map(String::as_str), Some("1"));
        session.close().await;
    }

    #[tokio::test]
    async fn live_reset_button_clears_counter_and_large_n_permille() {
        if !tool_available("ghdl") {
            return;
        }
        let b = board();
        let src = std::fs::read_to_string(repo_root().join("examples/counter.vhd")).unwrap();
        let mut session = LiveSession::start(&b, &[("counter.vhd".into(), src)], &config())
            .await
            .expect("live start");
        session.step(500).await.unwrap();
        let frame = session.recv_frame(Duration::from_secs(20)).await.expect("frame");
        assert_ne!(frame.values.get("led").map(|v| v.trim()), Some("00000000"));
        let reset = session.wrapper().inputs.iter().position(|p| p == "reset").expect("reset") as u32;
        session.set_input_bit(reset, 0, true).await.unwrap();
        session.step(10).await.unwrap();
        let frame = session.recv_frame(Duration::from_secs(20)).await.expect("frame");
        assert_eq!(frame.values.get("led").map(|v| v.trim()), Some("00000000"));
        session.set_input_bit(reset, 0, false).await.unwrap();
        session.step(500).await.unwrap();
        let frame = session.recv_frame(Duration::from_secs(20)).await.expect("frame");
        assert_ne!(frame.values.get("led").map(|v| v.trim()), Some("00000000"));
        session.close().await;

        // Large n must not overflow the 32-bit permille math.
        let toggle = r#"
library ieee; use ieee.std_logic_1164.all;
entity fast is port(clk: in std_logic; q: out std_logic); end;
architecture rtl of fast is signal s: std_logic := '0';
begin process(clk) begin if rising_edge(clk) then s <= not s; end if; end process; q <= s; end;
"#;
        let mut cfg = config();
        cfg.clock_period_ns = Some(2.0);
        let mut session = LiveSession::start(&b, &[("fast.vhd".into(), toggle.into())], &cfg)
            .await
            .expect("live start");
        session.step(3_000_000).await.unwrap();
        let frame = session.recv_frame(Duration::from_secs(120)).await.expect("large-n frame");
        let duty = frame.duty.get("q").and_then(|v| v.first()).copied().unwrap_or(0);
        assert!(duty <= 1000, "permille overflowed: {duty}");
        session.close().await;
    }

    #[tokio::test]
    async fn altpll_and_generic_override() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity pllgen is generic(N: integer := 4); port(clk: in std_logic; q: out std_logic_vector(N-1 downto 0));
end;
architecture rtl of pllgen is
  component altpll port(inclk0: in std_logic; areset: in std_logic; c0: out std_logic; locked: out std_logic); end component;
  signal c0, locked: std_logic;
begin
  u: altpll port map(inclk0 => clk, areset => '0', c0 => c0, locked => locked);
  q <= (others => c0);
end;
"#;
        let b = board();
        let mut cfg = config();
        cfg.generics.insert("N".into(), 6);
        let mut session = LiveSession::start(&b, &[("pllgen.vhd".into(), src.into())], &cfg)
            .await
            .expect("live start");
        assert!(session.wrapper().models.contains(&"altpll".to_owned()));
        session.step(100).await.unwrap();
        let frame = session.next_frame(Duration::from_secs(20)).await.expect("frame");
        for name in ["c0", "locked"] {
            if let Some(value) = frame.values.get(name) {
                assert!(value == "0" || value == "1", "{name} resolved to {value:?} (contention)");
            }
        }
        session.close().await;
    }

    #[tokio::test]
    async fn live_time_generic_wrapper_compiles() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity tg is generic (HALFPERIOD : time := 5 us);
  port (clk : in std_logic; q : out std_logic);
end;
architecture rtl of tg is begin q <= clk; end;
"#;
        let b = board();
        let mut session = LiveSession::start(&b, &[("tg.vhd".into(), src.into())], &config())
            .await
            .expect("time generic must not break live wrapper analysis");
        session.step(100).await.unwrap();
        let frame = session.next_frame(Duration::from_secs(20)).await.expect("frame");
        assert!(frame.cycles >= 100);
        session.close().await;
    }

    #[tokio::test]
    async fn live_lm75_temperature_update_steps() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity i2c_idle_live is
  port (clk : in std_logic; FPGA_SCL : inout std_logic; FPGA_SDA : inout std_logic; q : out std_logic);
end;
architecture rtl of i2c_idle_live is begin FPGA_SCL <= 'Z'; FPGA_SDA <= 'Z'; q <= clk; end;
"#;
        let b = board();
        let mut session = LiveSession::start(&b, &[("i2c_idle_live.vhd".into(), src.into())], &config())
            .await
            .expect("live start with lm75");
        assert!(session.wrapper().models.contains(&"lm75".to_owned()), "{:?}", session.wrapper().models);
        session.set_temperature_c(30).await.unwrap();
        session.step(200).await.unwrap();
        let frame = session.next_frame(Duration::from_secs(20)).await.expect("frame");
        assert!(frame.time_ns > 0.0);
        session.close().await;
    }

    #[tokio::test]
    async fn live_uart_rx_injection_reaches_the_dut() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;
entity uart_probe is
  port (clk : in std_logic; UART_RXD : in std_logic; COUNT : out std_logic_vector(7 downto 0));
end;
architecture rtl of uart_probe is
  signal prev : std_logic := '1';
  signal c : unsigned(7 downto 0) := (others => '0');
begin
  process (clk) begin
    if rising_edge(clk) then
      if UART_RXD = '0' and prev = '1' then c <= c + 1; end if;
      prev <= UART_RXD;
    end if;
  end process;
  COUNT <= std_logic_vector(c);
end;
"#;
        let b = board();
        let mut session = LiveSession::start(&b, &[("uart_probe.vhd".into(), src.into())], &config())
            .await
            .expect("live start with uart rx");
        session.uart_tx(0x55, 115_200).await.unwrap();
        session.step(500).await.unwrap();
        let frame = session.next_frame(Duration::from_secs(20)).await.expect("frame");
        let count = frame.values.get("COUNT").cloned().unwrap_or_default();
        let edges = i64::from_str_radix(count.trim_matches(|c| !matches!(c, '0' | '1')), 2).unwrap_or(0);
        assert!(edges > 0, "UART RX injection produced no falling edges: {count}");
        session.close().await;
    }

    #[tokio::test]
    async fn live_ps2_and_ir_injection_pulse_the_dut() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;
entity ps2_ir_probe is
  port (clk : in std_logic; PS_CLOCK : in std_logic; PS_DATA : in std_logic; IR : in std_logic;
        PSC : out std_logic_vector(7 downto 0); IRC : out std_logic_vector(7 downto 0));
end;
architecture rtl of ps2_ir_probe is
  signal pc_prev : std_logic := '1';
  signal ir_prev : std_logic := '1';
  signal pc, ic : unsigned(7 downto 0) := (others => '0');
begin
  process (clk) begin
    if rising_edge(clk) then
      if PS_CLOCK = '0' and pc_prev = '1' then pc <= pc + 1; end if;
      pc_prev <= PS_CLOCK;
      if IR = '0' and ir_prev = '1' then ic <= ic + 1; end if;
      ir_prev <= IR;
    end if;
  end process;
  PSC <= std_logic_vector(pc);
  IRC <= std_logic_vector(ic);
end;
"#;
        let b = board();
        let mut cfg = config();
        cfg.clock_period_ns = Some(1_000.0); // fewer clock edges during the 68 ms IR frame
        let mut session = LiveSession::start(&b, &[("ps2_ir_probe.vhd".into(), src.into())], &cfg)
            .await
            .expect("live start with ps2/ir");
        session.ps2_inject(0x5A).await.unwrap();
        session.ir_trigger(0x00, 0x01).await.unwrap();
        session.step(50).await.unwrap();
        let frame = session.next_frame(Duration::from_secs(60)).await.expect("frame");
        for name in ["PSC", "IRC"] {
            let value = frame.values.get(name).cloned().unwrap_or_default();
            let edges = i64::from_str_radix(value.trim_matches(|c| !matches!(c, '0' | '1')), 2).unwrap_or(0);
            assert!(edges > 0, "{name} saw no edges after injection: {value}");
        }
        session.close().await;
    }

    #[tokio::test]
    async fn live_uart_tx_emits_x_transitions_and_decodes_byte() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;
entity uart_sender is port (clk : in std_logic; UART_TXD : out std_logic); end;
architecture rtl of uart_sender is
  constant BIT : integer := 434;                 -- 115200 baud at 50 MHz
  signal frame : std_logic_vector(9 downto 0) := "1010101010"; -- stop, 0x55 LSB-first, start
  signal idx   : integer := 0;
  signal c     : integer := 0;
  signal tx    : std_logic := '1';
begin
  process (clk) begin
    if rising_edge(clk) then
      if c = BIT - 1 then
        c <= 0;
        if idx < 10 then tx <= frame(idx); idx <= idx + 1; end if;
      else
        c <= c + 1;
      end if;
    end if;
  end process;
  UART_TXD <= tx;
end;
"#;
        let b = board();
        let mut session = LiveSession::start(&b, &[("uart_sender.vhd".into(), src.into())], &config())
            .await
            .expect("live start");
        session.step(6_000).await.unwrap();
        let frame = session.recv_frame(Duration::from_secs(30)).await.expect("frame");
        assert!(!frame.uart_transitions.is_empty(), "no X telemetry: {frame:?}");
        let transitions: Vec<crate::decoders::Transition> = frame
            .uart_transitions
            .iter()
            .map(|(t, v)| (*t, if *v == 1 { "1".to_owned() } else { "0".to_owned() }))
            .collect();
        let decoded = crate::decoders::decode_uart(&transitions, 0, true, Some(434.0 * 20.0));
        assert!(decoded.bytes.contains(&0x55), "decoded {:?} from {:?}", decoded.bytes, frame.uart_transitions);
        session.close().await;
    }

    #[tokio::test]
    async fn live_lcd_emits_l_events_and_decodes_text() {
        if !tool_available("ghdl") {
            return;
        }
        let src = r#"
library ieee; use ieee.std_logic_1164.all;
entity lcd_probe is
  port (clk : in std_logic; LCD_RS : out std_logic; LCD_RW : out std_logic;
        LCD_E : out std_logic; LCD_D : out std_logic_vector(7 downto 0));
end;
architecture rtl of lcd_probe is
  signal c : integer := 0;
begin
  process (clk) begin
    if rising_edge(clk) then
      c <= c + 1;
      if c < 5 then
        LCD_RS <= '0'; LCD_RW <= '0'; LCD_D <= (others => '0'); LCD_E <= '0';
      elsif c < 20 then
        LCD_RS <= '1'; LCD_RW <= '0'; LCD_D <= x"41"; LCD_E <= '1';
      elsif c < 40 then
        LCD_RS <= '1'; LCD_RW <= '0'; LCD_D <= x"41"; LCD_E <= '0';
      else
        LCD_RS <= '0'; LCD_RW <= '0'; LCD_D <= (others => '0'); LCD_E <= '0';
      end if;
    end if;
  end process;
end;
"#;
        let b = board();
        let mut session = LiveSession::start(&b, &[("lcd_probe.vhd".into(), src.into())], &config())
            .await
            .expect("live start");
        session.step(200).await.unwrap();
        let frame = session.recv_frame(Duration::from_secs(30)).await.expect("frame");
        assert!(!frame.lcd_events.is_empty(), "no L telemetry: {frame:?}");
        let mut lcd = LcdState::default();
        let decoded = lcd.apply(&frame.lcd_events).expect("L events decoded");
        assert!(decoded.lines[0].contains('A'), "LCD line 0 = {:?}", decoded.lines);
        session.close().await;
    }

    #[tokio::test]
    async fn live_sevseg_ghost_and_uart_rx_idle_high() {
        if !tool_available("ghdl") {
            return;
        }
        // H telemetry on a real multiplexed 7-segment design.
        let src = std::fs::read_to_string(repo_root().join("examples/sevseg_4tube.vhd")).unwrap();
        let b = board();
        let mut session = LiveSession::start(&b, &[("sevseg.vhd".into(), src)], &config())
            .await
            .expect("live start");
        session.step(200_000).await.unwrap();
        let frame = session.recv_frame(Duration::from_secs(30)).await.expect("frame");
        assert!(!frame.ghost.is_empty(), "no H (ghost) telemetry: {frame:?}");
        session.close().await;

        // UART RX idles high so the first start bit is a real falling edge.
        let src = r#"
library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;
entity uart_edge is
  port (clk : in std_logic; UART_RXD : in std_logic; COUNT : out std_logic_vector(7 downto 0));
end;
architecture rtl of uart_edge is
  signal prev : std_logic := '1';
  signal c : unsigned(7 downto 0) := (others => '0');
begin
  process (clk) begin
    if rising_edge(clk) then
      if UART_RXD = '0' and prev = '1' then c <= c + 1; end if;
      prev <= UART_RXD;
    end if;
  end process;
  COUNT <= std_logic_vector(c);
end;
"#;
        let mut session = LiveSession::start(&b, &[("uart_edge.vhd".into(), src.into())], &config())
            .await
            .expect("live start");
        session.step(10).await.unwrap();
        session.recv_frame(Duration::from_secs(30)).await.expect("frame");
        assert!(
            session.wrapper().vhdl.contains("signal p_uart_rxd : std_logic := '1'"),
            "UART RXD signal must idle high"
        );
        session.uart_tx(0x00, 115_200).await.unwrap();
        session.step(600).await.unwrap();
        let frame = session.recv_frame(Duration::from_secs(30)).await.expect("frame");
        let value = frame.values.get("COUNT").cloned().unwrap_or_default();
        let edges = i64::from_str_radix(value.trim_matches(|c| !matches!(c, '0' | '1')), 2).unwrap_or(0);
        assert!(edges > 0, "start bit produced no falling edge: {value}");
        session.close().await;
    }
}
