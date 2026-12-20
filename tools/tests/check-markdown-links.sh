#!/usr/bin/env bash
set -euo pipefail

repo="$(mktemp -d "${TMPDIR:-/tmp}/fabrica-check-links.XXXXXX")"
trap 'rm -rf "$repo"' EXIT
tools="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
mkdir -p "$repo/tools/tests" "$repo/src" "$repo/docs/examples"
cp "$tools/check" "$repo/tools/"
cp "$tools/tests/links.markdownlint-cli2.cjs" "$repo/tools/tests/"
cp "$tools/../.markdownlint.json" "$repo/"
cd "$repo"
git init -q
touch src/lib.rs "docs/100% ready(1).txt"
cat > 'docs/guide[1].md' <<'EOF'
---
title: Link fixture
description: Relative Markdown destinations
---

## Guide

See [`lib.rs`](../src/lib.rs?raw=1#L42 "Source") and [this section](#guide).
Browse [examples](./examples/) or [notes](100%%20ready\(1\).txt).

[Web](https://example.org/a) [mail](mailto:user@example.org) [other](custom+scheme:abc) [host](//example.org/a)

`[inline](missing)` and `` `[nested](missing)` ``.

<!-- [hidden](missing)
[also hidden](missing) -->

```markdown
[example](missing)
```
EOF
git add -- 'docs/guide[1].md'

check() {
  ./tools/check --allow-default-branch --skip-rust --skip-webapp
}

check
rm src/lib.rs
rmdir docs/examples
if output="$(check 2>&1)" ||
  [[ "$output" != *"docs/guide[1].md:8:"*"relative-link"*"../src/lib.rs?raw=1#L42"* ||
     "$output" != *"docs/guide[1].md:9:"*"relative-link"*"./examples/"* ]]; then
  printf 'Expected broken file and directory diagnostics, got:\n%s\n' "$output" >&2
  exit 1
fi
