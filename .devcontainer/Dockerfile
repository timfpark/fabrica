# Features install at image build time, before devcontainer.json settings
# apply, and the node feature installs package managers with npm. Configuring
# the npm registry proxy here, globally, makes those installs and every later
# npm command use it. This is a proxy URL only; never add credentials or build
# arguments.
FROM mcr.microsoft.com/devcontainers/base:ubuntu-24.04

# npm's global config normally lives under each Node.js install prefix, which
# nvm creates later and per version, so point every version at /etc/npmrc.
ENV NPM_CONFIG_GLOBALCONFIG=/etc/npmrc

RUN printf '%s\n' 'registry=https://packagefeedproxy.microsoft.io/npm/' > /etc/npmrc \
    && apt-get update && export DEBIAN_FRONTEND=noninteractive \
    && apt-get -y install --no-install-recommends \
        jq \
        ripgrep \
        shellcheck \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/*
