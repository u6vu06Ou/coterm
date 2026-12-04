import { useEffect, useRef } from "react";
import { useI18n } from "../i18n";
import { selectRemoteTerminal, useRemoteStore } from "./store";

export interface RemoteTabSummaries {
  [terminalKey: string]: { summary: string | null } | undefined;
}

export function RemoteTabStrip({ summaries, onSelect }: {
  summaries: RemoteTabSummaries;
  /** Mobile also closes its PTY drawer after the shared selection action. */
  onSelect?: (key: string) => void;
}): React.JSX.Element | null {
  const { t } = useI18n();
  const tabs = useRemoteStore((state) => state.tabs);
  const selectedKey = useRemoteStore((state) => state.selectedKey);
  const trayRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    trayRef.current?.querySelector(".remote-terminal-tab.active")?.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [selectedKey, tabs.length]);

  if (tabs.length === 0) return null;
  return (
    <div ref={trayRef} className="topbar-switcher remote-terminal-tabs" role="group" aria-label={t("remote.tabs.aria")}>
      {tabs.map((tab) => {
        const active = tab.key === selectedKey;
        const title = `${tab.machineName} · ${tab.desktop ? `${t("remote.terminal.desktop")} · ` : ""}${summaries[tab.key]?.summary || tab.title}`;
        return (
          <div
            key={tab.key}
            className={`remote-terminal-tab${active ? " active" : ""}`}
            data-state={tab.state}
            style={{ "--remote-machine-color": tab.color } as React.CSSProperties}
          >
            <button
              data-action-id="remote.terminal.select"
              type="button"
              className="topbar-switcher-btn topbar-tab remote-terminal-select"
              title={title}
              aria-label={title}
              aria-pressed={active}
              onClick={() => {
                selectRemoteTerminal(tab.key);
                onSelect?.(tab.key);
              }}
            >
              <span className="remote-tab-machine">{tab.machineName}{tab.desktop ? ` · ${t("remote.terminal.desktop")}` : ""}</span>
              <span className="topbar-tab-cwd">{summaries[tab.key]?.summary || tab.title}</span>
              {tab.state === "detached" && <span className="remote-tab-link-state" aria-label={t("remote.terminal.reconnecting")}>↻</span>}
            </button>
          </div>
        );
      })}
    </div>
  );
}
