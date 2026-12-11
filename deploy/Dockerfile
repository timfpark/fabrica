# syntax=docker/dockerfile:1.7

# Multi-stage build for `ghcr.io/<owner>/fabrica-agent` (ADR 0005).
#
# Builder compiles the release `fabrica` binary using the exact Rust toolchain
# pinned in `rust-toolchain.toml` on Ubuntu 24.04 so libc matches the runtime
# stage cleanly. No Rust toolchain, source tree, tokens, or credentials exist
# in the final runtime image.

FROM ubuntu:24.04 AS builder

ENV DEBIAN_FRONTEND=noninteractive \
    CARGO_HOME=/usr/local/cargo \
    RUSTUP_HOME=/usr/local/rustup \
    PATH=/usr/local/cargo/bin:$PATH \
    CARGO_REGISTRIES_CRATES_IO_PROTOCOL=sparse

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        curl \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# Install rustup and the exact pinned toolchain from rust-toolchain.toml.
COPY rust-toolchain.toml ./
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
        | sh -s -- -y --profile minimal --default-toolchain none \
    && rustc --version \
    && cargo --version

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release --locked -p fabrica-runner \
    && strip /src/target/release/fabrica


FROM ubuntu:24.04 AS runtime

ARG TARGETARCH
ENV DEBIAN_FRONTEND=noninteractive \
    HOME=/home/fabrica \
    COPILOT_HOME=/home/fabrica/.copilot-fabrica

# Install minimal runtime dependencies: git, official GitHub CLI (`gh`),
# GitHub Copilot CLI (`copilot`), ca-certificates, and core shell utilities.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        bash \
        ca-certificates \
        curl \
        git \
        gnupg \
        jq \
        ripgrep \
    && mkdir -p -m 0755 /etc/apt/keyrings \
    && curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg \
        | tee /etc/apt/keyrings/githubcli-archive-keyring.gpg >/dev/null \
    && chmod go+r /etc/apt/keyrings/githubcli-archive-keyring.gpg \
    && echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main" \
        > /etc/apt/sources.list.d/github-cli.list \
    && apt-get update \
    && apt-get install -y --no-install-recommends gh \
    && rm -rf /var/lib/apt/lists/*

# Install GitHub Copilot CLI into /usr/local/bin/copilot.
RUN curl -fsSL https://gh.io/copilot-install | PREFIX=/usr/local bash \
    && copilot --version

# Copy compiled Fabrica binary from builder stage.
COPY --from=builder /src/target/release/fabrica /usr/local/bin/fabrica

# Create non-root `fabrica` user, isolated `/work` directory, and ADR 0003
# Copilot sandbox settings disabling token forwarding into `gh` and `git`.
RUN groupadd --system --gid 10001 fabrica \
    && useradd --system --uid 10001 --gid fabrica --create-home --home-dir /home/fabrica --shell /bin/bash fabrica \
    && mkdir -p /work /home/fabrica/.copilot-fabrica \
    && printf '{\n  "sandbox": {\n    "auth": {\n      "gh": false,\n      "git": false\n    }\n  }\n}\n' \
        > /home/fabrica/.copilot-fabrica/settings.json \
    && chmod 0700 /home/fabrica/.copilot-fabrica \
    && chmod 0600 /home/fabrica/.copilot-fabrica/settings.json \
    && chown -R fabrica:fabrica /work /home/fabrica

USER fabrica
WORKDIR /work

ENTRYPOINT ["/usr/local/bin/fabrica"]
CMD ["run", "--workdir", "/work/worktrees"]
