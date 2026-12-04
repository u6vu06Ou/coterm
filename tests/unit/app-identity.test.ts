// v1.5 Phase 0C acceptance: the Beta channel must resolve EVERY shared
// resource (appId, productName, userData/SQLite/settings/browser profile/
// token/config dir, Agent API + web default port) differently from stable,
// while stable keeps the exact legacy v1.4.11 values so the live install is
// untouched. package.json's channel selection and Tauri overlays must preserve
// the same side-by-side identity after the Electron builder is retired.
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import {
  BETA_IDENTITY,
  STABLE_IDENTITY,
  channelFromVersion,
  resolveAppIdentity,
} from "../../src/main/core/app-identity";
import { readStoredWebConfig, readWebConfig } from "../../src/main/web/web-config";
import { resolveDistChannel } from "../../scripts/tauri-dist";

const repoRoot = fileURLToPath(new URL("../../", import.meta.url));
const APPDATA = "C:\\Users\\Example\\AppData\\Roaming";
const LOCALAPPDATA = "C:\\Users\\Example\\AppData\\Local";

function channelPaths(dirName: string): Record<string, string> {
  const userData = join(APPDATA, dirName);
  return {
    userData,
    sqlite: join(userData, "ai-terminal.sqlite"),
    settings: join(userData, "settings.json"),
    sessionIndex: join(userData, "session-index.db"),
    browserProfiles: join(userData, "browser-profiles"),
    agentApiToken: join(userData, "agent-api-token.txt"),
    agentLaunchers: join(userData, "agent-launchers"),
    logs: join(userData, "logs"),
  };
}

describe("app identity channels (Phase 0C side-by-side Beta)", () => {
  it("package.json dist entry resolves the version's channel through Tauri", () => {
    const pkg = JSON.parse(readFileSync(join(repoRoot, "package.json"), "utf8")) as {
      version: string;
      scripts: Record<string, string>;
    };
    expect(pkg.version).toMatch(/^1\.5\.\d+(-beta\.\d+)?$/);
    expect(pkg.scripts.dist).toBe("npm run build");
    expect(pkg.scripts.build).toContain("tsx scripts/tauri-dist.ts");
    expect(pkg.scripts["dist:beta"]).toContain("tsx scripts/tauri-dist.ts beta");
    expect(pkg.scripts["dist:stable"]).toContain("tsx scripts/tauri-dist.ts stable");

    const stable = JSON.parse(readFileSync(join(repoRoot, "src-tauri/tauri.conf.json"), "utf8")) as {
      identifier: string;
      productName: string;
    };
    expect(stable.identifier).toBe("io.coterm.app");
    expect(stable.productName).toBe("Coterm");
  });

  it("the dist resolver matches native override and prerelease channel semantics", () => {
    expect(resolveDistChannel("1.5.80-beta.1", "auto", {})).toBe("beta");
    expect(resolveDistChannel("1.5.80", "auto", {})).toBe("stable");
    expect(resolveDistChannel("1.5.80", "auto", { COTERM_CHANNEL: " beta " })).toBe("beta");
    expect(resolveDistChannel("1.5.80-beta.1", "auto", { COTERM_CHANNEL: "stable" })).toBe("stable");
    expect(resolveDistChannel("1.5.80-beta.1", "auto", { COTERM_CHANNEL: "" })).toBe("stable");
    expect(resolveDistChannel("1.5.80-beta.1", "auto", { COTERM_CHANNEL: "garbage" })).toBe("stable");
    expect(resolveDistChannel("1.5.80", "beta", { COTERM_CHANNEL: "stable" })).toBe("beta");
    expect(resolveDistChannel("1.5.80-beta.1", "stable", { COTERM_CHANNEL: "beta" })).toBe("stable");
    expect(() => resolveDistChannel("1.5.80", "unknown", {})).toThrow("Unknown Coterm channel");
  });

  it("stable keeps the exact legacy v1.4.11 values", () => {
    expect(resolveAppIdentity("1.4.11", {})).toMatchObject(STABLE_IDENTITY);
    expect(STABLE_IDENTITY).toEqual({
      channel: "stable",
      productName: "Coterm",
      appId: "io.coterm.app",
      userDataDirName: "Coterm",
      configDirName: "Coterm",
      defaultWebPort: 43_127,
      isBeta: false,
    });
  });

  it("any prerelease version resolves to the beta channel", () => {
    expect(channelFromVersion("1.5.0-beta.1")).toBe("beta");
    expect(channelFromVersion("1.5.0-rc.2")).toBe("beta");
    expect(channelFromVersion("1.4.11")).toBe("stable");
  });

  it("COTERM_CHANNEL overrides the version-derived channel", () => {
    expect(resolveAppIdentity("1.5.0-beta.1", { COTERM_CHANNEL: "stable" }).channel).toBe("stable");
    expect(resolveAppIdentity("1.4.11", { COTERM_CHANNEL: "beta" }).channel).toBe("beta");
    expect(resolveAppIdentity("1.4.11", { COTERM_CHANNEL: "garbage" }).channel).toBe("stable");
  });

  it("beta differs from stable on every shared resource", () => {
    const stable = resolveAppIdentity("1.4.11", {});
    const beta = resolveAppIdentity("1.5.0-beta.1", {});
    expect(beta.appId).not.toBe(stable.appId);
    expect(beta.productName).not.toBe(stable.productName);
    expect(beta.defaultWebPort).not.toBe(stable.defaultWebPort);

    const stablePaths = channelPaths(stable.userDataDirName);
    const betaPaths = channelPaths(beta.userDataDirName);
    for (const key of Object.keys(stablePaths)) {
      expect(betaPaths[key], `${key} must differ`).not.toBe(stablePaths[key]);
      expect(betaPaths[key]?.startsWith(join(APPDATA, "Coterm Beta"))).toBe(true);
    }
    // Stable userData is the untouched legacy path; beta never resolves to it.
    expect(stablePaths.userData).toBe(join(APPDATA, "Coterm"));
    expect(betaPaths.userData).not.toBe(stablePaths.userData);
    // remote-config.json lives under %LOCALAPPDATA%\<configDirName>.
    expect(join(LOCALAPPDATA, beta.configDirName)).not.toBe(join(LOCALAPPDATA, stable.configDirName));
  });

  it("the beta Tauri config matches the beta identity", () => {
    const cfg = JSON.parse(readFileSync(join(repoRoot, "src-tauri/tauri.beta.conf.json"), "utf8")) as {
      identifier: string;
      productName: string;
    };
    expect(cfg.identifier).toBe(BETA_IDENTITY.appId);
    expect(cfg.productName).toBe(BETA_IDENTITY.productName);
  });

  it("the beta overlay inherits reviewed shared resources and safe installer defaults", () => {
    const base = JSON.parse(readFileSync(join(repoRoot, "src-tauri/tauri.conf.json"), "utf8")) as {
      bundle: { resources: Record<string, string> };
    };
    const windows = JSON.parse(readFileSync(join(repoRoot, "src-tauri/tauri.windows.conf.json"), "utf8")) as {
      bundle: { windows: { nsis: Record<string, unknown> } };
    };
    const beta = JSON.parse(readFileSync(join(repoRoot, "src-tauri/tauri.beta.conf.json"), "utf8")) as {
      identifier: string;
      productName: string;
      bundle?: Record<string, unknown>;
    };

    expect(Object.keys(base.bundle.resources).length).toBeGreaterThan(0);
    expect(beta.bundle).toBeUndefined();
    expect(windows.bundle.windows.nsis.installMode).toBe("currentUser");
    expect(windows.bundle.windows.nsis.installerHooks).toBeUndefined();
    expect(beta.identifier).toBe(BETA_IDENTITY.appId);
    expect(beta.productName).toBe(BETA_IDENTITY.productName);
  });

  it("web config honors the channel default port and keeps env override", () => {
    const stable = readWebConfig({ COTERM_AUTH_MODE: "tailscale" });
    const beta = readWebConfig({ COTERM_AUTH_MODE: "tailscale" }, BETA_IDENTITY.defaultWebPort);
    expect(stable?.port).toBe(43_127);
    expect(beta?.port).toBe(43_128);
    const overridden = readWebConfig(
      { COTERM_AUTH_MODE: "tailscale", COTERM_WEB_PORT: "44000" },
      BETA_IDENTITY.defaultWebPort,
    );
    expect(overridden?.port).toBe(44_000);
  });

  it("stored web config resolves with the channel default port", async () => {
    const { mkdtemp, writeFile, rm } = await import("node:fs/promises");
    const { tmpdir } = await import("node:os");
    const dir = await mkdtemp(join(tmpdir(), "coterm-webcfg-"));
    try {
      const file = join(dir, "remote-config.json");
      await writeFile(file, JSON.stringify({ authMode: "tailscale" }), "utf8");
      const stable = await readStoredWebConfig(file, { COTERM_WEB_PORT: "" });
      const beta = await readStoredWebConfig(file, { COTERM_WEB_PORT: "" }, BETA_IDENTITY.defaultWebPort);
      expect(stable?.port).toBe(43_127);
      expect(beta?.port).toBe(43_128);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });
});
