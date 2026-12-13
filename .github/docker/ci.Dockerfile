# syntax=docker/dockerfile:1.7

# Multi-target Linux x64 Forgejo Actions runner image:
# - `x64` (default): full Linux x86_64/aarch64 server, Linux x86_64 desktop,
#   Windows x86_64/aarch64 MSVC (cargo-xwin + Wine + KVM), macOS cross-packaging
#   (rcodesign + DMG tools), Wasm (wasm32-wasip2), and cargo-nextest.
# - `macos-cross`: extends `x64` with prebuilt osxcross + MacOSX 15.5 SDK under
#   `/opt/osxcross/target` so macOS cross jobs skip live SDK downloads & toolchain builds.
# - `arm64-desktop`: shares the compiled toolchain base with arm64 multiarch
#   GTK/WebKit2GTK sysroot for cross-compiling & bundling Linux aarch64 AppImages.
# - `nix`: standalone Ubuntu 24.04 + Node.js 24 + single-user Nix + Cachix image
#   for Nix flake validation and x86_64-linux NixOS binary cache builds.

FROM ubuntu:24.04 AS base

ARG DEBIAN_FRONTEND=noninteractive
ARG RUST_VERSION=1.100.1
ARG NODE_VERSION=24.22.3
ARG PI_CODING_AGENT_VERSION=1.7.0
ARG BUN_VERSION=1.4.5
ARG TASK_VERSION=3.55.0
ARG UV_VERSION=0.13.14
ARG CARGO_XWIN_VERSION=0.23.1
ARG PATCH_CRATE_VERSION=0.1.13
ARG SCCACHE_VERSION=0.10.0
ARG CARGO_NEXTEST_VERSION=0.9.152
ARG APPLE_CODESIGN_VERSION=0.29.0
ARG APT_MIRROR=""
ARG APT_MIRROR_PORTS=""
ARG RUSTUP_DIST_SERVER=""
ARG RUSTUP_UPDATE_ROOT=""
ARG NODE_MIRROR=""
ARG NPM_REGISTRY=""

# Keep CARGO_HOME unset at runtime so cargo uses $HOME/.cargo (matching standard actions/cache paths),
# while preinstalled rustup/cargo binaries live under /usr/local/cargo/bin on PATH.
# Do not bake UV_DEFAULT_INDEX here: overriding the default index breaks `uv run --locked` against uv.lock.
ENV RUSTUP_HOME=/usr/local/rustup \
    BUN_INSTALL=/usr/local/bun \
    XWIN_CACHE_DIR=/usr/local/xwin \
    XWIN_VERSION=16 \
    SCCACHE_CACHE_SIZE=5G \
    CARGO_INCREMENTAL=0 \
    WINEDEBUG=-all \
    PATH=/usr/local/cargo/bin:/usr/local/bun/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

# Configure Ubuntu apt mirror (defaults to archive.ubuntu.com; override via APT_MIRROR for domestic runners).
# zstd is required by actions/cache@v6 to use multi-threaded `.tzst` archives instead of single-threaded gzip.
RUN set -eux; \
    amd64_uri="${APT_MIRROR:-http://archive.ubuntu.com/ubuntu/}"; \
    printf '%s\n' \
      'Types: deb' \
      "URIs: ${amd64_uri}" \
      'Suites: noble noble-updates noble-security' \
      'Components: main universe restricted multiverse' \
      'Architectures: amd64' \
      'Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg' \
      > /etc/apt/sources.list.d/ubuntu.sources; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
      ca-certificates curl git jq unzip zip tar pigz xz-utils zstd bzip2 patch file \
      build-essential pkg-config cmake ninja-build clang llvm lld libclang-dev nasm \
      python3 python3-pip \
      libssl-dev \
      patchelf xdg-utils squashfs-tools minisign \
      gcc-aarch64-linux-gnu g++-aarch64-linux-gnu libc6-dev-arm64-cross; \
    rm -rf /var/lib/apt/lists/*

# Install Node.js 24 (required by actions/checkout@v7, actions/cache@v6, etc.) and pinned Pi CLI for release notes.
RUN set -eux; \
    node_base="${NODE_MIRROR:-https://nodejs.org/dist}"; \
    npm_registry="${NPM_REGISTRY:-https://registry.npmjs.org}"; \
    curl -fsSL "${node_base%/}/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-x64.tar.xz" \
      | tar -xJ --strip-components=1 -C /usr/local; \
    npm install -g --registry="${npm_registry}" --no-audit --no-fund "@earendil-works/pi-coding-agent@${PI_CODING_AGENT_VERSION}"; \
    npm cache clean --force; \
    node -v; npm -v; pi --version

# Install pinned Rust toolchain + cross-compilation targets.
RUN set -eux; \
    export CARGO_HOME=/usr/local/cargo; \
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
      | sh -s -- -y --no-modify-path --default-toolchain "${RUST_VERSION}" --profile minimal --component rustfmt,clippy; \
    rustup target add \
      wasm32-wasip2 \
      aarch64-unknown-linux-gnu \
      x86_64-pc-windows-msvc \
      aarch64-pc-windows-msvc \
      aarch64-apple-darwin \
      x86_64-apple-darwin; \
    cargo install --locked --version "${PATCH_CRATE_VERSION}" patch-crate; \
    cargo install --locked --version "${CARGO_XWIN_VERSION}" cargo-xwin; \
    rm -rf "${CARGO_HOME}/registry/cache" "${CARGO_HOME}/registry/src"

# Install pinned Bun, Task, uv, sccache, cargo-nextest, and rcodesign.
RUN set -eux; \
    curl -fsSL https://bun.sh/install | bash -s "bun-v${BUN_VERSION}"; \
    curl -fsSL "https://github.com/go-task/task/releases/download/v${TASK_VERSION}/task_linux_amd64.tar.gz" \
      | tar -xz -C /usr/local/bin task; \
    curl -fsSL "https://github.com/astral-sh/uv/releases/download/${UV_VERSION}/uv-x86_64-unknown-linux-gnu.tar.gz" \
      | tar -xz --strip-components=1 -C /usr/local/bin uv-x86_64-unknown-linux-gnu/uv uv-x86_64-unknown-linux-gnu/uvx; \
    curl -fsSL "https://github.com/mozilla/sccache/releases/download/v${SCCACHE_VERSION}/sccache-v${SCCACHE_VERSION}-x86_64-unknown-linux-musl.tar.gz" \
      | tar -xz --strip-components=1 -C /usr/local/bin "sccache-v${SCCACHE_VERSION}-x86_64-unknown-linux-musl/sccache"; \
    curl -fsSL "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-${CARGO_NEXTEST_VERSION}/cargo-nextest-${CARGO_NEXTEST_VERSION}-x86_64-unknown-linux-musl.tar.gz" \
      | tar -xz -C /usr/local/bin cargo-nextest; \
    curl -fsSL "https://github.com/indygreg/apple-platform-rs/releases/download/apple-codesign%2F${APPLE_CODESIGN_VERSION}/apple-codesign-${APPLE_CODESIGN_VERSION}-x86_64-unknown-linux-musl.tar.gz" \
      | tar -xz --strip-components=1 -C /usr/local/bin "apple-codesign-${APPLE_CODESIGN_VERSION}-x86_64-unknown-linux-musl/rcodesign"; \
    rustc --version; cargo --version; cargo xwin --version; cargo nextest --version; sccache --version; rcodesign --version; bun --version; task --version; uv --version

WORKDIR /workspace

# Linux aarch64 desktop cross-compilation image: keeps amd64 GTK/WebKit2GTK out of `base`
# so multiarch arm64 GTK/WebKit2GTK development packages install without file/gir conflicts.
FROM base AS arm64-desktop

ARG DEBIAN_FRONTEND=noninteractive
ARG APT_MIRROR_PORTS=""

RUN set -eux; \
    arm64_uri="${APT_MIRROR_PORTS:-http://ports.ubuntu.com/ubuntu-ports/}"; \
    dpkg --add-architecture arm64; \
    printf '%s\n' \
      'Types: deb' \
      "URIs: ${arm64_uri}" \
      'Suites: noble noble-updates noble-security' \
      'Components: main universe restricted multiverse' \
      'Architectures: arm64' \
      'Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg' \
      > /etc/apt/sources.list.d/ubuntu-arm64-ports.sources; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
      libwebkit2gtk-4.1-dev:arm64 \
      libgtk-3-dev:arm64 \
      libayatana-appindicator3-dev:arm64 \
      librsvg2-dev:arm64 \
      libssl-dev:arm64; \
    rm -rf /var/lib/apt/lists/*

# Default target (`x64`): full Linux x86_64 desktop, Windows xwin/Wine/KVM, and macOS cross-packaging.
FROM base AS x64

ARG DEBIAN_FRONTEND=noninteractive
ARG PREFETCH_XWIN=1

RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
      libwebkit2gtk-4.1-dev \
      libgtk-3-dev \
      libayatana-appindicator3-dev \
      librsvg2-dev \
      libxml2-dev uuid-dev zlib1g-dev libbz2-dev liblzma-dev hfsprogs \
      nsis wine64 wine \
      qemu-system-x86 qemu-utils genisoimage openssh-client \
      xvfb libnspr4 libnss3 libasound2t64 libxt6t64 libxmu6 libxaw7 \
      libxfont2 libxkbfile1 x11-xkb-utils xauth xfonts-encodings xfonts-utils \
      xfonts-scalable xserver-common fonts-liberation fonts-noto-color-emoji fonts-wqy-zenhei; \
    rm -rf /var/lib/apt/lists/*; \
    makensis -VERSION; wine --version; qemu-system-x86_64 --version; qemu-img --version; genisoimage --version; ssh -V

# Pre-populate Windows MSVC CRT + Windows SDK splat cache (x86_64 & aarch64) in cargo-xwin's
# expected layout (`$XWIN_CACHE_DIR/xwin/`) so CI jobs skip live Microsoft downloads.
RUN set -eux; \
    if [ "${PREFETCH_XWIN}" = "1" ]; then \
      mkdir -p "${XWIN_CACHE_DIR}"; \
      cargo xwin cache xwin \
        --xwin-cache-dir "${XWIN_CACHE_DIR}" \
        --xwin-version "${XWIN_VERSION}" \
        --xwin-arch x86_64,aarch64; \
    fi

# macOS cross-compilation image: extends `x64` with prebuilt osxcross + MacOSX 15.5 SDK
# under `/opt/osxcross/target` so CI & release macOS jobs never rebuild cctools/libtapi/ld64.
FROM x64 AS macos-cross

ARG DEBIAN_FRONTEND=noninteractive
ARG OSXCROSS_REV=899260caf42d609293b12b88e8260d78b702cbf6
ARG MACOS_SDK_VERSION=15.5
ARG MACOS_SDK_URL=https://github.com/joseluisq/macosx-sdks/releases/download/15.5/MacOSX15.5.sdk.tar.xz
ARG MACOS_SDK_SHA256=c15cf0f3f17d714d1aa5a642da8e118db53d79429eb015771ba816aa7c6c1cbd

ENV OSXCROSS_ROOT=/opt/osxcross \
    PATH=/opt/osxcross/target/bin:/usr/local/cargo/bin:/usr/local/bun/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

RUN set -eux; \
    git clone https://github.com/tpoechtrager/osxcross.git "${OSXCROSS_ROOT}"; \
    git -C "${OSXCROSS_ROOT}" checkout "${OSXCROSS_REV}"; \
    sdk_tarball="${OSXCROSS_ROOT}/tarballs/MacOSX${MACOS_SDK_VERSION}.sdk.tar.xz"; \
    curl -fsSL --retry 5 --retry-delay 2 --retry-all-errors "${MACOS_SDK_URL}" -o "${sdk_tarball}"; \
    if [ -n "${MACOS_SDK_SHA256}" ]; then \
      printf '%s  %s\n' "${MACOS_SDK_SHA256}" "${sdk_tarball}" | sha256sum -c -; \
    fi; \
    (cd "${OSXCROSS_ROOT}" && CC=clang CXX=clang++ UNATTENDED=1 OSX_VERSION_MIN=11.0 ./build.sh); \
    sdk_dir="$(find "${OSXCROSS_ROOT}/target/SDK" -maxdepth 1 -mindepth 1 -type d -name 'MacOSX*.sdk' | head -n 1)"; \
    arm_ar="$(find "${OSXCROSS_ROOT}/target/bin" -maxdepth 1 -name 'aarch64-apple-darwin[0-9]*-ar' | head -n 1)"; \
    x64_ar="$(find "${OSXCROSS_ROOT}/target/bin" -maxdepth 1 -name 'x86_64-apple-darwin[0-9]*-ar' | head -n 1)"; \
    [ -n "${sdk_dir}" ] && ln -sfn "${sdk_dir}" "${OSXCROSS_ROOT}/target/SDK/current"; \
    [ -n "${arm_ar}" ] && ln -sfn "${arm_ar}" "${OSXCROSS_ROOT}/target/bin/aarch64-apple-darwin-ar"; \
    [ -n "${x64_ar}" ] && ln -sfn "${x64_ar}" "${OSXCROSS_ROOT}/target/bin/x86_64-apple-darwin-ar"; \
    find "${OSXCROSS_ROOT}" -mindepth 1 -maxdepth 1 ! -name target -exec rm -rf {} +; \
    oa64-clang --version; \
    o64-clang --version

# Standalone Linux x64 Nix + Cachix image for Nix flake checks and x86_64-linux binary cache builds.
# Keeps Nix isolated from `base`/`x64` while keeping Node.js 24 and zstd for Forgejo Actions steps.
FROM ubuntu:24.04 AS nix

ARG DEBIAN_FRONTEND=noninteractive
ARG NODE_VERSION=24.22.3
ARG NIXPKGS_REV=8edc0c72e3a38faf5434e40d1f19431125fe4b30
ARG APT_MIRROR=""
ARG NODE_MIRROR=""
ARG NIX_SUBSTITUTER_MIRROR=""

ENV USER=root \
    HOME=/root \
    NIX_REMOTE="" \
    NIX_SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt \
    PATH=/nix/var/nix/profiles/default/bin:/root/.nix-profile/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

RUN set -eux; \
    amd64_uri="${APT_MIRROR:-http://archive.ubuntu.com/ubuntu/}"; \
    printf '%s\n' \
      'Types: deb' \
      "URIs: ${amd64_uri}" \
      'Suites: noble noble-updates noble-security' \
      'Components: main universe restricted multiverse' \
      'Architectures: amd64' \
      'Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg' \
      > /etc/apt/sources.list.d/ubuntu.sources; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
      ca-certificates curl git xz-utils zstd bzip2 tar; \
    rm -rf /var/lib/apt/lists/*; \
    git config --system --add safe.directory '*'

RUN set -eux; \
    node_base="${NODE_MIRROR:-https://nodejs.org/dist}"; \
    curl -fsSL "${node_base%/}/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-x64.tar.xz" \
      | tar -xJ --strip-components=1 -C /usr/local; \
    node -v

# Single-user Nix (no daemon) with dedicated unprivileged `nixbld` build users and
# sandbox/syscall-filter disabled for unprivileged Docker Forgejo runners.
# - Running builders as `nixbld` instead of root prevents derivations from creating
#   `/homeless-shelter` (which triggers Nix's non-sandboxed purity check) while keeping
#   `nix/package.nix` store paths identical to sandboxed builds via fixed-output sources.
# - Use GID 39000 / UIDs 39001..39032 (away from NixOS's default 30000..30128 yet <65536
#   for rootless userns) so a host `nix-daemon` calling `killUser` in the root PID namespace
#   never sends SIGKILL to builds running inside this container.
RUN set -eux; \
    groupadd -g 39000 nixbld; \
    mkdir -p /etc/nix /var/empty; \
    for i in $(seq 1 32); do \
      useradd -M -N -g nixbld -G nixbld -d /var/empty -s /usr/sbin/nologin -u $((39000 + i)) "nixbld${i}"; \
    done; \
    mkdir -m 0755 /nix; \
    curl -fsSL https://nixos.org/nix/install | sh -s -- --no-daemon --yes; \
    chown root:nixbld /nix/store; \
    chmod 1775 /nix/store; \
    { \
      printf '%s\n' \
        'experimental-features = nix-command flakes' \
        'accept-flake-config = false' \
        'sandbox = false' \
        'filter-syscalls = false' \
        'build-users-group = nixbld' \
        'max-jobs = 8' \
        'max-substitution-jobs = 32' \
        'http-connections = 50'; \
      if [ -n "${NIX_SUBSTITUTER_MIRROR}" ]; then \
        mirror_subs=""; \
        for mirror in ${NIX_SUBSTITUTER_MIRROR}; do \
          mirror="${mirror%/}"; \
          case "${mirror}" in \
            *\?*) mirror_subs="${mirror_subs} ${mirror}" ;; \
            *) mirror_subs="${mirror_subs} ${mirror}?priority=30" ;; \
          esac; \
        done; \
        printf 'substituters =%s https://cache.nixos.org\n' "${mirror_subs}"; \
      fi; \
      printf '%s\n' \
        'extra-substituters = https://stravia-platform.cachix.org https://nix-community.cachix.org' \
        'extra-trusted-public-keys = stravia-platform.cachix.org-1:hL3Z7P4yIu42OshQ0TzlLRj23+lhujpq8l4gIH4C144= nix-community.cachix.org-1:mB9FSh9qf2dCimDSUo8Zy7bkq5CX+/rkCWyvRCYg3Fs='; \
    } > /etc/nix/nix.conf; \
    nix profile add --profile /nix/var/nix/profiles/default "github:NixOS/nixpkgs/${NIXPKGS_REV}#cachix"; \
    nix-collect-garbage -d; \
    nix --version; \
    cachix --version

WORKDIR /workspace
