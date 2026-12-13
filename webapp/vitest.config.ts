import react from "@vitejs/plugin-react";
import { patchCssModules } from "vite-css-modules";
import { defineConfig } from "vitest/config";

export default defineConfig({
  plugins: [react(), patchCssModules()],
  test: {
    environment: "jsdom",
    setupFiles: ["./src/test/setup.ts"],
    include: ["src/**/*.test.{ts,tsx}"],
  },
});
