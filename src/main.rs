//! HTTP server entrypoint for the AWS Lambda MicroVM sandbox image.
//!
//! A MicroVM runs this container as a long-lived server. Two listeners, both
//! bound to 0.0.0.0:
//!   - **:8080** — the exec API the proxy routes external 443 to. `POST /exec`
//!     takes the sandbox request JSON and returns a structured exec response.
//!     `POST /mcp` relays one JSON-RPC message to a stdio MCP server it keeps running.
//!     `POST /workspace/token` rewrites the token file the workspace mount reads.
//!     `POST /workspace/end` stops the running exec and saves the workspace before a release.
//!     `POST /services` sets the services the server keeps running.
//!   - **:9000** — the lifecycle hooks Lambda calls (`/run` mounts the workspace's
//!     file system disk; `/suspend`/`/terminate` flush it). Configured via `--hooks` at
//!     image-create time; both ports must be `EXPOSE`d in the Dockerfile.

use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    routing::post,
    Json, Router,
};
use lambda_microvm_agent_sandbox::{
    burst,
    mcp::{McpHost, McpRequest},
    mount::{
        self, EndRequest, NotReady, TokenPush, Workspace, WorkspaceMount, END_LOCK_WAIT, END_PATH,
        QUIET_WAIT, TOKEN_PATH,
    },
    namespaced_dir, run_exec_until,
    services::{ServiceHost, ServicesRequest},
    ExecRequest, ExecResponse, MAX_REQUEST_BYTES,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{watch, Mutex};
use tokio::time::{sleep, timeout, timeout_at, Instant};

const EXEC_PORT: u16 = 8080;
const HOOKS_PORT: u16 = 9000;
/// How long an exec that runs when `/terminate` comes may still take, within `QUIET_WAIT`.
const EXEC_GRACE: Duration = Duration::from_millis(1000);
/// What `/terminate` keeps of `QUIET_WAIT` for a mount or a flush that still runs.
const LOCK_WAIT: Duration = Duration::from_millis(600);
const TERMINATING: &str = "the VM is terminating";
const HOOK_BASE: &str = "/aws/lambda-microvms/runtime/v1";

#[derive(Clone)]
struct AppState {
    // Serialize execs: cpu_usec is a delta of a process-wide counter, so overlapping
    // children would corrupt each other's accounting. One exec at a time keeps it exact.
    exec_lock: Arc<Mutex<()>>,
    workspace: Arc<Mutex<WorkspaceMount>>,
    // True once `/terminate` came: nothing starts any more and a running exec is stopped.
    ending: watch::Sender<bool>,
    // Counts the `END_PATH` requests that did not give up: each stops the execs before it.
    released: watch::Sender<u64>,
    // Stdio MCP servers started by `/mcp`, alive for as long as the VM.
    mcp: Arc<McpHost>,
    // Supervised services from `/services`, alive for as long as the VM.
    services: Arc<ServiceHost>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let state = AppState {
        exec_lock: Arc::new(Mutex::new(())),
        workspace: Arc::new(Mutex::new(WorkspaceMount::default())),
        ending: watch::Sender::new(false),
        released: watch::Sender::new(0),
        mcp: Arc::new(McpHost::default()),
        services: Arc::new(ServiceHost::default()),
    };
    burst::spawn_sampler();

    let exec_app = Router::new()
        .route("/", get(health))
        .route("/healthz", get(health))
        .route("/exec", post(exec_handler))
        .route("/mcp", post(mcp_handler))
        .route("/services", post(services_handler))
        .route(TOKEN_PATH, post(put_token_handler))
        .route(END_PATH, post(end_handler))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(state.clone());

    let hooks_app = Router::new()
        .route(&format!("{HOOK_BASE}/ready"), post(ok_hook))
        .route(&format!("{HOOK_BASE}/validate"), post(ok_hook))
        .route(&format!("{HOOK_BASE}/run"), post(run_hook))
        .route(&format!("{HOOK_BASE}/resume"), post(ok_hook))
        .route(&format!("{HOOK_BASE}/suspend"), post(suspend_hook))
        .route(&format!("{HOOK_BASE}/terminate"), post(terminate_hook))
        .with_state(state.clone());

    let exec_listener = TcpListener::bind(("0.0.0.0", EXEC_PORT)).await?;
    let hooks_listener = TcpListener::bind(("0.0.0.0", HOOKS_PORT)).await?;
    eprintln!("sandbox-server: exec on :{EXEC_PORT}, hooks on :{HOOKS_PORT}");

    // Run both servers; if either exits, propagate so the VM is recycled.
    tokio::try_join!(
        async {
            axum::serve(exec_listener, exec_app)
                .await
                .map_err(anyhow::Error::from)
        },
        async {
            axum::serve(hooks_listener, hooks_app)
                .await
                .map_err(anyhow::Error::from)
        },
    )?;
    Ok(())
}

async fn health() -> &'static str {
    "ok"
}

/// `POST /exec` — parse the request, run it under the exec lock, return the result.
/// Bad JSON yields a 200 + `ok:false` body so the harness gets a structured error
/// rather than an HTTP failure. A namespaced exec first gets its workspace mounted again when it has
/// to be, and what was lost by then is in `notice`. When there is no mount to run on it is refused
/// with 409 and nothing runs: `"error": "workspace_unavailable"` when trying again may do, as the
/// mount still holds unsaved writes, and `"workspace_unmounted"` when it will not. A VM that is terminating refuses every exec the
/// same way, and stops one that runs after `EXEC_GRACE`.
async fn exec_handler(State(state): State<AppState>, body: String) -> Response {
    let mut req: ExecRequest = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(e) => {
            return Json(invalid_request(format!("invalid request json: {e}"))).into_response()
        }
    };
    let mut released = state.released.subscribe();
    let before = *released.borrow_and_update();
    let serving = || match *state.released.borrow() == before {
        true => Ok(()),
        false => Err(NotReady {
            error: "workspace_unavailable",
            why: "the VM is being released".to_string(),
        }),
    };
    let _guard = state.exec_lock.lock().await;
    let mut ending = state.ending.subscribe();
    if *ending.borrow_and_update() {
        return refused(NotReady {
            error: "workspace_unmounted",
            why: TERMINATING.to_string(),
        });
    }
    if let Err(why) = serving() {
        return refused(why);
    }
    let ready = match namespaced_dir(&req) {
        Some(asked) => state.workspace.lock().await.ready(&asked, req.ack).await,
        None => Ok(None),
    };
    let ready = match ready.and_then(|ready| serving().map(|()| ready)) {
        Ok(ready) => ready,
        Err(why) => return refused(why),
    };
    req.mounted = ready.is_some();
    let ready = ready.unwrap_or_default();
    if ready.replaced {
        state.services.restart().await;
    }
    let stop = async move {
        tokio::select! {
            _ = ending.wait_for(|ending| *ending) => {}
            _ = released.wait_for(|count| *count != before) => {}
        }
        sleep(EXEC_GRACE).await;
    };
    let mut response = run_exec_until(req, stop).await;
    response.burst = Some(burst::totals());
    response.notice = ready.notice;

    Json(response).into_response()
}

/// The answer to an exec that has no workspace to run on.
fn refused(refused: NotReady) -> Response {
    let mut body = json!(invalid_request(refused.why));
    body["error"] = json!(refused.error);

    (StatusCode::CONFLICT, Json(body)).into_response()
}

/// `POST /mcp` — relay one JSON-RPC message to the named stdio MCP server. Host
/// failures come back as a JSON-RPC error with HTTP 200: the proxy's own 502/503
/// mean "VM still restoring" to the harness. Every answer carries the VM's burst
/// totals in `x-sandbox-burst`, as `/exec` does in its body, so MCP-only use bills.
async fn mcp_handler(State(state): State<AppState>, body: String) -> Response {
    let reply = match serde_json::from_str::<McpRequest>(&body) {
        Err(e) => Some(rpc_error(None, format!("invalid request json: {e}"))),
        Ok(request) if *state.ending.borrow() => Some(rpc_error(
            request.message.get("id").cloned(),
            TERMINATING.to_string(),
        )),
        Ok(request) => {
            let id = request.message.get("id").cloned();
            match state.mcp.handle(request).await {
                Ok(response) => response,
                Err(e) => Some(rpc_error(id, format!("{e:#}"))),
            }
        }
    };
    let burst = [(
        "x-sandbox-burst",
        serde_json::to_string(&burst::totals()).unwrap_or_default(),
    )];

    // A notification has no answer: a bodyless 202, as MCP's own transport sends.
    match reply {
        Some(reply) => (StatusCode::OK, burst, Json(reply)).into_response(),
        None => (StatusCode::ACCEPTED, burst).into_response(),
    }
}

/// `POST /services` — supervise exactly the listed services; answers their state.
async fn services_handler(State(state): State<AppState>, body: String) -> Response {
    let request = match serde_json::from_str::<ServicesRequest>(&body) {
        Ok(request) => request,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("invalid request json: {e}"),
            )
                .into_response()
        }
    };
    let mount = state.workspace.lock().await.point();
    match state.services.declare(request, mount.as_deref()).await {
        Ok(status) => Json(json!({ "services": status })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
    }
}

fn rpc_error(id: Option<Value>, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "error": { "code": -32000, "message": message },
    })
}

fn invalid_request(stderr: String) -> ExecResponse {
    ExecResponse {
        ok: false,
        runtime: "unknown".to_string(),
        exit_code: None,
        timed_out: false,
        duration_ms: 0,
        stdout: String::new(),
        stderr,
        workspace: String::new(),
        truncated: false,
        cpu_usec: None,
        burst: Some(burst::totals()),
        notice: None,
    }
}

async fn ok_hook() -> StatusCode {
    StatusCode::OK
}

/// `/run` — mount the workspace's file system disk (if the payload carries one). A mount
/// failure returns 500 so the platform fails the run rather than dropping the agent
/// into an unmounted local directory where writes would be silently lost. Asked again for the
/// same workspace it answers 200; for another one, or with another token, 409.
async fn run_hook(State(state): State<AppState>, body: String) -> (StatusCode, String) {
    let workspace = match mount::parse_payload(&body) {
        Ok(Some(ws)) => ws,
        Ok(None) => return (StatusCode::OK, String::new()),
        Err(e) => return hook_failed("/run", e),
    };
    match mount_workspace(&state, workspace).await {
        Ok(Some(point)) => {
            eprintln!("/run: mounted workspace at {point}");
            (StatusCode::OK, String::new())
        }
        Ok(None) => (
            StatusCode::CONFLICT,
            "this VM already runs another workspace, or this one with another token".to_string(),
        ),
        Err(e) => hook_failed("/run", e),
    }
}

/// Hook failures are the one thing worth reading back: MicroVM stderr does not always
/// reach CloudWatch, and a silent mount failure is exactly the bug this guards.
fn hook_failed(hook: &str, error: anyhow::Error) -> (StatusCode, String) {
    let message = format!("{error:#}");
    eprintln!("{hook}: {message}");

    (StatusCode::INTERNAL_SERVER_ERROR, message)
}

/// `POST /workspace/token` — the harness sends a fresh token before the mount's own expires.
async fn put_token_handler(
    State(state): State<AppState>,
    Json(push): Json<TokenPush>,
) -> (StatusCode, String) {
    let Some(renewed) = state.workspace.lock().await.renew(&push.token).await else {
        return (StatusCode::CONFLICT, "no workspace is mounted".to_string());
    };
    if renewed.replaced {
        state.services.restart().await;
    }

    (StatusCode::OK, String::new())
}

/// `POST /workspace/end` — for a harness that deletes the VM next: stop the running exec after
/// `EXEC_GRACE`, then what else uses the workspace, save it and take it down. Never waits for that
/// exec to end by itself. Answers like `/exec`, with what `file-system session down --json` said. The VM
/// is not over: when something could not be saved and it is kept, the next exec mounts again. Runs
/// on its own task so a caller that hangs up cannot stop it halfway.
async fn end_handler(State(state): State<AppState>, body: String) -> Response {
    let request = serde_json::from_str::<EndRequest>(&body).unwrap_or_default();
    let ended = tokio::spawn(end_workspace(state, request)).await;

    ended.unwrap_or_else(|e| Json(invalid_request(e.to_string())).into_response())
}

async fn end_workspace(state: AppState, request: EndRequest) -> Response {
    state.released.send_modify(|count| *count += 1);
    let locks = async {
        let exec = state.exec_lock.lock().await;
        (exec, state.workspace.lock().await)
    };
    let Ok((_exec, workspace)) = timeout(END_LOCK_WAIT, locks).await else {
        state.released.send_modify(|count| *count -= 1);
        return refused(NotReady {
            error: "workspace_unavailable",
            why: "the workspace is still being mounted or used, try again".to_string(),
        });
    };
    let output = match workspace.release(request.root.as_deref()).await {
        Ok(output) => output,
        Err(e) => return Json(invalid_request(format!("{e:#}"))).into_response(),
    };
    let mut response = invalid_request(String::from_utf8_lossy(&output.stderr).into_owned());
    response.ok = output.status.success();
    response.exit_code = output.status.code();
    response.stdout = String::from_utf8_lossy(&output.stdout).into_owned();

    Json(response).into_response()
}

/// Mount `workspace` unless it is mounted already. Holds the exec lock so no exec runs before
/// the mount is up, and runs on its own task so a caller that hangs up cannot stop it halfway.
/// None when the VM runs another workspace.
async fn mount_workspace(state: &AppState, workspace: Workspace) -> anyhow::Result<Option<String>> {
    let state = state.clone();
    let task = tokio::spawn(async move {
        let _exec = state.exec_lock.lock().await;
        let mut current = state.workspace.lock().await;

        current.run(workspace).await
    });

    task.await?
}

/// `/suspend` — make the workspace durable on the file server before the snapshot, then flush
/// local filesystem buffers. The mount reconnects by itself after resume. Answers 500 when the
/// server did not confirm changes that could still be saved.
async fn suspend_hook(State(state): State<AppState>) -> (StatusCode, String) {
    if let Err(e) = state.workspace.lock().await.flush().await {
        return hook_failed("/suspend", e);
    }
    flush();

    (StatusCode::OK, String::new())
}

/// `/terminate` — end whatever may still write, then flush and unmount the workspace so its last
/// writes reach the server. Services stop, a running exec gets `EXEC_GRACE`, new ones are refused,
/// and what else uses the workspace is stopped, all within `QUIET_WAIT`. Answers 500, with what
/// may be lost, unless the client exited cleanly. The mount stays in state until it does, so a
/// retried `/terminate` checks the same client again instead of answering 200.
async fn terminate_hook(State(state): State<AppState>) -> (StatusCode, String) {
    let quiet_by = Instant::now() + QUIET_WAIT;
    state.ending.send_replace(true);
    // An exec that does not end in time is stuck on the mount: the flush below fails with it.
    let settle_by = quiet_by - LOCK_WAIT;
    let (_, _exec) = tokio::join!(
        state.services.stop_all(settle_by),
        timeout_at(settle_by, state.exec_lock.lock()),
    );
    let Ok(mut current) = timeout_at(quiet_by, state.workspace.lock()).await else {
        let busy = anyhow::anyhow!("the workspace is still being mounted or flushed, try again");
        return hook_failed("/terminate", busy);
    };
    current.ended = true;
    if let Err(e) = current.end().await {
        return hook_failed("/terminate", e);
    }
    drop(current);
    flush();

    (StatusCode::OK, String::new())
}

fn flush() {
    // SAFETY: sync() takes no arguments and cannot fail; it flushes all filesystem
    // buffers. Best-effort durability backstop before suspend/terminate.
    unsafe {
        libc::sync();
    }
}
