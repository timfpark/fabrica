---
title: Fabrica Observability Webapp
description: Setup, local development proxy, scripts, and architecture guide for the Fabrica Observability Web UI
author: Tim Park
ms.date: 2026-12-12
ms.topic: reference
keywords:
  - webapp
  - observability
  - react
  - vite
  - typescript
estimated_reading_time: 2
---

## Overview

`webapp/` is the client-rendered **React 19 + TypeScript 6.0 + Vite 8** single-page application for Fabrica's strictly read-only Observability Web UI, designed in [ADR 0008](../docs/adrs/0008-observability-web-ui-and-dashboard.md) and [ADR 0009](../docs/adrs/0009-webapp-implementation-architecture.md).

Production builds compile static assets to `webapp/dist/`, which `fabrica-telemetry-api` embeds and serves directly without a Node.js runtime.

## Prerequisites

* **Node.js `26.13.1`** (enforced via `engines.node` in `package.json` and `engine-strict=true` in `.npmrc`).
* **npm** bundled with Node.js 26 LTS (`ignore-scripts=true` and `save-exact=true` are enforced by `.npmrc`).

## Quickstart

```bash
cd webapp
npm ci
npm run dev
```

The Vite dev server binds strictly to `http://127.0.0.1:5180` (`strictPort: true`) and proxies all `/v1` requests (REST JSON and Server-Sent Events) directly to `http://127.0.0.1:${FABRICA_TELEMETRY_PORT:-8080}` without path rewriting or CORS headers.

To point the dev proxy at a non-default local telemetry API port:

```bash
FABRICA_TELEMETRY_PORT=8090 npm run dev
```

## Scripts

| Command                | Purpose                                                                      |
|------------------------|------------------------------------------------------------------------------|
| `npm run dev`          | Start Vite dev server on `127.0.0.1:5180` with same-origin `/v1` proxy       |
| `npm run build`        | Build production static bundle to `webapp/dist/`                             |
| `npm run preview`      | Preview the built `webapp/dist/` bundle on `127.0.0.1:5180`                  |
| `npm run api:generate` | Regenerate `src/api/generated/schema.d.ts` from `openapi.json`               |
| `npm run api:check`    | Verify `src/api/generated/schema.d.ts` matches `openapi.json` without edits  |
| `npm run format`       | Format source and config files with Prettier 3                               |
| `npm run format:check` | Verify Prettier formatting without modifying files                           |
| `npm run lint`         | Run Oxlint 1 + `oxlint-tsgolint` (`--type-aware --deny-warnings`)            |
| `npm run typecheck`    | Run TypeScript 6.0 type checking (`tsc --noEmit`)                            |
| `npm run test`         | Run Vitest 5 unit and component tests (`jsdom` + Testing Library)            |

## Architecture and conventions

* See [webapp/AGENTS.md](./AGENTS.md) for CSP/XSS invariants, CSS Modules theming (`src/styles/tokens.css`), and SVG visualization rules.
* See [ADR 0008](../docs/adrs/0008-observability-web-ui-and-dashboard.md) for the five dashboard views, SSE/polling contract, and security headers.
* See [ADR 0009](../docs/adrs/0009-webapp-implementation-architecture.md) for the frontend stack, OpenAPI client generation roadmap, and `rust-embed` hosting architecture.
