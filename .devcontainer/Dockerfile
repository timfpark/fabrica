# Features install at image build time, before devcontainer.json settings
# apply, and the node feature installs package managers with npm. Configuring
# the npm registry proxy here, globally, makes those installs and every later
# npm command use it. This is a proxy URL only; never add credentials or build
# arguments.
FROM mcr.microsoft.com/devcontainers/base:ubuntu-24.04

# npm's global config normally lives under each Node.js install prefix, which
# nvm creates later and per version, so point every version at /etc/npmrc.
ENV NPM_CONFIG_GLOBALCONFIG=/etc/npmrc

# Use sccache for fast cross-worktree Rust incremental builds without
# CARGO_TARGET_DIR lock contention (ADR 0005), and keep Cargo's sparse index
# protocol enabled for minimal proxy traffic.
ENV RUSTC_WRAPPER=sccache \
    SCCACHE_DIR=/var/cache/sccache \
    CARGO_REGISTRIES_CRATES_IO_PROTOCOL=sparse

RUN printf '%s\n' 'registry=https://packagefeedproxy.microsoft.io/npm/' > /etc/npmrc \
    && apt-get update && export DEBIAN_FRONTEND=noninteractive \
    && apt-get -y install --no-install-recommends \
        jq \
        ripgrep \
        sccache \
        shellcheck \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /var/cache/sccache /etc/cargo \
    && chown -R vscode:vscode /var/cache/sccache

# Optional credential-free Cargo registry proxy hook (ADR 0005):
# Organizational deployments behind a crates.io feed proxy can bind-mount or
# layer a credential-free /etc/cargo/config.toml (for example defining
# [source.crates-io] replace-with = "proxy") without baking secrets into the image.
