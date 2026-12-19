import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { defineConfig, devices } from "@playwright/test";

function pickFreeLoopbackPortSync(): number {
  const raw = execFileSync(
    process.execPath,
    [
      "-e",
      [
        "const net = require('node:net');",
        "const srv = net.createServer();",
        "srv.listen(0, '127.0.0.1', () => {",
        "  const addr = srv.address();",
        "  process.stdout.write(String(addr.port));",
        "  srv.close();",
        "});",
      ].join(" "),
    ],
    { encoding: "utf8" },
  );
  const port = Number(raw.trim());
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new Error(`Failed to allocate ephemeral loopback port: "${raw}"`);
  }
  return port;
}

const externalBaseUrl = process.env["FABRICA_E2E_BASE_URL"]?.trim();
const isExternalServer =
  externalBaseUrl !== undefined && externalBaseUrl.length > 0;

if (!isExternalServer) {
  if (process.env["FABRICA_E2E_PORT"] === undefined) {
    process.env["FABRICA_E2E_PORT"] = String(pickFreeLoopbackPortSync());
  }
  if (process.env["FABRICA_E2E_DB_DIR"] === undefined) {
    process.env["FABRICA_E2E_DB_DIR"] = fs.mkdtempSync(
      path.join(os.tmpdir(), "fabrica-e2e-"),
    );
  }
}

const port = process.env["FABRICA_E2E_PORT"] ?? "18080";
const dbDir = process.env["FABRICA_E2E_DB_DIR"] ?? os.tmpdir();
const dbPath = path.join(dbDir, "telemetry.db");
const baseURL = isExternalServer ? externalBaseUrl : `http://127.0.0.1:${port}`;
const isCi = Boolean(process.env["CI"]);

export default defineConfig({
  testDir: "./e2e",
  testMatch: "**/*.spec.ts",
  fullyParallel: true,
  forbidOnly: isCi,
  retries: isCi ? 1 : 0,
  reporter: isCi
    ? [["github"], ["html", { open: "never" }]]
    : [["list"], ["html", { open: "never" }]],
  globalTeardown: "./e2e/globalTeardown.ts",
  use: {
    baseURL,
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
  },
  projects: [
    {
      name: "chromium",
      use: { ...devices["Desktop Chrome"] },
    },
  ],
  ...(isExternalServer
    ? {}
    : {
        webServer: {
          command: `node e2e/startServer.ts --port ${port} --db "${dbPath}" --cleanup-dir "${dbDir}"`,
          url: `${baseURL}/v1/health`,
          reuseExistingServer: false,
          timeout: 60_000,
          stdout: "pipe",
          stderr: "pipe",
        },
      }),
});
