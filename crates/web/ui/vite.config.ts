import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";
import { fileURLToPath, URL } from "node:url";
import { createHash } from "node:crypto";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";

// These copies ship with the embedded frontend. The root documents are the
// maintained originals, also embedded by the CLI for standalone distributions.
function licenseAssets() {
  return {
    name: "bruh-license-assets",
    buildStart() {
      const notices = readFileSync(new URL("../../../THIRD_PARTY_NOTICES.md", import.meta.url), "utf8");
      for (const [label, file] of [
        ["cargo-lock", "../../../Cargo.lock"],
        ["ui-lock", "./package-lock.json"],
      ] as const) {
        const digest = createHash("sha256").update(readFileSync(new URL(file, import.meta.url))).digest("hex");
        if (!notices.includes(`<!-- ${label}-sha256: ${digest} -->`)) {
          throw new Error(`Third-party notices are stale for ${file}; review and update THIRD_PARTY_NOTICES.md before building.`);
        }
      }
      for (const [, file, expected] of notices.matchAll(/<!-- notice-source-sha256: (\S+) ([a-f0-9]{64}) -->/g)) {
        const actual = createHash("sha256").update(readFileSync(new URL(`../../../${file}`, import.meta.url))).digest("hex");
        if (actual !== expected) {
          throw new Error(`Third-party notice source changed: ${file}; regenerate THIRD_PARTY_NOTICES.md before building.`);
        }
      }
      const documents = [
        ["third-party-notices.txt", notices],
        ["bruh-MIT.txt", readFileSync(new URL("../../../LICENSE", import.meta.url), "utf8")],
      ] as const;
      for (const directory of ["./public/licenses/", "./dist/licenses/"]) {
        const destination = new URL(directory, import.meta.url);
        mkdirSync(destination, { recursive: true });
        for (const [name, text] of documents) {
          const file = new URL(name, destination);
          try {
            if (readFileSync(file, "utf8") === text) continue;
          } catch (error) {
            if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
          }
          writeFileSync(file, text);
        }
      }
    },
  };
}

export default defineConfig(({ mode }) => ({
  plugins: [
    licenseAssets(),
    react(),
    tailwindcss(),
    mode === "demo" && {
      name: "bruh-demo",
      apply: "serve",
      // Load fixtures before main.tsx without adding them to the production graph.
      transformIndexHtml(_html, { path }) {
        if (path === "/preview.html") return;
        return [{ tag: "script", attrs: { type: "module", src: "/src/demo.ts" } }];
      },
    },
  ],
  // Which bundle a dictation ran with, in the server's log.
  define: { __BRUH_BUILD__: JSON.stringify(new Date().toISOString()) },
  resolve: {
    alias: [
      {
        find: "@",
        replacement: fileURLToPath(new URL("./src", import.meta.url)),
      },
      {
        find: /^shiki$/,
        replacement: fileURLToPath(
          new URL("./src/lib/shiki-bundle.ts", import.meta.url),
        ),
      },
      {
        find: /^tokenlens$/,
        replacement: fileURLToPath(
          new URL(
            "./node_modules/@tokenlens/helpers/dist/index.js",
            import.meta.url,
          ),
        ),
      },
    ],
  },
  build: { outDir: "dist", emptyOutDir: true, assetsInlineLimit: 0 },
  server: {
    // No requests from the demo, including login and uploads, reach a real host.
    proxy: mode === "demo" ? undefined : {
      "/api": "http://127.0.0.1:7777",
      "/rpc": "http://127.0.0.1:7777",
    },
  },
}));
