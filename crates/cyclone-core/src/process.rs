//! Deadlock-free, orphan-proof subprocess execution.
//!
//! Every external toolchain process (`ghdl`, `iverilog`, `vvp`,
//! `quartus_*`) goes through [`run_process`]:
//!
//! * stdout **and** stderr are drained concurrently into bounded ring buffers,
//!   so a large stderr burst can never fill the pipe and block the child;
//! * a hard timeout kills the child;
//! * on Windows the child is placed in a Job Object with
//!   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so the whole process tree dies with
//!   the job handle even if this process crashes.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

/// Default capture cap per stream (bytes). Output beyond it is dropped from
/// the *captured tail* but is still read from the pipe, so the child never
/// blocks.
pub const DEFAULT_OUTPUT_CAP: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct ProcessSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
    pub output_cap: usize,
}

impl ProcessSpec {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        ProcessSpec {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            timeout: Duration::from_secs(60),
            output_cap: DEFAULT_OUTPUT_CAP,
        }
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    pub fn output_cap(mut self, cap: usize) -> Self {
        self.output_cap = cap;
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProcessOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub duration: Duration,
}

impl ProcessOutput {
    pub fn success(&self) -> bool {
        !self.timed_out && self.exit_code == Some(0)
    }
}

#[derive(Debug, Clone)]
pub enum ProcessError {
    Spawn(String),
    Timeout(ProcessOutput),
    Io(String),
}

impl std::fmt::Display for ProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProcessError::Spawn(m) => write!(f, "failed to spawn process: {m}"),
            ProcessError::Timeout(o) => write!(
                f,
                "process timed out after {:?} (stdout {} B, stderr {} B captured)",
                o.duration,
                o.stdout.len(),
                o.stderr.len()
            ),
            ProcessError::Io(m) => write!(f, "process I/O error: {m}"),
        }
    }
}

impl std::error::Error for ProcessError {}

/// Bounded byte ring: keeps the newest bytes up to a cap, so a single huge
/// line (or non-UTF-8 binary output) can never allocate unbounded memory.
#[derive(Debug, Default)]
pub struct ByteRing {
    bytes: VecDeque<u8>,
    cap: usize,
}

impl ByteRing {
    pub fn new(cap: usize) -> Self {
        ByteRing { bytes: VecDeque::new(), cap: cap.max(1) }
    }

    pub fn extend(&mut self, chunk: &[u8]) {
        if chunk.len() >= self.cap {
            self.bytes.clear();
            let start = chunk.len() - self.cap;
            self.bytes.extend(&chunk[start..]);
            return;
        }
        let overflow = (self.bytes.len() + chunk.len()).saturating_sub(self.cap);
        for _ in 0..overflow {
            self.bytes.pop_front();
        }
        self.bytes.extend(chunk);
    }

    pub fn to_string_lossy(&self) -> String {
        let (a, b) = self.bytes.as_slices();
        let mut flat = Vec::with_capacity(self.bytes.len());
        flat.extend_from_slice(a);
        flat.extend_from_slice(b);
        String::from_utf8_lossy(&flat).into_owned()
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

impl std::fmt::Display for ByteRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_string_lossy())
    }
}

async fn drain<R>(reader: Option<R>, cap: usize) -> ByteRing
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut ring = ByteRing::new(cap);
    let Some(mut reader) = reader else { return ring };
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => ring.extend(&buf[..n]),
            Err(_) => break,
        }
    }
    ring
}

/// Await a reader task, but never longer than one second: a grandchild that
/// inherited the pipe handles must not be able to deadlock `run_process`.
async fn finish_task(mut task: tokio::task::JoinHandle<ByteRing>, cap: usize) -> ByteRing {
    match tokio::time::timeout(Duration::from_secs(1), &mut task).await {
        Ok(Ok(ring)) => ring,
        _ => {
            task.abort();
            ByteRing::new(cap)
        }
    }
}

#[cfg(windows)]
pub use job::JobGuard;

#[cfg(windows)]
mod job {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    /// Owns a Job Object configured to kill every member when the handle is
    /// closed (including process crash / forced exit).
    pub struct JobGuard(HANDLE);

    impl JobGuard {
        pub fn new() -> Option<Self> {
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return None;
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    CloseHandle(job);
                    return None;
                }
                Some(JobGuard(job))
            }
        }

        pub fn assign(&self, child: &tokio::process::Child) -> bool {
            let Some(handle) = child.raw_handle() else { return false };
            unsafe { AssignProcessToJobObject(self.0, handle as HANDLE) != 0 }
        }
    }

    // A Job Object handle is a plain kernel handle: moving it between threads
    // is safe. Without this the raw `HANDLE` pointer makes every `run_process`
    // future non-Send, which breaks axum handlers (they require Send futures).
    unsafe impl Send for JobGuard {}

    impl Drop for JobGuard {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Run a process with concurrent output draining, a hard timeout and (on
/// Windows) a kill-on-close Job Object.
pub async fn run_process(spec: ProcessSpec) -> Result<ProcessOutput, ProcessError> {
    let started = Instant::now();
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    for (key, value) in &spec.env {
        command.env(key, value);
    }
    let mut child: Child = command.spawn().map_err(|e| ProcessError::Spawn(format!("{}: {e}", spec.program.display())))?;

    #[cfg(windows)]
    let job = job::JobGuard::new();
    #[cfg(windows)]
    if let Some(job) = &job {
        job.assign(&child);
    }

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let cap = spec.output_cap.max(1024);
    let stdout_task = tokio::spawn(drain(stdout, cap));
    let stderr_task = tokio::spawn(drain(stderr, cap));

    let wait = tokio::time::timeout(spec.timeout, child.wait()).await;
    let (exit_code, timed_out, wait_error) = match wait {
        Ok(Ok(status)) => (status.code(), false, None),
        Ok(Err(e)) => (None, false, Some(e.to_string())),
        Err(_) => (None, true, None),
    };
    if timed_out || wait_error.is_some() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    // Close the Job Object BEFORE waiting for the readers: this kills any
    // surviving grandchild that still holds inherited stdout/stderr handles.
    #[cfg(windows)]
    drop(job);

    let stdout = finish_task(stdout_task, cap).await.to_string_lossy();
    let stderr = finish_task(stderr_task, cap).await.to_string_lossy();
    if let Some(message) = wait_error {
        return Err(ProcessError::Io(message));
    }

    let output = ProcessOutput {
        exit_code,
        stdout,
        stderr,
        timed_out,
        duration: started.elapsed(),
    };
    if timed_out {
        Err(ProcessError::Timeout(output))
    } else {
        Ok(output)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ToolInfo {
    pub name: String,
    pub path: Option<PathBuf>,
    pub version: Option<String>,
}

impl ToolInfo {
    pub fn available(&self) -> bool {
        self.path.is_some()
    }
}

/// Locate an executable on `PATH` (honouring `PATHEXT` on Windows).
pub fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into())
            .split(';')
            .map(|e| e.to_ascii_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };
    let candidate_names: Vec<String> = if cfg!(windows) {
        let mut names = vec![name.to_owned()];
        for ext in &exts {
            names.push(format!("{name}{ext}"));
        }
        names
    } else {
        vec![name.to_owned()]
    };
    for dir in std::env::split_paths(&path) {
        for candidate in &candidate_names {
            let full = dir.join(candidate);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

fn version_args(name: &str) -> &'static [&'static str] {
    match name {
        "ghdl" => &["--version"],
        "iverilog" => &["-V"],
        "vvp" => &["-V"],
        "quartus_map" => &["--version"],
        _ => &["--version"],
    }
}

async fn tool_version(path: &Path, name: &str) -> Option<String> {
    let mut spec = ProcessSpec::new(path.to_path_buf())
        .args(version_args(name).iter().copied())
        .timeout(Duration::from_secs(10))
        .output_cap(8192);
    spec = spec.env("PYTHONUNBUFFERED", "1");
    let output = run_process(spec).await.ok()?;
    let text = if output.stdout.trim().is_empty() { output.stderr } else { output.stdout };
    text.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_owned)
}

/// Discover the external toolchains used by the simulator.
pub async fn detect_toolchains() -> Vec<ToolInfo> {
    let names = ["ghdl", "iverilog", "vvp", "quartus_map"];
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let path = find_in_path(name);
        let version = match &path {
            Some(p) => tool_version(p, name).await,
            None => None,
        };
        out.push(ToolInfo { name: name.to_owned(), path, version });
    }
    out
}

/// Convenience for tests: does an executable exist on PATH?
pub fn tool_available(name: &str) -> bool {
    find_in_path(name).is_some()
}

/// Helper for the `OsStr` import above (kept public for callers building args).
pub fn os_arg(value: impl AsRef<OsStr>) -> String {
    value.as_ref().to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn captures_stdout_and_stderr() {
        #[cfg(windows)]
        let spec = ProcessSpec::new("cmd")
            .args(["/C", "echo out & echo err 1>&2"])
            .timeout(Duration::from_secs(20));
        #[cfg(not(windows))]
        let spec = ProcessSpec::new("sh")
            .args(["-c", "echo out; echo err >&2"])
            .timeout(Duration::from_secs(20));
        let out = run_process(spec).await.expect("process");
        assert!(out.stdout.contains("out"));
        assert!(out.stderr.contains("err"));
        assert_eq!(out.exit_code, Some(0));
        assert!(!out.timed_out);
    }

    #[tokio::test]
    async fn large_stderr_does_not_deadlock() {
        #[cfg(windows)]
        let spec = ProcessSpec::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "[Console]::Error.Write(('E' * 180000)); [Console]::Out.Write('OK')",
            ])
            .timeout(Duration::from_secs(90))
            .output_cap(32 * 1024);
        #[cfg(not(windows))]
        let spec = ProcessSpec::new("sh")
            .args(["-c", "head -c 180000 /dev/zero | tr '\\0' E >&2; printf OK"])
            .timeout(Duration::from_secs(90))
            .output_cap(32 * 1024);
        let out = run_process(spec).await.expect("must not deadlock");
        assert_eq!(out.stdout, "OK");
        assert!(!out.stderr.is_empty());
        assert!(out.stderr.len() <= 32 * 1024 + 8, "ring must stay bounded, got {}", out.stderr.len());
    }

    #[tokio::test]
    async fn timeout_kills_the_child() {
        #[cfg(windows)]
        let spec = ProcessSpec::new("powershell")
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
            .timeout(Duration::from_millis(700));
        #[cfg(not(windows))]
        let spec = ProcessSpec::new("sh")
            .args(["-c", "sleep 30"])
            .timeout(Duration::from_millis(700));
        let started = Instant::now();
        let err = run_process(spec).await.expect_err("must time out");
        assert!(matches!(err, ProcessError::Timeout(_)));
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn job_object_reaps_grandchildren_on_timeout() {
        let dir = std::env::temp_dir().join(format!("cyclone-job-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("survived.txt");
        let _ = std::fs::remove_file(&marker);
        let script = format!(
            "Start-Process cmd -ArgumentList '/C','ping -n 4 127.0.0.1 > nul & echo survived > \"{}\"' -WindowStyle Hidden; Start-Sleep -Seconds 30",
            marker.display()
        );
        let spec = ProcessSpec::new("powershell")
            .args(["-NoProfile", "-Command", script.as_str()])
            .timeout(Duration::from_millis(700));
        let err = run_process(spec).await.expect_err("must time out");
        assert!(matches!(err, ProcessError::Timeout(_)));
        // The grandchild would write the marker after ~3 s if it survived.
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(!marker.exists(), "grandchild survived Job Object teardown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn toolchain_discovery_reports_all_names() {
        let tools = detect_toolchains().await;
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["ghdl", "iverilog", "vvp", "quartus_map"]);
        assert!(tools.iter().any(|t| t.name == "ghdl"));
    }

    #[test]
    fn ring_buffer_is_bounded() {
        let mut ring = ByteRing::new(16);
        ring.extend(b"0123456789abcdefghij");
        assert_eq!(ring.len(), 16);
        assert_eq!(ring.to_string_lossy(), "456789abcdefghij");
        ring.extend(b"K");
        assert_eq!(ring.to_string_lossy(), "56789abcdefghijK");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn non_utf8_stderr_keeps_draining() {
        let spec = ProcessSpec::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "$s=[Console]::OpenStandardError(); $b=[byte[]](0xff,0xfe,0x80,0x41); $s.Write($b,0,$b.Length); $s.Flush(); [Console]::Out.Write('OK')",
            ])
            .timeout(Duration::from_secs(60));
        let out = run_process(spec).await.expect("non-UTF-8 stderr must not abort the drain");
        assert_eq!(out.stdout, "OK");
        assert!(!out.stderr.is_empty());
        assert!(out.stderr.contains('A'));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn timeout_with_stdio_holding_grandchild_returns_quickly() {
        let spec = ProcessSpec::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "Start-Process cmd -ArgumentList '/C','ping -n 20 127.0.0.1' -NoNewWindow; Start-Sleep -Seconds 30",
            ])
            .timeout(Duration::from_millis(700));
        let started = Instant::now();
        let err = run_process(spec).await.expect_err("must time out");
        assert!(matches!(err, ProcessError::Timeout(_)));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "run_process waited {:?} on inherited stdio handles",
            started.elapsed()
        );
    }
}
