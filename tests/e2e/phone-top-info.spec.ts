import { expect, test, chromium, devices } from "@playwright/test";
import { readFile } from "node:fs/promises";
import { startTailscaleLoopbackProxy } from "./helpers/tailscale-loopback-proxy";

interface PhoneSetup {
  baseUrl: string;
  login: string;
}

const setupPath = process.env.COTERM_PHONE_REMOTE_SETUP_FILE;
const artifactDir = process.env.COTERM_PHONE_REMOTE_ARTIFACT_DIR || "test-results/phone-remote";

test.skip(!setupPath, "Run npm run test:phone-remote:e2e to provision the real backend.");
test.setTimeout(60_000);

test("iPhone keeps the top controls in the visual viewport after Safari scrolls its layout viewport", async () => {
  const setup = JSON.parse(await readFile(setupPath!, "utf8")) as PhoneSetup;
  const proxy = await startTailscaleLoopbackProxy(setup.baseUrl, setup.login);
  const browser = await chromium.launch({ headless: true, args: ["--disable-webgl"] });
  try {
    const context = await browser.newContext({ ...devices["iPhone 13"], baseURL: proxy.origin });
    const page = await context.newPage();
    await page.goto("/");
    const topbar = page.locator("header.mobile-dock-bar");
    await expect(topbar).toBeVisible({ timeout: 30_000 });
    await expect(page.locator(".app-shell")).toBeVisible();

    // Mobile Safari can move the visible VisualViewport down the layout
    // viewport while its browser chrome or keyboard settles. The app must move
    // with that visible window instead of leaving its controls above it.
    const setViewportOffset = async (offsetTop: number): Promise<void> => {
      await page.evaluate((offset) => {
        const viewport = window.visualViewport;
        if (!viewport) throw new Error("iPhone emulation must expose VisualViewport");
        Object.defineProperty(viewport, "offsetTop", { configurable: true, value: offset });
        viewport.dispatchEvent(new Event("scroll"));
      }, offsetTop);
    };

    await setViewportOffset(66);
    await expect.poll(async () => topbar.evaluate((element) =>
      Math.round(element.getBoundingClientRect().top),
    )).toBe(66);
    await expect.poll(async () => page.locator(".app-shell").evaluate((element) =>
      Math.round(element.getBoundingClientRect().top),
    )).toBe(66);
    await page.screenshot({ path: `${artifactDir}/phone-top-info-offset.png`, fullPage: true });

    await setViewportOffset(0);
    await expect.poll(async () => topbar.evaluate((element) =>
      Math.round(element.getBoundingClientRect().top),
    )).toBe(0);
    await context.close();
  } finally {
    await browser.close();
    await proxy.close();
  }
});
