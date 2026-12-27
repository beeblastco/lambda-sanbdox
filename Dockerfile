# syntax=docker/dockerfile:1

# ─── Build stage ───
# Base images are pinned by digest: a moved tag cannot change what is built.
FROM rust:1.96.0-bookworm@sha256:5e2214abe154fe26e39f64488952e5c991eeed1d6d6da7cc8381ae83927f0cfc AS builder
WORKDIR /build
COPY Cargo.toml Cargo.toml
COPY Cargo.lock Cargo.lock
COPY src src

RUN cargo build --release --locked --bin sandbox-server


# ─── File system stage ───
#
# The file system client the /run hook mounts workspaces with: the release asset for this arch,
# checked against the sha256 pinned here. It is built on AL2023, so it runs on this base's glibc
# (2.34). To test a local AL2023 build, put it in a directory as `file-system` and replace this stage:
# docker buildx build --build-context file-system=<that directory> .
FROM public.ecr.aws/lambda/microvms:al2023-minimal@sha256:beae53e1ef51ba5643f4eacc0b681a790d8ae8ba0447a12609ebf0f3922afcc2 AS file-system

ARG FILE_SYSTEM_VERSION=v0.2.0
ARG FILE_SYSTEM_SHA256_AARCH64=118df18f77f7f47a34b6fc932fe08e3dd80d5f8af18d3ae33f480853979d9cca
ARG FILE_SYSTEM_SHA256_X86_64=6d975c2420f506c9b6c884c77cfbad662295bcf3dabb8d2602dee94dfaccc5b7
RUN ARCH=$(uname -m) \
    && case "$ARCH" in \
         aarch64) SHA="$FILE_SYSTEM_SHA256_AARCH64" ;; \
         x86_64) SHA="$FILE_SYSTEM_SHA256_X86_64" ;; \
         *) SHA="" ;; \
       esac \
    && if [ -z "$SHA" ]; then echo "no file-system sha256 pinned for $ARCH: set FILE_SYSTEM_SHA256_*" && exit 1; fi \
    && curl -fsSL -o /file-system \
       "https://github.com/beeblastco/file-system/releases/download/${FILE_SYSTEM_VERSION}/file-system-${ARCH}-unknown-linux-gnu" \
    && echo "${SHA}  /file-system" | sha256sum -c - \
    && chmod 755 /file-system


# ─── Runtime stage ───
#
# The AWS Lambda MicroVM managed base image. Lambda boots a Firecracker MicroVM
# from this OS, then runs this container's CMD as a long-lived server. This is
# not a Lambda custom runtime, RIE, or Runtime API image.
FROM public.ecr.aws/lambda/microvms:al2023-minimal@sha256:beae53e1ef51ba5643f4eacc0b681a790d8ae8ba0447a12609ebf0f3922afcc2 AS runtime

# Toolchain the agent's bash/python/node code expects, plus fuse3 (fusermount3) and
# util-linux (mountpoint) so the /run hook can mount the workspace with file-system.
# Packages: git, jq, tar, gzip, unzip, which, findutils, procps-ng, util-linux,
#           python3, python3-pip, shadow-utils, ca-certificates, fuse3, nodejs.
RUN dnf install -y \
    git \
    jq \
    tar \
    gzip \
    unzip \
    which \
    findutils \
    procps-ng \
    util-linux \
    python3 \
    python3-pip \
    shadow-utils \
    ca-certificates \
    fuse3 \
    && dnf clean all \
    && rm -rf /var/cache/dnf

# Node 22 from NodeSource's signed RPM repo instead of its piped setup script: the signing key
# is checked against the sha256 pinned here before rpm trusts it, and dnf checks every package.
ARG NODESOURCE_KEY_SHA256=cfb2b38ceed5893e02d77a9fb3755f70eeea40e5740505fd02307f0814bc3519
RUN curl -fsSL -o /tmp/nodesource.key https://rpm.nodesource.com/gpgkey/ns-operations-public.key \
    && echo "${NODESOURCE_KEY_SHA256}  /tmp/nodesource.key" | sha256sum -c - \
    && rpm --import /tmp/nodesource.key \
    && rm /tmp/nodesource.key \
    && printf '%s\n' '[nodesource-nodejs]' \
       'baseurl=https://rpm.nodesource.com/pub_22.x/nodistro/nodejs/$basearch' \
       'priority=9' 'enabled=1' 'gpgcheck=1' 'module_hotfixes=1' \
       > /etc/yum.repos.d/nodesource-nodejs.repo \
    && dnf install -y nodejs \
    && dnf clean all \
    && rm -rf /var/cache/dnf

# uv (Python package manager), system-wide: the release archive for this arch, checked against
# the sha256 pinned here instead of a piped install script.
ARG UV_VERSION=0.13.15
ARG UV_SHA256_X86_64=0bfe1e1319fcf977189b2cae1e39de6525f9412714a580b5c6d209d03e7dceab
ARG UV_SHA256_AARCH64=9c7ffc5ef480251577f6388ef1c09b5d717a61df5b23bdbd03ebf63ee9102767
RUN ARCH=$(uname -m) \
    && case "$ARCH" in \
         aarch64) SHA="$UV_SHA256_AARCH64" ;; \
         x86_64) SHA="$UV_SHA256_X86_64" ;; \
         *) echo "unsupported arch for uv: $ARCH" && exit 1 ;; \
       esac \
    && curl -fsSL -o /tmp/uv.tar.gz \
       "https://github.com/astral-sh/uv/releases/download/${UV_VERSION}/uv-${ARCH}-unknown-linux-gnu.tar.gz" \
    && echo "${SHA}  /tmp/uv.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/uv.tar.gz -C /tmp \
    && mv "/tmp/uv-${ARCH}-unknown-linux-gnu/uv" "/tmp/uv-${ARCH}-unknown-linux-gnu/uvx" /usr/local/bin/ \
    && rm -rf /tmp/uv.tar.gz "/tmp/uv-${ARCH}-unknown-linux-gnu"

# Install ripgrep — the harness `grep` tool shells out to `rg`. AL2023's default
# dnf repos don't carry ripgrep, so fetch the official static release binary.
ARG RIPGREP_VERSION=14.1.1
ARG RIPGREP_SHA256_X86_64=4cf9f2741e6c465ffdb7c26f38056a59e2a2544b51f7cc128ef28337eeae4d8e
ARG RIPGREP_SHA256_AARCH64=c827481c4ff4ea10c9dc7a4022c8de5db34a5737cb74484d62eb94a95841ab2f
RUN ARCH=$(uname -m) \
    && if [ "$ARCH" = "aarch64" ]; then RG_TARGET="aarch64-unknown-linux-gnu"; SHA="$RIPGREP_SHA256_AARCH64"; \
       elif [ "$ARCH" = "x86_64" ]; then RG_TARGET="x86_64-unknown-linux-musl"; SHA="$RIPGREP_SHA256_X86_64"; \
       else echo "unsupported arch for ripgrep: $ARCH" && exit 1; fi \
    && curl -fsSL -o /tmp/rg.tar.gz \
       "https://github.com/BurntSushi/ripgrep/releases/download/${RIPGREP_VERSION}/ripgrep-${RIPGREP_VERSION}-${RG_TARGET}.tar.gz" \
    && echo "${SHA}  /tmp/rg.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/rg.tar.gz -C /tmp \
    && mv "/tmp/ripgrep-${RIPGREP_VERSION}-${RG_TARGET}/rg" /usr/local/bin/rg \
    && chmod +x /usr/local/bin/rg \
    && rm -rf /tmp/rg.tar.gz "/tmp/ripgrep-${RIPGREP_VERSION}-${RG_TARGET}"

# Copy the compiled server binary and the file system client. Running file-system fails the build when it
# cannot load on this glibc or does not know `session`, instead of every mount at run time.
COPY --from=builder /build/target/release/sandbox-server /usr/local/bin/sandbox-server
COPY --from=file-system /file-system /usr/local/bin/file-system
RUN chmod +x /usr/local/bin/sandbox-server /usr/local/bin/file-system \
    && { file-system session 2>&1 || true; } | grep -q "file-system session up" \
    && mkdir -p /tmp/agent-workspace /mnt/workspaces

# The exec API (8080, proxied from external 443) and the lifecycle hooks (9000) must
# both be exposed — Lambda calls hooks over the guest network namespace.
EXPOSE 8080 9000

# For plain `docker run`. Lambda ignores it and drives readiness through the /ready hook.
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s \
    CMD curl -fsS http://localhost:8080/healthz || exit 1

# Stays root: file-system needs CAP_SYS_ADMIN for FUSE, and the MicroVM is the isolation boundary.
# checkov:skip=CKV_DOCKER_3: the server mounts and unmounts FUSE workspaces, which requires root
CMD ["/usr/local/bin/sandbox-server"]


# ─── Browser stage (docker build --target browser) ───
#
# Headless Chromium for screenshots, DOM dumps and CDP automation. MicroVMs are
# arm64-only and google-chrome-stable ships no linux-arm64 build, so this installs
# Playwright's Chrome Headless Shell and exposes it as `chromium`.
#
# Exec runs as root with HOME on the workspace mount, so keep the profile in TMPDIR,
# which is always on VM-local disk:
#   chromium --no-sandbox --disable-gpu --disable-dev-shm-usage \
#     --user-data-dir="$(mktemp -d)" --screenshot=/tmp/shot.png https://example.com
# From Node, point playwright-core at it: chromium.launch({ executablePath: "/usr/local/bin/chromium" }).
FROM runtime AS browser

# The libraries `ldd chrome-headless-shell` reports missing on al2023-minimal, plus
# fontconfig and DejaVu Sans so pages render text (it covers Vietnamese diacritics).
ARG PLAYWRIGHT_VERSION=1.63.0
RUN dnf install -y \
    alsa-lib \
    at-spi2-core \
    atk \
    dbus-libs \
    dejavu-sans-fonts \
    expat \
    fontconfig \
    libX11 \
    libXcomposite \
    libXdamage \
    libXext \
    libXfixes \
    libXrandr \
    libxcb \
    libxkbcommon \
    mesa-libgbm \
    nspr \
    nss \
    nss-util \
    systemd-libs \
    && PLAYWRIGHT_BROWSERS_PATH=/opt/ms-playwright \
       npx -y "playwright@${PLAYWRIGHT_VERSION}" install chromium-headless-shell \
    && ln -s /opt/ms-playwright/chromium_headless_shell-*/chrome-headless-shell-linux-arm64/chrome-headless-shell \
       /usr/local/bin/chromium \
    && dnf clean all \
    && rm -rf /var/cache/dnf /root/.npm /root/.cache


# ─── Obscura stage (docker build --target obscura) ───
#
# The runtime image plus Obscura, a Rust headless browser with its own V8, DOM, renderer
# and embedded fonts: `obscura fetch URL --dump markdown|text|links`, `--screenshot`,
# `--eval`, plus a CDP server (`obscura serve`) and an MCP server (`obscura mcp`). No
# Chromium. Upstream tarballs need glibc 2.35 and this base has 2.34, so
# .github/workflows/obscura.yml builds the pinned commit on AL2023, with our patch (see
# there), and publishes it as the release asset downloaded here. Bump the version there
# first, then copy its sha256.
FROM runtime AS obscura

ARG OBSCURA_VERSION=0.2.3
ARG OBSCURA_PATCH=mcp-2026-07-28
ARG OBSCURA_SHA256=863df14a7f77cfebc87043de35453e8f86f92f4b52c9a88eade51a614b3526da
RUN curl -fsSL -o /tmp/obscura.tar.gz \
       "https://github.com/beeblastco/lambda-sanbdox/releases/download/obscura-v${OBSCURA_VERSION}-${OBSCURA_PATCH}/obscura-${OBSCURA_VERSION}-${OBSCURA_PATCH}-aarch64-al2023.tar.gz" \
    && echo "${OBSCURA_SHA256}  /tmp/obscura.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/obscura.tar.gz -C /usr/local/bin obscura \
    && rm /tmp/obscura.tar.gz


# ─── Default target ───
#
# Last on purpose: CI and the MicroVM image build use the default target, so a plain
# build keeps producing the base image.
FROM runtime
