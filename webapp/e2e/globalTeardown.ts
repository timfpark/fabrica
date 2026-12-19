import fs from "node:fs";

export default function globalTeardown(): void {
  const dbDir = process.env["FABRICA_E2E_DB_DIR"];
  if (dbDir !== undefined && dbDir.length > 0 && fs.existsSync(dbDir)) {
    fs.rmSync(dbDir, { recursive: true, force: true });
  }
}
