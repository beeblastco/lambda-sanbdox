//! HTTP server entrypoint for the AWS Lambda MicroVM sandbox image.
//!
//! A MicroVM runs this container as a long-lived server. Two listeners, both
//! bound to 0.0.0.0:
//!   - **:8080** — the exec API the proxy routes external 443 to. `POST /exec`
//!     takes the sandbox request JSON and returns a structured exec response.
//!     `POST /mcp` relays one JSON-RPC message to a stdio MCP server it keeps running.
//!     `POST /workspace/token` rewrites the token file the workspace mount reads.
//!     `POST /services` sets the services the server keeps running.
//!   - **:9000** — the lifecycle hooks Lambda calls (`/run` mounts the workspace's
//!     Byeol disk; `/suspend`/`/terminate` flush it). Configured via `--hooks` at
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
    mount::{self, TokenPush, Workspace, WorkspaceMount, QUIET_WAIT, TOKEN_PATH},
    run_exec_until,
    services::{ServiceHost, ServicesRequest},
    ExecRequest, ExecResponse, MAX_REQUEST_BYTES,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{watch, Mutex};
use tokio::time::{sleep, timeout_at, Instant};

const EXEC_PORT: u16 = 8080;
const HOOKS_PORT: u16 = 9000;
/// How long an exec that runs when `/terminate` comes may still take, within `QUIET_WAIT`.
const EXEC_GRACE: Duration = Duration::from_millis(1000);
/// What `/terminate` keeps of `QUIET_WAIT` for processes that are neither service nor exec.
const USERS_WAIT: Duration = Duration::from_millis(600);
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
/// rather than an HTTP failure. A namespaced exec on a VM whose workspace mount died, or lost its
/// place on the disk, gets it mounted again first, and says so in `remounted`; when that fails it is refused with 409 and
/// `"error": "workspace_unmounted"`, with nothing run: its writes would land on the bare
/// directory under the mount point and be lost. A VM that is terminating refuses every exec the
/// same way, and stops one that runs after `EXEC_GRACE`.
async fn exec_handler(State(state): State<AppState>, body: String) -> Response {
    let req: ExecRequest = match serde_json::from_str(&body) {
        Ok(r) => r,
        Err(e) => {
            return Json(invalid_request(format!("invalid request json: {e}"))).into_response()
        }
    };
    let _guard = state.exec_lock.lock().await;
    let mut ending = state.ending.subscribe();
    if *ending.borrow_and_update() {
        return unmounted(anyhow::anyhow!(TERMINATING));
    }
    let remounted = match req.namespace.is_some() {
        true => state.workspace.lock().await.ready().await,
        false => Ok(None),
    };
    let remounted = match remounted {
        Ok(remounted) => remounted,
        Err(e) => return unmounted(e),
    };
    let stop = async move {
        let _ = ending.wait_for(|ending| *ending).await;
        sleep(EXEC_GRACE).await;
    };
    let mut response = run_exec_until(req, stop).await;
    response.burst = Some(burst::totals());
    response.remounted = remounted;

    Json(response).into_response()
}

/// The answer to an exec that has no workspace to run on.
fn unmounted(error: anyhow::Error) -> Response {
    let mut body = json!(invalid_request(format!("{error:#}")));
    body["error"] = json!("workspace_unmounted");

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
    match state.services.declare(request).await {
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
        remounted: None,
    }
}

async fn ok_hook() -> StatusCode {
    StatusCode::OK
}

/// `/run` — mount the workspace's Byeol disk (if the payload carries one). A mount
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
/// Only the token file changes: the mount reads it again before its token runs out. A mount that
/// died starts with it at the next exec.
async fn put_token_handler(
    State(state): State<AppState>,
    Json(push): Json<TokenPush>,
) -> (StatusCode, String) {
    match state.workspace.lock().await.renew(&push.token) {
        Ok(true) => (StatusCode::OK, String::new()),
        Ok(false) => (StatusCode::CONFLICT, "no workspace is mounted".to_string()),
        Err(e) => hook_failed(TOKEN_PATH, e),
    }
}

/// Mount `workspace` unless it is mounted already. Holds the exec lock so no exec runs before
/// the mount is up, and runs on its own task so a caller that hangs up cannot stop it halfway.
/// None when the VM runs another workspace.
async fn mount_workspace(state: &AppState, workspace: Workspace) -> anyhow::Result<Option<String>> {
    let state = state.clone();
    let task = tokio::spawn(async move {
        let _exec = state.exec_lock.lock().await;
        let mut current = state.workspace.lock().await;
        if current.conflicts(&workspace) {
            return Ok(None);
        }
        if let Some(mounted) = &current.mounted {
            return Ok(Some(mounted.point.clone()));
        }
        current.wanted = Some(workspace.clone());
        let mounted = mount::mount(&workspace).await?;
        let point = mounted.point.clone();
        current.mounted = Some(mounted);

        Ok(Some(point))
    });

    task.await?
}

/// `/suspend` — make the workspace durable on the Byeol server before the snapshot, then flush
/// local filesystem buffers. The mount reconnects by itself after resume. Answers 500 when the
/// server did not confirm the changes, or the workspace's mount is gone, so the platform is not
/// told it may snapshot them safely.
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
    let settle_by = quiet_by - USERS_WAIT;
    let (_, _exec) = tokio::join!(
        state.services.stop_all(settle_by),
        timeout_at(settle_by, state.exec_lock.lock()),
    );
    let Ok(mut current) = timeout_at(quiet_by, state.workspace.lock()).await else {
        let busy = anyhow::anyhow!("the workspace is still being mounted or flushed, try again");
        return hook_failed("/terminate", busy);
    };
    current.ended = true;
    if let Some(mounted) = current.mounted.as_mut() {
        let left = mounted.stop_users(quiet_by).await;
        if left > 0 {
            eprintln!("/terminate: {left} processes still use the workspace");
        }
        if let Err(e) = mount::unmount(mounted).await {
            return hook_failed("/terminate", e);
        }
        current.mounted = None;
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
