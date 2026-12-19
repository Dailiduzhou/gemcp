FROM --platform=$BUILDPLATFORM rust:1-slim-bookworm AS build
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
    && cp target/x86_64-unknown-linux-gnu/release/gemcp /gemcp

FROM debian:bookworm-slim AS sandbox
# Override when the default mirror is slow or flaky: --build-arg DEBIAN_MIRROR=http://mirrors.aliyun.com/debian
ARG DEBIAN_MIRROR=http://deb.debian.org/debian
RUN sed -i "s#http://deb.debian.org/debian#${DEBIAN_MIRROR}#g" /etc/apt/sources.list.d/debian.sources \
    && apt-get -o Acquire::Retries=5 update \
    && apt-get -o Acquire::Retries=5 install -y --no-install-recommends \
    bash git ripgrep fd-find curl ca-certificates python3 python3-venv \
    clang llvm lld libclang-dev libc6-dev pkg-config \
    && rm -rf /var/lib/apt/lists/* \
    && sed -i "s#${DEBIAN_MIRROR}#http://deb.debian.org/debian#g" /etc/apt/sources.list.d/debian.sources \
    && ln -s /usr/bin/fdfind /usr/local/bin/fd
RUN groupadd --gid 10001 gemcp \
    && useradd --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin gemcp \
    && install -d -o 10001 -g 10001 -m 0755 /workspace /cache \
    && install -d -o 10001 -g 10001 -m 0700 /run/gemcp
# Toolchains live in system directories that are read-only at runtime; the cargo
# registry cache and uv cache go to the writable, rebuildable /cache volume.
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --component clippy,rustfmt --default-toolchain stable
RUN curl -LsSf https://astral.sh/uv/install.sh | env UV_INSTALL_DIR=/usr/local/bin UV_NO_MODIFY_PATH=1 sh
COPY --from=build /gemcp /usr/local/bin/gemcp
ENV GEMCP_WORKER_SOCKET=/run/gemcp/worker.sock GEMCP_LOG_LEVEL=info \
    CARGO_BUILD_JOBS=1 GOMAXPROCS=2 HOME=/tmp \
    RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/cache/cargo \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=lld" \
    CC=clang CXX=clang++ \
    UV_CACHE_DIR=/cache/uv UV_PYTHON_INSTALL_DIR=/cache/uv/python \
    PATH=/cache/cargo/bin:/usr/local/cargo/bin:/usr/local/bin:/usr/local/sbin:/usr/bin:/usr/sbin:/bin:/sbin
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/gemcp"]
CMD ["worker"]

FROM debian:bookworm-slim AS gateway
RUN groupadd --gid 10001 gemcp \
    && useradd --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin gemcp \
    && install -d -o 10001 -g 10001 -m 0700 /var/lib/gemcp/auth
COPY --from=build /gemcp /usr/local/bin/gemcp
ENV GEMCP_BIND=0.0.0.0 GEMCP_PORT=8765 GEMCP_KEY_DIR=/var/lib/gemcp/auth GEMCP_LOG_LEVEL=info GEMCP_WORKERS=2
USER 10001:10001
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 CMD ["gemcp","healthcheck","--addr","127.0.0.1:8765"]
ENTRYPOINT ["/usr/local/bin/gemcp"]
CMD ["serve"]
