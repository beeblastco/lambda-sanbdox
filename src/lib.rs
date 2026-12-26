//! Agent sandbox — core exec engine for the AWS Lambda MicroVM sandbox image.
//!
//! Spawns bash/python/node subprocesses in isolated workspaces, captures output,
//! enforces timeouts, and returns structured JSON responses. `run_exec` is driven
//! by the long-lived MicroVM HTTP server in `main.rs` (`POST /exec`). The
//! persistent-workspace file system mount is set up by the `/run` lifecycle hook via the
//! [`mount`] module.
//!
//! Workspace modes:
//!   - Persistent: `namespace` provided → uses `{workspace_root}/{namespace}`, never cleaned up.
//!     Files persist across calls via the file system mount the `/run` hook established.
//!   - Ephemeral: no `namespace` → fresh /tmp/agent-workspace/<uuid>, cleaned up after.

pub mod burst;
pub mod mcp;
pub mod mount;
pub mod services;

use anyhow::{anyhow, Context};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::LazyLock;
use std::time::Instant;
use tokio::fs;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{timeout, Duration};
use uuid::Uuid;

const MAX_STDOUT_SIZE: usize = 256 * 1024; // 256 KB
const MAX_STDERR_SIZE: usize = 256 * 1024; // 256 KB
const MAX_CODE_BYTES: usize = 10 * 1024 * 1024; // 10 MB
const MAX_TOTAL_ENV_BYTES: usize = 256 * 1024; // 256 KB
const MAX_ARGS_COUNT: usize = 64;
const MAX_ARGS_TOTAL_BYTES: usize = 64 * 1024; // 64 KB
const MAX_TIMEOUT_MS: u64 = 600_000; // 10 minutes, the broods lambda provider's ceiling

// How long to keep reading output after the child exits. Anything it backgrounded
// inherits the pipes and can hold them open for as long as it runs.
const OUTPUT_DRAIN_GRACE: Duration = Duration::from_millis(100);

/// Largest `/exec` body the server buffers: the 10 MB code cap plus headroom for
/// the other fields and ordinary JSON escaping.
pub const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024; // 16 MB
const DEFAULT_WORKSPACE_ROOT: &str = "/mnt/workspaces";

// Tool caches on VM-local disk. HOME can be the workspace mount (a namespaced exec,
// or a caller pointing HOME there), shared and shipped to the server, which a cache
// has no reason to be. pip, uv, Playwright and Chromium follow XDG; npm does not.
const CACHE_ENV: [(&str, &str); 2] = [
    ("XDG_CACHE_HOME", "/tmp/.cache"),
    ("npm_config_cache", "/tmp/.cache/npm"),
];

// Where the browser image bakes Chrome Headless Shell, so Playwright finds it there
// instead of downloading it again.
const PLAYWRIGHT_BROWSERS_PATH: &str = "/opt/ms-playwright";

// Exec and MCP servers set these so Playwright uses the browser image's baked
// Chromium; only that image ships the directory, checked once at startup. The
// image dropped the npm install that registered the baked browser, so without
// SKIP_BROWSER_GC any `playwright install` would delete it as unused.
pub(crate) static BAKED_BROWSERS: LazyLock<&[(&str, &str)]> = LazyLock::new(|| {
    if Path::new(PLAYWRIGHT_BROWSERS_PATH).is_dir() {
        &[
            ("PLAYWRIGHT_BROWSERS_PATH", PLAYWRIGHT_BROWSERS_PATH),
            ("PLAYWRIGHT_SKIP_BROWSER_GC", "1"),
        ]
    } else {
        &[]
    }
});

#[derive(Debug, Deserialize)]
pub struct ExecRequest {
    #[serde(default = "default_runtime")]
    pub runtime: String,

    pub code: String,

    /// Workspace namespace (`fs-[a-f0-9]{40}`). When set, uses a persistent workspace
    /// at `{workspace_root}/{namespace}` backed by the MicroVM's file system mount. When omitted,
    /// an ephemeral /tmp workspace is used and cleaned up after the call.
    #[serde(default)]
    pub namespace: Option<String>,

    /// Override the workspace root. Defaults to the SANDBOX_WORKSPACE_MOUNT_PATH
    /// environment variable, or /mnt/workspaces.
    #[serde(default)]
    pub workspace_root: Option<String>,

    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,

    #[serde(default)]
    pub args: Vec<String>,

    #[serde(default)]
    pub env: HashMap<String, String>,

    /// The newest `notice` that reached a reader: it does not come back.
    #[serde(default)]
    pub ack: Option<u64>,

    /// Set by the server: the workspace is a mount, and nothing may run beside it.
    #[serde(skip)]
    pub mounted: bool,
}

#[derive(Debug, Serialize)]
pub struct ExecResponse {
    pub ok: bool,
    pub runtime: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u128,
    pub stdout: String,
    pub stderr: String,
    pub workspace: String,

    /// True when the returned stdout or stderr was cut to 256 KB. The cut text ends
    /// in `...[truncated]`, so callers decoding it must check this first.
    pub truncated: bool,

    /// CPU time (user + system, including descendants) charged to the sandboxed
    /// process, in microseconds. Measured as a delta around the run off the
    /// cgroup v2 `cpu.stat` `usage_usec` counter (microsecond resolution), with a
    /// `getrusage(RUSAGE_CHILDREN)` fallback. Omitted when no child was reaped
    /// (validation errors, timeouts) so the caller simply skips the CPU sample.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_usec: Option<u64>,

    /// This VM's usage above its baseline since boot, filled in by the server so
    /// the harness can bill burst. See [`burst`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub burst: Option<burst::BurstTotals>,

    /// Writes to the workspace that were lost before this run, until a request acknowledges it.
    /// Filled in by the server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<mount::Notice>,
}

fn default_runtime() -> String {
    "bash".to_string()
}

fn default_timeout_ms() -> u64 {
    30_000
}

pub(crate) fn validate_namespace(ns: &str) -> bool {
    if !ns.starts_with("fs-") {
        return false;
    }
    let hex = &ns[3..];
    hex.len() == 40 && hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}

/// The interpreter for `runtime` and a unique script name to run it on. Bash
/// scripts go through the interpreter too, so a script needs no exec bit.
fn runtime_program(runtime: &str) -> anyhow::Result<(&'static str, String)> {
    let (interpreter, extension) = match runtime {
        "bash" | "sh" => ("/bin/bash", "sh"),
        "python" | "python3" | "py" => ("/usr/bin/python3", "py"),
        "node" | "nodejs" | "js" | "javascript" => ("/usr/bin/node", "js"),
        other => return Err(anyhow!("unsupported runtime: {other}")),
    };

    Ok((
        interpreter,
        format!(".broods-exec-{}.{}", Uuid::new_v4(), extension),
    ))
}

/// The folder a namespaced exec asks for. None for an ephemeral one.
pub fn namespaced_dir(req: &ExecRequest) -> Option<PathBuf> {
    let root = req
        .workspace_root
        .clone()
        .or_else(|| std::env::var("SANDBOX_WORKSPACE_MOUNT_PATH").ok())
        .unwrap_or_else(|| DEFAULT_WORKSPACE_ROOT.to_string());

    Some(mount::mount_point(&root, req.namespace.as_ref()?).into())
}

fn resolve_workspace(req: &ExecRequest) -> Result<(PathBuf, bool), anyhow::Error> {
    match namespaced_dir(req) {
        Some(dir) => {
            if !req.namespace.as_deref().is_some_and(validate_namespace) {
                return Err(anyhow!("invalid namespace: must match fs-[a-f0-9]{{40}}"));
            }
            Ok((dir, false))
        }
        None => Ok((
            PathBuf::from("/tmp/agent-workspace").join(Uuid::new_v4().to_string()),
            true,
        )),
    }
}

/// Build an `ok: false` response for a failure that aborted before (or instead of)
/// running a child. `workspace` is the resolved path when known, else empty.
fn error_response(
    runtime: &str,
    started: Instant,
    stderr: String,
    workspace: String,
) -> ExecResponse {
    ExecResponse {
        ok: false,
        runtime: runtime.to_string(),
        exit_code: None,
        timed_out: false,
        duration_ms: started.elapsed().as_millis(),
        stdout: String::new(),
        stderr,
        workspace,
        truncated: false,
        cpu_usec: None,
        burst: None,
        notice: None,
    }
}

/// Run one exec request end to end: resolve the workspace, create it, execute the
/// code, and clean up an ephemeral workspace afterwards. Internal failures are
/// mapped into an `ok: false` ExecResponse (this never returns an Err) so the HTTP
/// layer always has a structured body to send back from the MicroVM HTTP endpoint.
pub async fn run_exec(req: ExecRequest) -> ExecResponse {
    run_exec_until(req, std::future::pending()).await
}

/// `run_exec`, whose code is killed with its process group once `stop` is done. The answer then
/// says so in `stderr`.
pub async fn run_exec_until(req: ExecRequest, stop: impl Future<Output = ()>) -> ExecResponse {
    let started = Instant::now();

    let (workspace, ephemeral) = match resolve_workspace(&req) {
        Ok(w) => w,
        Err(e) => return error_response(&req.runtime, started, e.to_string(), String::new()),
    };

    // Nothing is made or written in a mounted one from out here: its mount may just have gone.
    if !req.mounted {
        if let Err(e) = fs::create_dir_all(&workspace).await {
            return error_response(
                &req.runtime,
                started,
                format!("failed to create workspace: {e}"),
                String::new(),
            );
        }
    }

    let result = match execute_request(&req, &workspace, started, stop).await {
        Ok(resp) => resp,
        Err(e) => error_response(
            &req.runtime,
            started,
            e.to_string(),
            workspace.display().to_string(),
        ),
    };

    if ephemeral {
        if let Err(e) = fs::remove_dir_all(&workspace).await {
            eprintln!(
                "warning: failed to remove workspace {}: {e}",
                workspace.display()
            );
        }
    }

    result
}

async fn execute_request(
    req: &ExecRequest,
    workspace: &PathBuf,
    started: Instant,
    stop: impl Future<Output = ()>,
) -> anyhow::Result<ExecResponse> {
    if req.code.len() > MAX_CODE_BYTES {
        return Err(anyhow!(
            "code exceeds maximum size of {} bytes",
            MAX_CODE_BYTES
        ));
    }

    let total_env_size: usize = req.env.iter().map(|(k, v)| k.len() + v.len()).sum();
    if total_env_size > MAX_TOTAL_ENV_BYTES {
        return Err(anyhow!(
            "total env size exceeds maximum of {} bytes",
            MAX_TOTAL_ENV_BYTES
        ));
    }

    if req.args.len() > MAX_ARGS_COUNT {
        return Err(anyhow!("args exceeds maximum count of {}", MAX_ARGS_COUNT));
    }
    let total_args_size: usize = req.args.iter().map(|a| a.len()).sum();
    if total_args_size > MAX_ARGS_TOTAL_BYTES {
        return Err(anyhow!(
            "total args size exceeds maximum of {} bytes",
            MAX_ARGS_TOTAL_BYTES
        ));
    }

    if req.timeout_ms > MAX_TIMEOUT_MS {
        return Err(anyhow!(
            "timeout_ms exceeds maximum of {} ms",
            MAX_TIMEOUT_MS
        ));
    }

    let runtime = req.runtime.to_lowercase();

    let (interpreter, script_name) = runtime_program(&runtime)?;

    // A unique script in the workspace root preserves python/node relative imports
    // without letting parallel MicroVMs overwrite or remove each other's program.
    let script_path = workspace.join(&script_name);
    let written = match req.mounted {
        true => Path::new("/tmp").join(&script_name),
        false => script_path.clone(),
    };
    fs::write(&written, &req.code)
        .await
        .context("failed to write code file")?;

    let path_str = script_path.display().to_string();
    let mut words = vec![interpreter, &path_str];
    words.extend(req.args.iter().map(String::as_str));
    let mut bash_command = shlex::try_join(words).map_err(|e| anyhow!("invalid argument: {e}"))?;
    if req.mounted {
        let copy = shlex::try_join(["cp", &written.display().to_string(), &path_str])?;
        bash_command = format!("{copy} && exec {bash_command}");
    }

    // A namespaced workspace is the shared mount, no place for temp files like Chromium's.
    // An ephemeral one is already local.
    let namespaced = req.namespace.is_some();
    let tmpdir = if namespaced {
        Path::new("/tmp")
    } else {
        workspace.as_path()
    };

    let mut command = match req.mounted {
        true => mount::bash_in(workspace),
        false => Command::new("bash"),
    };
    // `file-system session exec` goes there itself, once it knows the mount is up.
    if !req.mounted {
        command.current_dir(workspace);
    }
    command
        .arg("-lc")
        .arg(&bash_command)
        .env_clear()
        .env("HOME", workspace)
        .env("TMPDIR", tmpdir)
        .env("PATH", "/usr/local/bin:/usr/bin:/bin:/opt/bin")
        .envs(CACHE_ENV)
        .envs(BAKED_BROWSERS.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group, so a timeout can kill everything the script started.
        .process_group(0)
        .kill_on_drop(true);

    // Last, so a caller's value wins over every default above.
    for (key, value) in &req.env {
        command.env(key, value);
    }

    let run = run_child(command, req.timeout_ms, stop).await;

    // Remove this run's unique script so it never lingers in a persistent workspace.
    // Best-effort: the sync below flushes the unlink too.
    let _ = fs::remove_file(&script_path).await;
    let _ = fs::remove_file(&written).await;

    // Hand the run's writes still in the kernel's page cache (a file a background process
    // keeps open) to the file system client, which ships them within about a second, so the next
    // reader on another mount or the file API sees them. Ephemeral workspaces are deleted.
    if namespaced {
        // SAFETY: sync() takes no arguments and has no failure mode; it flushes
        // all filesystem buffers.
        unsafe {
            libc::sync();
        }
    }

    let run = run?;
    let (stdout, stdout_cut) = capped_text(&run.stdout, MAX_STDOUT_SIZE);
    let (mut stderr, stderr_cut) = capped_text(&run.stderr, MAX_STDERR_SIZE);
    let Some(status) = run.status else {
        if !stderr.is_empty() && !stderr.ends_with('\n') {
            stderr.push('\n');
        }
        stderr.push_str(&match run.stopped {
            true => "execution stopped: the VM is terminating or being released".to_string(),
            false => format!("execution timed out after {} ms", req.timeout_ms),
        });
        // The killed child is reaped asynchronously, so RUSAGE_CHILDREN may not yet
        // reflect it. Omit the sample rather than report a misleading partial number.
        return Ok(ExecResponse {
            ok: false,
            runtime: req.runtime.clone(),
            exit_code: None,
            timed_out: !run.stopped,
            duration_ms: started.elapsed().as_millis(),
            stdout,
            stderr,
            workspace: workspace.display().to_string(),
            truncated: stdout_cut || stderr_cut,
            cpu_usec: None,
            burst: None,
            notice: None,
        });
    };

    Ok(ExecResponse {
        ok: status.success(),
        runtime: req.runtime.clone(),
        exit_code: status.code(),
        timed_out: false,
        duration_ms: started.elapsed().as_millis(),
        stdout,
        stderr,
        workspace: workspace.display().to_string(),
        truncated: stdout_cut || stderr_cut,
        cpu_usec: Some(run.cpu_usec),
        burst: None,
        notice: None,
    })
}

/// What one child run produced. `status` is `None` when the run timed out or was `stopped`.
struct ChildRun {
    status: Option<ExitStatus>,
    stopped: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    cpu_usec: u64,
}

/// Spawn `command`, wait up to `timeout_ms` or until `stop` for it, and collect its capped
/// output. A timeout and a stop kill the child's whole process group.
async fn run_child(
    mut command: Command,
    timeout_ms: u64,
    stop: impl Future<Output = ()>,
) -> anyhow::Result<ChildRun> {
    let cpu_before = children_cpu_usec();
    let mut child = command.spawn().context("failed to run child process")?;
    let stdout = CappedReader::spawn(
        child.stdout.take().context("stdout not piped")?,
        MAX_STDOUT_SIZE,
    );
    let stderr = CappedReader::spawn(
        child.stderr.take().context("stderr not piped")?,
        MAX_STDERR_SIZE,
    );
    let (waited, stopped) = tokio::select! {
        waited = timeout(Duration::from_millis(timeout_ms), child.wait()) => (waited.ok(), false),
        _ = stop => (None, true),
    };
    // Read right after the child is reaped, before the caller removes the script.
    let cpu_usec = children_cpu_usec().saturating_sub(cpu_before);
    let status = match waited {
        Some(status) => Some(status.context("failed to wait for child process")?),
        // No wait after the kill: a child stuck in I/O on a hung FUSE mount ignores
        // SIGKILL. kill_on_drop hands it to tokio's background reaper instead.
        None => {
            kill_process_group(&child);
            None
        }
    };
    let (stdout, stderr) = tokio::join!(stdout.finish(), stderr.finish());

    Ok(ChildRun {
        status,
        stopped,
        stdout,
        stderr,
        cpu_usec,
    })
}

/// A child's stdout or stderr, read to EOF on its own task so the child never
/// blocks on a full pipe. Keeps one byte past `cap`, so `capped_text` can tell
/// a cut stream from one that fits exactly, and discards the rest.
struct CappedReader {
    stop: oneshot::Sender<()>,
    task: JoinHandle<Vec<u8>>,
}

impl CappedReader {
    fn spawn(pipe: impl AsyncRead + Unpin + Send + 'static, cap: usize) -> Self {
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(read_capped(pipe, cap + 1, stopped));

        Self { stop, task }
    }

    /// The bytes read once the pipe closes, or after `OUTPUT_DRAIN_GRACE` if a
    /// process the child backgrounded still holds it open.
    async fn finish(mut self) -> Vec<u8> {
        if let Ok(read) = timeout(OUTPUT_DRAIN_GRACE, &mut self.task).await {
            return read.unwrap_or_default();
        }
        let _ = self.stop.send(());

        self.task.await.unwrap_or_default()
    }
}

/// Decode captured output and cut it at `cap` bytes. Returns the text and whether
/// it was cut. Invalid UTF-8 decodes to 3-byte U+FFFD, so binary output can be cut
/// below `cap` raw bytes.
fn capped_text(bytes: &[u8], cap: usize) -> (String, bool) {
    let text = String::from_utf8_lossy(bytes);

    (truncate_string(&text, cap), text.len() > cap)
}

/// SIGKILL the child's process group. A process that called `setsid` has left the
/// group and survives, as broods's detached jobs intend.
fn kill_process_group(child: &Child) {
    if let Some(pid) = child.id() {
        kill_group(pid);
    }
}

/// SIGKILL the process group led by `pid`, a child spawned with `process_group(0)`.
pub(crate) fn kill_group(pid: u32) {
    // SAFETY: killpg only sends a signal. The child was spawned with
    // process_group(0), so its pid is the group id.
    unsafe {
        libc::killpg(pid as libc::pid_t, libc::SIGKILL);
    }
}

/// Tests: wait up to 5 s for a killed `pid` to be reaped. True once it is gone.
#[cfg(test)]
pub(crate) async fn wait_gone(pid: libc::pid_t) -> bool {
    for _ in 0..100 {
        // SAFETY: signal 0 only checks that the pid exists.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    false
}

/// Body of a `CappedReader` task: reads `pipe` until EOF or `stop`, keeping the
/// first `keep` bytes.
async fn read_capped(
    mut pipe: impl AsyncRead + Unpin,
    keep: usize,
    mut stop: oneshot::Receiver<()>,
) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let read = tokio::select! {
            read = pipe.read(&mut chunk) => read,
            _ = &mut stop => break,
        };
        match read {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = keep.saturating_sub(kept.len());
                kept.extend_from_slice(&chunk[..n.min(room)]);
            }
        }
    }

    kept
}

#[cfg(test)]
mod runtime_script_tests {
    use super::runtime_program;

    #[test]
    fn creates_unique_hidden_script_names() {
        let (bash, first) = runtime_program("bash").expect("bash program");
        let (_, second) = runtime_program("bash").expect("bash program");

        assert_eq!(bash, "/bin/bash");
        assert_ne!(first, second);
        assert!(first.starts_with(".broods-exec-"));
        assert!(first.ends_with(".sh"));
        let (python, script) = runtime_program("python3").expect("python program");
        assert_eq!(python, "/usr/bin/python3");
        assert!(script.ends_with(".py"));
        let (node, script) = runtime_program("node").expect("node program");
        assert_eq!(node, "/usr/bin/node");
        assert!(script.ends_with(".js"));
    }

    #[test]
    fn rejects_unsupported_runtimes() {
        let error = runtime_program("ruby").expect_err("unsupported runtime");

        assert_eq!(error.to_string(), "unsupported runtime: ruby");
    }
}

#[cfg(test)]
mod exec_tests {
    use super::{run_exec, ExecRequest, MAX_STDOUT_SIZE};
    use std::collections::HashMap;

    fn bash(code: &str, timeout_ms: u64) -> ExecRequest {
        ExecRequest {
            runtime: "bash".to_string(),
            code: code.to_string(),
            namespace: None,
            workspace_root: None,
            timeout_ms,
            args: Vec::new(),
            env: HashMap::new(),
            ack: None,
            mounted: false,
        }
    }

    // A backgrounded process inherits the pipes. The run used to wait on them until
    // its timeout and lose the output of a script that had long exited.
    #[tokio::test]
    async fn a_backgrounded_process_does_not_hold_the_run_open() {
        let response = run_exec(bash("sleep 3 & echo done", 10_000)).await;

        assert!(response.ok, "{}", response.stderr);
        assert!(!response.timed_out);
        assert_eq!(response.stdout, "done\n");
        assert!(
            response.duration_ms < 2_000,
            "took {}ms",
            response.duration_ms
        );
    }

    /// A terminating VM stops the exec that runs: its group is killed and the answer says why.
    #[tokio::test]
    async fn a_stopped_exec_kills_its_group_and_says_so() {
        let stop = tokio::time::sleep(std::time::Duration::from_millis(500));
        let response =
            super::run_exec_until(bash("sleep 30 & echo $!; sleep 30", 20_000), stop).await;
        let pid: libc::pid_t = response.stdout.trim().parse().expect("pid");

        assert!(!response.ok && !response.timed_out);
        assert!(
            response.stderr.contains("terminating"),
            "{}",
            response.stderr
        );
        assert!(super::wait_gone(pid).await);
    }

    #[tokio::test]
    async fn a_timeout_kills_the_process_group_and_keeps_partial_output() {
        let response = run_exec(bash("sleep 30 & echo $!; sleep 30", 500)).await;
        let orphan: libc::pid_t = response.stdout.trim().parse().expect("orphan pid");

        assert!(response.timed_out);
        assert!(response
            .stderr
            .ends_with("execution timed out after 500 ms"));
        // The orphan's new parent reaps it asynchronously, so give it a moment.
        assert!(
            crate::wait_gone(orphan).await,
            "backgrounded sleep {orphan} survived the timeout"
        );
    }

    #[tokio::test]
    async fn flags_output_cut_at_the_cap() {
        let cut = run_exec(bash("head -c 300000 /dev/zero | tr '\\0' a", 10_000)).await;
        let fits = run_exec(bash("head -c 1000 /dev/zero | tr '\\0' a", 10_000)).await;

        assert!(cut.truncated);
        assert!(cut.stdout.starts_with(&"a".repeat(MAX_STDOUT_SIZE)));
        assert!(cut.stdout.ends_with("...[truncated]"));
        assert!(!fits.truncated);
        assert_eq!(fits.stdout.len(), 1000);
    }

    #[tokio::test]
    async fn a_namespaced_exec_keeps_home_on_the_workspace_and_tmpdir_off_it() {
        let root = std::env::temp_dir().join(format!("tmpdir-test-{}", uuid::Uuid::new_v4()));
        let mut request = bash("printf '%s\\n%s' \"$HOME\" \"$TMPDIR\"", 10_000);
        request.namespace = Some(format!("fs-{}", "a".repeat(40)));
        request.workspace_root = Some(root.display().to_string());

        let response = run_exec(request).await;
        let _ = std::fs::remove_dir_all(&root);

        assert!(response.ok, "{}", response.stderr);
        assert_eq!(response.stdout, format!("{}\n/tmp", response.workspace));
    }

    #[tokio::test]
    async fn a_namespaced_exec_keeps_tool_caches_off_the_workspace_unless_the_caller_sets_them() {
        let root = std::env::temp_dir().join(format!("cache-test-{}", uuid::Uuid::new_v4()));
        let mut request = bash(
            "printf '%s\\n' \"$XDG_CACHE_HOME\" \"$npm_config_cache\"",
            10_000,
        );
        request.namespace = Some(format!("fs-{}", "a".repeat(40)));
        request.workspace_root = Some(root.display().to_string());
        request
            .env
            .insert("npm_config_cache".to_string(), "/caller/npm".to_string());

        let response = run_exec(request).await;
        let _ = std::fs::remove_dir_all(&root);

        assert!(response.ok, "{}", response.stderr);
        assert_eq!(response.stdout, "/tmp/.cache\n/caller/npm\n");
    }
}

/// CPU time charged to this execution environment so far, in microseconds. Read
/// once before and once after a child runs; the delta is that child's CPU time
/// (the server serializes execs and blocks on each child, so the runtime's own CPU
/// between the two reads is negligible).
///
/// Prefers the cgroup v2 `cpu.stat` `usage_usec` counter, which the kernel tracks
/// at microsecond resolution from the scheduler's runtime accounting, so even a
/// sub-10ms command — the common case for an agent's shell calls — is counted.
/// `getrusage(RUSAGE_CHILDREN)` is the fallback: its child-time accounting is
/// clock-tick granular and silently rounds short commands down to zero, so it is
/// used only where the cgroup counter is unavailable.
fn children_cpu_usec() -> u64 {
    if let Some(usec) = cgroup_cpu_usec() {
        return usec;
    }
    rusage_children_cpu_usec()
}

/// cgroup v2 cumulative CPU (`usage_usec`) for this environment, if exposed.
fn cgroup_cpu_usec() -> Option<u64> {
    let contents = std::fs::read_to_string("/sys/fs/cgroup/cpu.stat").ok()?;
    parse_cpu_stat_usage_usec(&contents)
}

/// Extract the `usage_usec` value (microseconds) from a cgroup v2 `cpu.stat` body.
fn parse_cpu_stat_usage_usec(contents: &str) -> Option<u64> {
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("usage_usec ") {
            return rest.trim().parse::<u64>().ok();
        }
    }
    None
}

/// Total CPU (user + system) charged to reaped child processes so far, in
/// microseconds. RUSAGE_CHILDREN accumulates process-wide and rolls up the whole
/// descendant tree (bash waits on its subprocess before exiting).
fn rusage_children_cpu_usec() -> u64 {
    // SAFETY: getrusage only writes into the provided rusage; reading a zeroed
    // struct back is sound and RUSAGE_CHILDREN has no failure mode for a valid
    // pointer. On the unexpected error path we report 0 rather than panic.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) } != 0 {
        return 0;
    }
    timeval_usec(usage.ru_utime) + timeval_usec(usage.ru_stime)
}

fn timeval_usec(tv: libc::timeval) -> u64 {
    (tv.tv_sec.max(0) as u64) * 1_000_000 + (tv.tv_usec.max(0) as u64)
}

pub fn truncate_string(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !s.is_char_boundary(boundary) {
        boundary -= 1;
    }
    let mut truncated = s[..boundary].to_string();
    truncated.push_str("\n...[truncated]");
    truncated
}

#[cfg(test)]
mod cpu_tests {
    use super::{children_cpu_usec, parse_cpu_stat_usage_usec};

    /// A reaped CPU-burning child must register a non-trivial delta — this is the
    /// measurement that backs ExecResponse.cpu_usec.
    #[test]
    fn children_cpu_usec_counts_a_busy_child() {
        let before = children_cpu_usec();
        // A burst of pure CPU; output() waits (and thus reaps) the child.
        let result = std::process::Command::new("bash")
            .arg("-c")
            .arg("n=0; while [ $n -lt 5000000 ]; do n=$((n+1)); done")
            .output()
            .expect("spawn busy child");
        assert!(result.status.success());
        let delta = children_cpu_usec() - before;
        assert!(delta > 0, "expected child CPU to be counted, got {delta}us");
    }

    /// The microsecond `usage_usec` line is what we read for accurate sub-tick CPU.
    #[test]
    fn parses_usage_usec_from_cpu_stat() {
        let sample = "usage_usec 1234567\nuser_usec 1000000\nsystem_usec 234567\n";
        assert_eq!(parse_cpu_stat_usage_usec(sample), Some(1_234_567));
    }

    /// A body without the counter (e.g. a non-cgroup-v2 host) yields None so the
    /// caller falls back to getrusage instead of reporting a bogus zero.
    #[test]
    fn returns_none_when_usage_usec_absent() {
        assert_eq!(
            parse_cpu_stat_usage_usec("nr_periods 0\nnr_throttled 0\n"),
            None
        );
        assert_eq!(parse_cpu_stat_usage_usec(""), None);
    }
}
