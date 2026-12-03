import { execSync } from "node:child_process";
import { defineConfig } from "vite";
import preact from "@preact/preset-vite";

function buildStamp(): string {
  try {
    const revision = execSync("git rev-parse --short HEAD", {
      cwd: import.meta.dirname,
    })
      .toString()
      .trim();
    const dirty = execSync("git status --porcelain", {
      cwd: import.meta.dirname,
    })
      .toString()
      .trim()
      ? "-dirty"
      : "";
    return `${revision}${dirty}`;
  } catch {
    return "unknown";
  }
}

export default defineConfig({
  plugins: [preact()],
  define: { __SWING_WEB_BUILD__: JSON.stringify(buildStamp()) },
  build: { outDir: "dist", emptyOutDir: true },
  server: {
    proxy: {
      "/api": process.env.SWING_API ?? "http://127.0.0.1:8080",
    },
  },
});
