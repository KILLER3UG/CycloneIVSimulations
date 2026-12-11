//! Terminal bridge ported from `backend/terminal.py`.
//!
//! Shells are discovered from the environment (never hardcoded), commands run
//! through [`cyclone_core::process`] with a timeout and bounded output, and the
//! network-terminal guard mirrors the Python backend:
//! `CYCLONE_DISABLE_NETWORK_TERMINAL=1` disables `/ws/terminal` and
//! `/api/terminal/exec`.

use std::path::{Path, PathBuf};

use cyclone_core::process::{find_in_path, run_process, ProcessError, ProcessSpec};
use serde_json::{json, Value};

/// Desktop-IPC mode owns the PTY: the network terminal must be off.
pub fn terminal_disabled() -> bool {
    std::env::var("CYCLONE_DISABLE_NETWORK_TERMINAL").map(|v| v == "1").unwrap_or(false)
}

pub fn ghdl_on_path() -> bool {
    find_in_path("ghdl").is_some()
}

/// The user's default shell: `%COMSPEC%`/`$SHELL`, platform fallback last.
pub fn default_shell() -> String {
    if cfg!(windows) {
        std::env::var("COMSPEC")
            .or_else(|_| std::env::var("SHELL"))
            .unwrap_or_else(|_| "cmd.exe".to_owned())
    } else {
        std::env::var("SHELL")
            .or_else(|_| std::env::var("COMSPEC"))
            .unwrap_or_else(|_| "/bin/sh".to_owned())
    }
}

pub fn find_powershell() -> Option<String> {
    if !cfg!(windows) {
        return find_in_path("pwsh").map(|p| p.to_string_lossy().into_owned());
    }
    find_in_path("pwsh")
        .or_else(|| find_in_path("powershell.exe"))
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| {
            let fallback = PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
            fallback.is_file().then(|| fallback.to_string_lossy().into_owned())
        })
}

pub fn find_git_bash() -> Option<String> {
    if !cfg!(windows) {
        return find_in_path("bash").map(|p| p.to_string_lossy().into_owned());
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Ok(base) = std::env::var(var) {
            candidates.push(PathBuf::from(base).join("Git").join("bin").join("bash.exe"));
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local).join("Programs").join("Git").join("bin").join("bash.exe"));
    }
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

/// Available interactive shells, PowerShell first (the Python default).
pub fn list_available_shells() -> Vec<Value> {
    if !cfg!(windows) {
        let shell = default_shell();
        let label = Path::new(&shell)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or(shell.clone());
        return vec![json!({"id": "default", "label": label, "path": shell, "default": true})];
    }
    let mut shells = Vec::new();
    if let Some(ps) = find_powershell() {
        shells.push(json!({"id": "powershell", "label": "PowerShell", "path": ps, "default": true}));
    }
    let cmd = std::env::var("COMSPEC")
        .ok()
        .or_else(|| find_in_path("cmd.exe").map(|p| p.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "cmd.exe".to_owned());
    shells.push(json!({"id": "cmd", "label": "Command Prompt", "path": cmd, "default": false}));
    if let Some(bash) = find_git_bash() {
        shells.push(json!({"id": "gitbash", "label": "Git Bash", "path": bash, "default": false}));
    }
    shells
}

pub fn resolve_shell(shell_id: Option<&str>) -> String {
    let key = shell_id.unwrap_or("").trim().to_ascii_lowercase();
    if key.is_empty() {
        return if cfg!(windows) {
            find_powershell().unwrap_or_else(default_shell)
        } else {
            default_shell()
        };
    }
    match key.as_str() {
        "powershell" | "pwsh" => find_powershell().unwrap_or_else(default_shell),
        "cmd" => std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_owned()),
        "gitbash" | "git-bash" | "bash" => find_git_bash().unwrap_or_else(default_shell),
        _ => default_shell(),
    }
}

/// Working directory: explicit request, then the workspace/bundle root, then
/// the user's projects directory, then home.
pub fn resolve_cwd(explicit: Option<&str>, root: Option<&Path>, user_data: &Path) -> String {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(explicit) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        candidates.push(PathBuf::from(explicit));
    }
    if let Some(root) = root {
        candidates.push(root.to_path_buf());
    }
    candidates.push(user_data.join("projects"));
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        candidates.push(PathBuf::from(home));
    }
    candidates
        .into_iter()
        .find(|c| c.is_dir())
        .unwrap_or_else(std::env::temp_dir)
        .to_string_lossy()
        .into_owned()
}

/// Run one command in the default shell with a timeout and bounded output.
pub async fn exec_terminal_command(command: &str, cwd: &str, timeout_secs: f64) -> Value {
    let shell = default_shell();
    let args: Vec<String> = if cfg!(windows) {
        vec!["/C".into(), command.to_owned()]
    } else {
        vec!["-c".into(), command.to_owned()]
    };
    let spec = ProcessSpec::new(shell)
        .args(args)
        .cwd(PathBuf::from(cwd))
        .timeout(std::time::Duration::from_secs_f64(timeout_secs.clamp(1.0, 600.0)));
    match run_process(spec).await {
        Ok(out) => json!({
            "ok": out.success(),
            "code": out.exit_code,
            "output": format!("{}{}", out.stdout, out.stderr),
            "stdout": out.stdout,
            "stderr": out.stderr,
            "cwd": cwd,
            "ghdlOnPath": ghdl_on_path(),
        }),
        Err(ProcessError::Timeout(out)) => json!({
            "ok": false, "code": -1, "output": "Command timed out", "timedOut": true,
            "stdout": out.stdout, "stderr": out.stderr, "cwd": cwd,
        }),
        Err(err) => json!({"ok": false, "code": -1, "output": err.to_string(), "cwd": cwd}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shells_are_discovered_and_powershell_is_default() {
        let shells = list_available_shells();
        assert!(!shells.is_empty());
        if cfg!(windows) {
            assert_eq!(shells[0]["id"], "powershell");
            assert!(shells[0]["default"].as_bool().unwrap());
        }
    }

    #[test]
    fn resolve_shell_falls_back_cleanly() {
        assert!(!resolve_shell(Some("nonsense")).is_empty());
        assert!(!resolve_shell(None).is_empty());
    }
}
