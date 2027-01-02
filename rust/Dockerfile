# Builds the Reports server and runs it next to chrome-headless-shell.
#
# The build context is the repository root:
#   docker build -f rust/Dockerfile -t reports-server-rust .
#
# Build arguments:
#   ALLOCATOR            The global allocator: system (the default), mimalloc, or jemalloc.
#   CHROME_VERSION       The chrome-headless-shell version from Chrome for Testing, with the SHA-256 of its two
#   CHROME_SHA256_AMD64  downloads. .github/scripts/chrome-headless-shell.sh writes all three.
#   CHROME_SHA256_ARM64  To build another version, pass its checksums as well.
#
# It needs nothing of BuildKit, and builds for AMD64 if nothing says otherwise: Azure builds it for Container Apps
# Sandboxes, with a builder of its own.
#
# The base images are pinned by the digest of their multi-arch index; Dependabot updates them.

# The workspace without its sources: every manifest, and an empty stand-in for each crate. It only
# changes when a dependency or a crate does, whatever happens to the code.
FROM rust:1.101.0-slim-trixie@sha256:80ef3a39857119e38e07dec5b547e64e0834a0454a94786fd3b4addf82d18f97 AS manifests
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
FROM rust:1.101.0-slim-trixie@sha256:80ef3a39857119e38e07dec5b547e64e0834a0454a94786fd3b4addf82d18f97 AS build
ARG ALLOCATOR=system
WORKDIR /src
# Compile the dependencies alone, so a source change reuses them, like the .NET image's restored
# packages.
COPY --from=manifests /src ./
# jemalloc brings its own C sources, whose build needs make.
RUN if [ "$ALLOCATOR" = jemalloc ]; then apt-get update && apt-get install -y --no-install-recommends make; fi
RUN cargo build --release --locked -p reports-server --no-default-features --features "$ALLOCATOR"
COPY rust/crates/ crates/
# The link is the name by which provisioning services start the image, the one the .NET server had.
# Cargo compares modification times, and the checkout's can be older than the stand-ins'.
RUN find crates -name '*.rs' -exec touch {} + \
    && cargo build --release --locked -p reports-server --no-default-features --features "$ALLOCATOR" \
    && mkdir /app \
    && cp target/release/reports-server crates/reports-server/appsettings.json /app/ \
    && ln -s reports-server /app/Atli.Reports.Server \
    && chmod -R u=rwX,go=rX /app

# Stage 2: Chromium's dedicated headless build. Compared with the full browser it starts faster, prints
# faster, and creates the browser contexts that isolate documents several times faster.
FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd AS browser
ARG TARGETARCH
# Keep these plain ARG <name>=<value> lines: .github/scripts/chrome-headless-shell.sh rewrites them.
ARG CHROME_VERSION=159.0.8154.112
ARG CHROME_SHA256_AMD64=698e182d4e1144476a76e1453057a7cd8b4a5532270ff8813942df620b02a802
ARG CHROME_SHA256_ARM64=c9133d3f2ab193c266b6b5611e65d30813c8168896e15d00440df4030757bd00
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    unzip \
    && rm -rf /var/lib/apt/lists/*
RUN set -eux; \
    case "${TARGETARCH:-amd64}" in \
      amd64) platform=linux64; sha256="$CHROME_SHA256_AMD64" ;; \
      arm64) platform=linux-arm64; sha256="$CHROME_SHA256_ARM64" ;; \
      *) echo "Unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    curl -fsSLo /tmp/chrome.zip --retry 3 \
      "https://storage.googleapis.com/chrome-for-testing-public/${CHROME_VERSION}/${platform}/chrome-headless-shell-${platform}.zip"; \
    echo "$sha256  /tmp/chrome.zip" | sha256sum --check --strict; \
    unzip -q /tmp/chrome.zip -d /tmp; \
    mkdir -p /chrome/opt; \
    mv "/tmp/chrome-headless-shell-${platform}" /chrome/opt/chrome-headless-shell; \
    rm /tmp/chrome.zip
# The locale files are 13 MB compressed, and their strings do not show in a PDF. Which of them exist does matter:
# LANG selects the format of numbers and dates only when Chrome finds a file for that language.
# The fixed times give the same layer in every build of one Chrome version, so nodes keep it across releases.
RUN set -eu; \
    cd /chrome/opt/chrome-headless-shell/locales; \
    for file in *; do [ "$file" = en-US.pak ] || ln -sf en-US.pak "$file"; done; \
    find /chrome -exec touch --no-dereference --date=@0 {} +

# Fonts for the scripts that Liberation does not have, which docs/engine/server.md lists. Two of Ubuntu's packages have
# them, with 210 files of 140 MB. This takes one family for each script, regular and bold: no serifs, because Chrome does
# not ask for them when a document's own font lacks a character.
# The packages are not installed, so that an image built on this one can still install them whole. As above, every build
# gives the same layer.
FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd AS fonts
COPY rust/fonts/05-reports-fallback.conf /tmp/
RUN set -eu; \
    apt-get update; \
    cd /tmp; \
    apt-get download fonts-noto-cjk fonts-noto-core; \
    for package in *.deb; do dpkg-deb --extract "$package" packages; done; \
    mkdir -p /fonts/etc/fonts/conf.d /fonts/usr/share/fonts/truetype/reports /fonts/usr/share/doc; \
    cp 05-reports-fallback.conf /fonts/etc/fonts/conf.d/; \
    cp packages/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc \
      packages/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc /fonts/usr/share/fonts/truetype/reports/; \
    for script in Arabic Armenian Bengali Devanagari Ethiopic Georgian Gujarati Gurmukhi Kannada Khmer Lao Malayalam \
      Myanmar Oriya Sinhala Tamil Telugu Thaana Thai; do \
      cp "packages/usr/share/fonts/truetype/noto/NotoSans$script-Regular.ttf" \
        "packages/usr/share/fonts/truetype/noto/NotoSans$script-Bold.ttf" /fonts/usr/share/fonts/truetype/reports/; \
    done; \
    for package in fonts-noto-cjk fonts-noto-core; do \
      mkdir "/fonts/usr/share/doc/$package"; \
      cp "packages/usr/share/doc/$package/copyright" "/fonts/usr/share/doc/$package/"; \
    done; \
    chmod -R u=rwX,go=rX /fonts; \
    find /fonts -exec touch --no-dereference --date=2027-01-01T00:00:00Z {} +

# Stage 3: runtime.
FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd AS runtime
# tini runs as PID 1: it forwards SIGTERM to the server (whose shutdown closes the browser cleanly)
# and reaps the browser's exited child processes, so none linger as zombies. It has the server's environment, and
# Chrome runs as the same user: the kernel keeps /proc/1/environ from that user only while it cannot read tini's
# file, hence the mode 711. The server protects itself.
# The lib* packages are the browser's shared libraries that the base image lacks: the NEEDED entries
# of chrome-headless-shell (readelf -d). The linux64 and linux-arm64 builds differ (only linux64
# links libatk-bridge-2.0), so the ldd check below runs on every architecture.
# Without tzdata, Chrome takes a mounted /etc/localtime for another zone with a similar offset.
#
# libgbm1 depends on Mesa's drivers, and those on LLVM: 60 MB compressed for graphics cards. Chrome links libgbm
# but draws with the SwiftShader it brings, also for WebGL. An empty package takes the drivers' place, so apt and
# vulnerability scanners see what is really installed.
RUN set -eu; \
    apt-get update; \
    version="$(apt-cache show --no-all-versions libgbm1 | sed -n 's/^Version: //p')"; \
    mkdir -p /tmp/no-mesa/DEBIAN; \
    printf '%s\n' 'Package: reports-no-mesa' 'Version: 1' 'Architecture: all' 'Maintainer: Atli Reports' \
      "Provides: mesa-libgallium (= $version)" 'Description: Stands in for the graphics drivers, which are not used' \
      > /tmp/no-mesa/DEBIAN/control; \
    dpkg-deb --build /tmp/no-mesa; \
    apt-get install -y --no-install-recommends \
      /tmp/no-mesa.deb \
      ca-certificates \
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
      tini \
      tzdata; \
    chmod 711 /usr/bin/tini; \
    rm -r /tmp/no-mesa /tmp/no-mesa.deb /var/lib/apt/lists/*; \
    useradd --uid 1654 --user-group --no-create-home --no-log-init app
COPY --from=browser /chrome /
COPY --from=fonts /fonts /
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
# Chrome has a fontconfig of its own, which cannot read the cache that Ubuntu's fc-cache writes, and a container's file
# system is read-only: without a cache every start would read all fonts again, for a tenth of a second. So Chrome writes it here.
RUN set -eu; \
    rm -f /var/cache/fontconfig/*.cache-*; \
    HOME=/tmp/home /opt/chrome-headless-shell/chrome-headless-shell --no-sandbox --disable-gpu --disable-dev-shm-usage \
      --user-data-dir=/tmp/home/profile --dump-dom about:blank > /dev/null 2> /tmp/chrome.log || { cat /tmp/chrome.log >&2; exit 1; }; \
    ls /var/cache/fontconfig/*.cache-* > /dev/null; \
    rm -rf /tmp/home /tmp/chrome.log
# One allocation arena is enough for a server with little to allocate; glibc keeps up to 2 MB in each. Chrome does not
# get this variable.
ENV ASPNETCORE_HTTP_PORTS=8080 \
    MALLOC_ARENA_MAX=1 \
    ReportsEngine__Browser__ExecutablePath=/opt/chrome-headless-shell/chrome-headless-shell
WORKDIR /app
COPY --from=build /app .
# The user the .NET image has too, app, by number so that Kubernetes' runAsNonRoot can verify it. Nothing in the
# image is writable to it, and the server only writes to /tmp: run with a read-only root file system.
# The browser runs with Chromium's own sandbox, which needs user namespaces that Docker's default seccomp profile
# denies: run the container with deploy/seccomp/chromium.json (docker run --security-opt
# seccomp=deploy/seccomp/chromium.json ...). Without it the browser cannot start and readiness reports why. Only for
# trusted HTML on a platform that cannot allow user namespaces, opt out with ReportsEngine__Browser__NoSandbox=true.
USER 1654
EXPOSE 8080
ENTRYPOINT ["/usr/bin/tini", "--", "./reports-server"]
