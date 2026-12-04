import { expect, test, chromium, devices, type Locator, type Page } from "@playwright/test";
import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { startTailscaleLoopbackProxy } from "./helpers/tailscale-loopback-proxy";

// A LOCAL desktop pane (owned by the real Rust PtyManager, shown in the Tauri
// window at the same time) viewed and operated from an iPhone. The phone xterm
// must mirror the PTY grid exactly: a bottom-pinned TUI (Claude Code behind
// ConPTY) addresses rows absolutely, so any rows/cols disagreement leaves
// stacked copies of its prompt/status block (2026-11-30 phone report).

interface PhoneSetup {
  baseUrl: string;
  login: string;
  localProjectName: string;
}

const setupPath = process.env.COTERM_PHONE_REMOTE_SETUP_FILE;
const artifactDir = process.env.COTERM_PHONE_REMOTE_ARTIFACT_DIR || "test-results/phone-remote";
const fakeTui = fileURLToPath(new URL("./fixtures/fake-bottom-tui.mjs", import.meta.url));

test.skip(!setupPath, "Run npm run test:phone-remote:e2e to provision the real backend.");
test.setTimeout(120_000);

interface ScreenState {
  grid: { cols: number; rows: number };
  status: string[];
  prompts: number;
  lastRow: string;
}

async function readScreen(host: Locator): Promise<ScreenState> {
  return host.evaluate((element) => {
    const rows = Array.from(element.querySelectorAll(".xterm-rows > div")).map((row) => row.textContent ?? "");
    return {
      grid: { cols: Number((element as HTMLElement).dataset.xtermCols), rows: Number((element as HTMLElement).dataset.xtermRows) },
      status: rows.filter((row) => row.includes("TUI_STATUS")).map((row) => row.trim()),
      prompts: rows.filter((row) => row.includes("TUI_PROMPT")).length,
      lastRow: (rows.at(-1) ?? "").trim(),
    };
  });
}

/** One clean frame: exactly one prompt/status block, on the last row, drawn
 * by the TUI for the very grid the phone renders, and no wider than it. */
async function expectCleanBottomBlock(host: Locator, label: string): Promise<ScreenState> {
  let last: ScreenState | null = null;
  await expect.poll(async () => {
    last = await readScreen(host);
    const { grid, status, prompts, lastRow } = last;
    if (status.length !== 1 || prompts !== 1) return `${label}: ${status.length} status / ${prompts} prompt rows`;
    if (status[0] !== `TUI_STATUS ${grid.rows}x${grid.cols}`) return `${label}: TUI drew "${status[0]}" for phone grid ${grid.rows}x${grid.cols}`;
    if (!lastRow.startsWith("TUI_STATUS")) return `${label}: last row is "${lastRow}"`;
    return "clean";
  }, { timeout: 15_000, intervals: [250] }).toBe("clean");
  return last!;
}

async function expectGridFitsPane(host: Locator): Promise<void> {
  await expect.poll(async () => host.evaluate((element) => {
    const screen = element.querySelector<HTMLElement>(".xterm-screen");
    if (!screen) return "no screen";
    const outer = element.getBoundingClientRect();
    const inner = screen.getBoundingClientRect();
    return inner.right <= outer.right + 1 && inner.bottom <= outer.bottom + 1 ? "fits" : `overflows ${Math.round(inner.right)}>${Math.round(outer.right)} or ${Math.round(inner.bottom)}>${Math.round(outer.bottom)}`;
  }), { timeout: 10_000 }).toBe("fits");
}

async function openComposer(page: Page, host: Locator): Promise<void> {
  const composerInput = page.locator(".mobile-command-composer-input");
  if (await composerInput.isVisible()) return;
  const box = await host.boundingBox();
  expect(box).not.toBeNull();
  await page.touchscreen.tap(box!.x + box!.width / 2, box!.y + box!.height - 6);
  await expect(composerInput).toBeVisible();
}

async function closeComposer(page: Page): Promise<void> {
  const composer = page.locator(".mobile-command-composer");
  if (await composer.count() === 0) return;
  await page.locator('[data-action-id="topbar.mobile.paste-fallback.cancel"]').click();
  await expect(composer).toHaveCount(0, { timeout: 5_000 });
}

test("iPhone local pane mirrors the PTY grid so a bottom-pinned TUI never stacks its status rows", async () => {
  const setup = JSON.parse(await readFile(setupPath!, "utf8")) as PhoneSetup;
  const proxy = await startTailscaleLoopbackProxy(setup.baseUrl, setup.login);
  const browser = await chromium.launch({ headless: true, args: ["--disable-webgl"] });
  try {
    const context = await browser.newContext({ ...devices["iPhone 13"], baseURL: proxy.origin });
    const page = await context.newPage();
    await page.addInitScript(() => {
      try {
        localStorage.setItem("coterm.mobile.inputMode", "composer");
      } catch {
        // Storage is optional for this test.
      }
    });
    await page.goto("/");
    await expect(page.locator(".app-shell")).toBeVisible({ timeout: 30_000 });

    await page.locator('[data-action-id="sidebar.expand"]').click();
    const project = page.locator('[data-action-id="sidebar.project.open-agent"]').first();
    await expect(project).toBeVisible({ timeout: 20_000 });
    await project.click();
    await page.locator('[data-action-id="picker.plain.select"]').click();

    const pane = page.locator(".xterm-pane-frame").first();
    await expect(pane).toBeVisible({ timeout: 20_000 });
    expect(await pane.getAttribute("data-terminal-id")).not.toMatch(/^remote:/);
    const host = pane.locator(".xterm-host");
    await expect(pane.locator(".xterm-rows")).toContainText("$", { timeout: 20_000 });

    await openComposer(page, host);
    await page.locator(".mobile-command-composer-input").fill(`node ${JSON.stringify(fakeTui)}`);
    await page.locator('[data-action-id="topbar.mobile.enter"]').click();
    await expect(page.locator(".mobile-command-composer")).toHaveCount(0, { timeout: 10_000 });

    const first = await expectCleanBottomBlock(host, "after launch");
    await expectGridFitsPane(host);
    await page.screenshot({ path: `${artifactDir}/phone-local-tui.png`, fullPage: true });

    // Composer open/close changes the pane height twice in quick succession.
    for (let round = 0; round < 3; round += 1) {
      await openComposer(page, host);
      await page.waitForTimeout(400);
      await closeComposer(page);
      await expectCleanBottomBlock(host, `composer round ${round + 1}`);
    }

    // Phone viewport changes (rotation / browser chrome) resize the PTY.
    const viewport = page.viewportSize()!;
    await page.setViewportSize({ width: viewport.width, height: viewport.height - 120 });
    const shorter = await expectCleanBottomBlock(host, "shorter viewport");
    await page.setViewportSize(viewport);
    await expectCleanBottomBlock(host, "restored viewport");
    await expectGridFitsPane(host);
    expect(shorter.grid.rows).toBeLessThanOrEqual(first.grid.rows);
    await page.screenshot({ path: `${artifactDir}/phone-local-tui-after.png`, fullPage: true });
    await context.close();
  } finally {
    await browser.close();
    await proxy.close();
  }
});
