use std::collections::BTreeSet;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use cyclone_core::board::BoardRegistry;
use cyclone_core::elaboration::{elaborate, ElaborationOptions};
use cyclone_core::process::detect_toolchains;
use cyclone_core::live_session::{LiveConfig, LiveSession};
use cyclone_core::pin_assigner::{
    apply_to_qsf, auto_assign, read_all_qsf_assignments, PinAssignOptions,
};
use cyclone_core::sim_batch::{simulate, SimulationRequest, SourceFile, Stimulus, ToolPaths};
use cyclone_server::{
    board_summaries, parse_generic_overrides, qsf_report, read_hdl_dir, router, AppState,
};
use serde_json::{json, Value};

#[derive(Parser, Debug)]
#[command(name = "cyclone-server", version, about = "Rust core/server for Cyclone IV Studio")]
struct Cli {
    /// Repository root containing board/board.json (or a folder above it).
    #[arg(long, global = true, default_value = ".")]
    root: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run the axum HTTP server.
    Serve {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 0)]
        port: u16,
        #[arg(long)]
        board: Option<String>,
        /// Mutable per-user data directory (settings, imported boards).
        #[arg(long = "user-data-dir")]
        user_data_dir: Option<PathBuf>,
        /// Log filter, e.g. `info` (accepted for Tauri launch compatibility).
        #[arg(long = "log-level", default_value = "info")]
        log_level: String,
    },
    /// Print the discovered board summaries as JSON.
    Boards,
    /// Parse and validate a Quartus .qsf file.
    Qsf {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        board: Option<String>,
        #[arg(long = "known-port")]
        known_ports: Vec<String>,
    },
    /// Elaborate VHDL sources and print entities/top as JSON.
    Elaborate {
        #[arg(long = "file", required = true)]
        files: Vec<PathBuf>,
        #[arg(long)]
        top: Option<String>,
        #[arg(long = "generic")]
        generics: Vec<String>,
        #[arg(long)]
        board: Option<String>,
    },
    /// Print detected toolchains as JSON.
    Health,
    /// Run a headless batch simulation (GHDL or Icarus) and print JSON.
    Simulate {
        #[arg(long = "file")]
        files: Vec<PathBuf>,
        #[arg(long)]
        top: Option<String>,
        #[arg(long = "generic")]
        generics: Vec<String>,
        #[arg(long)]
        board: Option<String>,
        #[arg(long)]
        qsf: Option<PathBuf>,
        #[arg(long = "clock-period-ns")]
        clock_period_ns: Option<f64>,
        #[arg(long = "duration-ns")]
        duration_ns: Option<f64>,
        #[arg(long = "strict-pins")]
        strict_pins: bool,
        /// `PORT=KIND:VALUE:PERIOD_CYCLES:PULSE_CYCLES` (e.g. `btn1=constant:0`).
        #[arg(long = "stimulus")]
        stimuli: Vec<String>,
    },
    /// Smart pin assignment for a project folder (safe `only_missing` default).
    Pins {
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        #[arg(long)]
        top: Option<String>,
        #[arg(long)]
        board: Option<String>,
        /// Re-assign nodes that already have a manual lock.
        #[arg(long)]
        force: bool,
        /// Actually write the merged `.qsf` (default: dry run).
        #[arg(long)]
        write: bool,
        /// Print the structured result instead of the human report.
        #[arg(long)]
        json: bool,
    },
    /// Headless live-session smoke test: start, step, print one frame, stop.
    LiveSmoke {
        #[arg(long = "file", required = true)]
        files: Vec<PathBuf>,
        #[arg(long, default_value_t = 1000)]
        cycles: u64,
        #[arg(long)]
        board: Option<String>,
        #[arg(long = "clock-period-ns")]
        clock_period_ns: Option<f64>,
        #[arg(long = "generic")]
        generics: Vec<String>,
    },
}

fn parse_stimuli(items: &[String]) -> Result<Vec<Stimulus>, String> {
    let mut out = Vec::new();
    for item in items {
        let (port, spec) = item
            .split_once('=')
            .ok_or_else(|| format!("stimulus '{item}' must be PORT=KIND:VALUE:PERIOD:PULSE"))?;
        let mut parts = spec.split(':');
        let kind = parts.next().unwrap_or("constant").to_owned();
        let value = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let period_cycles = parts.next().and_then(|v| v.parse().ok()).unwrap_or(1);
        let pulse_cycles = parts.next().and_then(|v| v.parse().ok()).unwrap_or(1);
        out.push(Stimulus {
            port: port.to_owned(),
            kind,
            value,
            values: Vec::new(),
            period_cycles,
            pulse_cycles,
            hold_cycles: pulse_cycles,
        });
    }
    Ok(out)
}

fn registry(root: &std::path::Path) -> Result<BoardRegistry, String> {
    BoardRegistry::load(root).map_err(|e| e.to_string())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Command::Serve { host, port, board, user_data_dir, log_level } => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::new(log_level))
                .try_init();
            let registry = registry(&cli.root)?;
            let tools = detect_toolchains().await;
            let user_data = user_data_dir.unwrap_or_else(cyclone_server::default_user_data_dir);
            let state = AppState::with_root(registry, tools, cli.root.clone())
                .with_user_data(user_data);
            if let Some(board) = board {
                state.set_active(&board).map_err(std::io::Error::other)?;
            }
            let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
            let addr = listener.local_addr()?;
            println!("{}", json!({"ok": true, "url": format!("http://{addr}"), "engine": "rust"}));
            axum::serve(listener, router(state)).await?;
        }
        Command::Boards => {
            let registry = registry(&cli.root)?;
            println!("{}", serde_json::to_string_pretty(&board_summaries(&registry))?);
        }
        Command::Qsf { file, board, known_ports } => {
            let registry = registry(&cli.root)?;
            let profile = match board {
                Some(id) => registry.get(&id).cloned().ok_or_else(|| format!("unknown board '{id}'"))?,
                None => registry.default_board().cloned().ok_or("no board profile")?,
            };
            let text = std::fs::read_to_string(&file)?;
            let known: Option<BTreeSet<String>> = if known_ports.is_empty() {
                None
            } else {
                Some(known_ports.iter().map(|s| s.to_ascii_uppercase()).collect())
            };
            let report = qsf_report(&profile, &text, known.as_ref());
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::Elaborate { files, top, generics, board } => {
            let registry = registry(&cli.root)?;
            let mut sources = Vec::new();
            for file in files {
                let content = std::fs::read_to_string(&file)?;
                sources.push((file.to_string_lossy().to_string(), content));
            }
            let options = ElaborationOptions {
                generics: parse_generic_overrides(&generics)?,
                top,
                board: match board {
                    Some(id) => Some(registry.get(&id).cloned().ok_or_else(|| format!("unknown board '{id}'"))?),
                    None => registry.default_board().cloned(),
                },
            };
            let result = elaborate(&sources, &options);
            let value = json!({
                "ok": result.diagnostics.is_empty(),
                "entities": result.entities,
                "top": result.top,
                "warnings": result.warnings,
                "diagnostics": result.diagnostics,
            });
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
        Command::Health => {
            let tools = detect_toolchains().await;
            let value: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "available": t.available(),
                        "path": t.path.as_ref().map(|p| p.to_string_lossy().to_string()),
                        "version": t.version,
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&Value::Array(value))?);
        }
        Command::Simulate {
            files,
            top,
            generics,
            board,
            qsf,
            clock_period_ns,
            duration_ns,
            strict_pins,
            stimuli,
        } => {
            let registry = registry(&cli.root)?;
            let profile = match board {
                Some(id) => registry.get(&id).cloned().ok_or_else(|| format!("unknown board '{id}'"))?,
                None => registry.default_board().cloned().ok_or("no board profile")?,
            };
            let mut sources = Vec::new();
            for file in files {
                let content = std::fs::read_to_string(&file)?;
                sources.push(SourceFile { name: file.to_string_lossy().to_string(), content });
            }
            let request = SimulationRequest {
                files: sources,
                top,
                generics: parse_generic_overrides(&generics)?,
                qsf: match qsf {
                    Some(path) => Some(std::fs::read_to_string(path)?),
                    None => None,
                },
                clock_period_ns,
                duration_ns,
                strict_pins,
                stimuli: parse_stimuli(&stimuli)?,
                ..Default::default()
            };
            // Do not probe versions here: `detect_toolchains()` would spawn
            // `quartus_map --version` (and friends) on every headless run.
            let find = |name: &str| cyclone_core::process::find_in_path(name);
            let tools = ToolPaths {
                ghdl: find("ghdl"),
                iverilog: find("iverilog"),
                vvp: find("vvp"),
                models_dir: Some(cli.root.join("board").join("models")),
            };
            let result = simulate(request, &profile, &tools).await;
            let ok = result.ok;
            println!("{}", serde_json::to_string_pretty(&serde_json::to_value(result)?)?);
            if !ok {
                std::process::exit(1);
            }
        }
        Command::Pins { dir, top, board, force, write, json } => {
            let registry = registry(&cli.root)?;
            let profile = match board {
                Some(id) => registry.get(&id).cloned().ok_or_else(|| format!("unknown board '{id}'"))?,
                None => registry.default_board().cloned().ok_or("no board profile")?,
            };
            let sources = read_hdl_dir(&dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
            if sources.is_empty() {
                return Err(format!("no HDL sources found in {}", dir.display()).into());
            }
            let existing = if force { Default::default() } else { read_all_qsf_assignments(&dir) };
            let options = PinAssignOptions { top, only_missing: !force, existing };
            let result = auto_assign(&sources, &profile, &options);
            if write {
                if let Some(top) = &result.top {
                    let path = apply_to_qsf(&dir, &profile, top, &result.assignments, !force)?;
                    eprintln!("wrote {}", path.display());
                }
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                println!("{}", result.report());
            }
            if !result.ok {
                std::process::exit(1);
            }
        }
        Command::LiveSmoke { files, cycles, board, clock_period_ns, generics } => {
            let registry = registry(&cli.root)?;
            let profile = match board {
                Some(id) => registry.get(&id).cloned().ok_or_else(|| format!("unknown board '{id}'"))?,
                None => registry.default_board().cloned().ok_or("no board profile")?,
            };
            let mut sources = Vec::new();
            for file in files {
                let content = std::fs::read_to_string(&file)?;
                sources.push((file.to_string_lossy().to_string(), content));
            }
            let ghdl = cyclone_core::process::find_in_path("ghdl")
                .ok_or("GHDL not found on PATH")?;
            let config = LiveConfig {
                ghdl,
                models_dir: cli.root.join("board").join("models"),
                clock_period_ns,
                generics: parse_generic_overrides(&generics)?,
                ..Default::default()
            };
            let mut session = LiveSession::start(&profile, &sources, &config).await?;
            session.step(cycles).await?;
            let frame = session.next_frame(std::time::Duration::from_secs(30)).await;
            println!("{}", serde_json::to_string_pretty(&frame)?);
            session.close().await;
        }
    }
    Ok(())
}
