# Linux Agent image for scheme A: rootful Docker/Podman + host network + NET_ADMIN.
ARG RUST_IMAGE=rust:1-bookworm
ARG RUNTIME_IMAGE=debian:bookworm-slim

FROM ${RUST_IMAGE} AS build
WORKDIR /src
COPY ha-agent/Cargo.toml ha-agent/Cargo.lock ./
COPY ha-agent/src ./src
RUN cargo build --release --locked --bin ha-agent

FROM ${RUNTIME_IMAGE}
ARG PODMAN_REMOTE_VERSION=6.2.1
ARG PODMAN_REMOTE_BASE=https://github.com/podman-container-tools/podman/releases/download
ARG DOCKER_CLI_VERSION=27.5.1
ARG DOCKER_CLI_BASE=https://download.docker.com/linux/static/stable/x86_64

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl libssl3 zlib1g libzstd1 \
    && rm -rf /var/lib/apt/lists/*

# Container CLIs for container discovery / exec / cp and SA password fallback.
RUN set -eux; \
    tmp="$(mktemp -d)"; \
    curl -fsSL --retry 5 --retry-delay 3 --retry-all-errors "${PODMAN_REMOTE_BASE}/v${PODMAN_REMOTE_VERSION}/podman-remote-static-linux_amd64.tar.gz" -o "$tmp/podman.tar.gz"; \
    tar -xzf "$tmp/podman.tar.gz" -C /usr/local/bin --strip-components=1; \
    mv /usr/local/bin/podman-remote-static-linux_amd64 /usr/local/bin/podman-remote; \
    ln -sf /usr/local/bin/podman-remote /usr/local/bin/podman; \
    curl -fsSL --retry 5 --retry-delay 3 --retry-all-errors "${DOCKER_CLI_BASE}/docker-${DOCKER_CLI_VERSION}.tgz" -o "$tmp/docker.tgz"; \
    tar -xzf "$tmp/docker.tgz" -C "$tmp" --strip-components=1 docker/docker; \
    install -m 0755 "$tmp/docker" /usr/local/bin/docker; \
    rm -rf "$tmp"

COPY --from=build /src/target/release/ha-agent /usr/local/bin/ha-agent
ENV MSSQLHA_DATA_DIR=/data \
    CONTAINER_HOST=unix:///var/run/docker.sock
VOLUME ["/data"]
EXPOSE 18630
ENTRYPOINT ["/usr/local/bin/ha-agent"]
CMD ["serve", "--port", "18630", "--data-dir", "/data"]
