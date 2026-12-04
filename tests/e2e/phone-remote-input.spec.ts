import { expect, test, chromium, devices } from "@playwright/test";
import { readFile, writeFile } from "node:fs/promises";
import { startTailscaleLoopbackProxy } from "./helpers/tailscale-loopback-proxy";

interface PhoneRemoteSetup {
  baseUrl: string;
  login: string;
  machineId: string;
  machineName: string;
  terminalId: string | null;
}

const setupPath = process.env.COTERM_PHONE_REMOTE_SETUP_FILE;
const artifactDir = process.env.COTERM_PHONE_REMOTE_ARTIFACT_DIR || "test-results/phone-remote";

// The documented npm command supplies this file after launching the real Rust
// backend and pairing the VM. Local generic Playwright runs remain lightweight.
test.skip(!setupPath, "Run npm run test:phone-remote:e2e to provision the real VM backend.");
test.setTimeout(90_000);

test("iPhone remote pane exposes the picker, composer and keys, and executes typed input", async () => {
  const setup = JSON.parse(await readFile(setupPath!, "utf8")) as PhoneRemoteSetup;
  const proxy = await startTailscaleLoopbackProxy(setup.baseUrl, setup.login);
  const browser = await chromium.launch({ headless: true, args: ["--disable-webgl"] });
  try {
    const context = await browser.newContext({
      ...devices["iPhone 13"],
      baseURL: proxy.origin,
    });
    const page = await context.newPage();
    await page.addInitScript(() => {
      try {
        localStorage.setItem("coterm.mobile.inputMode", "composer");
        localStorage.setItem("coterm.remoteMachinePicker:v1", JSON.stringify({ orders: {}, hidden: [] }));
      } catch {
        // Storage can be unavailable in private browser contexts; the test does
        // not depend on remembered UI state.
      }
    });
    await page.goto("/");
    await expect(page.locator(".app-shell")).toBeVisible({ timeout: 30_000 });

    // The visible machine action must open the real LLM picker on that machine.
    await page.locator('[data-action-id="sidebar.expand"]').click();
    const machine = page.locator(`[data-machine-id="${setup.machineId}"]`);
    const openButton = machine.locator('[data-action-id="remote.machine.terminal.open"]');
    await expect(openButton).toBeVisible({ timeout: 20_000 });
    await openButton.click();
    await expect(page.locator('[data-action-id="picker.dialog.consume"]')).toBeVisible();
    await expect(page.locator('[data-action-id="picker.plain.select"]')).toBeVisible();
    await page.locator('[data-action-id="picker.plain.select"]').click();

    const pane = page.locator(".remote-terminal-slot.active .xterm-pane-frame");
    await expect(pane).toBeVisible({ timeout: 20_000 });
    const key = await pane.getAttribute("data-terminal-id");
    const prefix = `remote:${setup.machineId}:`;
    expect(key?.startsWith(prefix)).toBe(true);
    setup.terminalId = key!.slice(prefix.length);
    await writeFile(setupPath!, `${JSON.stringify(setup, null, 2)}\n`, { mode: 0o600 });

    // Metadata comes from RemoteTerminalInfo, not a PowerShell-safe hard-coded
    // "bash". On this Linux VM the genuine daemon profile is bash.
    await expect(pane.locator(".xterm-model-label")).toHaveText("bash");
    const terminalInput = pane.locator(".xterm-helper-textarea");
    await expect(terminalInput).toBeEnabled();
    expect(await terminalInput.evaluate((element) => (element as HTMLTextAreaElement).readOnly)).toBe(false);

    // Regression: selecting a remote tab must expose the composer immediately;
    // it must not require discovering the bottom 10% xterm gesture first.
    const composer = page.locator(".mobile-command-composer");
    await expect(composer).toBeVisible();
    const composerInput = page.locator(".mobile-command-composer-input");
    await expect(composerInput).toBeFocused();

    const keysToggle = page.locator('[data-action-id="topbar.mobile.keys.toggle"]');
    await expect(keysToggle).toBeEnabled();
    await keysToggle.click();
    await expect(page.locator(".mobile-keys-tray")).toBeVisible();
    for (const action of ["key.left", "key.right", "key.up", "key.down", "paste", "reader.toggle"]) {
      await expect(page.locator(`[data-action-id="topbar.mobile.${action}"]`)).toBeEnabled();
    }
    await page.screenshot({ path: `${artifactDir}/phone-remote-composer.png`, fullPage: true });
    await keysToggle.click();

    await composerInput.pressSequentially("echo PHONE_OK", { delay: 20 });
    await expect(composerInput).toHaveValue("echo PHONE_OK");
    // Regression: orange ENTER submits the draft before sending CR, using the
    // selected remote key all the way through the real SSH + daemon + PTY path.
    await page.locator('[data-action-id="topbar.mobile.enter"]').click();
    await expect(composer).toHaveCount(0, { timeout: 10_000 });
    await expect(pane.locator(".xterm-rows")).toContainText("PHONE_OK", { timeout: 20_000 });
    await page.screenshot({ path: `${artifactDir}/phone-remote-output.png`, fullPage: true });
    // Geometry regression: a phone-owned remote PTY must be fitted to the phone
    // xterm. Claude Code pins its prompt and status line to the PTY's bottom
    // rows; with the old 120x32 default those rows sat below the phone's fold.
    const host = pane.locator(".xterm-host");
    await expect.poll(async () => host.evaluate((element) => {
      const screen = element.querySelector<HTMLElement>(".xterm-screen");
      if (!screen) return "no screen";
      const outer = element.getBoundingClientRect();
      const inner = screen.getBoundingClientRect();
      return inner.bottom <= outer.bottom + 1 && inner.right <= outer.right + 1 ? "fits" : "overflows";
    }), { timeout: 10_000 }).toBe("fits");
    const grid = await host.evaluate((element) => ({
      cols: Number(element.dataset.xtermCols),
      rows: Number(element.dataset.xtermRows),
    }));
    expect(grid.cols).toBeLessThan(120);

    // The composer must stay reachable from the remote pane's bottom input zone
    // (the same tap a local pane uses), fully on screen. Commands go through it
    // as one write each: per-key remote writes would also exercise the web RPC
    // mutation rate limit, which is not what this test is about.
    const runInRemotePane = async (command: string): Promise<void> => {
      const box = await host.boundingBox();
      expect(box).not.toBeNull();
      await page.touchscreen.tap(box!.x + box!.width / 2, box!.y + box!.height - 6);
      await expect(composerInput).toBeVisible();
      const composerBox = await composer.boundingBox();
      expect(composerBox!.y + composerBox!.height).toBeLessThanOrEqual(page.viewportSize()!.height + 1);
      await composerInput.fill(command);
      await page.locator('[data-action-id="topbar.mobile.enter"]').click();
      await expect(composer).toHaveCount(0, { timeout: 10_000 });
    };
    await runInRemotePane("echo SIZE=$(stty size)");
    await expect(pane.locator(".xterm-rows")).toContainText(`SIZE=${grid.rows} ${grid.cols}`, { timeout: 10_000 });

    // Paint a marker on the PTY's last row, as a bottom-pinned TUI does, and
    // require it to be on screen inside the pane.
    await runInRemotePane("clear; printf '\\033[%d;1HBOTTOM_ROW_OK' $(stty size | cut -d' ' -f1); read -t 5");
    const lastRow = pane.locator(".xterm-rows > div").last();
    await expect(lastRow).toContainText("BOTTOM_ROW_OK", { timeout: 10_000 });
    const visible = await lastRow.evaluate((row) => {
      const hostRect = row.closest(".xterm-host")!.getBoundingClientRect();
      const rect = row.getBoundingClientRect();
      return rect.top >= hostRect.top && rect.bottom <= hostRect.bottom + 1 && rect.bottom <= window.innerHeight;
    });
    expect(visible).toBe(true);
    await page.screenshot({ path: `${artifactDir}/phone-remote-bottom-row.png`, fullPage: true });

    // Launch through the agent row too, not just the plain-terminal picker.
    // Gemini is deliberately absent on the test VM: the real shell safely prints
    // its launch command and "command not found", without starting an external
    // agent or requiring a test-only production command override.
    await pane.locator('[data-action-id="terminal.close"]').click();
    await expect(page.locator(".remote-terminal-slot.active")).toHaveCount(0);
    setup.terminalId = null;
    await writeFile(setupPath!, `${JSON.stringify(setup, null, 2)}\n`, { mode: 0o600 });
    await page.locator('[data-action-id="sidebar.expand"]').click();
    await openButton.click();
    await expect(page.locator('[data-action-id="picker.dialog.consume"]')).toBeVisible();
    await page.locator('[data-action-id="picker.agent.select"][data-agent-id="gemini"]').click();

    const agentPane = page.locator(".remote-terminal-slot.active .xterm-pane-frame");
    await expect(agentPane).toBeVisible({ timeout: 25_000 });
    const agentKey = await agentPane.getAttribute("data-terminal-id");
    expect(agentKey?.startsWith(prefix)).toBe(true);
    setup.terminalId = agentKey!.slice(prefix.length);
    await writeFile(setupPath!, `${JSON.stringify(setup, null, 2)}\n`, { mode: 0o600 });
    // Readiness regression: the command is submitted by the agent picker's own
    // launch path only after attach + first shell output, with exactly one CR.
    await expect(agentPane.locator(".xterm-rows")).toContainText("gemini --yolo", { timeout: 20_000 });
    await page.screenshot({ path: `${artifactDir}/phone-remote-agent.png`, fullPage: true });
    await context.close();
  } finally {
    await browser.close();
    await proxy.close();
  }
});
