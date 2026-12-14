import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { resolveApiBinaryPath, seedFixtureDatabase } from "./seedFixture.ts";

const STRIPPED_ENV_KEYS = new Set([
  "FABRICA_TELEMETRY_BIND",
  "FABRICA_TELEMETRY_DATABASE_URL",
  "FABRICA_TELEMETRY_INGEST_TOKEN",
  "FABRICA_TELEMETRY_READ_TOKEN",
  "FABRICA_TELEMETRY_UI_ENABLED",
  "FABRICA_TELEMETRY_REPOS",
  "FABRICA_GITHUB_READ_APP_ID",
  "FABRICA_GITHUB_READ_APP_KEY_FILE",
  "FABRICA_GITHUB_READ_TOKEN",
  "GH_TOKEN",
]);

function parseArgs(argv: ReadonlyArray<string>): {
  readonly port: number;
  readonly dbPath: string;
  readonly cleanupDir: string | null;
} {
  let portStr: string | undefined;
  let dbPath: string | undefined;
  let cleanupDir: string | null = null;

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--port") {
      portStr = argv[i + 1];
      i += 1;
    } else if (arg === "--db") {
      dbPath = argv[i + 1];
      i += 1;
    } else if (arg === "--cleanup-dir") {
      cleanupDir = argv[i + 1] ?? null;
      i += 1;
    }
  }

  const port = Number(portStr);
  if (
    portStr === undefined ||
    !Number.isInteger(port) ||
    port < 1 ||
    port > 65535
  ) {
    throw new Error(`Invalid or missing --port argument: ${String(portStr)}`);
  }
  if (dbPath === undefined || dbPath.trim().length === 0) {
    throw new Error("Missing required --db argument");
  }

  return { port, dbPath: path.resolve(dbPath), cleanupDir };
}

function buildSanitizedEnv(): NodeJS.ProcessEnv {
  const sanitized: NodeJS.ProcessEnv = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!STRIPPED_ENV_KEYS.has(key) && value !== undefined) {
      sanitized[key] = value;
    }
  }
  return sanitized;
}

function main(): void {
  const { port, dbPath, cleanupDir } = parseArgs(process.argv.slice(2));
  const apiBinary = resolveApiBinaryPath();

  seedFixtureDatabase(dbPath, { apiBinaryPath: apiBinary });

  const bindAddr = `127.0.0.1:${port}`;
  const child = spawn(
    apiBinary,
    ["--bind", bindAddr, "--database-url", dbPath],
    {
      stdio: "inherit",
      env: buildSanitizedEnv(),
    },
  );

  let shuttingDown = false;
  const cleanup = (): void => {
    if (cleanupDir !== null) {
      fs.rmSync(cleanupDir, { recursive: true, force: true });
    }
  };

  const forwardSignal = (signal: NodeJS.Signals): void => {
    if (shuttingDown) {
      return;
    }
    shuttingDown = true;
    child.kill(signal);
  };

  process.on("SIGINT", () => forwardSignal("SIGINT"));
  process.on("SIGTERM", () => forwardSignal("SIGTERM"));

  child.on("error", (err) => {
    cleanup();
    process.stderr.write(
      `Failed to launch fabrica-telemetry-api: ${err.message}\n`,
    );
    process.exit(1);
  });

  child.on("exit", (code, signal) => {
    cleanup();
    if (shuttingDown) {
      process.exit(0);
    }
    if (signal !== null) {
      process.stderr.write(
        `fabrica-telemetry-api exited with signal ${signal}\n`,
      );
      process.exit(1);
    }
    process.exit(code ?? 1);
  });
}

main();
