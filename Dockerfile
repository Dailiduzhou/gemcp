# Reuse a prebuilt gateway image's binary with --build-arg GEMCP_FROM=gemcp-gateway:<tag> on hosts
# that should not compile Rust; the default builds from source.
ARG GEMCP_FROM=build

FROM --platform=$BUILDPLATFORM rust:1-slim-bookworm AS build
ARG TARGETARCH
RUN test "${TARGETARCH:-amd64}" = amd64 || { echo "gemcp requires --platform linux/amd64 (TARGETARCH=$TARGETARCH)" >&2; exit 1; }
# Debian ships no x86_64 cross gcc for arm64 hosts; clang+lld target x86_64 directly.
RUN apt-get update && apt-get install -y --no-install-recommends \
    clang lld libc6-dev-amd64-cross libgcc-12-dev-amd64-cross \
    && rm -rf /var/lib/apt/lists/*
RUN rustup target add x86_64-unknown-linux-gnu
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=--target=x86_64-linux-gnu -C link-arg=-fuse-ld=lld -C link-arg=-L/usr/x86_64-linux-gnu/lib" \
    CC_x86_64_unknown_linux_gnu="clang --target=x86_64-linux-gnu"
WORKDIR /app
COPY . .
RUN --mount=type=cache,target=/app/target \
    --mount=type=cache,target=/usr/local/cargo/registry \
    cargo build --release --locked --target x86_64-unknown-linux-gnu \
    && install -m 0755 target/x86_64-unknown-linux-gnu/release/gemcp /usr/local/bin/gemcp

# Every runtime stage takes the binary from here.
FROM ${GEMCP_FROM} AS gemcp-binary

FROM debian:bookworm-slim AS sandbox
ARG TARGETARCH
RUN test "${TARGETARCH:-amd64}" = amd64 || { echo "gemcp requires --platform linux/amd64 (TARGETARCH=$TARGETARCH)" >&2; exit 1; }
# Override when the default mirror is slow or flaky: --build-arg DEBIAN_MIRROR=http://mirrors.aliyun.com/debian
ARG DEBIAN_MIRROR=http://deb.debian.org/debian
# Both the classic sources.list and the deb822 debian.sources layouts are handled.
RUN find /etc/apt -type f \( -name sources.list -o -name '*.sources' \) \
      -exec sed -i "s#http://deb.debian.org/debian#${DEBIAN_MIRROR}#g; s#http://security.debian.org/debian-security#${DEBIAN_MIRROR}-security#g" {} + \
    && apt-get -o Acquire::Retries=5 update \
    && apt-get -o Acquire::Retries=5 install -y --no-install-recommends \
    bash git ripgrep fd-find curl ca-certificates python3 python3-venv python3-pip \
    clang llvm lld libclang-dev libc6-dev pkg-config \
    && rm -rf /var/lib/apt/lists/* \
    && find /etc/apt -type f \( -name sources.list -o -name '*.sources' \) \
      -exec sed -i "s#${DEBIAN_MIRROR}-security#http://security.debian.org/debian-security#g; s#${DEBIAN_MIRROR}#http://deb.debian.org/debian#g" {} + \
    && ln -s /usr/bin/fdfind /usr/local/bin/fd
RUN groupadd --gid 10001 gemcp \
    && useradd --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin gemcp \
    && install -d -o 10001 -g 10001 -m 0755 /workspace /cache \
    && install -d -o 10001 -g 10001 -m 0700 /run/gemcp
# Toolchains live in system directories that are read-only at runtime; the cargo
# registry cache and uv cache go to the writable, rebuildable /cache volume.
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo
# Regional mirrors can be passed at build time; the defaults are the official sources.
ARG RUSTUP_DIST_SERVER=https://static.rust-lang.org
ARG RUSTUP_UPDATE_ROOT=https://static.rust-lang.org/rustup
ARG PIP_INDEX_URL=https://pypi.org/simple
ENV RUSTUP_DIST_SERVER=${RUSTUP_DIST_SERVER} RUSTUP_UPDATE_ROOT=${RUSTUP_UPDATE_ROOT}
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --component clippy,rustfmt --default-toolchain stable
RUN pip install --break-system-packages --no-cache-dir --index-url "${PIP_INDEX_URL}" uv
# Set to a sparse registry mirror (e.g. sparse+https://rsproxy.cn/index/) where crates.io is unreachable.
ARG CARGO_REGISTRY_MIRROR=
COPY docker/sandbox-entrypoint.sh /usr/local/bin/gemcp-sandbox-entrypoint.sh
COPY --from=gemcp-binary /usr/local/bin/gemcp /usr/local/bin/gemcp
ENV GEMCP_WORKER_SOCKET=/run/gemcp/worker.sock GEMCP_LOG_LEVEL=info \
    CARGO_BUILD_JOBS=1 GOMAXPROCS=2 HOME=/tmp \
    RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/cache/cargo GEMCP_CARGO_MIRROR=${CARGO_REGISTRY_MIRROR} \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=lld" \
    CC=clang CXX=clang++ \
    UV_CACHE_DIR=/cache/uv UV_PYTHON_INSTALL_DIR=/cache/uv/python \
    PATH=/cache/cargo/bin:/usr/local/cargo/bin:/usr/local/bin:/usr/local/sbin:/usr/bin:/usr/sbin:/bin:/sbin
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/gemcp-sandbox-entrypoint.sh"]
CMD ["worker"]

FROM debian:bookworm-slim AS gateway
ARG TARGETARCH
RUN test "${TARGETARCH:-amd64}" = amd64 || { echo "gemcp requires --platform linux/amd64 (TARGETARCH=$TARGETARCH)" >&2; exit 1; }
RUN groupadd --gid 10001 gemcp \
    && useradd --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin gemcp \
    && install -d -o 10001 -g 10001 -m 0700 /var/lib/gemcp/auth
COPY --from=gemcp-binary /usr/local/bin/gemcp /usr/local/bin/gemcp
ENV GEMCP_BIND=0.0.0.0 GEMCP_PORT=8765 GEMCP_KEY_DIR=/var/lib/gemcp/auth GEMCP_LOG_LEVEL=info GEMCP_WORKERS=2
USER 10001:10001
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 CMD ["gemcp","healthcheck","--addr","127.0.0.1:8765"]
ENTRYPOINT ["/usr/local/bin/gemcp"]
CMD ["serve"]
