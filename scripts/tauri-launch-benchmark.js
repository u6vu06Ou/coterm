// Fixed U5 launch benchmark. The native opt-in driver evaluates this scenario
// only in the real renderer. Every launch starts with the actual sidebar button;
// no private invoke, process, filesystem, or clock hook is exposed to the page.
async function cotermTauriLaunchBenchmark(workspace, requestedRuns) {
  const checks = [];
  globalThis.__cotermTauriE2eProgress = checks;
  const assert = (condition, message) => {
    if (!condition) throw new Error(message);
  };
  const runs = Number(requestedRuns);
  assert(Number.isInteger(runs) && runs >= 1 && runs <= 100, "Invalid launch benchmark run count");
  const pause = (milliseconds) => new Promise((resolve) => setTimeout(resolve, milliseconds));
  const waitFor = async (description, predicate, timeout = 20_000) => {
    const deadline = performance.now() + timeout;
    while (performance.now() < deadline) {
      const value = await predicate();
      if (value) return value;
      await pause(5);
    }
    throw new Error(`Timed out waiting for ${description}`);
  };
  const click = async (selector) => {
    const element = await waitFor(selector, () => document.querySelector(selector));
    element.click();
  };
  const median = (values) => {
    const sorted = [...values].sort((left, right) => left - right);
    const middle = Math.floor(sorted.length / 2);
    return sorted.length % 2 === 0 ? (sorted[middle - 1] + sorted[middle]) / 2 : sorted[middle];
  };

  await waitFor("the public renderer API", () => window.aiTerminal);
  const api = window.aiTerminal;
  await waitFor("the sidebar", () => document.querySelector(".sidebar-panel, .sidebar"));
  await api.setSettings({
    locale: "en-US",
    onboardingCompleted: true,
    defaultWorkspacePath: workspace,
    defaultShell: "bash",
    theme: "dark",
  });
  for (let step = 2; step <= 6; step += 1) {
    await click('[data-action-id="wizard.next"]');
    await waitFor(`wizard step ${step}`, () => document.querySelector(".wizard-kicker")?.dataset.wizardStep === String(step));
  }
  await click('[data-action-id="wizard.complete"]');
  await waitFor("the first-run wizard to close", () => !document.querySelector(".first-run-wizard"));
  const initial = await api.bootstrap();
  const project = initial.projects.find((item) => item.name === "Tauri Acceptance 2048");
  assert(project, "The synthetic launch project is missing");
  await waitFor("the real project launch button", () => document.querySelector('[data-action-id="sidebar.project.open-agent"]'));

  const outputByTerminal = new Map();
  const unsubscribe = api.onTerminalData((event) => {
    if (typeof event?.terminalId !== "string" || typeof event.data !== "string") return;
    outputByTerminal.set(event.terminalId, `${outputByTerminal.get(event.terminalId) ?? ""}${event.data}`);
  });
  const stateByTerminal = new Map();
  const unsubscribeState = api.onPtyStateChanged((event) => {
    if (typeof event?.terminalId === "string") stateByTerminal.set(event.terminalId, event.state);
  });
  const samples = [];
  try {
    for (let index = 0; index < runs; index += 1) {
      const marker = `COTERM_U5_ACCEPTED_${index + 1}`;
      const startedAt = performance.now();
      // This timestamp is deliberately immediately before the real DOM click.
      await click('[data-action-id="sidebar.project.open-agent"]');
      const terminalId = await waitFor("the new selected dock terminal", async () => {
        const layout = await api.getDockLayout();
        return layout.tiles.length === 1 ? layout.selectedTerminalId : null;
      });
      assert(terminalId, "Launch returned no selected terminal");
      const dockMs = performance.now() - startedAt;
      await waitFor("the selected terminal's visible xterm", () =>
        document.querySelector(`[data-terminal-id="${terminalId}"] .xterm`));
      const visibleMs = performance.now() - startedAt;
      await waitFor("the shell's canonical prompt-ready state", () =>
        stateByTerminal.get(terminalId) === "done", 10_000);
      const promptMs = performance.now() - startedAt;
      await api.writeTerminal({
        terminalId,
        data: `printf '${marker}\\n'\n`,
        source: "human",
        waitForShellReady: true,
      });
      // At this point the prompt exists, its pane is visible, and the same
      // public input path accepted a keystroke sequence for the ready shell.
      const interactiveMs = performance.now() - startedAt;
      await waitFor("the accepted input to execute in the real shell", () =>
        (outputByTerminal.get(terminalId) ?? "").includes(marker), 10_000);
      const confirmedMs = performance.now() - startedAt;
      samples.push({ run: index + 1, dockMs, visibleMs, promptMs, interactiveMs, confirmedMs });

      const closePicker = await waitFor("the agent picker", () => document.querySelector('[data-action-id="picker.close"]'));
      closePicker.click();
      await waitFor("the agent picker to close", () => !document.querySelector('[data-action-id="picker.close"]'));
      await api.closeTile({ terminalId });
      await waitFor("the measured pane to close before the next run", async () =>
        (await api.getDockLayout()).tiles.length === 0);
    }
  } finally {
    unsubscribeState();
    unsubscribe();
  }
  const launchBenchmark = {
    medianInteractiveMs: median(samples.map((sample) => sample.interactiveMs)),
    medianConfirmedMs: median(samples.map((sample) => sample.confirmedMs)),
    runs: samples,
  };
  checks.push(`${runs} real sidebar clicks reached a visible OSC-ready xterm and accepted input`);
  checks.push(`${runs} real Bash inputs executed and returned their unique output markers`);
  return { ok: true, checks, error: null, launchBenchmark };
}
