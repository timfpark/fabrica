import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";
import { patchCssModules } from "vite-css-modules";

const telemetryPort = process.env["FABRICA_TELEMETRY_PORT"] ?? "8080";
const telemetryTarget = `http://127.0.0.1:${telemetryPort}`;

export default defineConfig({
  plugins: [react(), patchCssModules()],
  server: {
    host: "127.0.0.1",
    port: 5180,
    strictPort: true,
    proxy: {
      "/v1": {
        target: telemetryTarget,
        changeOrigin: false,
      },
    },
  },
  build: {
    outDir: "dist",
    emptyOutDir: true,
  },
});
