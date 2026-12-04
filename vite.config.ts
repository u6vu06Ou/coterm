import { resolve } from "node:path";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// Standalone renderer pipeline shared by Tauri development and production.
export default defineConfig({
  root: resolve("src/renderer"),
  base: "./",
  resolve: {
    alias: {
      "@renderer": resolve("src/renderer/src"),
      "@shared": resolve("src/shared"),
    },
  },
  plugins: [react()],
  server: {
    host: "127.0.0.1",
    port: 18000,
    strictPort: true,
  },
  build: {
    outDir: resolve("out/renderer"),
    emptyOutDir: true,
  },
});
