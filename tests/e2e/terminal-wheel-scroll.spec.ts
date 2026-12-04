import { expect, test } from "@playwright/test";
import { launchCoterm } from "./helpers/coterm-launch";

async function readScrollTop(host: ReturnType<import("@playwright/test").Page["locator"]>): Promise<number> {
  return host.locator(".xterm-scrollbar.xterm-vertical .xterm-slider").evaluate((element: HTMLElement) => (
    Number.parseFloat(element.style.top) || 0
  ));
}

async function readDistanceFromBottom(host: ReturnType<import("@playwright/test").Page["locator"]>): Promise<number> {
  return host.locator(".xterm-scrollbar.xterm-vertical").evaluate((track) => {
    const slider = track.querySelector<HTMLElement>(".xterm-slider")!;
    return track.clientHeight - (Number.parseFloat(slider.style.top) || 0) - slider.clientHeight;
  });
}

async function dispatchPixelWheels(
  host: ReturnType<import("@playwright/test").Page["locator"]>,
  deltaY: number,
  count: number,
): Promise<void> {
  await host.evaluate(async (element, input) => {
    const rect = element.getBoundingClientRect();
    for (let index = 0; index < input.count; index += 1) {
      element.dispatchEvent(new WheelEvent("wheel", {
        bubbles: true,
        cancelable: true,
        clientX: rect.left + rect.width / 2,
        clientY: rect.top + rect.height / 2,
        deltaMode: WheelEvent.DOM_DELTA_PIXEL,
        deltaY: input.deltaY,
      }));
      // Separate the low-rate events into frames like a real touchpad. The
      // burst caller passes negative deltaY too; separating all events keeps
      // both measurements on the same event-loop path.
      await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()));
    }
  }, { deltaY, count });
}

test("terminal wheel scrolling retains small deltas and scales linearly", async () => {
  const coterm = await launchCoterm();
  try {
    const { page } = coterm;
    await page.locator(".boot-screen").waitFor({ state: "detached", timeout: 20_000 });
    await page.evaluate(async () => {
      const { projects } = await window.aiTerminal.bootstrap();
      await window.aiTerminal.openTile({ projectId: projects[0]!.id });
    });

    const host = page.locator(".xterm-host").first();
    await host.locator(".xterm").waitFor({ state: "visible", timeout: 15_000 });
    const fill = process.platform === "win32"
      ? "1..220 | ForEach-Object { Write-Output \"WHEEL-LINE-$_\" }\r"
      : "for i in $(seq 1 220); do echo WHEEL-LINE-$i; done\r";
    await host.evaluate(async (element, command) => {
      const section = element.closest("section");
      const terminalId = section?.getAttribute("data-terminal-id");
      if (!terminalId) throw new Error("terminal id is missing");
      await window.aiTerminal.writeTerminal({ terminalId, data: command, source: "automation" });
    }, fill);

    const scrollbar = host.locator(".xterm-scrollbar.xterm-vertical");
    await expect.poll(async () => {
      const ratio = await scrollbar.evaluate((track) => (
        (track.querySelector<HTMLElement>(".xterm-slider")?.clientHeight ?? track.clientHeight) / track.clientHeight
      ));
      return ratio < 1 / 3 && await readDistanceFromBottom(host) < 2;
    }, { timeout: 15_000 }).toBe(true);

    const gentleStart = await readScrollTop(host);
    await dispatchPixelWheels(host, -10, 20);
    await expect.poll(() => readScrollTop(host)).toBeLessThan(gentleStart);

    // Five versus ten equally-sized large deltas must move twice as far, not
    // trigger xterm's old magnitude/modifier-dependent acceleration.
    await dispatchPixelWheels(host, 100_000, 1);
    await expect.poll(() => readDistanceFromBottom(host)).toBeLessThan(2);
    const shortStart = await readScrollTop(host);
    await dispatchPixelWheels(host, -100, 5);
    const shortDistance = shortStart - await readScrollTop(host);

    await dispatchPixelWheels(host, 100_000, 1);
    await expect.poll(() => readDistanceFromBottom(host)).toBeLessThan(2);
    const longStart = await readScrollTop(host);
    await dispatchPixelWheels(host, -100, 10);
    const longDistance = longStart - await readScrollTop(host);

    expect(shortDistance).toBeGreaterThan(0);
    expect(longDistance / shortDistance).toBeGreaterThan(1.75);
    expect(longDistance / shortDistance).toBeLessThan(2.25);
  } finally {
    await coterm.close();
  }
});
