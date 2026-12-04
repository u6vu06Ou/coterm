// Build the same channel identity at package time that the Rust host resolves at runtime.
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

export type DistChannel = "stable" | "beta";

export function resolveDistChannel(
  version: string,
  requested: string,
  environment: NodeJS.ProcessEnv,
): DistChannel {
  if (requested === "stable" || requested === "beta") return requested;
  if (requested !== "auto") throw new Error(`Unknown Coterm channel: ${requested}`);

  // Rust treats any present non-beta override (including empty/garbage values)
  // as stable. Only an absent override falls back to the prerelease version.
  const override = environment.COTERM_CHANNEL;
  if (override !== undefined) {
    return override.trim().toLowerCase() === "beta" ? "beta" : "stable";
  }
  return version.includes("-") ? "beta" : "stable";
}

const runningDirectly = resolve(process.argv[1] ?? "") === resolve(fileURLToPath(import.meta.url));
if (runningDirectly) {
  const root = fileURLToPath(new URL("../", import.meta.url));
  const forwardedArgs = process.argv.slice(2);
  const firstArgument = forwardedArgs[0];
  const requested = firstArgument && !firstArgument.startsWith("-")
    ? forwardedArgs.shift() ?? "auto"
    : "auto";
  let channel: DistChannel;
  try {
    const pkg = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8")) as {
      version: string;
    };
    channel = resolveDistChannel(pkg.version, requested, process.env);
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    process.exit(2);
  }

  const cli = fileURLToPath(new URL("../node_modules/@tauri-apps/cli/tauri.js", import.meta.url));
  const args = [cli, "build"];
  if (channel === "beta") args.push("--config", "src-tauri/tauri.beta.conf.json");
  args.push(...forwardedArgs);

  console.log(`Building Coterm ${channel} with Tauri...`);
  const result = spawnSync(process.execPath, args, {
    cwd: root,
    env: { ...process.env, COTERM_CHANNEL: channel },
    stdio: "inherit",
    shell: false,
  });
  if (result.error) throw result.error;
  process.exit(result.status ?? 1);
}
