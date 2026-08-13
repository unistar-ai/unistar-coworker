import { useStore } from "../../store/wsStore";
import { useChatUiStore } from "../../store/chatUiStore";
import { apiPost } from "../../lib/api";

export default function ConfigTab() {
  const configPath = useStore((s) => s.config_path);
  const llmModel = useStore((s) => s.llm_model);
  const llmProfile = useStore((s) => s.llm_profile);
  const llmProfiles = useStore((s) => s.llm_profile_options);
  const chatBusy = useStore((s) => s.chat_busy);
  const engineBusy = useStore((s) => s.engine_busy);
  const llmOk = useStore((s) => s.llm_ok);
  const llmLatency = useStore((s) => s.llm_latency_ms);
  const mcpServers = useStore((s) => s.mcp_servers);
  const appVersion = useStore((s) => s.app_version);
  const upgradeAvailable = useStore((s) => s.upgrade_available);
  const latestRelease = useStore((s) => s.latest_release);
  const releaseUrl = useStore((s) => s.release_url);
  const enterToSend = useChatUiStore((s) => s.enterToSend);
  const toggleEnterToSend = useChatUiStore((s) => s.toggleEnterToSend);

  const profileBusy = chatBusy || engineBusy;
  const activeProfile = llmProfile ?? "";

  const onProfileChange = (profile: string) => {
    if (!profile || profile === activeProfile || profileBusy) return;
    void apiPost("/api/config/llm-profile", { profile });
  };

  return (
    <div className="config-page">
      <div className="config-section">
        <div className="config-section-title">Config path</div>
        <code className="config-mono">{configPath || "(unknown)"}</code>
        <p className="config-muted config-llm-hint">
          Active <code className="config-mono">coworker.yaml</code> for this workdir.
        </p>
      </div>

      <div className="config-section">
        <div className="config-section-title">LLM</div>
        {llmProfiles.length > 0 ? (
          <>
            <label className="config-llm-picker">
              <span className="config-muted">Profile</span>
              <select
                className="config-llm-select"
                value={activeProfile}
                disabled={profileBusy}
                onChange={(e) => onProfileChange(e.target.value)}
                title={
                  profileBusy
                    ? "Wait for chat or a background task to finish before switching"
                    : "Switch LLM preset"
                }
              >
                {llmProfiles.map((p) => (
                  <option key={p.id} value={p.id}>
                    {p.id} — {p.model}
                  </option>
                ))}
              </select>
            </label>
            {profileBusy && (
              <div className="config-muted config-llm-hint">
                Switching disabled while agent is busy.
              </div>
            )}
          </>
        ) : (
          <div className="config-muted config-llm-hint">
            Add named endpoints under <code>llm</code> in coworker.yaml to enable quick
            switching.
          </div>
        )}
        <code className="config-mono config-llm-model">{llmModel || "(unset)"}</code>
      </div>

      <div className="config-section">
        <div className="config-section-title">Connectivity</div>
        <ProbeRow label="LLM" ok={llmOk} latency={llmLatency} />
        <button
          type="button"
          className="btn btn-primary config-reprobe-btn"
          onClick={() => void apiPost("/api/config/probe")}
        >
          Re-probe
        </button>
      </div>

      <div className="config-section">
        <div className="config-section-title">MCP servers</div>
        {mcpServers.length === 0 ? (
          <div className="config-muted">none configured</div>
        ) : (
          <div>
            {mcpServers.map((s) => (
              <div key={s.id} className="config-mcp-card">
                <div className="ctx-chip-row">
                  <span className={`config-probe-dot ${s.connected ? "ok" : "dead"}`} />
                  <span className="config-mono">{s.id}</span>
                  {s.tool_count > 0 && (
                    <span className="config-muted">{s.tool_count} tools</span>
                  )}
                  {s.last_rpc_ms != null && (
                    <span className="config-muted">{s.last_rpc_ms}ms</span>
                  )}
                </div>
                {s.last_error && <div className="config-mcp-error">{s.last_error}</div>}
              </div>
            ))}
          </div>
        )}
      </div>

      <div className="config-section">
        <div className="config-section-title">About</div>
        <div className="config-muted">
          Version <code className="config-mono">{appVersion || "…"}</code>
        </div>
        {upgradeAvailable && (
          <div className="config-upgrade-banner config-muted">
            Update available:{" "}
            <a href={releaseUrl ?? "#"} target="_blank" rel="noreferrer">
              {latestRelease ?? "latest"}
            </a>
          </div>
        )}
        <div className="config-muted config-llm-hint">
          Help:{" "}
          <a
            href="https://github.com/unistar-ai/unistar-coworker/blob/main/docs/troubleshooting.md"
            target="_blank"
            rel="noreferrer"
          >
            troubleshooting
          </a>
          {" · "}
          <code className="config-mono">unistar-coworker doctor --bundle</code>
        </div>
      </div>

        <div className="config-section">
        <div className="config-section-title">Keyboard shortcuts</div>
        <div className="config-shortcuts">
          <ShortcutRow keys={["Ctrl/⌘", "1–4"]} desc="Switch to tab 1–4" />
          <ShortcutRow keys={["Ctrl/⌘", "K"]} desc="Open command palette" />
          <ShortcutRow
            keys={enterToSend ? ["Enter"] : ["Shift", "Enter"]}
            desc={enterToSend ? "Send chat message" : "Send chat message"}
          />
          <ShortcutRow
            keys={enterToSend ? ["Shift", "Enter"] : ["Enter"]}
            desc="Insert newline in chat input"
          />
          <ShortcutRow keys={["Esc"]} desc="Cancel generation / close dialog / context drawer" />
          <div className="config-option-row">
            <label className="config-toggle">
              <input
                type="checkbox"
                checked={enterToSend}
                onChange={toggleEnterToSend}
              />
              <span>Enter 发送（Shift+Enter 换行）— matches the TUI</span>
            </label>
          </div>
        </div>
      </div>
    </div>
  );
}

function ShortcutRow({ keys, desc }: { keys: string[]; desc: string }) {
  return (
    <div className="config-shortcut-row">
      <span className="config-shortcut-keys">
        {keys.map((k, i) => (
          <kbd key={i} className="kbd">
            {k}
          </kbd>
        ))}
      </span>
      <span className="config-shortcut-desc">{desc}</span>
    </div>
  );
}

function ProbeRow({
  label,
  ok,
  latency,
  optional = false,
  optionalHint,
}: {
  label: string;
  ok: boolean;
  latency: number | null;
  optional?: boolean;
  optionalHint?: string;
}) {
  const status = ok
    ? latency != null
      ? `${latency}ms`
      : "ok"
    : optional
      ? "not configured"
      : "offline";
  const dotClass = ok ? "ok" : optional ? "optional" : "dead";
  return (
    <div className="config-probe-row">
      <span className={`config-probe-dot ${dotClass}`} />
      <span className="config-probe-label">{label}</span>
      <span className={`config-probe-status${ok ? " ok" : optional ? " optional" : ""}`}>
        {status}
      </span>
      {!ok && optional && optionalHint ? (
        <span className="config-muted config-probe-hint">{optionalHint}</span>
      ) : null}
    </div>
  );
}
