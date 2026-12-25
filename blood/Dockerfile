# The Reports server in Blood, next to the same Chrome as the Rust server has.
#   docker build -f blood/Dockerfile -t reports-server-blood .
# RUST_IMAGE is the image to start from. By default it is a published one, 0.27.0-preview.1 with Chrome 159.
ARG RUST_IMAGE=ghcr.io/atlitech/reports-server@sha256:40e2285ac8720d23b0ee894827df896e86f2bebd4f533be745f1e4ed2d44b0b6
FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd AS build
ARG TARGETARCH
ARG BLOOD_VERSION=0.0.22
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates clang curl git lld libc6-dev && rm -rf /var/lib/apt/lists/*
# The installer checks the download against the release's checksums.
RUN curl -fsSLo /tmp/install.sh "https://raw.githubusercontent.com/anomalyco/blood/v${BLOOD_VERSION}/tools/install/install.sh" \
    && sh /tmp/install.sh --version "$BLOOD_VERSION"
ENV PATH=/root/.blood/bin:$PATH BLOOD_CPU=generic
WORKDIR /src
COPY blood/*.blood blood/package.lock ./
RUN blood pkg fetch && blood build -o /reports-server && ls -l /reports-server

# Everything but the server is the Rust server's image, so that a comparison compares servers.
FROM ${RUST_IMAGE}
# Its labels say what Rust version it is. This is none, and the race would call it by that name.
LABEL org.opencontainers.image.title="Reports server in Blood" org.opencontainers.image.description="An experiment, not for production." \
    org.opencontainers.image.version="" org.opencontainers.image.revision="" org.opencontainers.image.created=""
USER 0
RUN rm /app/reports-server /app/Atli.Reports.Server /app/appsettings.json
COPY --from=build /reports-server /app/reports-server
USER 1654
