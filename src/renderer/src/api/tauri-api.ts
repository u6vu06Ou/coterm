import { invoke, isTauri, type InvokeArgs } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { IPC, type AiTerminalApi } from "@shared/ipc";
import type { ArtifactPreview, PresentationModel, SpreadsheetModel } from "@shared/types";
import { createTerminalWriteQueue } from "./terminal-write-queue";

export type TauriInvoke = <T>(command: string, args?: InvokeArgs) => Promise<T>;
export type TauriListen = <T>(
  event: string,
  handler: (event: { payload: T }) => void,
) => Promise<() => void>;

export interface TauriAdapterTransport {
  invoke: TauriInvoke;
  listen: TauriListen;
}

export const isTauriRuntime = (): boolean => isTauri();

/**
 * Desktop renderer adapter. The public surface remains AiTerminalApi; neither
 * invoke nor listen is exposed on window. Each method uses a fixed IPC command
 * or event from the shared contract.
 */
export function createTauriApi(
  transport: TauriAdapterTransport = { invoke, listen },
): AiTerminalApi {
  const call = <T>(command: string, args?: InvokeArgs): Promise<T> =>
    transport.invoke<T>(command, args);
  const writeTerminal = createTerminalWriteQueue((input) =>
    call(IPC.terminalWrite, { input }),
  );

  const subscribe = <T>(eventName: string, callback: (payload: T) => void): (() => void) => {
    let active = true;
    let unlisten: (() => void) | undefined;
    void transport
      .listen<T>(eventName, (event) => {
        if (active) callback(event.payload);
      })
      .then((dispose) => {
        if (active) unlisten = dispose;
        else dispose();
      })
      .catch((error: unknown) => {
        active = false;
        console.error(`Coterm could not subscribe to desktop event: ${eventName}`, error);
      });

    return () => {
      active = false;
      unlisten?.();
      unlisten = undefined;
    };
  };

  const api: AiTerminalApi = {
    remote: {
      listMachines: () => call(IPC.remoteMachinesList),
      addMachine: (input) => call(IPC.remoteMachineAdd, { input }),
      removeMachine: (machineId) => call(IPC.remoteMachineRemove, { machineId }),
      listTerminals: (machineId) => call(IPC.remoteTerminalsList, { machineId }),
      openTerminal: (machineId, size) =>
        call(IPC.remoteTerminalOpen, { input: { machineId, ...size } }),
      attachTerminal: (machineId, terminalId) =>
        call(IPC.remoteTerminalAttach, { input: { machineId, terminalId } }),
      detachTerminal: (machineId, terminalId) =>
        call(IPC.remoteTerminalDetach, { input: { machineId, terminalId } }),
      write: (machineId, terminalId, data) =>
        call(IPC.remoteTerminalWrite, { input: { machineId, terminalId, data } }),
      resize: (machineId, terminalId, cols, rows) =>
        call(IPC.remoteTerminalResize, { input: { machineId, terminalId, cols, rows } }),
      closeTerminal: (machineId, terminalId) =>
        call(IPC.remoteTerminalClose, { input: { machineId, terminalId } }),
      hostStatus: () => call(IPC.remoteHostStatus),
      startHost: (input) => call(IPC.remoteHostStart, { input }),
      stopHost: () => call(IPC.remoteHostStop),
      pairHost: () => call(IPC.remoteHostPair),
      onMachineStatus: (callback) => subscribe(IPC.remoteMachineStatus, callback),
      onTerminalOutput: (callback) => subscribe(IPC.remoteTerminalOutput, callback),
      onTerminalState: (callback) => subscribe(IPC.remoteTerminalState, callback),
      onTerminalOpened: (callback) => subscribe(IPC.remoteTerminalOpened, callback),
    },
    recordUiAction: (input) => call(IPC.uiActionRecord, { input }),
    reportRendererError: (input) => call(IPC.reportRendererError, { input }),
    quitApp: () => call(IPC.appQuit),
    bootstrap: () => call(IPC.bootstrap),
    getSettings: () => call(IPC.settingsGet),
    setSettings: (settings) => call(IPC.settingsSet, { settings }),
    diagnostics: () => call(IPC.diagnostics),
    exportDiagnostics: () => call(IPC.diagnosticsExport),
    createBackup: () => call(IPC.backupCreate),
    restoreBackup: async () => {
      const source = await call<unknown>(IPC.backupRestore);
      if (source !== null && typeof source !== "string") {
        throw new Error("Invalid backup restore response.");
      }
      if (source) await call(IPC.backupRestoreRelaunch);
      return source;
    },
    pickWorkspace: () => call(IPC.workspacePick),
    pickAttachmentFiles: () => call(IPC.workspacePickFiles),
    listWorkspace: (input) => call(IPC.workspaceList, { input }),
    searchWorkspaceEntries: (input) => call(IPC.workspaceSearch, { input }),
    renameWorkspaceEntry: (input) => call(IPC.workspaceRename, { input }),
    createWorkspaceFile: (input) => call(IPC.workspaceCreateFile, { input }),
    createWorkspaceDirectory: (input) => call(IPC.workspaceCreateDirectory, { input }),
    deleteWorkspaceEntry: (input) => call(IPC.workspaceDelete, { input }),
    duplicateWorkspaceEntry: (input) => call(IPC.workspaceDuplicate, { input }),
    revealWorkspaceEntry: (input) => call(IPC.workspaceReveal, { input }),
    openWorkspaceEntryExternal: (input) => call(IPC.workspaceOpenExternal, { input }),
    search: (input) => call(IPC.search, { input }),
    sessionIndexStatus: () => call(IPC.sessionIndexStatus),
    saveAttachment: (input) => call(IPC.attachmentSave, { input }),
    saveUpload: (input) => call(IPC.uploadSave, { input }),
    listAttachments: (conversationId) => call(IPC.attachmentsList, { conversationId }),
    deleteAttachment: (attachmentId) => call(IPC.attachmentDelete, { attachmentId }),
    readArtifact: async (input) =>
      parseArtifactPreview(await call(IPC.artifactRead, { input })),
    readArtifactWorkbook: async (input) =>
      parseWorkbook(await call(IPC.artifactWorkbookRead, { input })),
    readArtifactPresentation: async (input) =>
      parsePresentation(await call(IPC.artifactPresentationRead, { input })),
    openBrowserArtifact: async (input) =>
      parseArtifactPreview(await call(IPC.browserArtifactOpen, { input })),
    onBrowserArtifactSaved: (callback) => subscribe(IPC.browserArtifactSaved, callback),
    createBrowserSession: (input) => call(IPC.browserSessionCreate, { input: input ?? {} }),
    listBrowserSessions: () => call(IPC.browserSessionList),
    closeBrowserSession: (sessionId) => call(IPC.browserSessionClose, { sessionId }),
    newBrowserPage: (input) => call(IPC.browserPageNew, { input }),
    listBrowserPages: (sessionId) => call(IPC.browserPageList, { sessionId }),
    closeBrowserPage: (input) => call(IPC.browserPageClose, { input }),
    selectBrowserPage: (input) => call(IPC.browserPageSelect, { input }),
    navigateBrowser: (input) => call(IPC.browserNavigate, { input }),
    browserBack: (pageId) => call(IPC.browserBack, { pageId }),
    browserForward: (pageId) => call(IPC.browserForward, { pageId }),
    browserReload: (pageId) => call(IPC.browserReload, { pageId }),
    browserStop: (pageId) => call(IPC.browserStop, { pageId }),
    snapshotBrowser: (input) => call(IPC.browserSnapshot, { input }),
    clickBrowser: (input) => call(IPC.browserClick, { input }),
    clickBrowserCoordinates: (input) => call(IPC.browserClickCoordinates, { input }),
    fillBrowser: (input) => call(IPC.browserFill, { input }),
    typeBrowser: (input) => call(IPC.browserType, { input }),
    pressBrowser: (input) => call(IPC.browserPress, { input }),
    extractBrowser: (input) => call(IPC.browserExtract, { input }),
    saveBrowserExtraction: (input) => call(IPC.browserSaveExtraction, { input }),
    searchBrowserIndex: (input) => call(IPC.browserSearchIndex, { input }),
    screenshotBrowser: (input) => call(IPC.browserScreenshot, { input }),
    openInAgentBrowser: (target) => call(IPC.browserOpenInAgent, { target }),
    issueBrowserSecret: (input) => call(IPC.browserSecretIssue, { input }),
    writeArtifact: (input) => call(IPC.artifactWrite, { input }),
    revealArtifact: (input) => call(IPC.artifactReveal, { input }),
    openArtifactExternal: (input) => call(IPC.artifactOpenExternal, { input }),
    createProject: (input) => call(IPC.projectsCreate, { input }),
    renameProject: (input) => call(IPC.projectsRename, { input }),
    pinProject: (input) => call(IPC.projectsPin, { input }),
    reorderProjects: (input) => call(IPC.projectsReorder, { input }),
    archiveProject: (input) => call(IPC.projectsArchive, { input }),
    deleteProject: (input) => call(IPC.projectDelete, { input }),
    createConversation: (input) => call(IPC.conversationsCreate, { input }),
    continueConversationWithProvider: (input) => call(IPC.conversationsContinue, { input }),
    renameConversation: (input) => call(IPC.conversationsRename, { input }),
    archiveConversation: (input) => call(IPC.conversationsArchive, { input }),
    deleteConversation: (conversationId) => call(IPC.conversationsDelete, { conversationId }),
    listEvents: (conversationId) => call(IPC.conversationsEvents, { conversationId }),
    listProjectSessions: (projectId) => call(IPC.projectSessions, { projectId }),
    getConversationSession: (conversationId) => call(IPC.conversationsSession, { conversationId }),
    summarizeConversation: (input) => call(IPC.conversationsSummarize, { input }),
    setConversationClaudeModel: (input) => call(IPC.conversationsModel, { input }),
    listClaudeHistory: (input) => call(IPC.claudeHistoryList, { input }),
    readClaudeHistory: (input) => call(IPC.claudeHistoryRead, { input }),
    adoptClaudeHistory: (input) => call(IPC.claudeHistoryAdopt, { input }),
    sendMessage: (input) => call(IPC.messageSend, { input }),
    cancelMessage: (turnId) => call(IPC.messageCancel, { turnId }),
    runTerminalCommand: (input) => call(IPC.terminalCommand, { input }),
    resolveApproval: (input) => call(IPC.approvalResolve, { input }),
    resolveUserInput: (input) => call(IPC.userInputResolve, { input }),
    startCouncil: (input) => call(IPC.councilStart, { input }),
    cancelCouncil: (turnGroupId) => call(IPC.councilCancel, { turnGroupId }),
    refreshProviders: (input) => call(IPC.providersRefresh, { input }),
    createTerminal: (input) => call(IPC.terminalCreate, { input }),
    writeTerminal,
    transcribeVoice: async (input) => {
      try {
        const result = await call<unknown>(IPC.voiceTranscribe, {
          audioBase64: arrayBufferToBase64(input.audio),
          mimeType: input.mimeType,
          lang: input.lang,
        });
        const transcription = result as { text?: unknown; detectedLanguage?: unknown } | null;
        if (
          !transcription ||
          typeof transcription.text !== "string" ||
          (transcription.detectedLanguage !== undefined &&
            typeof transcription.detectedLanguage !== "string")
        ) {
          throw new Error("Invalid voice transcription response.");
        }
        return transcription as { text: string; detectedLanguage?: string };
      } catch (error: unknown) {
        const envelope = error as { error?: { message?: unknown } } | null;
        if (typeof envelope?.error?.message === "string") {
          throw new Error(envelope.error.message, { cause: error });
        }
        throw error;
      }
    },
    warmVoice: () => call(IPC.voiceWarmup),
    voiceDiag: (input) => call(IPC.voiceDiag, { input }),
    resizeTerminal: (input) => call(IPC.terminalResize, { input }),
    requestTerminalGeometry: (input) => call(IPC.terminalRequestGeometry, { input }),
    renameTerminal: (input) => call(IPC.terminalRename, { input }),
    setTerminalLabel: (input) => call(IPC.terminalSetLabel, { input }),
    markTerminalAgent: (input) => call(IPC.terminalMarkAgent, { input }),
    setTerminalNativeSessionId: (input) => call(IPC.terminalSetNativeSessionId, { input }),
    killTerminal: (input) => call(IPC.terminalKill, { input }),
    listTerminals: (projectId) => call(IPC.terminalList, { projectId }),
    getPtyState: (terminalId) => call(IPC.terminalPtyState, { terminalId }),
    setTerminalKeepalive: (input) => call(IPC.terminalKeepaliveSet, { input }),
    exportTerminalHandoff: (terminalId) => call(IPC.terminalExportHandoff, { terminalId }),
    requestReadAloud: (terminalId) => call(IPC.terminalReadAloud, { terminalId }),
    listTerminalKeepalives: () => call(IPC.terminalKeepaliveList),
    getLastCommand: (terminalId) => call(IPC.terminalLastCommand, { terminalId }),
    getAgentLauncherDir: () => call(IPC.agentLauncherDir),
    getTerminalDashboard: () => call(IPC.terminalDashboard),
    getTerminalWorkspace: (projectId) => call(IPC.terminalWorkspaceGet, { projectId }),
    getTerminalTranscript: (terminalId) => call(IPC.terminalTranscriptGet, { terminalId }),
    getTerminalSessionInfo: (terminalId) => call(IPC.terminalSessionInfoGet, { terminalId }),
    refreshTerminal: (terminalId) => call(IPC.terminalRefresh, { terminalId }),
    saveTerminalWorkspace: (input) => call(IPC.terminalWorkspaceSave, { input }),
    onEvent: (callback) => subscribe(IPC.event, callback),
    onTerminalData: (callback) => subscribe(IPC.terminalData, callback),
    onTerminalExit: (callback) => subscribe(IPC.terminalExit, callback),
    onTerminalListChanged: (callback) => subscribe(IPC.terminalListChanged, callback),
    onTerminalGeometryChanged: (callback) => subscribe(IPC.terminalGeometryChanged, callback),
    onTerminalCommand: (callback) => subscribe(IPC.terminalCommandFinished, callback),
    listAttention: () => call(IPC.attentionList),
    resolveAttention: (input) => call(IPC.attentionResolve, { input }),
    onPtyStateChanged: (callback) => subscribe(IPC.ptyStateChanged, callback),
    onAttentionChanged: (callback) => subscribe(IPC.attentionChanged, callback),
    getUsageSnapshot: () => call(IPC.usageGet),
    getSystemActivity: () => call(IPC.systemActivityGet),
    getAgentFileActivity: (input) => call(IPC.agentFileActivityGet, { input }),
    getDiskOverview: (input) => call(IPC.diskOverviewGet, { input }),
    getWorktreeRegistry: () => call(IPC.worktreeRegistryGet),
    onUsageChanged: (callback) => subscribe(IPC.usageChanged, callback),
    createAgentApiWorkflow: (input) => call(IPC.agentapiCreate, { input }),
    getAgentApiWorkflow: (id) => call(IPC.agentapiGet, { id }),
    resumeAgentApiWorkflow: (id) => call(IPC.agentapiResume, { id }),
    pauseAgentApiWorkflow: (id) => call(IPC.agentapiPause, { id }),
    cancelAgentApiWorkflow: (id) => call(IPC.agentapiCancel, { id }),
    getAgentApiWorldSnapshot: () => call(IPC.agentapiWorldSnapshot),
    onAgentApiWorldChanged: (callback) => subscribe(IPC.agentapiWorldChanged, callback),
    getAgentApiSemanticState: (terminalId) => call(IPC.agentapiSemanticState, { terminalId }),
    agentapiVoiceTurn: (input) => call(IPC.agentapiVoiceTurn, { input }),
    interruptAgentApiVoice: () => call(IPC.agentapiVoiceInterrupt),
    liveVoiceSession: (input) => call(IPC.liveVoiceSession, { input }),
    transcribeVoiceAgent: (input) => call(IPC.transcribeVoiceAgent, { input }),
    getDockLayout: () => call(IPC.dockGetLayout),
    openTile: (input) => call(IPC.dockOpenTile, { input }),
    closeTile: (input) => call(IPC.dockCloseTile, { input }),
    selectTile: (input) => call(IPC.dockSelectTile, { input }),
    setDockLayout: (input) => call(IPC.dockSetLayout, { input }),
    setExclusive: (input) => call(IPC.dockSetExclusive, { input }),
    reorderTile: (input) => call(IPC.dockReorderTile, { input }),
    onDockLayout: (callback) => subscribe(IPC.dockLayoutChanged, callback),
    onProfilesChanged: (callback) => subscribe(IPC.profilesChanged, callback),
    createWorktree: (input) => call(IPC.worktreeCreate, { input }),
    listWorktrees: (input) => call(IPC.worktreeList, { input }),
    getWorktree: (input) => call(IPC.worktreeGet, { input }),
    worktreeDiffSummary: (input) => call(IPC.worktreeDiffSummary, { input }),
    mergeWorktree: (input) => call(IPC.worktreeMerge, { input }),
    abortWorktree: (input) => call(IPC.worktreeAbort, { input }),
    cleanupWorktree: (input) => call(IPC.worktreeCleanup, { input }),
    bindWorktreeSession: (input) => call(IPC.worktreeBindSession, { input }),
    resumeWorktree: (input) => call(IPC.worktreeResume, { input }),
    listCheckpoints: (input) => call(IPC.checkpointList, { input }),
    getCheckpoint: (input) => call(IPC.checkpointGet, { input }),
    checkpointDiff: (input) => call(IPC.checkpointDiff, { input }),
    checkpointRestorePreview: (input) => call(IPC.checkpointRestorePreview, { input }),
    restoreCheckpoint: (input) => call(IPC.checkpointRestore, { input }),
    restoreCheckpointHunk: (input) => call(IPC.checkpointRestoreHunk, { input }),
    undoCheckpoint: (input) => call(IPC.checkpointUndo, { input }),
    redoCheckpoint: (input) => call(IPC.checkpointRedo, { input }),
    createExplicitCheckpoint: (input) => call(IPC.checkpointCreateExplicit, { input }),
  };

  return api;
}

function arrayBufferToBase64(buffer: ArrayBuffer): string {
  const bytes = new Uint8Array(buffer);
  let binary = "";
  const chunkSize = 0x8000;
  for (let offset = 0; offset < bytes.length; offset += chunkSize) {
    binary += String.fromCharCode(...bytes.subarray(offset, offset + chunkSize));
  }
  return btoa(binary);
}

function parseArtifactPreview(value: unknown): ArtifactPreview {
  if (!value || typeof value !== "object") throw new Error("Invalid artifact preview response.");
  const preview = value as Record<string, unknown>;
  const kinds = ["image", "video", "pdf", "markdown", "html", "code", "text", "spreadsheet", "presentation", "browser", "unsupported"];
  if (
    !kinds.includes(String(preview.kind)) ||
    typeof preview.mimeType !== "string" ||
    typeof preview.path !== "string" ||
    typeof preview.size !== "number" ||
    preview.size < 0
  ) throw new Error("Invalid artifact preview response.");
  const binary = preview.kind === "image" || preview.kind === "video" || preview.kind === "pdf";
  const office = preview.kind === "spreadsheet" || preview.kind === "presentation";
  if (binary && typeof preview.dataUrl !== "string") {
    throw new Error("Artifact preview content is missing.");
  }
  if (!binary && !office && preview.kind !== "browser" && preview.kind !== "unsupported" && typeof preview.text !== "string") {
    throw new Error("Artifact preview content is missing.");
  }
  if (preview.kind === "spreadsheet" && typeof preview.workbookToken !== "string") throw new Error("Spreadsheet preview token is missing.");
  if (preview.kind === "presentation" && typeof preview.presentationToken !== "string") throw new Error("Presentation preview token is missing.");
  if (preview.kind === "browser" && typeof preview.url !== "string") throw new Error("Browser artifact URL is missing.");
  return preview as ArtifactPreview;
}

function parseWorkbook(value: unknown): SpreadsheetModel {
  if (!value || typeof value !== "object" || !Array.isArray((value as { sheets?: unknown }).sheets)) throw new Error("Invalid workbook preview response.");
  return value as SpreadsheetModel;
}

function parsePresentation(value: unknown): PresentationModel {
  if (!value || typeof value !== "object" || !Array.isArray((value as { slides?: unknown }).slides)) throw new Error("Invalid presentation preview response.");
  return value as PresentationModel;
}
