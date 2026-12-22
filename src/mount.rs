//! Byeol workspace mount for the `/run` lifecycle hook.
//!
//! The harness sends the workspace's Byeol disk, the server that holds it and a short-lived,
//! disk-scoped token in the MicroVM `runHookPayload` (the body of `POST /run`). `/run` writes
//! the token to a 0600 file on VM-local disk and starts `byeol mount --token-file` on
//! `{root}/{namespace}`, so the exec engine's persistent-workspace path
//! (`{workspace_root}/{namespace}`) lands on the disk. The token never reaches a log, an
//! argument or an environment. Any code the agent runs as root can still read the file, so the
//! token must stay scoped to this one disk.
//!
//! `byeol mount` reads the token file again on every reconnect (after a network blip or a
//! resume from suspend) and shortly before its token expires, then reconnects with the new one.
//! `POST /workspace/token` only replaces the file, so a fresh token reaches the live mount with
//! no flush and no remount.

use std::collections::HashSet;
use std::future::Future;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{anyhow, Context};
use serde::Deserialize;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout, timeout_at, Instant};

use crate::validate_namespace;

/// Path the harness posts a fresh mount token to.
pub const TOKEN_PATH: &str = "/workspace/token";

/// Where each mount keeps its data cache and log. VM-local disk, outside every workspace.
pub const STATE_DIR: &str = "/var/lib/byeol";

const BYEOL_BINARY: &str = "byeol";
// The hook timeouts are 10 s (`suspendTimeoutInSeconds`, `terminateTimeoutInSeconds`). A
// terminate spends `QUIET_WAIT`, then `UNMOUNT_FLUSH_WAIT`, then `EXIT_WAIT` at most.
const EXIT_WAIT: Duration = Duration::from_secs(3);
const FLUSH_RETRY: Duration = Duration::from_millis(250);
const LOG_TAIL_LINES: usize = 3;
/// How long processes that still use a mount that lost its place get to end.
const LOST_QUIET_WAIT: Duration = Duration::from_secs(1);
const MOUNT_POLL: Duration = Duration::from_millis(100);
const MOUNT_WAIT: Duration = Duration::from_secs(15);
/// How long `/terminate` gives services, a running exec and whoever else uses the workspace to
/// end before the last flush.
pub const QUIET_WAIT: Duration = Duration::from_secs(2);
/// `byeol status` answers within about a second, with or without a server.
const STATUS_WAIT: Duration = Duration::from_secs(2);
const SUSPEND_FLUSH_WAIT: Duration = Duration::from_secs(8);
const UNMOUNT_FLUSH_WAIT: Duration = Duration::from_secs(4);
/// How often a process that was asked to end is looked for.
const USERS_POLL: Duration = Duration::from_millis(50);

/// Asks the filesystem at a mount root to make every change durable. Blocking.
type SyncFn = fn(&Path) -> std::io::Result<()>;

/// Body of `POST /aws/lambda-microvms/runtime/v1/run`. Lambda does not spread what
/// we handed `RunMicrovm` at the top level — it nests it under `runHookPayload`, as a
/// JSON *string*, beside `microvmId`. Reading only a top-level `workspace` made every
/// mount a silent no-op: the hook found nothing to do and answered 200.
#[derive(Deserialize)]
pub struct RunHookPayload {
    #[serde(default)]
    pub workspace: Option<Workspace>,
    #[serde(default, rename = "runHookPayload")]
    pub run_hook_payload: Option<serde_json::Value>,
}

/// The workspace `/run` mounts: Byeol disk `byeol.disk` at `{root}/{namespace}`.
#[derive(Clone, Deserialize)]
pub struct Workspace {
    pub namespace: String,
    pub root: String,
    pub byeol: Byeol,
}

/// How to reach the disk. No `Debug`, so the token cannot reach a log by accident.
#[derive(Clone, Deserialize)]
pub struct Byeol {
    /// `host:port` of the Byeol server.
    pub server: String,
    #[serde(default)]
    pub tls: bool,
    pub disk: String,
    /// HMAC token for `disk`, minted by the harness. Written to the mount's token file.
    pub token: String,
}

/// Body of `POST /workspace/token`: a fresh token for the disk `/run` mounted.
#[derive(Deserialize)]
pub struct TokenPush {
    pub token: String,
}

/// What `byeol status` says that decides whether a mount can still be used.
#[derive(Deserialize)]
struct ClientStatus {
    lost: bool,
    read_only_reason: Option<String>,
}

/// A running `byeol mount`, held so the hooks can flush it, stop it and hand it new tokens.
pub struct Mount {
    pub point: String,
    pub token_file: PathBuf,
    /// The `byeol` program that serves it and answers for it.
    client: PathBuf,
    child: Child,
    log: PathBuf,
    /// SIGTERM was sent: a client shipping after it unmounted is not signalled again.
    signalled: bool,
}

/// The workspace `/run` asked for and the mount serving it. `wanted` without `mounted` means the
/// mount failed or died: namespaced execs are refused until it is up again. Byeol survives the
/// suspend snapshot and reconnects on its own, so `/resume` has nothing to do.
#[derive(Default)]
pub struct WorkspaceMount {
    /// With the latest token the harness sent, for a mount that has to start again.
    pub wanted: Option<Workspace>,
    pub mounted: Option<Mount>,
    /// `/terminate` came: a mount that is gone stays gone.
    pub ended: bool,
}

impl Mount {
    /// Ends a mount that takes no more writes: its client has nothing left to send. Whoever still
    /// uses it would keep a dead directory, so they are stopped too.
    async fn discard(mut self) {
        self.stop_users(Instant::now() + LOST_QUIET_WAIT).await;
        if let Err(error) = self.child.kill().await {
            eprintln!("byeol: could not stop the mount of {}: {error}", self.point);
        }
        detach(&self.point);
    }

    /// Why the client takes no more writes: another writer took its place on the disk, say while
    /// the VM was suspended, and what it had not sent is gone. It stays so until the disk is
    /// mounted again. None when it did not say so.
    async fn lost(&self) -> Option<String> {
        let mut status = client_command(&self.client);
        status.arg("status").arg(&self.point).kill_on_drop(true);
        let output = timeout(STATUS_WAIT, status.output()).await.ok()?.ok()?;
        let status: ClientStatus = serde_json::from_slice(&output.stdout).ok()?;

        status.lost.then(|| {
            format!(
                "byeol mount of {} lost its place on the disk and writes it had not sent were lost: {}",
                self.point,
                status.read_only_reason.unwrap_or_default()
            )
        })
    }

    /// Stops every process that works in the mount or holds a file of it open, detached jobs
    /// too: SIGTERM first, SIGKILL half-way to `deadline`. Answers how many are left then.
    pub async fn stop_users(&self, deadline: Instant) -> usize {
        let kill_at = Instant::now() + deadline.saturating_duration_since(Instant::now()) / 2;
        let mut asked = HashSet::new();
        loop {
            let users = self.users();
            let killing = Instant::now() >= kill_at;
            if users.is_empty() || Instant::now() >= deadline {
                return users.len();
            }
            for pid in users {
                if !killing && !asked.insert(pid) {
                    continue;
                }
                let signal = if killing {
                    libc::SIGKILL
                } else {
                    libc::SIGTERM
                };
                // SAFETY: kill only sends a signal, to a process seen using this mount.
                unsafe { libc::kill(pid, signal) };
            }
            sleep(USERS_POLL).await;
        }
    }

    /// The processes whose working directory, program, open files or mappings are in the mount,
    /// without this server and the client.
    fn users(&self) -> Vec<libc::pid_t> {
        let own = [std::process::id(), self.child.id().unwrap_or(0)];
        let pids = std::fs::read_dir("/proc").into_iter().flatten().flatten();
        let pids = pids.filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok());

        pids.filter(|pid| !own.contains(pid) && uses(*pid, &self.point))
            .map(|pid| pid as libc::pid_t)
            .collect()
    }
}

impl WorkspaceMount {
    /// Before a namespaced exec: makes sure the client still runs and has its place on the disk, and
    /// mounts the workspace again when not. Ok says why it had to, None when the mount was up or no workspace is wanted;
    /// an error means there is no mount to run on.
    pub async fn ready(&mut self) -> anyhow::Result<Option<String>> {
        self.ready_with(|workspace| async move { mount(&workspace).await })
            .await
    }

    /// Take a fresh token: for the live mount's token file, and for a mount started later. False
    /// when the VM has no workspace.
    pub fn renew(&mut self, token: &str) -> anyhow::Result<bool> {
        let Some(wanted) = &mut self.wanted else {
            return Ok(false);
        };
        wanted.byeol.token = token.to_string();
        if let Some(mounted) = &self.mounted {
            write_token(&mounted.token_file, token)?;
        }

        Ok(true)
    }

    /// Before `/suspend`: make everything written to the workspace durable on the server. Ok only
    /// when the client confirmed it, or no workspace is wanted.
    pub async fn flush(&mut self) -> anyhow::Result<()> {
        self.flush_with(SUSPEND_FLUSH_WAIT, sync_root).await
    }

    /// True when `/run` asked for another workspace before, or for this one with another token
    /// than its mount has.
    pub fn conflicts(&self, asked: &Workspace) -> bool {
        let place = |ws: &Workspace| {
            let point = mount_point(&ws.root, &ws.namespace);
            let byeol = &ws.byeol;
            (point, byeol.server.clone(), byeol.tls, byeol.disk.clone())
        };

        self.wanted.as_ref().is_some_and(|wanted| {
            let retoken = self.mounted.is_some() && wanted.byeol.token != asked.byeol.token;
            retoken || place(wanted) != place(asked)
        })
    }

    async fn flush_with(&mut self, wait: Duration, sync: SyncFn) -> anyhow::Result<()> {
        if self.wanted.is_none() {
            return Ok(());
        }
        let mounted = self.served().await?;
        flush_with(mounted, wait, sync).await?;

        // A client that went meanwhile left a bare directory, whose sync says nothing.
        self.served().await.map(|_| ())
    }

    /// Where the workspace is mounted, an error when its client died or its point is bare.
    async fn served(&mut self) -> anyhow::Result<&Mount> {
        let down = match (self.down().await?, &self.mounted) {
            (None, Some(mounted)) if is_mounted(&mounted.point).await => {
                return Ok(mounted);
            }
            (None, _) => "the workspace is not mounted".to_string(),
            (Some(down), _) => down,
        };

        Err(anyhow!("{down}: what it had not sent may be lost"))
    }

    /// Why no client serves the workspace: none was started, or it died. None while one runs.
    async fn down(&mut self) -> anyhow::Result<Option<String>> {
        let Some(mounted) = self.mounted.as_mut() else {
            return Ok(Some("the workspace is not mounted".to_string()));
        };
        if let Some(status) = mounted.child.try_wait()? {
            return Ok(Some(format!(
                "byeol mount of {} ended ({status}): {}",
                mounted.point,
                log_tail(&mounted.log).await
            )));
        }

        Ok(None)
    }

    async fn ready_with<F: Future<Output = anyhow::Result<Mount>>>(
        &mut self,
        start: impl FnOnce(Workspace) -> F,
    ) -> anyhow::Result<Option<String>> {
        let Some(wanted) = self.wanted.clone() else {
            return Ok(None);
        };
        let down = self.down().await?;
        let lost = match &self.mounted {
            Some(mounted) if down.is_none() => mounted.lost().await,
            _ => None,
        };
        let Some(why) = down.or(lost) else {
            return Ok(None);
        };
        if self.ended {
            return Err(anyhow!("{why}; the VM is terminating"));
        }
        eprintln!("byeol: {why}; mounting again");
        if let Some(mut old) = self.mounted.take() {
            if old.child.try_wait()?.is_none() {
                old.discard().await;
            }
        }
        let mounted = start(wanted).await.with_context(|| why.clone())?;
        self.mounted = Some(mounted);

        Ok(Some(why))
    }
}

/// Local mount point for a workspace: `{root}/{namespace}` with `root`'s trailing
/// slashes trimmed. Kept pure so it can be unit-tested without touching the FS.
pub fn mount_point(root: &str, namespace: &str) -> String {
    format!("{}/{}", root.trim_end_matches('/'), namespace)
}

/// Parse the `/run` body. `None` is a stateless run (no workspace); an error, also for a
/// namespace `/exec` would refuse, is turned into a non-200 by the hook so the platform fails the run loudly rather
/// than silently dropping the agent into an unmounted local directory.
pub fn parse_payload(body: &str) -> anyhow::Result<Option<Workspace>> {
    let payload: RunHookPayload =
        serde_json::from_str(body).context("invalid /run hook payload json")?;
    if payload.workspace.is_some() {
        return checked(payload.workspace);
    }
    let Some(nested) = payload.run_hook_payload else {
        return Ok(None);
    };
    let inner: RunHookPayload = match nested {
        serde_json::Value::String(raw) => {
            serde_json::from_str(&raw).context("invalid nested runHookPayload json")?
        }
        other => serde_json::from_value(other).context("invalid nested runHookPayload")?,
    };

    checked(inner.workspace)
}

/// Refuse a workspace whose namespace is not `fs-` and 40 hex digits: it becomes part of paths.
fn checked(workspace: Option<Workspace>) -> anyhow::Result<Option<Workspace>> {
    if workspace
        .as_ref()
        .is_some_and(|ws| !validate_namespace(&ws.namespace))
    {
        return Err(anyhow!("invalid namespace: must match fs-[a-f0-9]{{40}}"));
    }

    Ok(workspace)
}

/// Start `byeol mount` for `ws` and return once the disk is mounted. The process runs in its
/// own process group and outlives the hook. Fails, with the tail of its log, when it exits or
/// is not mounted within `MOUNT_WAIT`.
pub async fn mount(ws: &Workspace) -> anyhow::Result<Mount> {
    let point = mount_point(&ws.root, &ws.namespace);
    // A mount left by an earlier server process finishes on its own, off this path. One whose
    // client died has to go first: its point answers ENOTCONN and looks like no directory.
    detach(&point);
    tokio::fs::create_dir_all(&point)
        .await
        .with_context(|| format!("create mount dir {point}"))?;
    tokio::fs::create_dir_all(STATE_DIR)
        .await
        .with_context(|| format!("create {STATE_DIR}"))?;
    let token_file = token_path(&ws.namespace);
    write_token(&token_file, &ws.byeol.token)?;
    let log = log_path(&ws.namespace);
    // Append: a mount left by an earlier server process may still be writing its last lines.
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .with_context(|| format!("open {}", log.display()))?;
    let mut child = mount_command(ws, &point, &token_file, Path::new(STATE_DIR))
        .stdout(log_file.try_clone()?)
        .stderr(log_file)
        .spawn()
        .context("spawn byeol mount")?;
    let deadline = Instant::now() + MOUNT_WAIT;
    loop {
        if is_mounted(&point).await {
            return Ok(Mount {
                point,
                token_file,
                client: BYEOL_BINARY.into(),
                child,
                log,
                signalled: false,
            });
        }
        let exited = child.try_wait()?;
        if exited.is_some() || Instant::now() >= deadline {
            let _ = child.start_kill();
            let _ = child.wait().await;
            detach(&point);
            let how = exited.map_or("did not mount in time".to_string(), |status| {
                format!("exited ({status})")
            });
            return Err(anyhow!(
                "byeol mount of {point} {how}: {}",
                log_tail(&log).await
            ));
        }
        sleep(MOUNT_POLL).await;
    }
}

/// The `byeol mount` command for `ws` at `point`, reading its token from `token_file` and
/// caching under `state_dir`.
pub fn mount_command(ws: &Workspace, point: &str, token_file: &Path, state_dir: &Path) -> Command {
    let mut cmd = client_command(Path::new(BYEOL_BINARY));
    cmd.arg("mount").arg("--server").arg(&ws.byeol.server);
    if ws.byeol.tls {
        cmd.arg("--tls");
    }
    // The disk is shared: with the kernel's writeback cache an append would land at the offset
    // this mount knew, over what another one appended meanwhile.
    cmd.arg("--no-writeback-cache")
        .arg("--token-file")
        .arg(token_file)
        .arg("--cache-dir")
        .arg(state_dir.join(format!("{}.cache", ws.namespace)))
        .arg(point)
        // Its own group: a signal meant for the server's group must not end the mount uncleanly.
        .process_group(0);

    cmd
}

/// A command of the byeol program `client`. The environment is cleared, so nothing inherited rides
/// along, and every command looks for a mount's socket in the same place.
fn client_command(client: &Path) -> Command {
    let mut cmd = Command::new(client);
    cmd.env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .stdin(Stdio::null());

    cmd
}

/// Replace `path` with a file that holds `token` and only its owner can read. Written beside it
/// and renamed over it, so the mount never reads half a token.
pub fn write_token(path: &Path, token: &str) -> anyhow::Result<()> {
    let next = path.with_extension("token.new");
    let _ = std::fs::remove_file(&next);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&next)
        .with_context(|| format!("create {}", next.display()))?;
    writeln!(file, "{token}").with_context(|| format!("write {}", next.display()))?;
    std::fs::rename(&next, path).with_context(|| format!("replace {}", path.display()))?;

    Ok(())
}

/// Flush, then ask `byeol mount` to unmount (SIGTERM) and wait for it to exit. Ok only when the
/// client exited cleanly, which it does only once it shipped everything: a flush alone says
/// nothing about writes made after it. A client that exits with an error has logged `NOT SHIPPED`
/// or a lost lease, and the error carries that line. One still running is left to ship until the
/// VM ends. On an error the caller keeps `mount` and may call again: that checks the same client.
pub async fn unmount(mount: &mut Mount) -> anyhow::Result<()> {
    unmount_with(mount, UNMOUNT_FLUSH_WAIT, EXIT_WAIT, sync_root).await
}

/// Run `sync` on `point` until it succeeds or `wait` runs out. A failed sync leaves the changes
/// queued in the client, so it is tried again. One that has not returned is still in the
/// client's queue, so it is waited on, not sent again. A mount that lost its place fails at once:
/// no wait brings back what it had not sent.
async fn flush_with(mount: &Mount, wait: Duration, sync: SyncFn) -> anyhow::Result<()> {
    let point = &mount.point;
    let deadline = Instant::now() + wait;
    loop {
        let root = PathBuf::from(point);
        let work = tokio::task::spawn_blocking(move || sync(&root));
        let error = match timeout_at(deadline, work).await {
            Ok(Ok(Ok(()))) => return Ok(()),
            Ok(Ok(Err(error))) => anyhow::Error::from(error),
            Ok(Err(joined)) => anyhow::Error::from(joined),
            Err(_) => {
                return Err(anyhow!(
                    "the Byeol server did not confirm the changes in {point} within {wait:?}"
                ))
            }
        };
        if let Ok(Some(lost)) = timeout_at(deadline, mount.lost()).await {
            return Err(anyhow!(lost));
        }
        if Instant::now() + FLUSH_RETRY >= deadline {
            return Err(error.context(format!("flush {point} for {wait:?}")));
        }
        sleep(FLUSH_RETRY).await;
    }
}

/// `stop_with`, then the token file goes once the client has exited: no copy outlives the mount,
/// and a client that is still shipping can read it again when it has to reconnect.
async fn unmount_with(
    mount: &mut Mount,
    flush_wait: Duration,
    exit_wait: Duration,
    sync: SyncFn,
) -> anyhow::Result<()> {
    let stopped = stop_with(mount, flush_wait, exit_wait, sync).await;
    if mount.child.try_wait()?.is_none() {
        return stopped;
    }
    for path in [
        mount.token_file.clone(),
        mount.token_file.with_extension("token.new"),
    ] {
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("byeol: could not remove {}: {error}", path.display());
            }
        }
    }

    stopped
}

async fn stop_with(
    mount: &mut Mount,
    flush_wait: Duration,
    exit_wait: Duration,
    sync: SyncFn,
) -> anyhow::Result<()> {
    let point = mount.point.clone();
    if let Some(status) = mount.child.try_wait()? {
        return exited(mount, status).await;
    }
    // Signalled, the client unmounts first and ships after: its point is a bare directory then.
    let flushed = if mount.signalled && !is_mounted(&point).await {
        Err(anyhow!(
            "byeol mount of {point} is unmounted and still shipping"
        ))
    } else {
        flush_with(mount, flush_wait, sync).await
    };
    if let Err(error) = &flushed {
        eprintln!("byeol: {error:#}");
    }
    if let (false, Some(pid)) = (mount.signalled, mount.child.id()) {
        // SAFETY: kill only sends a signal to the mount process this struct owns.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
        mount.signalled = true;
    }
    match (timeout(exit_wait, mount.child.wait()).await, flushed) {
        (Ok(Ok(status)), flushed) => {
            let exited = exited(mount, status).await;
            exited.map_err(|error| match flushed {
                Ok(()) => error,
                Err(flush) => error.context(format!("{flush:#}")),
            })
        }
        (Ok(Err(error)), _) => Err(anyhow::Error::from(error).context("wait for byeol mount")),
        (Err(_), Ok(())) => Err(anyhow!(
            "byeol mount of {point} was flushed and is still running after {exit_wait:?}: what was \
             written since the flush may be lost"
        )),
        (Err(_), Err(error)) => Err(error.context(format!(
            "byeol mount of {point} still running after {exit_wait:?}, its changes may be lost"
        ))),
    }
}

/// Lazily unmount `point` (`MNT_DETACH`). A no-op when nothing is mounted there.
fn detach(point: &str) {
    let Ok(path) = std::ffi::CString::new(point) else {
        return;
    };
    // SAFETY: umount2 reads the NUL-terminated path and changes no memory of ours.
    unsafe {
        libc::umount2(path.as_ptr(), libc::MNT_DETACH);
    }
}

/// Ok when the client exited cleanly, which it does only once it shipped everything. Otherwise
/// the error carries its last log lines and a mount it left behind is detached.
async fn exited(mount: &Mount, status: std::process::ExitStatus) -> anyhow::Result<()> {
    if status.success() {
        return Ok(());
    }
    if is_mounted(&mount.point).await {
        detach(&mount.point);
    }

    Err(anyhow!(
        "byeol mount of {} exited ({status}): {}",
        mount.point,
        log_tail(&mount.log).await
    ))
}

/// True if `point` is a live mount point (a dead FUSE mount answers ENOTCONN and is not).
async fn is_mounted(point: &str) -> bool {
    Command::new("mountpoint")
        .arg("-q")
        .arg(point)
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

/// `syncfs` hands the kernel's dirty pages to the client, and an `fsync` of the root asks the
/// client to ship every change and answer only once the server has it on stable storage.
fn sync_root(root: &Path) -> std::io::Result<()> {
    let dir = std::fs::File::open(root)?;
    // SAFETY: syncfs only reads the open descriptor `dir` owns.
    if unsafe { libc::syncfs(dir.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }

    dir.sync_all()
}

/// True when process `pid` uses something at or below `point`. One that is gone or belongs to
/// someone this server may not look into does not.
fn uses(pid: u32, point: &str) -> bool {
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let inside = |link: PathBuf| std::fs::read_link(link).is_ok_and(|to| to.starts_with(point));
    let mut files = std::fs::read_dir(proc.join("fd"))
        .into_iter()
        .flatten()
        .flatten();
    let maps = std::fs::read_to_string(proc.join("maps")).unwrap_or_default();

    ["cwd", "exe", "root"]
        .iter()
        .any(|link| inside(proc.join(link)))
        || files.any(|file| inside(file.path()))
        || maps.contains(&format!(" {point}/"))
}

fn log_path(namespace: &str) -> PathBuf {
    Path::new(STATE_DIR).join(format!("{namespace}.log"))
}

fn token_path(namespace: &str) -> PathBuf {
    Path::new(STATE_DIR).join(format!("{namespace}.token"))
}

async fn log_tail(log: &Path) -> String {
    let text = tokio::fs::read_to_string(log).await.unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();

    lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS: &str = "fs-0123456789abcdef0123456789abcdef01234567";

    fn workspace(tls: bool) -> Workspace {
        Workspace {
            namespace: NS.to_string(),
            root: "/mnt/workspaces".to_string(),
            byeol: Byeol {
                server: "byeol.example.com:7000".to_string(),
                tls,
                disk: NS.to_string(),
                token: "v1.claims.mac".to_string(),
            },
        }
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn mount_point_trims_trailing_slashes() {
        assert_eq!(
            mount_point("/mnt/workspaces", "fs-abc"),
            "/mnt/workspaces/fs-abc"
        );
        assert_eq!(
            mount_point("/mnt/workspaces/", "fs-abc"),
            "/mnt/workspaces/fs-abc"
        );
    }

    #[test]
    fn the_mount_command_dials_the_server_and_reads_the_token_file() {
        let point = format!("/mnt/workspaces/{NS}");
        let token = token_path(NS);
        let state = Path::new("/var/lib/byeol");
        let plain = mount_command(&workspace(false), &point, &token, state);
        let tls = mount_command(&workspace(true), &point, &token, state);

        assert_eq!(plain.as_std().get_program(), "byeol");
        assert_eq!(
            args(&plain),
            [
                "mount",
                "--server",
                "byeol.example.com:7000",
                "--no-writeback-cache",
                "--token-file",
                &format!("/var/lib/byeol/{NS}.token"),
                "--cache-dir",
                &format!("/var/lib/byeol/{NS}.cache"),
                &point,
            ]
        );
        assert_eq!(args(&tls)[3], "--tls");
        assert_eq!(args(&tls).len(), 10);
    }

    // The real client refuses BYEOL_TOKEN next to --token-file, and nothing inherited from the
    // server rides along.
    #[test]
    fn the_mount_gets_no_token_in_its_environment_or_arguments() {
        let cmd = mount_command(
            &workspace(false),
            "/w",
            Path::new("/var/lib/byeol/w.token"),
            Path::new("/var/lib/byeol"),
        );
        let env: Vec<(String, Option<String>)> = cmd
            .as_std()
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect();

        assert_eq!(
            env,
            [(
                "PATH".to_string(),
                Some("/usr/local/bin:/usr/bin:/bin".to_string())
            )]
        );
        assert!(!args(&cmd).iter().any(|arg| arg.contains("v1.claims.mac")));
    }

    #[test]
    fn the_token_file_is_replaced_whole_and_only_its_owner_reads_it() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("byeol-token-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).expect("temp dir");
        let path = dir.join("fs-abc.token");
        // A temp file left by a crash, readable by all, must not lend the token its mode.
        let stale = path.with_extension("token.new");
        std::fs::write(&stale, "stale").expect("stale temp");
        std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o644)).expect("chmod");

        write_token(&path, "v1.first.mac").expect("first");
        write_token(&path, "v1.second.mac").expect("second");
        let text = std::fs::read_to_string(&path).expect("read");
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        let entries = std::fs::read_dir(&dir).expect("list").count();
        std::fs::remove_dir_all(&dir).expect("cleanup");

        assert_eq!(text, "v1.second.mac\n");
        assert_eq!(mode, 0o600);
        assert_eq!(entries, 1);
    }

    #[test]
    fn a_token_push_carries_only_the_token() {
        let push: TokenPush = serde_json::from_str(r#"{"token":"v1.a.b"}"#).expect("parse");

        assert_eq!(push.token, "v1.a.b");
    }

    #[test]
    fn parses_a_byeol_workspace_payload() {
        let body = serde_json::json!({
            "workspace": {
                "namespace": NS,
                "root": "/mnt/workspaces",
                "byeol": {
                    "server": "byeol.example.com:443",
                    "tls": true,
                    "disk": format!("{NS}-0123456789abcdef0123"),
                    "token": "v1.a.b"
                }
            },
            "microvmId": "microvm-123"
        })
        .to_string();
        let ws = parse_payload(&body).expect("parse").expect("workspace");

        assert_eq!(ws.byeol.server, "byeol.example.com:443");
        assert!(ws.byeol.tls);
        assert_eq!(ws.byeol.disk, format!("{NS}-0123456789abcdef0123"));
        assert_eq!(ws.byeol.token, "v1.a.b");
        assert_eq!(
            mount_point(&ws.root, &ws.namespace),
            format!("/mnt/workspaces/{NS}")
        );
    }

    #[test]
    fn a_run_payload_with_a_bad_namespace_is_refused() {
        for namespace in [
            "",
            "fs-abc",
            "../../etc",
            "fs-0123456789abcdef0123456789abcdef0123456/",
        ] {
            let workspace = serde_json::json!({ "workspace": {
                "namespace": namespace, "root": "/w",
                "byeol": { "server": "h:1", "disk": "d", "token": "t" },
            } });
            let nested = serde_json::json!({ "runHookPayload": workspace.to_string() });
            for body in [workspace.to_string(), nested.to_string()] {
                let refused = parse_payload(&body).err().expect("refused");
                assert!(format!("{refused:#}").contains("invalid namespace"));
            }
        }
    }

    #[test]
    fn tls_defaults_to_off() {
        let body = r#"{"workspace":{"namespace":"fs-0123456789abcdef0123456789abcdef01234567","root":"/w","byeol":{"server":"10.0.0.1:7000","disk":"fs-abc","token":"t"}}}"#;
        let ws = parse_payload(body).expect("parse").expect("workspace");

        assert!(!ws.byeol.tls);
    }

    // The old mount-s3 shape must fail the hook, not mount nothing and answer 200.
    #[test]
    fn a_payload_without_byeol_fails_loudly() {
        let body = r#"{"workspace":{"namespace":"fs-0123456789abcdef0123456789abcdef01234567","root":"/w","mount":{"bucket":"b","prefix":"fs-abc/"}}}"#;

        assert!(parse_payload(body).is_err());
    }

    #[test]
    fn stateless_payload_has_no_workspace() {
        assert!(parse_payload(r#"{"microvmId":"microvm-1"}"#)
            .expect("parse")
            .is_none());
    }

    // The shape Lambda actually delivers. Parsing only the flat one turned every
    // workspace mount into a silent no-op that still answered 200.
    #[test]
    fn parses_the_payload_lambda_nests_as_a_string() {
        let inner = r#"{"workspace":{"namespace":"fs-0123456789abcdef0123456789abcdef01234567","root":"/mnt/workspaces","byeol":{"server":"h:1","disk":"fs-abc","token":"t"}}}"#;
        let body =
            serde_json::json!({ "microvmId": "microvm-1", "runHookPayload": inner }).to_string();
        let ws = parse_payload(&body).expect("parse").expect("workspace");

        assert_eq!(ws.byeol.server, "h:1");
        assert_eq!(
            mount_point(&ws.root, &ws.namespace),
            format!("/mnt/workspaces/{NS}")
        );
    }

    #[test]
    fn parses_the_nested_payload_when_delivered_as_an_object() {
        let body = serde_json::json!({
            "microvmId": "microvm-1",
            "runHookPayload": {
                "workspace": {
                    "namespace": NS,
                    "root": "/mnt/workspaces",
                    "byeol": { "server": "h:1", "disk": "fs-abc", "token": "t" }
                }
            }
        })
        .to_string();
        let ws = parse_payload(&body).expect("parse").expect("workspace");

        assert_eq!(ws.byeol.disk, "fs-abc");
    }

    #[test]
    fn a_malformed_nested_payload_fails_loudly() {
        let body = serde_json::json!({ "runHookPayload": "{not json" }).to_string();

        assert!(parse_payload(&body).is_err());
    }

    const SHORT: Duration = Duration::from_millis(600);

    fn sync_ok(_: &Path) -> std::io::Result<()> {
        Ok(())
    }

    // What fsync of the root answers when the client could not ship: EIO, changes kept queued.
    fn sync_refused(_: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    }

    // An unreachable server: the client retries forever, so fsync of the root never returns.
    fn sync_hangs(_: &Path) -> std::io::Result<()> {
        std::thread::sleep(Duration::from_secs(2));
        Ok(())
    }

    // A stand-in for `byeol mount` that does `on_term` on SIGTERM, and the temp dir it lives in.
    // Returns once its trap is set, so a SIGTERM sent right away does not kill it outright.
    async fn fake_mount(on_term: &str) -> (Mount, PathBuf) {
        let dir = std::env::temp_dir().join(format!("byeol-mount-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).expect("temp dir");
        let log = dir.join("mount.log");
        let log_file = std::fs::File::create(&log).expect("log");
        let child = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "trap '{on_term}' TERM; echo ready; while :; do sleep 0.05; done"
            ))
            .stdout(log_file.try_clone().expect("log fd"))
            .stderr(log_file)
            .kill_on_drop(true)
            .spawn()
            .expect("spawn fake byeol");
        let point = dir.join("point");
        std::fs::create_dir(&point).expect("point");
        while !log_tail(&log).await.contains("ready") {
            sleep(MOUNT_POLL).await;
        }

        let mount = Mount {
            point: point.to_string_lossy().into_owned(),
            token_file: dir.join("w.token"),
            client: dir.join("byeol"),
            child,
            log,
            signalled: false,
        };

        (mount, dir)
    }

    // What `byeol status` says of a mount that another writer took the disk from.
    fn says_lost(mount: &Mount) {
        use std::os::unix::fs::PermissionsExt;

        let status =
            r#"{"lost": true, "read_only_reason": "3 changes had not reached the server"}"#;
        std::fs::write(&mount.client, format!("#!/bin/sh\necho '{status}'\n")).expect("client");
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&mount.client, mode).expect("chmod");
    }

    // The client lives and answers reads, but takes no write until the disk is mounted again.
    #[tokio::test]
    async fn a_mount_that_lost_its_place_is_mounted_again() {
        let (mount, dir) = fake_mount("").await;
        says_lost(&mount);
        let pid = mount.child.id().expect("pid");
        let mut user = Command::new("sleep")
            .arg("30")
            .current_dir(&mount.point)
            .kill_on_drop(true)
            .spawn()
            .expect("spawn");
        let mut state = WorkspaceMount {
            wanted: Some(workspace(false)),
            mounted: Some(mount),
            ended: false,
        };
        let (again, other) = fake_mount("").await;
        let why = state.ready_with(|_| async move { Ok(again) }).await;
        let ended = user.try_wait().expect("user").is_some();
        let settled = state.ready_with(|_| async { Err(anyhow!("again")) }).await;
        for dir in [dir, other] {
            std::fs::remove_dir_all(&dir).expect("cleanup");
        }
        let why = why.expect("mounted again").expect("why");

        assert!(why.contains("were lost"), "{why}");
        assert!(why.contains("3 changes"), "{why}");
        assert!(ended, "a process kept the old mount");
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        assert_eq!(settled.expect("the new one is fine"), None);
    }

    // Those writes are gone: waiting for them only runs out the hook's time.
    #[tokio::test]
    async fn a_lost_mount_is_not_waited_for_and_says_so() {
        let (mut mount, dir) = fake_mount("exit 1").await;
        says_lost(&mount);
        let wait = Duration::from_secs(5);
        let started = Instant::now();
        let flushed = flush_with(&mount, wait, sync_refused).await;
        let unmounted = unmount_with(&mut mount, wait, wait, sync_refused).await;
        let elapsed = started.elapsed();
        std::fs::remove_dir_all(&dir).expect("cleanup");

        for result in [flushed, unmounted] {
            let error = format!("{:#}", result.expect_err("lost"));
            assert!(error.contains("were lost"), "{error}");
        }
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    }

    #[tokio::test]
    async fn a_flush_the_client_confirms_succeeds() {
        let (mount, dir) = fake_mount("").await;
        let flushed = flush_with(&mount, SHORT, sync_ok).await;
        std::fs::remove_dir_all(&dir).expect("cleanup");

        flushed.expect("confirmed");
    }

    #[tokio::test]
    async fn a_flush_the_server_refuses_is_retried_then_fails() {
        let (mount, dir) = fake_mount("").await;
        let started = Instant::now();
        let flushed = flush_with(&mount, SHORT, sync_refused).await;
        std::fs::remove_dir_all(&dir).expect("cleanup");
        let error = format!("{:#}", flushed.expect_err("refused"));

        assert!(started.elapsed() >= FLUSH_RETRY);
        assert!(error.contains(&format!("flush {}", mount.point)), "{error}");
    }

    #[tokio::test]
    async fn a_flush_that_never_returns_fails_at_its_deadline() {
        let (mount, dir) = fake_mount("").await;
        let started = Instant::now();
        let flushed = flush_with(&mount, SHORT, sync_hangs).await;
        std::fs::remove_dir_all(&dir).expect("cleanup");
        let error = flushed.expect_err("timed out");

        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(format!("{error:#}").contains("did not confirm"));
    }

    #[tokio::test]
    async fn an_unmount_the_client_confirms_succeeds() {
        let (mut mount, dir) = fake_mount("exit 0").await;
        let unmounted = unmount_with(&mut mount, SHORT, SHORT, sync_ok).await;
        std::fs::remove_dir_all(&dir).expect("cleanup");

        unmounted.expect("confirmed");
    }

    #[tokio::test]
    async fn an_unmount_removes_the_token_file_even_when_it_fails() {
        let (mut mount, dir) = fake_mount("exit 3").await;
        write_token(&mount.token_file, "v1.claims.signature").expect("token");
        let unmounted = unmount_with(&mut mount, SHORT, SHORT, sync_ok).await;
        let left = mount.token_file.exists();
        std::fs::remove_dir_all(&dir).expect("cleanup");

        assert!(unmounted.is_err());
        assert!(!left);
    }

    // Server unreachable at the last ship: the client exits non-zero after its NOT SHIPPED line.
    #[tokio::test]
    async fn an_unmount_that_loses_changes_fails_with_the_clients_report() {
        let (mut mount, dir) = fake_mount(
            "echo byeol: NOT SHIPPED: 12 bytes of file data and 1 metadata changes were lost >&2; exit 1",
        )
        .await;
        let unmounted = unmount_with(&mut mount, SHORT, SHORT, sync_refused).await;
        // A retried /terminate must not read the dead client as a clean unmount.
        let retried = unmount_with(&mut mount, SHORT, SHORT, sync_ok).await;
        std::fs::remove_dir_all(&dir).expect("cleanup");
        let error = unmounted.expect_err("not shipped");
        let again = retried.expect_err("still not shipped");

        assert!(format!("{error:#}").contains("NOT SHIPPED: 12 bytes"));
        assert!(format!("{again:#}").contains("NOT SHIPPED: 12 bytes"));
    }

    // SIGTERM unmounts at once and the client ships after. The retry must not flush the bare
    // directory left at the point: it waits for the client and fails while it still runs.
    #[tokio::test]
    async fn a_retried_unmount_waits_for_the_client_instead_of_flushing_the_point() {
        let (mut mount, dir) = fake_mount("").await;
        let first = unmount_with(&mut mount, SHORT, SHORT, sync_hangs).await;
        let retried = unmount_with(&mut mount, SHORT, SHORT, sync_ok).await;
        std::fs::remove_dir_all(&dir).expect("cleanup");
        let error = retried.expect_err("still shipping");

        assert!(first.is_err());
        assert!(format!("{error:#}").contains("still shipping"));
        assert!(format!("{error:#}").contains("still running"));
    }

    #[tokio::test]
    async fn a_retried_unmount_succeeds_once_the_client_exits_cleanly() {
        let (mut mount, dir) = fake_mount("sleep 1; exit 0").await;
        let first = unmount_with(&mut mount, SHORT, SHORT, sync_hangs).await;
        let retried = unmount_with(&mut mount, SHORT, Duration::from_secs(3), sync_hangs).await;
        std::fs::remove_dir_all(&dir).expect("cleanup");

        assert!(first.is_err());
        retried.expect("shipped and exited");
    }

    #[tokio::test]
    async fn an_unmount_that_times_out_unflushed_fails() {
        let (mut mount, dir) = fake_mount("").await;
        let started = Instant::now();
        let unmounted = unmount_with(&mut mount, SHORT, SHORT, sync_hangs).await;
        let elapsed = started.elapsed();
        std::fs::remove_dir_all(&dir).expect("cleanup");
        let error = unmounted.expect_err("timed out");

        assert!(elapsed < Duration::from_secs(3));
        assert!(format!("{error:#}").contains("still running"));
        assert!(format!("{error:#}").contains("did not confirm"));
    }

    // The client reads the file again on every reconnect: without it the retries it still makes
    // could not say who they are, and what it holds would be lost.
    #[tokio::test]
    async fn the_token_file_stays_until_the_client_has_exited() {
        let (mut mount, dir) = fake_mount("sleep 1; exit 0").await;
        write_token(&mount.token_file, "v1.claims.signature").expect("token");
        let first = unmount_with(&mut mount, SHORT, SHORT, sync_hangs).await;
        let while_running = mount.token_file.exists();
        let retried = unmount_with(&mut mount, SHORT, Duration::from_secs(3), sync_hangs).await;
        let after = mount.token_file.exists();
        std::fs::remove_dir_all(&dir).expect("cleanup");

        assert!(first.is_err());
        assert!(while_running, "the token went while the client still ran");
        retried.expect("shipped and exited");
        assert!(!after, "the token outlived the client");
    }

    // A client that dies, say of the OOM killer, leaves a bare directory: the next namespaced exec
    // must run on a new mount, with the latest token, or not at all.
    #[tokio::test]
    async fn a_dead_mount_is_started_again_or_refused() {
        let (mount, dir) = fake_mount("").await;
        let pid = mount.child.id().expect("pid") as libc::pid_t;
        let mut state = WorkspaceMount {
            wanted: Some(workspace(false)),
            mounted: Some(mount),
            ended: false,
        };
        let none = |_| async { Err(anyhow!("no server")) };
        assert!(state.ready_with(none).await.expect("alive").is_none());
        assert!(state.renew("v1.fresh.mac").expect("renew"));

        // SAFETY: kill only signals the stand-in this test started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        state
            .mounted
            .as_mut()
            .expect("mount")
            .child
            .wait()
            .await
            .expect("dead");
        let refused = state.ready_with(none).await.expect_err("nothing to run on");
        assert!(format!("{refused:#}").contains("signal: 9"), "{refused:#}");
        assert!(format!("{refused:#}").contains("no server"));

        let (again, other) = fake_mount("").await;
        let mounted = state
            .ready_with(|ws| async move {
                assert_eq!(ws.byeol.token, "v1.fresh.mac");
                Ok(again)
            })
            .await
            .expect("mounted again");
        assert!(mounted.expect("why").contains("not mounted"));
        assert!(state.ready_with(none).await.expect("alive").is_none());

        state.mounted = None;
        state.ended = true;
        assert!(state.ready_with(none).await.is_err());
        for dir in [dir, other] {
            std::fs::remove_dir_all(&dir).expect("cleanup");
        }
    }

    // A sync of the bare directory a dead client leaves says nothing about what it held.
    #[tokio::test]
    async fn a_suspend_without_a_live_mount_fails() {
        let (mount, dir) = fake_mount("").await;
        let pid = mount.child.id().expect("pid") as libc::pid_t;
        let mut state = WorkspaceMount::default();
        state.flush_with(SHORT, sync_ok).await.expect("stateless");
        state.wanted = Some(workspace(false));
        let missing = state.flush_with(SHORT, sync_ok).await;
        state.mounted = Some(mount);
        let unmounted = state.flush_with(SHORT, sync_ok).await;

        state.mounted.as_mut().expect("mount").point = "/".to_string();
        state.flush_with(SHORT, sync_ok).await.expect("mounted");

        // SAFETY: kill only signals the stand-in this test started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        let child = &mut state.mounted.as_mut().expect("mount").child;
        child.wait().await.expect("dead");
        let dead = state.flush_with(SHORT, sync_ok).await;
        std::fs::remove_dir_all(&dir).expect("cleanup");

        for (result, why) in [
            (missing, "is not mounted"),
            (unmounted, "is not mounted"),
            (dead, "signal: 9"),
        ] {
            let error = format!("{:#}", result.expect_err(why));
            assert!(error.contains(why), "{error}");
        }
    }

    // The VM serves one workspace: another one must not be told that it is mounted.
    #[tokio::test]
    async fn a_second_run_for_another_workspace_conflicts() {
        let mut state = WorkspaceMount::default();
        let first = workspace(false);
        assert!(!state.conflicts(&first));
        state.wanted = Some(first.clone());
        assert!(!state.conflicts(&first));

        let mut namespace = first.clone();
        namespace.namespace = NS.replace('0', "1");
        let mut disk = first.clone();
        disk.byeol.disk = "other".to_string();
        let mut token = first.clone();
        token.byeol.token = "v1.other.mac".to_string();
        assert!(state.conflicts(&namespace));
        assert!(state.conflicts(&disk));
        assert!(state.conflicts(&workspace(true)));
        assert!(!state.conflicts(&token), "nothing runs on the first token");

        let (mount, dir) = fake_mount("").await;
        state.mounted = Some(mount);
        std::fs::remove_dir_all(&dir).expect("cleanup");
        assert!(!state.conflicts(&first));
        assert!(state.conflicts(&token));
    }

    // Whoever keeps the client busy may have written after the flush: only a clean exit says that
    // everything reached the server.
    #[tokio::test]
    async fn an_unmount_flushed_but_busy_fails() {
        let (mut mount, dir) = fake_mount("").await;
        let unmounted = unmount_with(&mut mount, SHORT, SHORT, sync_ok).await;
        std::fs::remove_dir_all(&dir).expect("cleanup");
        let error = format!("{:#}", unmounted.expect_err("still running"));

        assert!(error.contains("still running"), "{error}");
        assert!(error.contains("may be lost"), "{error}");
    }

    // A detached job, which no process group reaches, is stopped with whatever else uses the
    // workspace: asked first, killed when it does not listen. Others are left alone.
    #[tokio::test]
    async fn processes_that_use_the_workspace_are_stopped() {
        use std::os::unix::process::ExitStatusExt;

        let (mount, dir) = fake_mount("").await;
        let sh = |script: &str, cwd: &str| {
            let mut sh = Command::new("sh");
            sh.args(["-c", script]).current_dir(cwd).kill_on_drop(true);
            sh.process_group(0).spawn().expect("spawn")
        };
        let mut polite = sh(
            "trap 'echo saved > saved; exit 0' TERM; echo > ready; while :; do sleep 0.05; done",
            &mount.point,
        );
        let mut deaf = sh(
            &format!(
                "trap '' TERM; exec 7>{}/deaf; while :; do sleep 0.05; done",
                mount.point
            ),
            "/",
        );
        let mut other = sh("sleep 30", "/");
        let point = PathBuf::from(&mount.point);
        while !point.join("ready").exists() || !point.join("deaf").exists() {
            sleep(MOUNT_POLL).await;
        }
        let left = mount
            .stop_users(Instant::now() + Duration::from_secs(2))
            .await;
        let saved = std::fs::read_to_string(point.join("saved")).unwrap_or_default();
        let ended = polite.wait().await.expect("polite");
        let killed = deaf.wait().await.expect("deaf");
        std::fs::remove_dir_all(&dir).expect("cleanup");

        assert_eq!(left, 0);
        assert_eq!((saved.as_str(), ended.code()), ("saved\n", Some(0)));
        assert_eq!(killed.signal(), Some(libc::SIGKILL));
        assert!(other.try_wait().expect("other").is_none());
    }

    #[tokio::test]
    async fn the_log_tail_keeps_the_last_lines() {
        let log = std::env::temp_dir().join(format!("byeol-log-{}", uuid::Uuid::new_v4()));
        std::fs::write(&log, "one\ntwo\nthree\nfour\n").expect("write log");

        let tail = log_tail(&log).await;
        std::fs::remove_file(&log).expect("cleanup");

        assert_eq!(tail, "two | three | four");
    }
}
