# Use the released sandbox and browser on each native architecture. The .NET host is published
# from the checkout and mounted read-only at runtime so a launcher change can be measured here.
FROM ghcr.io/atlitech/reports-server:0.26.1@sha256:c9ddbfc621cb046f9113cb5f651172884ef7d43bc36771ce785158c2cd404095 AS headless
USER root
COPY requirements.txt /opt/harness/
RUN apt-get update && apt-get install -y --no-install-recommends python3-venv \
    && rm -rf /var/lib/apt/lists/* \
    && python3 -m venv /opt/observer-env \
    && /opt/observer-env/bin/pip install --no-cache-dir --only-binary=:all: -r /opt/harness/requirements.txt
USER $APP_UID

FROM headless AS full
USER root
ARG TARGETARCH
RUN apt-get update && apt-get install -y --no-install-recommends \
    curl unzip libcups2t64 libdrm2 libpango-1.0-0 libcairo2 libx11-xcb1 libxss1 \
    && rm -rf /var/lib/apt/lists/*
# Use the browser in the release image as the version source for full Chrome for Testing.
RUN set -eu; \
    case "$TARGETARCH" in amd64) platform=linux64 ;; arm64) platform=linux-arm64 ;; *) exit 1 ;; esac; \
    version="$(/opt/chrome-headless-shell/chrome-headless-shell --version)"; \
    curl -fsSL --retry 3 -o /tmp/chrome.zip \
      "https://storage.googleapis.com/chrome-for-testing-public/${version##* }/$platform/chrome-$platform.zip"; \
    unzip -q /tmp/chrome.zip -d /opt; \
    mv "/opt/chrome-$platform" /opt/full-chrome; \
    rm /tmp/chrome.zip; \
    /opt/full-chrome/chrome --version
COPY --chmod=0755 chrome-wrapper.sh /opt/harness/chrome-wrapper
USER $APP_UID
