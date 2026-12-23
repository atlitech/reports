# The Reports server in Blood, next to the same Chrome as the Rust server has.
#   docker build -f blood/Dockerfile -t reports-server-blood .
ARG RUST_IMAGE=rustexp-next:gl159
FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd AS build
ARG TARGETARCH
ARG BLOOD_VERSION=0.0.20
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
USER 0
RUN rm /app/reports-server /app/Atli.Reports.Server /app/appsettings.json
COPY --from=build /reports-server /app/reports-server
USER 1654
