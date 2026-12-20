# syntax=docker/dockerfile:1
# bb server image (WI-5906): the `bb-app` headless server on the vogt-estate base, so a bb
# machine or server pod carries the same toolchains, agent CLIs and estate layout as an engine
# pod. ESTATE_IMAGE must be the estate base pinned by digest (no default on purpose).
ARG ESTATE_IMAGE
FROM ${ESTATE_IMAGE}

LABEL org.opencontainers.image.title="bb-server" \
      org.opencontainers.image.description="bb (get-bb/bb) headless server on the vogt-estate base" \
      org.opencontainers.image.source="https://github.com/TheDancingDeveloper-org/vogt"

# Pinned: matches the operator's Windows install (0.52.0). Bump here, never in-app.
ARG BB_APP_VERSION=0.52.0
USER root
# npm 12+ blocks install scripts; bb needs them for better-sqlite3, node-pty, @parcel/watcher.
RUN set -eu; \
    npm install --global --allow-scripts=better-sqlite3,node-pty,@parcel/watcher \
      "bb-app@${BB_APP_VERSION}"; \
    bb-app --help >/dev/null 2>&1 || true; \
    command -v bb-app; \
    npm ls --global --depth=0 | grep -F "bb-app@${BB_APP_VERSION}"; \
    mkdir -p /data && chown 1000:1000 /data

ENV BB_DATA_DIR=/data \
    HOME=/data/home
VOLUME ["/data"]
EXPOSE 38886
USER 1000:1000
WORKDIR /data
# The server binds loopback unless told otherwise; the k3s Deployment passes
# --server-bind-host 0.0.0.0 behind the private ingress and a NetworkPolicy.
CMD ["bb-app", "--data-dir", "/data", "--no-in-app-updates"]
