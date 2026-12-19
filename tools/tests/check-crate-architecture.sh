#!/usr/bin/env bash
set -euo pipefail

repo="$(mktemp -d "${TMPDIR:-/tmp}/fabrica-check-crates.XXXXXX")"
trap 'rm -rf "$repo"' EXIT
mkdir -p "$repo/tools/tests"
cp "$(dirname "${BASH_SOURCE[0]}")/../check" "$repo/tools/check"
cp "$(dirname "${BASH_SOURCE[0]}")/links.markdownlint-cli2.cjs" "$repo/tools/tests/"
cp "$(dirname "${BASH_SOURCE[0]}")/../../rust-toolchain.toml" "$repo/"
cp "$(dirname "${BASH_SOURCE[0]}")/../../.markdownlint.json" "$repo/"
cd "$repo"

cat > Cargo.toml <<'EOF'
[workspace]
members = ["util", "domain", "adapter", "peer", "app"]
resolver = "2"
EOF

member() {
  mkdir -p "$1/src"
  touch "$1/src/$2.rs"
  cat > "$1/README.md" <<EOF
---
title: $1
description: Crate architecture fixture for $1
---

Fixture workspace member.
EOF
  cat > "$1/Cargo.toml" <<EOF
[package]
name = "$1"
version = "0.1.0"
edition = "2024"
EOF
  if [[ -n "$3" ]]; then
    printf '\n[package.metadata.fabrica]\nkind = "%s"\n' "$3" >> "$1/Cargo.toml"
  fi
}

check() {
  ./tools/check --allow-default-branch --skip-rust --skip-webapp
}

reject() {
  local output
  if output="$(check 2>&1)" || [[ "$output" != *"$1"* ]]; then
    printf 'Expected architecture failure containing "%s", got:\n%s\n' "$1" "$output" >&2
    exit 1
  fi
}

member util lib kit
member domain lib contract
member adapter lib implementation
member peer lib implementation
member app main binary
mkdir app/tests
touch app/tests/composition.rs app/build.rs
printf '\n[dependencies]\nutil = { path = "../util" }\n' >> domain/Cargo.toml
printf '\n[dependencies]\ndomain = { path = "../domain" }\n' >> adapter/Cargo.toml
printf '\n[dev-dependencies]\nadapter = { path = "../adapter" }\n' >> app/Cargo.toml
check

member peer lib ""
reject "peer: invalid package.metadata.fabrica.kind"
member peer lib unknown
reject "peer: invalid package.metadata.fabrica.kind"
member peer lib implementation

touch app/src/lib.rs
reject "app (binary): expected binary only"
rm app/src/lib.rs
touch peer/src/main.rs
reject "peer (implementation): expected library only"
rm peer/src/main.rs

for table in dependencies dev-dependencies build-dependencies 'target."cfg(target_os = \"none\")".dependencies'; do
  member peer lib implementation
  printf '\n[%s]\nrenamed = { package = "adapter", path = "../adapter" }\n' "$table" >> peer/Cargo.toml
  reject "peer (implementation) -> adapter (implementation)"
done

member peer lib implementation
printf '\n[dependencies]\napp = { path = "../app" }\n' >> peer/Cargo.toml
reject "peer (implementation) -> app (binary)"

member peer lib implementation
printf 'peer = { path = "../peer" }\n' >> domain/Cargo.toml
reject "domain (contract) -> peer (implementation)"

member domain lib contract
printf '\n[dependencies]\npeer = { path = "../peer" }\n' >> util/Cargo.toml
reject "util (kit) -> peer (implementation)"
