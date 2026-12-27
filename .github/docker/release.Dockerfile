# syntax=docker/dockerfile:1.7

# Thin release runtime image that packages prebuilt Linux server binaries
# produced by release.yml's `build-linux-x64` job (Ubuntu 24.04, glibc 2.39).
# Debian Trixie (glibc 2.41) satisfies the glibc requirement while keeping the
# runtime environment aligned with the root source Dockerfile.
FROM debian:trixie-slim AS runtime

ARG TARGETOS
ARG TARGETARCH

LABEL org.opencontainers.image.source="https://github.com/Stravia-AI/StraviaPlatform" \
      org.opencontainers.image.licenses="AGPL-3.0-only"

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 65532 nonroot \
    && useradd --uid 65532 --gid nonroot --create-home --shell /usr/sbin/nologin nonroot \
    && install -d -o nonroot -g nonroot -m 0750 /data

COPY --chmod=0755 ${TARGETOS}/${TARGETARCH}/stravia-server /usr/local/bin/stravia-server

ENV HOME=/home/nonroot \
    STRAVIA_HOST=0.0.0.0 \
    STRAVIA_PORT=23471 \
    STRAVIA_DATA_DIR=/data

# Optional context-relative pg18 install tree (bin/, lib/, share/). Existing CI omits it.
ARG PG_SIDECAR_DIR=""
RUN --mount=type=bind,source=.,target=/context,ro \
    set -eu; install -d -o 65532 -g 65532 -m 0700 /data/pg-data /data/pg-run; \
    if [ -n "$PG_SIDECAR_DIR" ]; then \
        src=$(realpath -e "/context/$PG_SIDECAR_DIR"); case "$src" in /context/*) ;; *) exit 1 ;; esac; \
        dest=/usr/local/lib/stravia/pg18; mkdir -p "$dest"; \
        cp -a --no-preserve=ownership "$src/." "$dest/"; \
        chmod -R a+rX,go-w "$dest"; chmod 0755 "$dest/bin/postgres" "$dest/bin/initdb" "$dest/bin/pg_ctl"; \
    fi

# For bind mounts, chown the data directory to 65532:65532 before starting.
# Use docker run --stop-timeout 25 to allow HTTP drain and PostgreSQL fast shutdown.
STOPSIGNAL SIGTERM
USER nonroot:nonroot
EXPOSE 23471

# /healthz reports liveness (200 during migrations). Route traffic only once /readyz succeeds (503 during migrations).
HEALTHCHECK --interval=30s --timeout=3s --start-period=10s --retries=3 \
    CMD ["sh", "-c", "curl --fail --silent --output /dev/null --max-time 2 \"http://127.0.0.1:${STRAVIA_PORT}/healthz\""]

ENTRYPOINT ["/usr/local/bin/stravia-server"]
