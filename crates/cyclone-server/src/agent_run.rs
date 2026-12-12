//! Quiet "---" line tasks: run the CLI agent headless in the project folder.
//!
//! Parity with `backend/agent_bridge.py::run_line_agent`. The editor posts
//! `{dir, file, prompt, request, agent}`; we copy the project sources to a
//! private temp folder, run e.g. `claude -p <prompt> --permission-mode
//! acceptEdits` there, cut the "---" request comment if the agent left it,
//! and return `changes: [{name, before, after}]`. The user's files are not
//! touched: the editor asks "Apply these changes?" and writes them on OK.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};

use crate::workspace::{collect_sources, resolve_root, safe_rel_path, MAX_FILE_BYTES};

pub const AGENT_RUN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MAX_OUTPUT_CHARS: usize = 4000;

/// Find `cmd` on PATH, trying PATHEXT extensions on Windows (`claude.cmd` from npm).
fn which(cmd: &str) -> Option<PathBuf> {
    let p = Path::new(cmd);
    if p.components().count() > 1 {
        return p.is_file().then(|| p.to_path_buf());
    }
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        Vec::new()
    };
    let path = std::env::var_os("PATH").unwrap_or_else(OsString::new);
    for dir in std::env::split_paths(&path) {
        let plain = dir.join(cmd);
        if !cfg!(windows) && plain.is_file() {
            return Some(plain);
        }
        for ext in &exts {
            let cand = dir.join(format!("{cmd}{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Headless arguments (after the program) for a known agent CLI.
pub fn agent_args(agent_command: &str, prompt: &str) -> Vec<String> {
    let name = Path::new(agent_command)
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let p = prompt.to_owned();
    match name.as_str() {
        "claude" => vec!["-p".into(), p, "--permission-mode".into(), "acceptEdits".into()],
        "codex" => vec!["exec".into(), "--full-auto".into(), p],
        "gemini" => vec!["--approval-mode".into(), "auto_edit".into(), "-p".into(), p],
        _ => vec![p],
    }
}

/// `text` with the first line holding `request` cleaned: the comment is cut
/// (code before it kept), a comment-only line removed. None when absent.
pub fn strip_request_comment(text: &str, request: &str) -> Option<String> {
    let req = request.trim();
    if req.is_empty() {
        return None;
    }
    let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    for i in 0..lines.len() {
        let raw = &lines[i];
        let (body, cr) = match raw.strip_suffix('\r') {
            Some(b) => (b, "\r"),
            None => (raw.as_str(), ""),
        };
        let Some(at) = body.find(req) else { continue };
        let code = body[..at].trim_end();
        if code.is_empty() {
            lines.remove(i);
        } else {
            lines[i] = format!("{code}{cr}");
        }
        return Some(lines.join("\n"));
    }
    None
}

fn tail_chars(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max { s.to_owned() } else { s.chars().skip(n - max).collect() }
}

const GUIDE_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

/// Project sources (+ .qsf etc.) by posix relative path.
fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    for (rel, path) in collect_sources(root, 3) {
        let small = std::fs::metadata(&path).map(|m| m.len() <= MAX_FILE_BYTES).unwrap_or(false);
        if let (true, Ok(bytes)) = (small, std::fs::read(&path)) {
            out.insert(rel, bytes);
        }
    }
    out
}

/// A temp folder removed on drop.
struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_temp_dir() -> Result<TempDir, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("cyclone-agent-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("Cannot create temp folder: {e}"))?;
    Ok(TempDir(dir))
}

pub async fn run_line_agent(
    dir: &str,
    file: &str,
    prompt: &str,
    request: &str,
    agent_command: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let root = resolve_root(dir)?;
    let path = safe_rel_path(&root, file)?;
    if !path.is_file() {
        return Err(format!("Not a file in the project: {file}"));
    }
    if prompt.trim().is_empty() {
        return Err("Empty agent prompt".into());
    }
    let rel_file = file.replace('\\', "/");
    let before = snapshot(&root);
    let work = make_temp_dir()?;
    for (rel, bytes) in &before {
        let dst = work.0.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("Cannot copy project: {e}"))?;
        }
        std::fs::write(&dst, bytes).map_err(|e| format!("Cannot copy project: {e}"))?;
    }
    for guide in GUIDE_FILES {
        if root.join(guide).is_file() {
            let _ = std::fs::copy(root.join(guide), work.0.join(guide));
        }
    }
    let mut result = run_agent(&work.0, &work.0.join(&rel_file), prompt, request, agent_command, timeout).await?;
    let mut changes = Vec::new();
    if result["ok"] == json!(true) {
        for (rel, bytes) in snapshot(&work.0) {
            let old = before.get(&rel);
            if old != Some(&bytes) {
                changes.push(json!({
                    "name": rel,
                    "before": old.map(|b| String::from_utf8_lossy(b).into_owned()),
                    "after": String::from_utf8_lossy(&bytes).into_owned(),
                }));
            }
        }
    }
    result["changes"] = Value::Array(changes);
    Ok(result)
}

async fn run_agent(
    cwd: &Path,
    path: &Path,
    prompt: &str,
    request: &str,
    agent_command: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let cmd = if agent_command.trim().is_empty() { "claude" } else { agent_command.trim() };
    let Some(program) = which(cmd) else {
        return Ok(json!({"ok": false, "exitCode": null,
            "output": format!("Agent command not found: {cmd} (set it with 'Set Agent Command...')")}));
    };
    let mut command = tokio::process::Command::new(&program);
    command
        .args(agent_args(cmd, prompt))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flash from the GUI app
    let child = command.spawn().map_err(|e| format!("Cannot start {}: {e}", program.display()))?;
    let out = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(res) => res.map_err(|e| format!("Agent failed: {e}"))?,
        Err(_) => {
            return Ok(json!({"ok": false, "exitCode": null,
                "output": format!("Agent took longer than {} minutes and was stopped.", timeout.as_secs() / 60)}));
        }
    };
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    let output = tail_chars(if stdout.is_empty() { &stderr } else { &stdout }, MAX_OUTPUT_CHARS);
    let ok = out.status.success();
    if ok && path.is_file() {
        // The agent may have left the request comment in place: tidy it up.
        if let Ok(bytes) = std::fs::read(path) {
            let current = String::from_utf8_lossy(&bytes).into_owned();
            if let Some(cleaned) = strip_request_comment(&current, request) {
                if cleaned != current {
                    let _ = std::fs::write(path, cleaned);
                }
            }
        }
    }
    Ok(json!({"ok": ok, "exitCode": out.status.code(), "output": output}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_for_known_clis() {
        assert_eq!(agent_args("claude", "x"), ["-p", "x", "--permission-mode", "acceptEdits"]);
        assert_eq!(agent_args("C:/bin/codex.cmd", "x"), ["exec", "--full-auto", "x"]);
        assert_eq!(agent_args("mine", "x"), ["x"]);
    }

    #[test]
    fn strip_matches_python() {
        assert_eq!(
            strip_request_comment("a;\r\nled <= x; --- fix\r\nend;\r\n", "--- fix").as_deref(),
            Some("a;\r\nled <= x;\r\nend;\r\n")
        );
        assert_eq!(strip_request_comment("a;\n  --- fix\nend;\n", "--- fix").as_deref(), Some("a;\nend;\n"));
        assert_eq!(strip_request_comment("a;\n", "--- fix"), None);
        assert_eq!(strip_request_comment("a;\n", " "), None);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn runs_on_a_copy_and_reports_changes() {
        let base = make_temp_dir().unwrap();
        let proj = base.0.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("top.vhd"), "led <= x; --- fix\n").unwrap();
        // Stand-in agent: rewrites top.vhd and adds a file, in its cwd.
        let agent = base.0.join("fake-agent.cmd");
        std::fs::write(&agent, "@echo off\r\n(echo led ^<= not x; --- fix)> top.vhd\r\n(echo -- new)> extra.vhd\r\necho done\r\n").unwrap();
        let out = run_line_agent(
            proj.to_str().unwrap(), "top.vhd", "prompt", "--- fix", agent.to_str().unwrap(), Duration::from_secs(60),
        )
        .await
        .unwrap();
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(std::fs::read_to_string(proj.join("top.vhd")).unwrap(), "led <= x; --- fix\n");
        assert!(!proj.join("extra.vhd").exists());
        let changes = out["changes"].as_array().unwrap();
        let names: Vec<&str> = changes.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["extra.vhd", "top.vhd"]);
        assert_eq!(changes[0]["before"], Value::Null);
        assert_eq!(changes[1]["after"].as_str().unwrap().trim_end(), "led <= not x;");
    }
}
