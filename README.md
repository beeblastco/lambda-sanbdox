# AWS Lambda MicroVM Agent Sandbox

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Rust](https://img.shields.io/badge/rust-1.96.0-orange?logo=rust)](https://www.rust-lang.org)
[![Architecture](https://img.shields.io/badge/architecture-arm64-blue?logo=docker)](https://www.docker.com)

A Rust **HTTP server** packaged specifically for [AWS Lambda MicroVMs](https://docs.aws.amazon.com/lambda/latest/dg/microvms-how-it-works.html). It executes arbitrary code inside a Firecracker-isolated MicroVM with `bash`, `python`, and `node`, timeout enforcement, output capture, and a persistent workspace on a [Byeol](https://github.com/beeblastco/byeol) disk.

This repository targets **AWS Lambda MicroVMs only**. It is not an AWS Lambda function custom runtime, not a Lambda Runtime API/RIE project, and not a general-purpose multi-architecture container image. Local Docker builds exist only to reproduce and smoke-test the same arm64 container that Lambda MicroVMs build, snapshot, and run.

> **Migration note (v0.2):** this used to be a Lambda *custom runtime* invoked per request (`bootstrap` + the Runtime API / RIE). It now only supports the AWS Lambda MicroVM model: Lambda builds a MicroVM image from this source artifact, snapshots the running server, and resumes MicroVM instances from that image. The binary is `sandbox-server` and the wire protocol is HTTP.

---

## What It Does

A MicroVM boots from a snapshot of this image and runs `sandbox-server`, which listens on two ports:

- **`:8080` — exec API.** `POST /exec` takes a JSON request describing code to run, spawns it in an isolated workspace, captures stdout/stderr/exit code, and returns a structured JSON response. The MicroVM proxy routes external `443` here.
- **`:9000` — lifecycle hooks.** The endpoints AWS Lambda calls at MicroVM transitions (`/ready`, `/run`, `/resume`, `/suspend`, `/terminate`). `/run` mounts the workspace's Byeol disk with `byeol mount`.

**Supported runtimes:** `bash`, `python` (python3), `node` (Node.js)

**Key features:**

- Isolated per-run workspace under `/tmp/agent-workspace/<uuid>/` (ephemeral) or `/mnt/workspaces/<namespace>/` (persistent, on Byeol)
- Configurable execution timeout (default 30s, 600s cap)
- stdout/stderr capture with truncation at 256 KB each, flagged by `truncated`
- Custom environment variables and command-line arguments
- Automatic ephemeral-workspace cleanup after each run
- `env_clear()` prevents AWS credential leakage into sandbox code
- Execs are serialized so the per-run `cpu_usec` accounting stays exact
- Input size limits: 10 MB code, 256 KB env, 64 args / 64 KB total

---

## Prerequisites

| Tool | Version | Purpose |
| ---- | ------- | ------- |
| [Rust](https://rustup.rs/) | 1.80+ | Build the `sandbox-server` binary |
| [Docker](https://docs.docker.com/get-docker/) | 24+ | Build and run the container locally |
| [AWS CLI](https://docs.aws.amazon.com/cli/latest/userguide/getting-started-install.html) | 2.x | Publish and run Lambda MicroVM images |

> **Note:** The Lambda MicroVM managed base image currently publishes `linux/arm64`, so Docker builds and CI target arm64. Pull request CI builds and smoke-tests it on a native arm64 runner. On an amd64 host, pass `--platform linux/arm64` to `docker build` and `docker run`; Docker Desktop then runs it through emulation.

---

## Local Development

### 1. Clone the repository

```bash
git clone <repo-url>
cd lambda-microvm-agent-sandbox
```

### 2. Build the Rust binary

```bash
cargo build --release --bin sandbox-server
```

### 3. Run Rust quality checks

```bash
# Format check
cargo fmt -- --check

# Lint
cargo clippy -- -D warnings

# Unit tests
cargo test
```

---

## Build the Docker Image

```bash
docker build --platform linux/arm64 -t lambda-microvm-agent-sandbox .
```

The Dockerfile is a multi-stage build:

- **Builder stage:** `rust:1.96.0-bookworm` compiles the `sandbox-server` binary
- **Runtime stage:** `public.ecr.aws/lambda/microvms:al2023-minimal` (the MicroVM managed base) with bash, git, jq, python3, Node.js 22, `uv`, ripgrep, `byeol` and `fusermount3`
- **Byeol stage:** downloads the `byeol` release asset for the build's arch and checks its pinned sha256 (`BYEOL_VERSION`, `BYEOL_SHA256_AARCH64`, `BYEOL_SHA256_X86_64`). To test a local build instead, put it in a directory as `byeol` and pass `--build-context byeol=<that directory>`. It must load on AL2023's glibc 2.34; the build fails if it does not.
- **Browser stage** (opt-in, `--target browser`): the runtime stage plus headless Chromium

The default target is the runtime stage, so CI and the MicroVM image build are unaffected by the browser stage.

### Browser image

```bash
docker build --platform linux/arm64 --target browser -t lambda-microvm-agent-sandbox:browser .
```

MicroVMs are arm64-only and `google-chrome-stable` publishes no linux-arm64 build, so this stage installs Playwright's Chrome Headless Shell and links it as `chromium`. It adds roughly 770 MB to the image.

Exec runs as root with `HOME` on the workspace mount (S3-backed in production), so keep the profile in `TMPDIR`, which is always on VM-local disk (`/tmp` for a namespaced exec):

```bash
chromium --no-sandbox --disable-gpu --disable-dev-shm-usage \
  --user-data-dir="$(mktemp -d)" --screenshot=/tmp/shot.png https://example.com
```

For CDP automation, install `playwright-core` at run time and point it at the binary: `chromium.launch({ executablePath: "/usr/local/bin/chromium" })`. Execs and `/mcp` servers get `PLAYWRIGHT_BROWSERS_PATH=/opt/ms-playwright` (and `PLAYWRIGHT_SKIP_BROWSER_GC=1`), so `playwright@1.63.0` also finds the baked browser without `executablePath`. Chromium logs harmless D-Bus and GPU warnings to stderr in a MicroVM.

### Obscura image

```bash
docker build --platform linux/arm64 --target obscura -t lambda-microvm-agent-sandbox:obscura .
```

The runtime image plus [Obscura](https://github.com/h4ckf0r0day/obscura), a Rust headless browser with its own V8, DOM and renderer. It adds about 77 MB and no system packages, against roughly 770 MB for the browser image. Use it to read the web; use the browser image when a screenshot must match Chrome.

```bash
obscura fetch https://example.com --dump markdown --quiet   # also text, links, html, assets, cookies
obscura fetch https://example.com --eval "document.title" --quiet
obscura fetch https://example.com --screenshot /tmp/shot.png --quiet
obscura mcp                                                  # MCP server over stdio
```

- Markdown is 3 to 17x smaller than the page's HTML, which is what an agent should read.
- Private and link-local addresses (127.0.0.1, 169.254.169.254, 10.x, 192.168.x) are refused unless `--allow-private-network` is passed.
- Obscura renders with its embedded fonts only. Some stacked Vietnamese diacritics (ố, ớ, ị) are missing from screenshots; text dumps are unaffected.
- Upstream Linux tarballs need glibc 2.35 and this base ships 2.34, so `.github/workflows/obscura.yml` builds the pinned commit on AL2023 and publishes it as the `obscura-v<version>-<patch>` release asset the Dockerfile downloads and checks by sha256. That workflow also applies our MCP patch; it says why.

---

### MCP servers in the VM

`POST /mcp` runs a stdio [MCP](https://modelcontextprotocol.io) server inside the VM and relays one JSON-RPC message to it:

```bash
curl -s -X POST localhost:8080/mcp -H 'content-type: application/json' -d '{
  "server": "obscura",
  "command": ["obscura", "mcp"],
  "message": { "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }
}'
```

- The host speaks MCP `2026-07-28` only. The first message for a `server` name starts `command` and opens it with `server/discover`; a server whose `supportedVersions` lack `2026-07-28` (a 2025-era server that only answers `initialize`, say) is stopped and the call fails with a JSON-RPC `error` saying so. There is no fallback to `initialize`.
- Every message the host writes carries the `2026-07-28` `_meta` envelope (`io.modelcontextprotocol/protocolVersion`, `clientInfo`, `clientCapabilities`), so callers send plain `tools/list` / `tools/call` messages. `_meta` keys the caller sets win. Requests from the server are dropped unanswered, as that revision has no server-to-client requests.
- Later messages reuse the same process, so a stateful server such as a browser session keeps its state for as long as the VM lives, across suspend and resume.
- A process that exited, or a changed `command` or `env`, is started again on the next message. So is one that wrote a line over 16 MB, which is stopped rather than buffered.
- The response is the server's JSON-RPC response with HTTP 200. A notification gets HTTP 202. A failure to start or reach the server is a JSON-RPC `error` with HTTP 200, because the proxy's own 502/503 mean the VM is still restoring.
- Optional `env` sets the server's environment and `timeout_ms` (default 60000, max 600000) bounds the wait for one answer.
- Every answer carries the VM's burst totals as JSON in the `x-sandbox-burst` header, the same numbers `/exec` returns in `burst`, so MCP-only use is billed.

### Supervised services

`POST /services` sets the services the server keeps running. The harness sends the sandbox's whole list on every acquire:

```bash
curl -s -X POST localhost:8080/services -H 'content-type: application/json' -d '{
  "dir": "/tmp/broods-services",
  "work_dir": "/tmp",
  "env": { "PORT": "8000" },
  "services": [{ "name": "web", "command": "python3 -m http.server $PORT", "cwd": "." }]
}'
```

- A new service starts at once; one whose `command`, `cwd` or `env` changed starts again; one no longer listed is stopped with everything it started. At most 10, names in lowercase letters, digits and dashes.
- A service that exits restarts after 1 s, then twice as long each time up to 30 s, back to 1 s after a run of 10 s or more. The supervisor lives in the server, so services keep running across suspend and resume.
- The answer is `{"services":[{"name","state","restarts"}]}`, `state` being `running` or `backoff`. The same state is in `<dir>/<name>.sup` (server pid and boot id), `.state`, `.restarts`, and the output in `.log` (cut to its last 512 KiB past 1 MiB), which the harness reads with an exec.

---

## Run Locally (HTTP server)

The image runs the same `sandbox-server` locally as it does inside a MicroVM, so a plain `docker run` reproduces the runtime. A stateless exec needs no fuse/privileges; the workspace mount (`/run` hook) needs `--device /dev/fuse --cap-add SYS_ADMIN` and a reachable `byeol serve`.

### Start the container

```bash
docker build --platform linux/arm64 -t lambda-microvm-agent-sandbox .
docker run -d --platform linux/arm64 --name sandbox -p 8080:8080 -p 9000:9000 lambda-microvm-agent-sandbox
sleep 3
```

### Send a test request

```bash
curl -s -X POST "http://localhost:8080/exec" \
  -H 'content-type: application/json' \
  -d '{
    "runtime": "bash",
    "code": "echo hello from bash; node -v; python3 --version; curl -sI https://example.com | head -n 1",
    "timeout_ms": 30000
  }'
```

**Expected response:**

```json
{
  "ok": true,
  "runtime": "bash",
  "exit_code": 0,
  "timed_out": false,
  "duration_ms": 1234,
  "stdout": "hello from bash\nv22.x.x\nPython 3.x.x\nHTTP/2 200",
  "stderr": "",
  "workspace": "/tmp/agent-workspace/<uuid>",
  "truncated": false,
  "cpu_usec": 84210,
  "burst": { "vcpu_seconds": 0.0, "gb_seconds": 0.0 }
}
```

### Lifecycle hooks

```bash
# /ready returns 200 once the server is up
curl -i -X POST "http://localhost:9000/aws/lambda-microvms/runtime/v1/ready"
```

### Timeout test

```bash
curl -s -X POST "http://localhost:8080/exec" \
  -d '{"runtime": "bash", "code": "sleep 5", "timeout_ms": 1000}'
# => {"ok":false,"timed_out":true,"stderr":"execution timed out after 1000 ms", ...}
```

### Stop the container

```bash
docker rm -f sandbox
```

---

## Publish as a MicroVM image

A MicroVM image is **not** an ECR-image Lambda. AWS builds the image itself from a
zip containing the `Dockerfile` + sources, snapshots it, and versions it. CI does
this in [`.github/workflows/microvm-image.yml`](.github/workflows/microvm-image.yml);
the manual equivalent:

```bash
# 1. Package the code artifact (Dockerfile at the zip root + everything it COPYs)
zip -r artifact.zip Dockerfile Cargo.toml Cargo.lock src
aws s3 cp artifact.zip "s3://${ARTIFACT_BUCKET}/microvm-images/lambda-microvm-agent-sandbox/$(git rev-parse --short HEAD).zip"

# 2. Create (first time) the image, declaring the lifecycle hooks on port 9000
aws lambda-microvms create-microvm-image \
  --name lambda-microvm-agent-sandbox \
  --base-image-arn "$(aws lambda-microvms list-managed-microvm-images \
      --query 'reverse(sort_by(managedMicrovmImages,&imageArn))[0].imageArn' --output text)" \
  --build-role-arn "$MICROVM_BUILD_ROLE_ARN" \
  --code-artifact '{"uri":"s3://.../lambda-microvm-agent-sandbox/<sha>.zip"}' \
  --hooks '{"port":9000,"microvmImageHooks":{"ready":"ENABLED","readyTimeoutInSeconds":120},"microvmHooks":{"run":"ENABLED","runTimeoutInSeconds":30,"resume":"ENABLED","resumeTimeoutInSeconds":10,"suspend":"ENABLED","suspendTimeoutInSeconds":10,"terminate":"ENABLED","terminateTimeoutInSeconds":10}}'

# 3. Ship new code as a new version
aws lambda-microvms update-microvm-image \
  --image-identifier "arn:aws:lambda:<region>:<account>:microvm-image:lambda-microvm-agent-sandbox" \
  --base-image-arn "<base>" --build-role-arn "$MICROVM_BUILD_ROLE_ARN" \
  --code-artifact '{"uri":"s3://.../lambda-microvm-agent-sandbox/<sha>.zip"}' --hooks '<same as above>'
```

The build role, artifact bucket, and execution role must exist in the same region
as the MicroVM image. Downstream infrastructure should run MicroVMs from this image
via `MICROVM_IMAGE_IDENTIFIER`.

---

## API Reference

### Request format

| Field | Type | Required | Default | Description |
| ----- | ---- | -------- | ------- | ----------- |
| `runtime` | string | No | `bash` | One of: `bash`, `python`, `node` |
| `code` | string | **Yes** | — | The code to execute |
| `namespace` | string | No | — | Persistent workspace namespace (see below) |
| `workspace_root` | string | No | `SANDBOX_WORKSPACE_MOUNT_PATH` env var or `/mnt/workspaces` | Root directory for persistent workspaces |
| `timeout_ms` | integer | No | `30000` | Max execution time in milliseconds |
| `args` | string[] | No | `[]` | Command-line arguments passed to the script |
| `env` | object | No | `{}` | Custom environment variables (key → value) |

### Response format

| Field | Type | Description |
| ----- | ---- | ----------- |
| `ok` | boolean | `true` if the process exited with code 0 |
| `runtime` | string | The runtime that was used |
| `exit_code` | integer \| null | Process exit code, or `null` if timed out |
| `timed_out` | boolean | `true` if execution exceeded `timeout_ms` |
| `duration_ms` | integer | Wall-clock execution time in milliseconds |
| `stdout` | string | Captured stdout (truncated to 256 KB). Partial output on a timeout. |
| `stderr` | string | Captured stderr (truncated to 256 KB) |
| `workspace` | string | Path to the workspace directory used for this run |
| `truncated` | boolean | `true` if the returned stdout or stderr was cut to 256 KB. Cut text ends in `...[truncated]`, so check this before decoding output. |
| `cpu_usec` | integer | CPU time (user + system, incl. descendants) charged to the run, in microseconds. Omitted on validation errors and timeouts. |
| `burst` | object | This VM's usage above its baseline since boot: cumulative `vcpu_seconds` (vCPU-seconds) and `gb_seconds` (GiB-seconds). Sampled once a second and at the end of each exec, from `/proc/stat` and `/proc/meminfo`, so background processes count. Survives suspend and resume. Baseline from `SANDBOX_BASELINE_VCPU` and `SANDBOX_BASELINE_MEMORY_MB`, default 1 vCPU / 2048 MB. |

---

## Workspace Modes

### Ephemeral (default)

When `namespace` is **not** set, each exec request gets a fresh directory under `/tmp/agent-workspace/<uuid>/`. It is deleted automatically after the call. Good for stateless one-shot scripts.

```json
{
  "runtime": "bash",
  "code": "echo hello"
}
```

### Persistent (namespace)

When `namespace` is set, the MicroVM uses `{workspace_root}/{namespace}` as the working directory and **never cleans it up**. Files written in one call are still there in the next.

```json
{
  "runtime": "bash",
  "code": "echo hello > greeting.txt",
  "namespace": "fs-a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2"
}
```

Then in the next call:

```json
{
  "runtime": "bash",
  "code": "cat greeting.txt",
  "namespace": "fs-a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2"
}
```

```json
{ "ok": true, "stdout": "hello\n", ... }
```

The namespace must match `fs-[a-f0-9]{40}`. In the MicroVM deployment path, the `/run` hook mounts the workspace's Byeol disk there, so files persist on the Byeol server across MicroVM suspend/resume and replacement. Once `/run` was asked for a workspace, a namespaced exec is refused while that mount is down, so nothing is written to the bare directory under it.

`workspace_root` overrides where namespaced workspaces are rooted. The default is the `SANDBOX_WORKSPACE_MOUNT_PATH` environment variable (set by SST to `/mnt/workspaces`) or `/mnt/workspaces` if the variable is absent.

#### Environment

Every exec starts from a cleared environment with `HOME` set to its workspace, so dotfiles, config and shell history persist in a namespaced one. `TMPDIR` is `/tmp` for a namespaced exec and the workspace for an ephemeral one. Tool caches always go to VM-local disk under `/tmp/.cache`: `XDG_CACHE_HOME` (pip, uv, Playwright, Chromium) and `npm_config_cache` (npm ignores XDG). They are shared by every exec on the VM and gone when it is replaced. In the browser image `PLAYWRIGHT_BROWSERS_PATH` is `/opt/ms-playwright`, where the image bakes Chrome Headless Shell, with `PLAYWRIGHT_SKIP_BROWSER_GC=1` so a `playwright install` doesn't delete it. A variable in the request's `env` overrides any of these.

#### Write durability

After a persistent run finishes, the handler calls `sync(2)`, which hands writes still in the page cache to the Byeol client; it ships them to the server within about a second. `/suspend` asks the client to make every change durable on the server before the snapshot (an `fsync` of the mount root, which the client answers only once the server has stored them), and `/terminate` does the same, then unmounts.

Both hooks answer 200 only when the client confirmed the changes, and 500 with the reason in the body otherwise:

- `/suspend` retries the flush for up to 8 s. A 500 means changes may still sit only in the client's queue, or that the client died and took what it had not sent with it. When the client lost its place on the disk, those writes are gone already: the answer is a 500 at once that says they were lost, and `/terminate` waits for no flush either.
- `/terminate` first ends whatever may still write, within 2 s: services get SIGTERM and are not started again, a running exec has 1 s left before its process group is killed (its answer says `execution stopped: the VM is terminating`), new execs, services and MCP calls are refused (409 for `/exec`), and any other process that works in the workspace or holds a file of it open, a detached job say, gets SIGTERM and then SIGKILL. Then it retries the flush for up to 4 s, sends the client SIGTERM and waits up to 3 s for it to exit. It answers 200 only when the client exited cleanly, which it does once everything is on the server: a flush alone says nothing about writes made after it. A client that exits with an error has logged `NOT SHIPPED` or a lost lease, and that line is in the 500 body. A client that is still running keeps shipping until the VM ends, and the answer is 500. A retried `/terminate` checks that same client again.

Both waits fit the 10 s `suspendTimeoutInSeconds` and `terminateTimeoutInSeconds`.

#### Workspace hooks

`/run` reads `{"workspace":{"namespace","root","byeol":{"server","tls","disk","token"}}}` (Lambda nests it under `runHookPayload`) writes the token to `/var/lib/byeol/<namespace>.token` (mode 0600, outside every workspace), then starts `byeol mount --server <server> [--tls] --no-writeback-cache --token-file /var/lib/byeol/<namespace>.token --cache-dir /var/lib/byeol/<namespace>.cache <root>/<namespace>` with an environment of `PATH` only. Its log is `/var/lib/byeol/<namespace>.log`. The client reads the token file on every reconnect and again shortly before its token expires, so before that the harness posts `{"token":"<new token>"}` to `POST /workspace/token` on `:8080`. The server only replaces the token file (writes a new one beside it and renames it over), with no flush and no remount; the live mount moves to the new token on its own. The endpoint answers 409 when `/run` asked for no workspace. `/terminate` removes the token file once the client has exited, not before: a client still shipping reads it when it reconnects. `/run` answers 500 for a namespace that is not `fs-` and 40 hex digits, 200 when the VM runs that workspace already, and 409 when it runs another one or the mount has another token: a VM serves one workspace. The server never reads the token's claims or lifetime: the harness decides how long a token lasts and when to push the next one. A mount whose token expired, say after a long suspend, keeps retrying until a fresh token arrives.

Before each namespaced exec the server checks that the client still runs. One that died (killed for memory, say) is started again with the latest token the harness sent, and the answer carries `"remounted": "<why the old one ended>"`: what an earlier run wrote without syncing may be lost. The same goes for one that runs but lost its place on the disk to another writer (`byeol status` says `"lost": true`), say while the VM was suspended: it takes no write until the disk is mounted again, so whatever still uses it is stopped within 1 s, it is ended and started again, and `remounted` says that the writes it had not sent were lost. When it cannot be mounted again nothing runs, and `/exec` answers **409** with the usual body plus `"error": "workspace_unmounted"` and the reason in `stderr`. The harness then pushes a fresh token and tries again, or replaces the VM.

Each runtime script uses a unique hidden name in the workspace root. This prevents parallel MicroVM executions from overwriting or deleting each other's scripts while preserving `python`/`node` relative imports. The script is removed after its run.

---

## Security Notes

- **Workspace isolation:** Ephemeral runs get a fresh UUID-named directory under `/tmp/agent-workspace/`. It is deleted after execution. Persistent runs use a stable namespace path and are never cleaned up by the handler.
- **The exec port is the trust boundary:** whoever reaches `:8080` can already run any command as root in the VM, so `POST /workspace/token` and `POST /services` have no check of their own and add no power: a command could write the same file or start the same process. Keep the port behind the MicroVM proxy and its auth token, as Lambda does, and do not publish it. The worst a caller does with the token route is break the VM's own mount; a token still only opens the disk it was signed for.
- **Credential isolation:** The child process environment is cleared (`env_clear()`) before setting explicit variables. MicroVM execution-role credentials are **not** leaked into sandbox code.
- **Input limits:** Code is capped at 10 MB, environment variables at 256 KB total, and arguments at 64 items / 64 KB total.
- **Timeout enforcement:** Each run gets its own process group. On timeout the server SIGKILLs the whole group, so processes the script started die with it. A process that called `setsid` has left the group and survives. Maximum configurable timeout is **600 seconds** (10 minutes).
- **Background processes:** A run returns once its script exits, even if something it backgrounded still holds stdout or stderr open. The server then closes those pipes, so a background process that writes to them again gets SIGPIPE and usually dies. To keep one running, redirect its output: `setsid cmd >log 2>&1 &`. Its CPU time counts toward whichever run is active.

---

## Shell Quoting with `curl`

When sending JSON with `curl -d`, your shell interprets the outer quotes **before** the JSON ever reaches the MicroVM HTTP server. A common mistake is nesting single quotes inside a single-quoted shell string:

```bash
# ❌ BROKEN — bash terminates the string at the inner '
curl -d '{
  "code": "echo 'hello from bash'"
}'
# JSON actually sent: {"code": "echo   (unterminated string)
```

### Solutions

1. Use a JSON file (cleanest)

    ```bash
    cat > /tmp/payload.json << 'EOF'
    {
      "runtime": "bash",
      "code": "echo 'hello from bash'",
      "timeout_ms": 30000
    }
    EOF
    curl -s -X POST "http://localhost:8080/exec" \
      -d @/tmp/payload.json
    ```

2. Use a heredoc with `curl -d @-`

    ```bash
    curl -s -X POST "http://localhost:8080/exec" \
      -d @- << 'EOF'
    {"runtime":"bash","code":"echo 'hello from bash'","timeout_ms":30000}
    EOF
    ```

3. Use `jq` to build JSON safely

    ```bash
    jq -n '{runtime: "bash", code: "echo \'hello from bash\'", timeout_ms: 30000}' | \
      curl -s -X POST "http://localhost:8080/exec" -d @-
    ```

4. Escape single quotes inside double-quoted shell strings
    In bash, `'` inside `"..."` is literal, but `"` must be escaped with `\`:

    ```bash
    curl -s -X POST "http://localhost:8080/exec" \
      -d "{\"runtime\":\"bash\",\"code\":\"echo 'hello from bash'\",\"timeout_ms\":30000}"
    ```

> **Remember:** the MicroVM server runs bash behind the scenes, but the JSON must be valid **before** it gets there. The error `EOF while parsing a string` is a JSON deserialization failure in the HTTP request body, not a bash error.

---

## Troubleshooting

| Issue | Cause | Fix |
| ----- | ----- | --- |
| `curl: (7) Failed to connect` | Server not up yet | Wait a few seconds after `docker run`; check `docker logs sandbox` |
| Code returns `ok: false` with no output | Script error or non-zero exit | Check `stderr` and `exit_code` in the response |
| `uv` not found | `~/.local/bin` not on PATH | The Dockerfile moves `uv` to `/usr/local/bin/uv`; rebuild if missing |
| `502` from the MicroVM proxy | App not listening on 8080 yet (snapshot still warming) | The harness retries within its warm-up budget; if it persists, check `/ready` + that the server binds `0.0.0.0:8080` |
| `/run` returns 500 | `byeol mount` failed (server unreachable, bad or expired token) | The 500 body carries the tail of `/var/lib/byeol/<namespace>.log`; check the MicroVM can reach the Byeol server and the token is for that disk |
| MicroVM build `FAILED` | Dockerfile build or `/ready` hook failed | See the [troubleshooting page](https://docs.aws.amazon.com/lambda/latest/dg/microvms-troubleshooting.html); inspect `stateReason` via `get-microvm-image` |

---

## CI / CD

This repository uses **GitHub Actions** for continuous integration and delivery.

### On every Pull Request

- **Rust checks:** `cargo fmt`, `cargo clippy -- -D warnings`, `cargo test`
- **Docker build:** Arm64 image (`linux/arm64`) with layer caching
- **Smoke test:** Starts the container and verifies `/ready` (200) + a stateless `POST /exec` returns `ok:true`

### On push to `main`

- All PR checks run first
- **MicroVM image publish** ([`microvm-image.yml`](.github/workflows/microvm-image.yml)): zips the Dockerfile + sources, uploads to the SST-provisioned artifact bucket, and creates/versions the MicroVM image (skipped until the required repo vars/secrets are set)
- The arm64 container image is also pushed to GHCR/ECR for local reproducibility

### Workflow files

See [`.github/workflows/ci.yml`](.github/workflows/ci.yml) and [`.github/workflows/microvm-image.yml`](.github/workflows/microvm-image.yml).

---

## Contributing

Contributions are welcome! Please see [CONTRIBUTING.md](./CONTRIBUTING.md) for guidelines.

---

## License

Distributed under the [MIT License](./LICENSE). See [CHANGELOG.md](./CHANGELOG.md) for version history.
