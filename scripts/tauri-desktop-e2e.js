// Fixed P4.8 desktop acceptance scenario. Injected by the opt-in native test
// runner after the real production renderer has loaded. Only the public
// AiTerminalApi is used; there is deliberately no generic invoke bridge.
async function cotermTauriDesktopE2e(workspace) {
  const checks = [];
  globalThis.__cotermTauriE2eProgress = checks;
  const assert = (condition, message) => {
    if (!condition) throw new Error(message);
  };
  const pause = (milliseconds) => new Promise((resolve) => setTimeout(resolve, milliseconds));
  const waitFor = async (description, predicate, timeout = 20_000) => {
    const deadline = Date.now() + timeout;
    while (Date.now() < deadline) {
      const value = await predicate();
      if (value) return value;
      await pause(50);
    }
    const diagnostic = description === "the renderer API"
      ? ` (${JSON.stringify({
        api: typeof window.aiTerminal,
        ready: document.readyState,
        text: document.body?.innerText?.slice(0, 160) ?? "",
      })})`
      : description.includes("turn copy")
        ? ` (${JSON.stringify({
          buttons: [...document.querySelectorAll(turnCopySelector)].map((button) => ({
            id: button.dataset.turnId,
            line: button.dataset.line,
            endLine: button.dataset.endLine,
            closed: button.dataset.closed,
            state: button.dataset.copyState,
            title: button.title,
          })),
          rails: [...document.querySelectorAll(turnRailSelector)].map((element) => ({
            now: element.getAttribute("aria-valuenow"),
            max: element.getAttribute("aria-valuemax"),
            count: element.dataset.turnCount,
          })),
        })})`
        : "";
    throw new Error(`Timed out waiting for ${description}${diagnostic}`);
  };
  const one = (selector) => {
    const element = document.querySelector(selector);
    assert(element, `Missing UI element: ${selector}`);
    return element;
  };
  const click = async (selector) => {
    const element = await waitFor(selector, () => document.querySelector(selector));
    element.click();
  };
  const setInput = async (selector, value) => {
    const element = one(selector);
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(element, value);
    element.dispatchEvent(new Event("input", { bubbles: true }));
  };
  const setSelect = async (selector, value) => {
    const element = await waitFor(selector, () => document.querySelector(selector));
    Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value").set.call(element, value);
    element.dispatchEvent(new Event("change", { bubbles: true }));
  };
  const record = (name) => checks.push(name);

  await waitFor("the renderer API", () => window.aiTerminal);
  const api = window.aiTerminal;
  assert(typeof api.pickAttachmentFiles === "function", "The native attachment path picker is unavailable");
  record("native attachment path picker uses the fixed Tauri surface");
  await waitFor("renderer bootstrap", () => document.querySelector(".sidebar-panel, .sidebar"));
  await api.setSettings({
    locale: "en-US",
    onboardingCompleted: true,
    defaultWorkspacePath: workspace,
    defaultShell: "bash",
    theme: "dark",
  });
  // The settings call persists defaults but does not mutate the React store;
  // finish the visible wizard to exercise its own updateSettings flow.
  for (let step = 2; step <= 6; step += 1) {
    await click('[data-action-id="wizard.next"]');
    await waitFor(`wizard step ${step}`, () => one(".wizard-kicker").dataset.wizardStep === String(step));
  }
  await click('[data-action-id="wizard.complete"]');
  await waitFor("the first-run wizard to close", () => !document.querySelector(".first-run-wizard"));
  const initial = await api.bootstrap();
  assert(Array.isArray(initial.projects) && Array.isArray(initial.conversations), "Invalid bootstrap data");
  record("bootstrap and settings use Tauri");

  const projectName = "Tauri Acceptance 2048";
  const conversationName = "Renamed Conversation 2048";
  const project = initial.projects.find((item) => item.name === projectName);
  assert(project, "The synthetic project fixture did not bootstrap");
  assert(initial.conversations.some((item) => item.name === "Persisted Conversation 2048"),
    "The synthetic conversation fixture did not bootstrap");
  await api.renameProject({ projectId: project.id, name: projectName });
  let conversation = await api.createConversation({
    projectId: project.id,
    name: "Draft title",
    provider: "claude-official",
  });
  conversation = await api.renameConversation({ conversationId: conversation.id, name: conversationName });
  const providerSession = await api.getConversationSession(conversation.id);
  assert(providerSession === null || Object.hasOwn(providerSession, "nativeSessionId"),
    "Invalid provider session response");
  assert(conversation.name === conversationName, "Conversation rename did not persist");
  assert((await api.listEvents(conversation.id)).length === 0, "Unexpected conversation events");
  await waitFor("the seeded project in the sidebar", () =>
    [...document.querySelectorAll(".project-copy strong")].some((node) => node.textContent === projectName));
  const bootstrapped = await api.bootstrap();
  assert(bootstrapped.projects.some((item) => item.id === project.id), "Project missing after bootstrap reload");
  assert(bootstrapped.conversations.some((item) => item.id === conversation.id && item.name === conversationName),
    "Conversation missing after bootstrap reload");
  record("projects and conversations persist through SQLite");

  await waitFor("the search index to catch up", async () => {
    const results = await api.search({ query: projectName, limit: 20 });
    return results.some((result) => result.kind === "project" && result.id === project.id)
      ? results
      : null;
  }, 30_000);
  await setInput('[data-action-id="sidebar.search.change"]', projectName);
  await waitFor("project search result in the renderer", () =>
    [...document.querySelectorAll('[data-action-id="sidebar.search-result.open"] strong')]
      .some((node) => node.textContent === projectName));
  await setInput('[data-action-id="sidebar.search.change"]', "");
  await waitFor("search results to close", () => !document.querySelector(".search-results"));
  record("global search reaches the sidebar through Tauri");

  let directTerminalData = "";
  let terminalEventShape = "none";
  const listenerErrors = [];
  const originalConsoleError = console.error;
  console.error = (...args) => {
    if (typeof args[0] === "string" && args[0].startsWith("Coterm could not subscribe")) {
      listenerErrors.push(`${args[0]}: ${args.slice(1).map(String).join(" ")}`);
    }
    originalConsoleError(...args);
  };
  const unsubscribeTerminalData = api.onTerminalData((event) => {
    terminalEventShape = JSON.stringify({
      type: typeof event,
      dataType: typeof event?.data,
      keys: event && typeof event === "object" ? Object.keys(event) : [],
    });
    if (typeof event?.data === "string") directTerminalData += event.data;
  });

  await click('[data-action-id="sidebar.project.open-agent"]');
  let layout = await waitFor("the first terminal in the dock", async () => {
    const current = await api.getDockLayout();
    return current.tiles.length === 1 ? current : null;
  });
  assert(layout.selectedTerminalId, "The dock did not select the real terminal");
  const terminalId = layout.selectedTerminalId;
  await click('[data-action-id="picker.plain.select"]');
  await waitFor("the first xterm pane", () => document.querySelector(".xterm-pane-frame .xterm"));
  const running = await api.listTerminals(project.id);
  assert(running.some((terminal) => terminal.id === terminalId && terminal.status === "running"),
    "The dock terminal is not a running PTY");
  const marker = "COTERM_E2E_PTY_READY_2048";
  await api.writeTerminal({
    terminalId,
    data: "printf 'COTERM_E2E_%s\\n' 'PTY_READY_2048'\n",
    source: "human",
    waitForShellReady: true,
  });
  try {
    await waitFor("real shell output through renderer terminal events", () =>
      directTerminalData.includes(marker), 30_000);
  } catch (error) {
    const diagnostics = await api.diagnostics();
    throw new Error(`${error.message}; terminal event=${terminalEventShape}; listener errors=${JSON.stringify(listenerErrors)}; renderer errors=${JSON.stringify(diagnostics.recentErrors ?? [])}`);
  }
  await api.resizeTerminal({ terminalId, cols: 100, rows: 30 });
  await api.requestTerminalGeometry({ terminalId, cols: 100, rows: 30 });
  record("dock opens a real PTY and streams terminal events");

  const turnRailSelector = `[data-terminal-id="${terminalId}"] [data-action-id="terminal.turn-rail.scrub"]`;
  const turnDotSelector = `[data-terminal-id="${terminalId}"] [data-action-id="terminal.turn-rail.jump"]`;
  await api.writeTerminal({
    terminalId,
    data: "printf 'COTERM_E2E_%s\\n' 'TURN_TWO_2048'\n",
    source: "human",
    waitForShellReady: true,
  });
  await waitFor("the second real user turn", () => directTerminalData.includes("COTERM_E2E_TURN_TWO_2048"));
  await api.writeTerminal({
    terminalId,
    data: "for i in $(seq 1 80); do printf 'COTERM_E2E_SCROLL_%s\\n' \"$i\"; done\n",
    source: "human",
    waitForShellReady: true,
  });
  await waitFor("enough real PTY scrollback for the turn rail", () => directTerminalData.includes("COTERM_E2E_SCROLL_80"));
  const turnDots = await waitFor("OSC-backed user-turn dots", () => {
    const dots = [...document.querySelectorAll(turnDotSelector)];
    return dots.length >= 3 && dots.every((dot) => dot.dataset.source === "osc") ? dots : null;
  });
  const previewDot = turnDots.find((dot) => dot.title.includes("TURN_TWO_2048"));
  assert(previewDot, "The hover preview did not preserve the real user command");
  assert(previewDot.querySelector('[data-action-id="terminal.turn-rail.preview"]').textContent.includes("TURN_TWO_2048"),
    "The visible hover-preview surface is missing the user command");

  const turnCopySelector = `[data-terminal-id="${terminalId}"] [data-action-id="terminal.turn.copy"]`;
  const latestTurnDot = turnDots.find((dot) => dot.title.includes("seq 1 80"));
  assert(latestTurnDot, "The long-output turn has no OSC marker");
  latestTurnDot.click();
  // Native event delivery precedes xterm's queued parse/scroll work. Let that
  // queue paint before jumping again with the current, connected rail dot.
  await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  const settledLatestTurnDot = [...document.querySelectorAll(turnDotSelector)]
    .find((dot) => dot.title.includes("seq 1 80"));
  assert(settledLatestTurnDot, "The parsed long-output turn has no rail dot");
  settledLatestTurnDot.click();
  const latestTurnCopy = await waitFor("the visible real turn copy button", () => {
    const buttons = [...document.querySelectorAll(turnCopySelector)];
    return buttons.find((button) => button.title.includes("seq 1 80") && button.dataset.closed === "true" &&
      Number(button.dataset.endLine) - Number(button.dataset.line) >= 80) ?? null;
  });
  const copiedTurns = [];
  Object.defineProperty(navigator, "clipboard", {
    configurable: true,
    value: { writeText: async (text) => { copiedTurns.push(text); } },
  });
  latestTurnCopy.click();
  const latestTurnCopyId = latestTurnCopy.dataset.turnId;
  await waitFor("turn copy success feedback", () =>
    [...document.querySelectorAll(turnCopySelector)]
      .some((button) => button.dataset.turnId === latestTurnCopyId && button.dataset.copyState === "ok"));
  const copiedTurn = copiedTurns[0] ?? "";
  assert(copiedTurn.includes("for i in $(seq 1 80);"), "Turn copy omitted the user's command");
  assert(copiedTurn.includes("COTERM_E2E_SCROLL_1\n") && copiedTurn.endsWith("COTERM_E2E_SCROLL_80"),
    `Turn copy did not contain exactly the complete final output: ${JSON.stringify(copiedTurn.slice(-120))}`);
  assert(copiedTurn.split("\n").every((line) => !/[ \t ]+$/u.test(line)),
    "Turn copy leaked trailing terminal-cell padding");
  await waitFor("turn copy feedback to reset", () =>
    [...document.querySelectorAll(turnCopySelector)]
      .some((button) => button.dataset.turnId === latestTurnCopyId && button.dataset.copyState === "idle"), 5000);
  record("PTY turn button copies the clean full command and output with feedback");

  const turnTarget = Number(previewDot.dataset.line);
  previewDot.click();
  await waitFor("dot click to position the xterm viewport", () => {
    const rail = one(turnRailSelector);
    return Number(rail.getAttribute("aria-valuenow")) === turnTarget ? rail : null;
  });
  const railElement = one(turnRailSelector);
  const railRect = railElement.getBoundingClientRect();
  assert(railRect.height > 0, "The conversation scrub rail has no usable height");
  railElement.dispatchEvent(new PointerEvent("pointerdown", {
    bubbles: true,
    pointerId: 2048,
    clientY: railRect.top + (railRect.height / 2),
  }));
  railElement.dispatchEvent(new PointerEvent("pointerup", { bubbles: true, pointerId: 2048 }));
  await waitFor("the rail scrub to move the viewport", () => {
    const rail = one(turnRailSelector);
    const current = Number(rail.getAttribute("aria-valuenow"));
    const maximum = Number(rail.getAttribute("aria-valuemax"));
    return Math.abs(current - Math.round(maximum / 2)) <= 1 ? rail : null;
  });
  const replayTurnCount = document.querySelectorAll(turnDotSelector).length;

  await click('[data-action-id="sidebar.project.open-agent"]');
  const secondLayout = await waitFor("the second terminal in the dock", async () => {
    const current = await api.getDockLayout();
    return current.tiles.length === 2 ? current : null;
  });
  await click('[data-action-id="picker.plain.select"]');
  const secondTerminalId = secondLayout.tiles.find((tile) => tile.terminalId !== terminalId).terminalId;
  layout = await api.setDockLayout({
    rows: [0.5, 0.5],
    cols: [[1], [1]],
  });
  assert(layout.rows.length === 2 && layout.cols.length === 2 && layout.cols.every((column) => column.length === 1),
    "The split dock layout was not preserved");
  layout = await api.selectTile({ terminalId });
  await api.saveTerminalWorkspace({
    projectId: project.id,
    split: "vertical",
    terminalIds: [terminalId, secondTerminalId],
    activeId: terminalId,
    secondaryId: secondTerminalId,
  });
  const savedWorkspace = await api.getTerminalWorkspace(project.id);
  assert(savedWorkspace && savedWorkspace.terminals.length === 2, "Terminal workspace was not saved");
  await waitFor("both split terminal panes", () => document.querySelectorAll(".xterm-pane-frame").length === 2);
  record("split dock selection and workspace replay persist");

  // Bind the isolated native transcript fixture to a real docked PTY, then use
  // the production reader controls. Clipboard writes are captured in-page so
  // acceptance never depends on OS clipboard permission or personal sessions.
  await api.markTerminalAgent({ terminalId: secondTerminalId, agentProfile: "claude-official" });
  await api.setTerminalNativeSessionId({
    terminalId: secondTerminalId,
    nativeSessionId: "20482048-2048-4048-8048-204820482048",
  });
  const codeTranscript = await api.getTerminalTranscript(secondTerminalId);
  assert(codeTranscript.status === "ready" && codeTranscript.messages.length === 1,
    `The isolated code transcript did not load: ${JSON.stringify(codeTranscript)}`);
  await click(`[data-terminal-id="${secondTerminalId}"] [data-action-id="terminal.clean-view.toggle"]`);
  const inlineCopy = '[data-code-kind="inline"][data-action-id="terminal.reader.copy-code"]';
  const blockCopy = '[data-code-kind="block"][data-action-id="terminal.reader.copy-code"]';
  await waitFor("inline and fenced code copy buttons in the native transcript reader", () =>
    document.querySelector(inlineCopy) && document.querySelector(blockCopy));
  const copiedCode = [];
  Object.defineProperty(navigator, "clipboard", {
    configurable: true,
    value: { writeText: async (text) => { copiedCode.push(text); } },
  });
  await click(inlineCopy);
  await waitFor("inline code copy success feedback", () =>
    document.querySelector(inlineCopy)?.dataset.copyState === "ok");
  assert(copiedCode[0] === "npm run verify", `Inline code copy was not clean: ${JSON.stringify(copiedCode[0])}`);
  await click(blockCopy);
  await waitFor("code block copy success feedback", () =>
    document.querySelector(blockCopy)?.dataset.copyState === "ok");
  assert(copiedCode[1] === "const answer = 42;\n  console.log(answer);",
    `Code block copy was not clean: ${JSON.stringify(copiedCode[1])}`);
  await waitFor("code copy feedback to reset", () =>
    document.querySelector(inlineCopy)?.dataset.copyState === "idle"
      && document.querySelector(blockCopy)?.dataset.copyState === "idle", 5000);
  await click('[data-action-id="terminal.reader.close"]');
  await waitFor("reader to close", () => !document.querySelector(".terminal-reader-overlay"));
  record("reading view copies clean inline and fenced code with copied feedback");

  await click('[data-action-id="topbar.settings.open"]');
  await setSelect('[data-action-id="settings.theme.change"]', "light");
  await waitFor("light theme through the settings UI", () => document.documentElement.dataset.theme === "light");
  assert((await api.getSettings()).theme === "light", "Settings UI did not persist the light theme");
  await setSelect('[data-action-id="settings.theme.change"]', "dark");
  await waitFor("dark theme restoration", () => document.documentElement.dataset.theme === "dark");
  await click('[data-action-id="settings.close"]');
  await waitFor("settings drawer to close", () => !document.querySelector(".settings-drawer"));
  record("settings drawer updates persisted workspace settings");

  await api.refreshTerminal(terminalId);
  await waitFor("user-turn dots to reconstruct from authoritative replay", () => {
    const dots = [...document.querySelectorAll(turnDotSelector)];
    return dots.length === replayTurnCount
      && dots.every((dot) => dot.dataset.source === "osc")
      && dots.some((dot) => dot.title.includes("TURN_TWO_2048"))
      ? dots
      : null;
  });
  record("PTY turn rail scrubs real OSC turns and reconstructs after replay");
  const snapshot = await api.getTerminalWorkspace(project.id);
  assert(snapshot.scrollbackRevision[terminalId] > 0, "Terminal snapshot has no live revision");
  assert(snapshot.scrollback[terminalId].includes(marker), "Reconnect snapshot lost real PTY output");
  const activeWorkspace = await api.getTerminalWorkspace(project.id);
  assert(activeWorkspace.terminals.some((terminal) => terminal.id === terminalId), "Saved workspace cannot be read back");
  const dismiss = document.querySelector('[data-action-id="app.error.dismiss"]');
  if (dismiss) dismiss.click();
  unsubscribeTerminalData();
  console.error = originalConsoleError;
  record("terminal reconnect snapshot preserves real output");
  await pause(750);

  return { ok: true, checks, error: null };
}
