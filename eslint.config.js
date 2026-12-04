import js from "@eslint/js";
import globals from "globals";
import reactHooks from "eslint-plugin-react-hooks";
import reactRefresh from "eslint-plugin-react-refresh";
import tseslint from "typescript-eslint";

export default tseslint.config(
  {
    ignores: [
      "node_modules",
      "out",
      "target",
      "release",
      // side-by-side output folders from manual ship runs (release-1561, dist-1557, ...)
      "release-*",
      "dist-*",
      "coverage",
      "test-results",
      "playwright-report",
      "resources/codex-protocol",
      "tools/codex-team",
      // Plain-JS one-run sidecar and its Node-native protocol tests are outside tsconfig;
      // node --check and node --test validate both without weakening TS project rules.
      "tools/claude-agent-sdk-sidecar.mjs",
      "tools/claude-agent-sdk-sidecar.test.mjs",
      // Development-only schema exporter: `tsx --check` verifies the generated
      // contract instead of adding this standalone tool to the app tsconfig.
      "tools/export-browser-action-schemas.mjs",
      // Plain-JS optional NDJSON sidecars, build scripts and offline protocol
      // tests; production bundling, node --check and node --test validate them
      // outside the app tsconfig.
      "tools/browser-sidecar.mjs",
      "tools/browser-sidecar.test.mjs",
      "scripts/build-browser-sidecar.mjs",
      "tools/live-voice-sidecar.mjs",
      "tools/live-voice-sidecar.test.mjs",
      "scripts/build-live-voice-sidecar.mjs",
      "eslint.config.js",
      ".review",
      ".test-screenshots",
      "evo-wt",
      ".warroom",
      "scripts/enum-ui-actions.mjs",
      "scripts/check-browser-index.mjs",
      // Standalone native-WebView acceptance and launch-benchmark scripts; syntax
      // and the full real-PTY scenarios run outside tsconfig through their native driver.
      "scripts/tauri-desktop-e2e.js",
      "scripts/tauri-launch-benchmark.js",
      // Plain-JS packaged HTTP/WS acceptance client, checked with node --check
      // and scripts/smoke-linux-package.sh against the real bundled server.
      "scripts/package-web-smoke.js",
      // Standalone Node VM pairing client; node --check and the full real-browser
      // scenario validate it outside the app's TypeScript project.
      "scripts/phone-remote-e2e-setup.mjs",
      // Plain Node stand-in TUI that the phone e2e runs inside a real PTY.
      "tests/e2e/fixtures/fake-bottom-tui.mjs",
      // .mts is not covered by tsconfig include, so the typed project service cannot parse it
      "scripts/bench-scrollback-chunks.mts",
      ".apply_patch.cjs",
    ],
  },
  js.configs.recommended,
  ...tseslint.configs.recommendedTypeChecked,
  {
    languageOptions: {
      parserOptions: {
        projectService: true,
        tsconfigRootDir: import.meta.dirname,
      },
      globals: {
        ...globals.browser,
        ...globals.node,
      },
    },
    plugins: {
      "react-hooks": reactHooks,
      "react-refresh": reactRefresh,
    },
    rules: {
      ...reactHooks.configs.recommended.rules,
      "react-refresh/only-export-components": ["warn", { allowConstantExport: true }],
      "@typescript-eslint/consistent-type-imports": "error",
      "@typescript-eslint/no-explicit-any": "error",
      "@typescript-eslint/no-floating-promises": "error",
      "@typescript-eslint/no-unused-vars": ["error", { argsIgnorePattern: "^_", varsIgnorePattern: "^_" }]
    },
  },
  {
    files: ["tests/**/*.{ts,tsx}"],
    rules: {
      "@typescript-eslint/consistent-type-imports": "off",
      "@typescript-eslint/no-unnecessary-type-assertion": "off",
      "@typescript-eslint/no-unsafe-argument": "off",
      "@typescript-eslint/no-unsafe-assignment": "off",
      "@typescript-eslint/no-unsafe-call": "off",
      "@typescript-eslint/no-unsafe-member-access": "off",
      "@typescript-eslint/no-unsafe-return": "off",
      "@typescript-eslint/prefer-promise-reject-errors": "off",
      "@typescript-eslint/require-await": "off",
      "no-control-regex": "off",
    },
  },
);
