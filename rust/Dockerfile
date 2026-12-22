# Builds the Rust port of the Reports server and runs it next to chrome-headless-shell.
#
# The build context is the repository root:
#   docker build -f rust/Dockerfile -t reports-server-rust .
#
# Everything from the browser stage on is src/Atli.Reports.Server/Dockerfile's, instruction for
# instruction, so both images share those layers and differ only in /app.
#
# Build arguments:
#   ALLOCATOR       The global allocator: system (the default), mimalloc, or jemalloc.
#   CHROME_VERSION  As in the .NET Dockerfile.

# The workspace without its sources: every manifest, and an empty stand-in for each crate. It only
# changes when a dependency or a crate does, whatever happens to the code.
FROM rust:1.100.1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819 AS manifests
WORKDIR /src
COPY rust/Cargo.toml rust/Cargo.lock ./
COPY rust/crates/ crates/
RUN set -eu; \
    find crates -type f ! -name Cargo.toml ! -name lib.rs ! -name main.rs ! -path '*/src/bin/*.rs' -delete; \
    find crates -name lib.rs -exec truncate -s 0 {} +; \
    find crates -name '*.rs' ! -name lib.rs -exec sh -c 'for file; do echo "fn main() { }" > "$file"; done' sh {} +; \
    find crates -type d -empty -delete

# Stage 1: build. Debian 13's glibc (2.41) is older than the runtime image's (Ubuntu 26.04), which
# is the direction in which glibc is compatible.
FROM rust:1.100.1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819 AS build
ARG ALLOCATOR=system
WORKDIR /src
# Compile the dependencies alone, so a source change reuses them, like the .NET image's restored
# packages.
COPY --from=manifests /src ./
# jemalloc brings its own C sources, whose build needs make.
RUN if [ "$ALLOCATOR" = jemalloc ]; then apt-get update && apt-get install -y --no-install-recommends make; fi
RUN cargo build --release --locked -p reports-server --no-default-features --features "$ALLOCATOR"
COPY rust/crates/ crates/
# Cargo compares modification times, and the checkout's can be older than the stand-ins'.
RUN find crates -name '*.rs' -exec touch {} + \
    && cargo build --release --locked -p reports-server --no-default-features --features "$ALLOCATOR" \
    && mkdir /app \
    && cp target/release/reports-server crates/reports-server/appsettings.json /app/ \
    && chmod -R u=rwX,go=rX /app

# Stage 2: download chrome-headless-shell, Chromium's dedicated headless build. Compared with the full
# browser it starts faster, prints faster, and creates the per-conversion browser contexts the engine
# isolates documents with several times faster.
FROM mcr.microsoft.com/dotnet/runtime-deps:11.0-resolute@sha256:b392cb6e185b0c02cd8066b8b3b2e78d58f7cc15ba5d52ea3e2bfe8f3c0060f9 AS browser
ARG TARGETARCH
# The version src/Atli.Reports.Server/Dockerfile pins; keep the two the same.
ARG CHROME_VERSION=158.0.8127.91
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    unzip \
    && rm -rf /var/lib/apt/lists/*
RUN set -eux; \
    case "${TARGETARCH:-amd64}" in \
      amd64) platform=linux64 ;; \
      arm64) platform=linux-arm64 ;; \
      *) echo "Unsupported architecture: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    version="${CHROME_VERSION}"; \
    if [ "${version}" = "stable" ]; then \
      version="$(curl -fsSL https://googlechromelabs.github.io/chrome-for-testing/LATEST_RELEASE_STABLE)"; \
    fi; \
    curl -fsSLo /tmp/chrome-headless-shell.zip \
      "https://storage.googleapis.com/chrome-for-testing-public/${version}/${platform}/chrome-headless-shell-${platform}.zip"; \
    unzip -q /tmp/chrome-headless-shell.zip -d /opt; \
    mv "/opt/chrome-headless-shell-${platform}" /opt/chrome-headless-shell; \
    rm /tmp/chrome-headless-shell.zip

# Stage 3: runtime.
FROM mcr.microsoft.com/dotnet/runtime-deps:11.0-resolute@sha256:b392cb6e185b0c02cd8066b8b3b2e78d58f7cc15ba5d52ea3e2bfe8f3c0060f9
# tini runs as PID 1: it forwards SIGTERM to the server (whose shutdown closes the browser cleanly)
# and reaps the browser's exited child processes, so none linger as zombies.
# The lib* packages are the browser's shared libraries that the base image lacks: the NEEDED entries
# of chrome-headless-shell (readelf -d). The linux64 and linux-arm64 builds differ (only linux64
# links libatk-bridge-2.0), so the ldd check below runs on every architecture.
RUN apt-get update && apt-get install -y --no-install-recommends \
    tini \
    fontconfig \
    fonts-liberation \
    fonts-noto-color-emoji \
    libasound2t64 \
    libatk-bridge2.0-0t64 \
    libatk1.0-0t64 \
    libatspi2.0-0t64 \
    libdbus-1-3 \
    libexpat1 \
    libgbm1 \
    libglib2.0-0t64 \
    libnspr4 \
    libnss3 \
    libx11-6 \
    libxcb1 \
    libxcomposite1 \
    libxdamage1 \
    libxext6 \
    libxfixes3 \
    libxkbcommon0 \
    libxrandr2 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=browser /opt/chrome-headless-shell /opt/chrome-headless-shell
# Fail the image build when the browser or a library it bundles needs a shared library that is not
# installed; otherwise it only shows when the browser first starts, as failed conversions.
RUN set -eu; \
    status=0; \
    for file in /opt/chrome-headless-shell/chrome-headless-shell /opt/chrome-headless-shell/*.so*; do \
      [ -e "$file" ] || continue; \
      libraries="$(ldd "$file")"; \
      missing="$(echo "$libraries" | grep 'not found' || true)"; \
      if [ -n "$missing" ]; then \
        echo "$file needs shared libraries this image does not install:" >&2; \
        echo "$missing" >&2; \
        status=1; \
      fi; \
    done; \
    exit "$status"
# The base image sets ASPNETCORE_HTTP_PORTS=8080, the port the server listens on.
ENV ReportsEngine__Browser__ExecutablePath=/opt/chrome-headless-shell/chrome-headless-shell
WORKDIR /app
COPY --from=build /app .
# The non-root user the .NET images provide, app (UID 1654), by number so that Kubernetes'
# runAsNonRoot can verify it. The browser runs with Chromium's own sandbox, which needs user
# namespaces that Docker's default seccomp profile denies: run the container with
# deploy/seccomp/chromium.json (docker run --security-opt seccomp=deploy/seccomp/chromium.json ...).
# Without it the browser cannot start and readiness reports why. Only for trusted HTML on a
# platform that cannot allow user namespaces, opt out with ReportsEngine__Browser__NoSandbox=true.
USER $APP_UID
EXPOSE 8080
ENTRYPOINT ["/usr/bin/tini", "--", "./reports-server"]
