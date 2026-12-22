//! Supervised services, behind `POST /services`.
//!
//! The harness sends the sandbox's whole service set on every acquire. A service
//! not yet running starts at once; one whose command, directory or environment
//! changed starts again; one no longer listed is stopped. Each runs under a loop
//! that restarts it when it exits, waiting 1 s, then twice as long each time up to
//! 30 s, back to 1 s after a run of 10 s or more. The loop lives in this server,
//! so it survives a suspend snapshot with the server.
//!
//! The status goes to files the harness reads with a shell command, the same files
//! its shell supervisor writes on other providers: `<dir>/<name>.sup` (supervisor
//! pid and boot id), `.state` (`running` or `backoff`), `.restarts` and `.log`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout_at, Duration, Instant};

use crate::kill_group;

const MAX_SERVICES: usize = 10;
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A run this long resets the backoff to one second.
const HEALTHY_RUN: Duration = Duration::from_secs(10);
const LOG_KEEP_BYTES: u64 = 512 * 1024;
const BOOT_ID_FILE: &str = "/proc/sys/kernel/random/boot_id";
/// How often a service that was asked to stop is looked for.
const STOP_POLL: Duration = Duration::from_millis(50);
const PATH: &str = "/usr/local/bin:/usr/bin:/bin:/opt/bin";

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ServiceSpec {
    pub name: String,
    pub command: String,
    /// Relative to `work_dir`; `work_dir` itself when absent.
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ServicesRequest {
    /// Absolute directory for the status files.
    pub dir: String,
    pub work_dir: String,
    #[serde(default)]
    pub env: HashMap<String, String>,
    pub services: Vec<ServiceSpec>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct ServiceStatus {
    pub name: String,
    pub state: &'static str,
    pub restarts: u64,
}

/// Every service this VM supervises, by name.
#[derive(Default)]
pub struct ServiceHost {
    running: Mutex<HashMap<String, Supervised>>,
    /// Set by `stop_all`: the VM ends and starts nothing any more.
    ended: AtomicBool,
}

struct Supervised {
    /// What it was started with; a change restarts it.
    started: (ServiceSpec, PathBuf, Vec<(String, String)>),
    dir: PathBuf,
    progress: Arc<Progress>,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct Progress {
    restarts: AtomicU64,
    /// The running child's pid (its process group), 0 while none runs.
    child: AtomicU32,
    /// Between an exit and the restart.
    waiting: AtomicBool,
}

impl ServiceHost {
    /// Makes the supervised set exactly `request.services` and answers their state. One that works
    /// under `mount`, the workspace, runs only while that is mounted.
    pub async fn declare(
        &self,
        request: ServicesRequest,
        mount: Option<&str>,
    ) -> anyhow::Result<Vec<ServiceStatus>> {
        let dir = PathBuf::from(&request.dir);
        validate(&request, &dir)?;
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let work_dir = PathBuf::from(&request.work_dir);
        let mut env = request.env;
        env.entry("HOME".to_string())
            .or_insert_with(|| request.work_dir.clone());
        for (key, value) in crate::CACHE_ENV {
            env.entry(key.to_string())
                .or_insert_with(|| value.to_string());
        }
        let mut env: Vec<(String, String)> = env.into_iter().collect();
        env.sort();
        let boot = std::fs::read_to_string(BOOT_ID_FILE).unwrap_or_default();
        let mut running = self.running.lock().await;
        if self.ended.load(Ordering::SeqCst) {
            bail!("the VM is terminating");
        }

        let wanted: Vec<&str> = request.services.iter().map(|s| s.name.as_str()).collect();
        let gone: Vec<String> = running
            .keys()
            .filter(|name| !wanted.contains(&name.as_str()))
            .cloned()
            .collect();
        for name in gone {
            if let Some(service) = running.remove(&name) {
                stop(&service);
                remove_files(&service.dir, &name);
            }
        }

        for spec in request.services {
            let cwd = match &spec.cwd {
                Some(cwd) => work_dir.join(cwd),
                None => work_dir.clone(),
            };
            let mount = mount
                .map(PathBuf::from)
                .filter(|root| cwd.starts_with(root));
            let started = (spec.clone(), cwd.clone(), env.clone());
            if let Some(service) = running.get(&spec.name) {
                if service.started == started && service.dir == dir {
                    continue;
                }
                stop(service);
            }
            let progress = Arc::new(Progress::default());
            std::fs::write(
                dir.join(format!("{}.sup", spec.name)),
                format!("{} {} rust\n", std::process::id(), boot.trim()),
            )?;
            let task = tokio::spawn(supervise(
                spec.clone(),
                (cwd, mount),
                env.clone(),
                dir.clone(),
                progress.clone(),
            ));
            running.insert(
                spec.name.clone(),
                Supervised {
                    started,
                    dir: dir.clone(),
                    progress,
                    task,
                },
            );
        }

        let mut status: Vec<ServiceStatus> = running
            .iter()
            .map(|(name, service)| ServiceStatus {
                name: name.clone(),
                state: if service.progress.waiting.load(Ordering::SeqCst) {
                    "backoff"
                } else {
                    "running"
                },
                restarts: service.progress.restarts.load(Ordering::SeqCst),
            })
            .collect();
        status.sort_by(|a, b| a.name.cmp(&b.name));

        Ok(status)
    }

    /// Starts every running service again: the mount it worked on was replaced.
    pub async fn restart(&self) {
        for service in self.running.lock().await.values() {
            let pid = service.progress.child.load(Ordering::SeqCst);
            if pid != 0 {
                kill_group(pid);
            }
        }
    }

    /// Stops every service for good, for the end of the VM: SIGTERM, and SIGKILL to what is left
    /// of its group half-way to `deadline`.
    pub async fn stop_all(&self, deadline: Instant) {
        self.ended.store(true, Ordering::SeqCst);
        let Ok(mut running) = timeout_at(deadline, self.running.lock()).await else {
            return;
        };
        let groups: Vec<libc::pid_t> = running
            .drain()
            .filter_map(|(_, service)| {
                service.task.abort();
                let pid = service.progress.child.swap(0, Ordering::SeqCst);
                (pid != 0).then_some(pid as libc::pid_t)
            })
            .collect();
        drop(running);
        let signal = |group: libc::pid_t, signal: libc::c_int| {
            // SAFETY: killpg only sends a signal, to a group `spawn` made.
            unsafe { libc::killpg(group, signal) == 0 }
        };
        for group in &groups {
            signal(*group, libc::SIGTERM);
        }
        let kill_at = Instant::now() + deadline.saturating_duration_since(Instant::now()) / 2;
        while Instant::now() < kill_at && groups.iter().any(|group| signal(*group, 0)) {
            sleep(STOP_POLL).await;
        }
        for group in &groups {
            signal(*group, libc::SIGKILL);
        }
    }
}

fn validate(request: &ServicesRequest, dir: &Path) -> anyhow::Result<()> {
    if !dir.is_absolute() || !Path::new(&request.work_dir).is_absolute() {
        bail!("dir and work_dir must be absolute");
    }
    if request.services.len() > MAX_SERVICES {
        bail!("at most {MAX_SERVICES} services");
    }
    for (index, spec) in request.services.iter().enumerate() {
        let valid = !spec.name.is_empty()
            && spec.name.len() <= 63
            && spec
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !spec.name.starts_with('-');
        if !valid
            || request.services[..index]
                .iter()
                .any(|s| s.name == spec.name)
        {
            bail!(
                "service name {:?} must be unique lowercase letters, digits and dashes",
                spec.name
            );
        }
        if spec.command.trim().is_empty() {
            bail!("service {} needs a command", spec.name);
        }
    }

    Ok(())
}

/// The restart loop: one run of the command at a time, its output appended to the log.
async fn supervise(
    spec: ServiceSpec,
    place: (PathBuf, Option<PathBuf>),
    env: Vec<(String, String)>,
    dir: PathBuf,
    progress: Arc<Progress>,
) {
    let file = |ext: &str| dir.join(format!("{}.{ext}", spec.name));
    let _ = std::fs::write(file("restarts"), "0\n");
    let mut backoff = Duration::from_secs(1);
    loop {
        progress.waiting.store(false, Ordering::SeqCst);
        trim_log(&file("log"));
        let _ = std::fs::write(file("state"), "running\n");
        let began = Instant::now();
        match spawn(&spec, &place, &env, &file("log")) {
            Ok(mut child) => {
                progress
                    .child
                    .store(child.id().unwrap_or(0), Ordering::SeqCst);
                let _ = child.wait().await;
            }
            Err(e) => {
                eprintln!("service {}: {e:#}", spec.name);
            }
        }
        progress.child.store(0, Ordering::SeqCst);
        let restarts = progress.restarts.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = std::fs::write(file("restarts"), format!("{restarts}\n"));
        let _ = std::fs::write(file("state"), "backoff\n");
        progress.waiting.store(true, Ordering::SeqCst);
        if began.elapsed() >= HEALTHY_RUN {
            backoff = Duration::from_secs(1);
        }
        sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

fn spawn(
    spec: &ServiceSpec,
    (cwd, mount): &(PathBuf, Option<PathBuf>),
    env: &[(String, String)],
    log: &Path,
) -> anyhow::Result<tokio::process::Child> {
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)?;
    let err = out.try_clone()?;
    let mut command = match mount {
        Some(mount) => crate::mount::bash_in(mount),
        None => Command::new("bash"),
    };
    // Again inside, as the workspace's own bash starts in its root.
    let cwd = shlex::try_quote(cwd.to_str().context("cwd is not UTF-8")?)?;
    let child = command
        .arg("-lc")
        .arg(format!("cd {cwd} || exit 1\n{}", spec.command))
        .current_dir("/")
        .env_clear()
        .env("PATH", PATH)
        .env("TMPDIR", "/tmp")
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        // Its own group, so stopping the service stops everything it started.
        .process_group(0)
        .spawn()
        .with_context(|| format!("start service {}", spec.name))?;

    Ok(child)
}

fn stop(service: &Supervised) {
    service.task.abort();
    let pid = service.progress.child.swap(0, Ordering::SeqCst);
    if pid != 0 {
        kill_group(pid);
    }
}

fn remove_files(dir: &Path, name: &str) {
    for ext in ["sup", "state", "restarts", "log"] {
        let _ = std::fs::remove_file(dir.join(format!("{name}.{ext}")));
    }
}

/// Keeps a crash-looping service's log from filling the disk: past twice the cap, the tail stays.
fn trim_log(log: &Path) {
    let Ok(meta) = std::fs::metadata(log) else {
        return;
    };
    if meta.len() <= LOG_KEEP_BYTES * 2 {
        return;
    }
    if let Ok(bytes) = std::fs::read(log) {
        let keep = &bytes[bytes.len() - LOG_KEEP_BYTES as usize..];
        let _ = std::fs::write(log, keep);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(dir: &Path, services: Vec<ServiceSpec>) -> ServicesRequest {
        ServicesRequest {
            dir: dir.join("services").display().to_string(),
            work_dir: dir.display().to_string(),
            env: HashMap::from([("GREETING".to_string(), "up".to_string())]),
            services,
        }
    }

    fn spec(name: &str, command: &str) -> ServiceSpec {
        ServiceSpec {
            name: name.to_string(),
            command: command.to_string(),
            cwd: None,
        }
    }

    fn read(dir: &Path, file: &str) -> String {
        std::fs::read_to_string(dir.join("services").join(file))
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    #[tokio::test]
    async fn a_service_that_exits_restarts_with_backoff_and_logs() {
        let root = std::env::temp_dir().join(format!("services-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let host = ServiceHost::default();
        host.declare(
            request(&root, vec![spec("flappy", "echo $GREETING; exit 1")]),
            None,
        )
        .await
        .unwrap();
        sleep(Duration::from_millis(3_500)).await;

        let restarts: u64 = read(&root, "flappy.restarts").parse().unwrap();
        // Exits at 0 s, 1 s and 3 s: the waits are 1 s then 2 s.
        assert!((2..=3).contains(&restarts), "restarts {restarts}");
        assert!(read(&root, "flappy.log").starts_with("up\nup"));
        let sup = read(&root, "flappy.sup");
        assert!(
            sup.starts_with(&format!("{} ", std::process::id())),
            "{sup}"
        );

        host.declare(request(&root, vec![]), None).await.unwrap();
        assert!(!root.join("services/flappy.sup").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn an_unchanged_service_keeps_running_and_a_changed_one_starts_again() {
        let root = std::env::temp_dir().join(format!("services-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let host = ServiceHost::default();
        let first = host
            .declare(request(&root, vec![spec("web", "sleep 30")]), None)
            .await
            .unwrap();
        assert_eq!(first[0].state, "running");
        let mut pid = 0;
        for _ in 0..50 {
            pid = host.running.lock().await["web"]
                .progress
                .child
                .load(Ordering::SeqCst);
            if pid != 0 {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
        assert_ne!(pid, 0, "the service never started");
        host.declare(request(&root, vec![spec("web", "sleep 30")]), None)
            .await
            .unwrap();
        assert_eq!(
            host.running.lock().await["web"]
                .progress
                .child
                .load(Ordering::SeqCst),
            pid
        );

        host.declare(request(&root, vec![spec("web", "sleep 31")]), None)
            .await
            .unwrap();
        assert!(
            crate::wait_gone(pid as libc::pid_t).await,
            "old run still alive"
        );
        host.declare(request(&root, vec![]), None).await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    // The VM ends: services stop before the last flush, may save first, and none starts again.
    #[tokio::test]
    async fn stopped_services_stay_stopped() {
        let root = std::env::temp_dir().join(format!("services-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let host = ServiceHost::default();
        let command =
            "trap 'echo saved > saved; exit 0' TERM; echo > ready; while :; do sleep 0.05; done";
        let services = || vec![spec("web", command)];
        host.declare(request(&root, services()), None)
            .await
            .unwrap();
        while !root.join("ready").exists() {
            sleep(Duration::from_millis(50)).await;
        }
        host.stop_all(Instant::now() + Duration::from_secs(2)).await;
        let saved = std::fs::read_to_string(root.join("saved")).unwrap_or_default();
        std::fs::remove_file(root.join("ready")).unwrap();
        let refused = host.declare(request(&root, services()), None).await;
        sleep(Duration::from_millis(1_500)).await;
        let again = root.join("ready").exists();
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(saved, "saved\n");
        assert!(refused.is_err());
        assert!(!again, "a service started again");
    }

    // Its workspace is down, say while its mount is replaced: a run now would write beside it.
    #[tokio::test]
    async fn a_service_waits_for_its_workspace() {
        let root = std::env::temp_dir().join(format!("services-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let host = ServiceHost::default();
        let services = vec![spec("web", "echo > started; sleep 30")];
        let mount = root.display().to_string();
        host.declare(request(&root, services), Some(&mount))
            .await
            .unwrap();
        sleep(Duration::from_millis(1_500)).await;
        let started = root.join("started").exists();
        let restarts: u64 = read(&root, "web.restarts").parse().unwrap_or(0);
        host.stop_all(Instant::now()).await;
        let _ = std::fs::remove_dir_all(&root);

        assert!(!started, "it ran on the bare folder");
        assert!(restarts > 0, "it is tried again");
    }

    #[tokio::test]
    async fn a_bad_name_is_refused() {
        let host = ServiceHost::default();
        let root = std::env::temp_dir();
        for name in ["../etc", "Web", "", "-x"] {
            assert!(host
                .declare(request(&root, vec![spec(name, "true")]), None)
                .await
                .is_err());
        }
        let twice = vec![spec("a", "true"), spec("a", "true")];
        assert!(host.declare(request(&root, twice), None).await.is_err());
    }
}
