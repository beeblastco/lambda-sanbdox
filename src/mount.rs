//! The file system workspace of a MicroVM, from the `/run` lifecycle hook to `/terminate`.
//!
//! The harness sends the workspace's file system disk, the server that holds it and a short-lived,
//! disk-scoped token in the MicroVM `runHookPayload` (the body of `POST /run`). Everything the
//! mount needs then goes through `file-system session`, which knows how the mount stands: `up` before
//! each namespaced exec, `flush` for `/suspend`, `down` for `/terminate`, and `exec` around every
//! command, so none runs on the bare folder. The token is only ever in the environment of `up`.
//! Any code the agent runs as root can still read the file `file-system` keeps it in, so the token must
//! stay scoped to this one disk.

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::{anyhow, Context};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::time::{error::Elapsed, timeout};

use crate::validate_namespace;

/// Path the harness posts a fresh mount token to.
pub const TOKEN_PATH: &str = "/workspace/token";
/// Path the harness posts to before it deletes the VM.
pub const END_PATH: &str = "/workspace/end";

pub(crate) const FILE_SYSTEM_BINARY: &str = "file-system";
/// `file-system session`'s own exit codes.
const LOST: i32 = 3;
const IN_USE: i32 = 4;
const RETRY: i32 = 5;
/// `/exec` waits this long for a dead or cut off mount, on top of its own timeout.
const EXEC_WAIT: Duration = Duration::from_secs(30);
/// Within the 30 s of `runTimeoutInSeconds`.
const RUN_WAIT: Duration = Duration::from_secs(25);
/// A token push only has to hand the token over.
const RENEW_WAIT: Duration = Duration::from_secs(5);
/// Within the 10 s of `suspendTimeoutInSeconds`.
const SUSPEND_WAIT: Duration = Duration::from_secs(8);
/// With `QUIET_WAIT` before it, within the 10 s of `terminateTimeoutInSeconds`.
const TERMINATE_WAIT: Duration = Duration::from_secs(7);
/// How long `END_PATH` waits for an exec that is still mounting. With `END_DOWN_WAIT` after it,
/// within the 70 s the harness waits.
pub const END_LOCK_WAIT: Duration = Duration::from_secs(33);
const END_DOWN_WAIT: Duration = Duration::from_secs(30);
/// How long `/terminate` gives services and a running exec to end before the last flush.
pub const QUIET_WAIT: Duration = Duration::from_secs(2);
/// What `file-system session` may take past its own `--timeout`.
const ANSWER_SLACK: Duration = Duration::from_secs(1);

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

/// The workspace `/run` mounts: disk `fileSystem.disk` at `{root}/{namespace}`.
#[derive(Clone, Deserialize)]
pub struct Workspace {
    pub namespace: String,
    pub root: String,
    #[serde(rename = "fileSystem")]
    pub file_system: FileSystem,
}

/// How to reach the disk. No `Debug`, so the token cannot reach a log by accident.
#[derive(Clone, Deserialize)]
pub struct FileSystem {
    /// `host:port` of the file server.
    pub server: String,
    #[serde(default)]
    pub tls: bool,
    pub disk: String,
    /// HMAC token for `disk`, minted by the harness.
    pub token: String,
}

/// Body of `POST /workspace/token`: a fresh token for the disk `/run` mounted.
#[derive(Deserialize)]
pub struct TokenPush {
    pub token: String,
}

/// Body of `POST /workspace/end`.
#[derive(Default, Deserialize)]
pub struct EndRequest {
    /// Where to look for mounts in a VM without a workspace.
    pub root: Option<String>,
}

/// Writes that were lost. It comes with every answer until a request acknowledges its `id`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Notice {
    pub id: u64,
    pub text: String,
}

/// What `file-system session` says about the mount.
#[derive(Deserialize)]
struct Answer {
    error: Option<String>,
    notice: Option<Notice>,
    /// `up` made a new mount.
    #[serde(default)]
    fresh: bool,
}

/// A mounted workspace, ready for an exec.
#[derive(Debug, Default)]
pub struct Ready {
    pub notice: Option<Notice>,
    /// The first `up` to answer for this mount: what may still run on an older one starts again.
    pub replaced: bool,
}

/// Why there is no workspace to run on: `error` is what `/exec` answers under that name.
#[derive(Debug)]
pub struct NotReady {
    pub error: &'static str,
    pub why: String,
}

/// The workspace `/run` asked for. Its mount survives the suspend snapshot and reconnects on its own,
/// so `/resume` has nothing to do.
pub struct WorkspaceMount {
    /// The `file-system` program that holds the mount.
    client: PathBuf,
    /// With the latest token the harness sent.
    wanted: Option<Workspace>,
    /// The workspace was mounted once.
    mounted: bool,
    /// `/terminate` came: the workspace is not mounted again.
    pub ended: bool,
}

impl Default for WorkspaceMount {
    fn default() -> Self {
        WorkspaceMount {
            client: FILE_SYSTEM_BINARY.into(),
            wanted: None,
            mounted: false,
            ended: false,
        }
    }
}

impl WorkspaceMount {
    /// Mounts `workspace` for `/run` and answers where; again for the same one is fine. None when
    /// the VM runs another one, or this one with another token.
    pub async fn run(&mut self, workspace: Workspace) -> anyhow::Result<Option<String>> {
        if self.conflicts(&workspace) {
            return Ok(None);
        }
        self.wanted = Some(workspace);
        self.up(None, RUN_WAIT)
            .await
            .map_err(|refused| anyhow!(refused.why))?;

        Ok(self.point())
    }

    /// Before an exec that names the folder `asked`: the workspace is mounted, again if it has to
    /// be. `ack` is the newest notice the harness passed on. None when `/run` asked for no
    /// workspace.
    pub async fn ready(
        &mut self,
        asked: &Path,
        ack: Option<u64>,
    ) -> Result<Option<Ready>, NotReady> {
        let Some(point) = self.point() else {
            return Ok(None);
        };
        if asked != Path::new(&point) {
            return Err(NotReady {
                error: "workspace_unavailable",
                why: format!(
                    "this VM has its workspace at {point}, not {}",
                    asked.display()
                ),
            });
        }

        self.up(ack, EXEC_WAIT).await.map(Some)
    }

    /// Takes a fresh token, and hands it to the mount. A mount that cannot take it now gets it with
    /// the next exec. None when the VM has no workspace.
    pub async fn renew(&mut self, token: &str) -> Option<Ready> {
        self.wanted.as_mut()?.file_system.token = token.to_string();
        let renewed = self.up(None, RENEW_WAIT).await;

        Some(renewed.unwrap_or_else(|refused| {
            eprintln!("file-system: the new token waits: {}", refused.why);
            Ready::default()
        }))
    }

    /// Before `/suspend`: everything written is on the server. Lost writes do not hold it up: no
    /// wait brings them back, and the next exec says so.
    pub async fn flush(&self) -> anyhow::Result<()> {
        match self.save(&["flush"], SUSPEND_WAIT).await? {
            (LOST, _) => Ok(()),
            (_, why) => why.map_or(Ok(()), |why| Err(anyhow!(why))),
        }
    }

    /// For `/terminate`: stops what uses the workspace, saves it and takes it down. Ok only when
    /// everything is on the server; a retry asks the same mount again.
    pub async fn end(&self) -> anyhow::Result<()> {
        let (_, why) = self
            .save(&["down", "--stop-users", "1"], TERMINATE_WAIT)
            .await?;

        why.map_or(Ok(()), |why| Err(anyhow!(why)))
    }

    /// For a harness that deletes the VM next: `end` with more time, for every mount under the
    /// workspace's root, or under `root` in a VM without one. The exit code and output of
    /// `file-system session`; the VM serves on when it is kept.
    pub async fn release(&self, root: Option<&str>) -> anyhow::Result<Output> {
        let own = self.wanted.as_ref().map(|wanted| wanted.root.as_str());
        let root = own.or(root).context("this VM has no workspace")?;
        let args = ["down", "--stop-users", "10", "--all", root];

        self.file_system(&args, None, END_DOWN_WAIT, None).await
    }

    /// Where the workspace belongs, mounted or not.
    pub fn point(&self) -> Option<String> {
        self.wanted
            .as_ref()
            .map(|wanted| mount_point(&wanted.root, &wanted.namespace))
    }

    fn conflicts(&self, asked: &Workspace) -> bool {
        let place = |ws: &Workspace| {
            let file_system = &ws.file_system;
            (
                mount_point(&ws.root, &ws.namespace),
                file_system.server.clone(),
                file_system.tls,
                file_system.disk.clone(),
            )
        };

        self.wanted.as_ref().is_some_and(|wanted| {
            let retoken = self.mounted && wanted.file_system.token != asked.file_system.token;
            retoken || place(wanted) != place(asked)
        })
    }

    async fn up(&mut self, ack: Option<u64>, wait: Duration) -> Result<Ready, NotReady> {
        let refused = |error, why| Err(NotReady { error, why });
        if self.ended {
            return refused("workspace_unmounted", "the VM is terminating".to_string());
        }
        let Some(wanted) = &self.wanted else {
            return Ok(Ready::default());
        };
        let ack = ack.map(|id| id.to_string());
        let mut args = vec!["up", "--server", &wanted.file_system.server];
        args.extend(wanted.file_system.tls.then_some("--tls"));
        args.extend(ack.iter().flat_map(|id| ["--ack", id]));
        let (code, answer) = match self
            .session(&args, wait, Some(&wanted.file_system.token))
            .await
        {
            Ok(answered) => answered,
            Err(error) => {
                // A mount that is slow to answer may still hold unsaved writes.
                let late = error.is::<Elapsed>();
                let name = if late {
                    "workspace_unavailable"
                } else {
                    "workspace_unmounted"
                };
                return refused(name, format!("{error:#}"));
            }
        };
        if code != 0 {
            let error = match code {
                IN_USE | RETRY => "workspace_unavailable",
                _ => "workspace_unmounted",
            };
            return refused(error, answer.text());
        }
        self.mounted = true;

        Ok(Ready {
            notice: answer.notice,
            replaced: answer.fresh,
        })
    }

    /// Runs a command that saves the workspace. Its exit code, and why it did not save everything.
    async fn save(&self, args: &[&str], wait: Duration) -> anyhow::Result<(i32, Option<String>)> {
        if self.wanted.is_none() {
            return Ok((0, None));
        }
        let (code, answer) = self.session(args, wait, None).await?;

        Ok((code, (code != 0).then(|| answer.text())))
    }

    async fn session(
        &self,
        args: &[&str],
        wait: Duration,
        token: Option<&str>,
    ) -> anyhow::Result<(i32, Answer)> {
        let output = self.file_system(args, self.point(), wait, token).await?;
        let answer = serde_json::from_slice(&output.stdout).map_err(|_| {
            anyhow!(
                "this image has no file-system that knows `file-system session` ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )
        })?;

        Ok((output.status.code().unwrap_or(-1), answer))
    }

    /// `file-system session <args> [<mount point>]`. The environment is cleared, so nothing inherited
    /// rides along, and the token never becomes an argument.
    async fn file_system(
        &self,
        args: &[&str],
        point: Option<String>,
        wait: Duration,
        token: Option<&str>,
    ) -> anyhow::Result<Output> {
        let mut command = Command::new(&self.client);
        command
            .arg("session")
            .args(args)
            .args(["--json", "--timeout", &wait.as_secs().to_string()])
            .args(point)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .envs(token.map(|token| ("FILE_SYSTEM_TOKEN", token)))
            .stdin(Stdio::null())
            .kill_on_drop(true);

        timeout(wait + ANSWER_SLACK, command.output())
            .await
            .with_context(|| format!("file-system session did not answer within {wait:?}"))?
            .context("this image has no file-system to mount the workspace with")
    }
}

impl Answer {
    fn text(&self) -> String {
        let notice = self.notice.as_ref().map(|notice| notice.text.as_str());
        let texts: Vec<&str> = self.error.as_deref().into_iter().chain(notice).collect();

        texts.join(": ")
    }
}

/// A bash that runs in the workspace mounted at `point`, or nowhere: `file-system session exec` answers
/// 125 when it is not mounted.
pub fn bash_in(point: &Path) -> Command {
    let mut command = Command::new(FILE_SYSTEM_BINARY);
    command
        .args(["session", "exec"])
        .arg(point)
        .args(["--", "bash"]);

    command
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const NS: &str = "fs-0123456789abcdef0123456789abcdef01234567";

    fn workspace(tls: bool) -> Workspace {
        Workspace {
            namespace: NS.to_string(),
            root: "/mnt/workspaces".to_string(),
            file_system: FileSystem {
                server: "file-system.example.com:7000".to_string(),
                tls,
                disk: NS.to_string(),
                token: "v1.claims.mac".to_string(),
            },
        }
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
    fn a_token_push_carries_only_the_token() {
        let push: TokenPush = serde_json::from_str(r#"{"token":"v1.a.b"}"#).expect("parse");

        assert_eq!(push.token, "v1.a.b");
    }

    #[test]
    fn parses_a_file_system_workspace_payload() {
        let body = serde_json::json!({
            "workspace": {
                "namespace": NS,
                "root": "/mnt/workspaces",
                "fileSystem": {
                    "server": "file-system.example.com:443",
                    "tls": true,
                    "disk": format!("{NS}-0123456789abcdef0123"),
                    "token": "v1.a.b"
                }
            },
            "microvmId": "microvm-123"
        })
        .to_string();
        let ws = parse_payload(&body).expect("parse").expect("workspace");

        assert_eq!(ws.file_system.server, "file-system.example.com:443");
        assert!(ws.file_system.tls);
        assert_eq!(ws.file_system.disk, format!("{NS}-0123456789abcdef0123"));
        assert_eq!(ws.file_system.token, "v1.a.b");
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
                "fileSystem": { "server": "h:1", "disk": "d", "token": "t" },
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
        let body = r#"{"workspace":{"namespace":"fs-0123456789abcdef0123456789abcdef01234567","root":"/w","fileSystem":{"server":"10.0.0.1:7000","disk":"fs-abc","token":"t"}}}"#;
        let ws = parse_payload(body).expect("parse").expect("workspace");

        assert!(!ws.file_system.tls);
    }

    // The old mount-s3 shape must fail the hook, not mount nothing and answer 200.
    #[test]
    fn a_payload_without_file_system_fails_loudly() {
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
        let inner = r#"{"workspace":{"namespace":"fs-0123456789abcdef0123456789abcdef01234567","root":"/mnt/workspaces","fileSystem":{"server":"h:1","disk":"fs-abc","token":"t"}}}"#;
        let body =
            serde_json::json!({ "microvmId": "microvm-1", "runHookPayload": inner }).to_string();
        let ws = parse_payload(&body).expect("parse").expect("workspace");

        assert_eq!(ws.file_system.server, "h:1");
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
                    "fileSystem": { "server": "h:1", "disk": "fs-abc", "token": "t" }
                }
            }
        })
        .to_string();
        let ws = parse_payload(&body).expect("parse").expect("workspace");

        assert_eq!(ws.file_system.disk, "fs-abc");
    }

    #[test]
    fn a_malformed_nested_payload_fails_loudly() {
        let body = serde_json::json!({ "runHookPayload": "{not json" }).to_string();

        assert!(parse_payload(&body).is_err());
    }

    /// A `file-system` that notes how it was called and answers as `script` says.
    fn fake(script: &str) -> (WorkspaceMount, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("file-system-session-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("root").join(NS)).expect("temp dir");
        let client = dir.join("file-system");
        let calls = dir.join("calls").display().to_string();
        let body = format!(
            "#!/bin/sh\necho \"$FILE_SYSTEM_TOKEN|$TMPDIR|$*\" >> {calls}\nsay() {{ echo \"{{\\\"error\\\": $2, \\\"notice\\\": $3}}\"; exit $1; }}\n{script}\n"
        );
        std::fs::write(&client, body).expect("write the fake");
        std::fs::set_permissions(&client, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let mut wanted = workspace(true);
        wanted.root = dir.join("root").display().to_string();
        let mount = WorkspaceMount {
            client,
            wanted: Some(wanted),
            ..WorkspaceMount::default()
        };

        (mount, dir)
    }

    /// The folder an exec for the VM's own workspace asks for.
    fn own(mount: &WorkspaceMount) -> PathBuf {
        mount.point().expect("a workspace").into()
    }

    fn calls(dir: &Path) -> Vec<String> {
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap_or_default();
        let point = format!(" {}/root/{NS}", dir.display());

        calls.lines().map(|call| call.replace(&point, "")).collect()
    }

    // The token is in the environment of `up` alone, and nothing of the server's rides along.
    #[tokio::test]
    async fn every_step_is_one_file_system_session_command() {
        let (mut mount, dir) = fake("say 0 null null");
        let asked = own(&mount);
        let first = mount
            .ready(&asked, None)
            .await
            .expect("up")
            .expect("a workspace");
        mount.ready(&asked, Some(7)).await.expect("up again");
        assert!(mount.renew("v2.next").await.is_some());
        mount.flush().await.expect("flush");
        mount.end().await.expect("end");
        let released = mount.release(Some("/other")).await.expect("release");

        let up = "session up --server file-system.example.com:7000 --tls";
        assert!(!first.replaced && released.status.success());
        assert_eq!(
            calls(&dir),
            [
                format!("v1.claims.mac||{up} --json --timeout 30"),
                format!("v1.claims.mac||{up} --ack 7 --json --timeout 30"),
                format!("v2.next||{up} --json --timeout 5"),
                "||session flush --json --timeout 8".to_string(),
                "||session down --stop-users 1 --json --timeout 7".to_string(),
                format!(
                    "||session down --stop-users 10 --all {}/root --json --timeout 30",
                    dir.display()
                ),
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_exec_hears_what_was_lost_and_why_there_is_no_mount() {
        let lost = r#"say 0 null '{"id": 9, "text": "killed"}'"#;
        let (mut mount, dir) = fake(lost);
        let ready = mount
            .ready(&own(&mount), None)
            .await
            .expect("up")
            .expect("a workspace");
        assert_eq!(ready.notice.expect("a notice").text, "killed");
        let _ = std::fs::remove_dir_all(dir);

        for (script, error, why) in [
            (
                r#"say 5 '"cut off"' null"#,
                "workspace_unavailable",
                "cut off",
            ),
            (
                r#"say 4 '"in use"' null"#,
                "workspace_unavailable",
                "in use",
            ),
            (
                r#"say 7 '"bad token"' null"#,
                "workspace_unmounted",
                "bad token",
            ),
            (
                "echo usage >&2; exit 1",
                "workspace_unmounted",
                "no file-system that knows `file-system session`",
            ),
        ] {
            let (mut mount, dir) = fake(script);
            let refused = mount.ready(&own(&mount), None).await.expect_err("no mount");
            assert_eq!(refused.error, error);
            assert!(refused.why.contains(why), "{}", refused.why);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    // The harness deletes a VM that says "unmounted", so a slow mount and a wrong name never do.
    #[tokio::test]
    async fn a_mount_that_is_slow_and_an_exec_for_another_folder_keep_the_vm() {
        let (mut mount, dir) = fake("sleep 30");
        let late = mount.up(None, Duration::ZERO).await.expect_err("no answer");
        assert_eq!(late.error, "workspace_unavailable");
        assert!(late.why.contains("did not answer"), "{}", late.why);
        let _ = std::fs::remove_dir_all(dir);

        let (mut mount, dir) = fake("say 0 null null");
        let other = Path::new("/other").join(NS);
        let refused = mount.ready(&other, None).await.expect_err("another root");
        assert_eq!(refused.error, "workspace_unavailable");
        assert_eq!(calls(&dir), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn services_start_again_on_every_new_mount_also_after_an_up_that_timed_out() {
        let (mut mount, dir) = fake(r#"echo "{\"fresh\": $(cat ${0%file-system}fresh)}""#);
        // Its mount came up later, and services started on it.
        assert!(mount.up(None, Duration::ZERO).await.is_err());
        for fresh in [true, false] {
            std::fs::write(dir.join("fresh"), fresh.to_string()).expect("write");
            let ready = mount.ready(&own(&mount), None).await.expect("up");
            assert_eq!(ready.expect("a workspace").replaced, fresh);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    // A lost write stays an error of `/terminate`; before a suspend no wait brings it back.
    #[tokio::test]
    async fn only_what_can_still_be_saved_stops_a_suspend_and_every_loss_fails_a_terminate() {
        let lost = r#"say 3 null '{"id": 9, "text": "killed"}'"#;
        let (mount, dir) = fake(lost);
        mount.flush().await.expect("nothing left to save");
        let ended = mount.end().await.expect_err("writes were lost");
        assert_eq!(ended.to_string(), "killed");
        let _ = std::fs::remove_dir_all(dir);

        let (mount, dir) = fake(r#"say 5 '"cut off"' null"#);
        assert!(mount.flush().await.is_err());
        assert!(mount.end().await.is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_vm_without_a_workspace_and_one_that_ends_mount_nothing() {
        let mut none = WorkspaceMount::default();
        assert!(none
            .ready(Path::new("/w"), None)
            .await
            .expect("no workspace")
            .is_none());
        assert!(none.renew("token").await.is_none());
        none.flush().await.expect("nothing to flush");
        none.end().await.expect("nothing to end");

        let (mut mount, dir) = fake("say 0 null null");
        mount.ended = true;
        let refused = mount
            .ready(&own(&mount), None)
            .await
            .expect_err("terminating");
        assert_eq!(refused.error, "workspace_unmounted");
        assert_eq!(calls(&dir), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_second_run_for_another_workspace_conflicts() {
        let (mut mount, dir) = fake("say 0 null null");
        let first = mount.wanted.take().expect("a workspace");
        assert!(mount.run(first.clone()).await.expect("up").is_some());
        assert!(mount.run(first.clone()).await.expect("again").is_some());

        let mut others = [first.clone(), first.clone(), first];
        others[0].namespace = "fs-1123456789abcdef0123456789abcdef01234567".to_string();
        others[1].file_system.disk = "another".to_string();
        others[2].file_system.token = "another".to_string();
        for other in others {
            assert!(mount.run(other).await.expect("a conflict").is_none());
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
