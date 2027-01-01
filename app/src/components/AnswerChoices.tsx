import { Monitor, KeyRound, Blocks } from "lucide-react";
import { M1_COPY, M2_COPY } from "../lib/desktop";
import { M3_COPY } from "../AiApps";
import type { AppState } from "../hooks/useApp";

export function AnswerChoices({ state }: { state: AppState }) {
  const {
    models,
    chooserVisible,
    offered,
    buttonStyle,
    choosePath,
    transferBusy,
    installing,
    addAnswerModel,
    cloud,
    keyBusy,
    openSetup,
    claudeDisclosure,
    appClients,
    startClaude,
  } = state;
  if (!chooserVisible || !models) return null;
  return (
    <aside className="chooser stack" aria-label={M2_COPY.chooser}>
      <h2>{M2_COPY.chooser}</h2>
      <div className="choices">
        <div className="choice stack">
          <h3>
            <Monitor />
            {M2_COPY.local}
          </h3>
          {offered && <p>{M1_COPY.answerOffer(offered)}</p>}
          {models.answer?.state === "ready" ? (
            <button id="chooser-local" className={buttonStyle} onClick={() => void choosePath("local")}>
              {M2_COPY.useLocal}
            </button>
          ) : (
            <button className={buttonStyle} disabled={transferBusy || installing} onClick={addAnswerModel}>
              {M1_COPY.add}
            </button>
          )}
        </div>
        <div className="choice stack">
          <h3>
            <KeyRound />
            {M2_COPY.api}
          </h3>
          <p>{M2_COPY.apiDescription}</p>
          <p>{M2_COPY.chatgpt}</p>
          <p>{M2_COPY.search}</p>
          <button
            id="chooser-api"
            className={buttonStyle}
            disabled={keyBusy || installing}
            onClick={() =>
              cloud?.api_key.enabled && cloud.consent_current
                ? void choosePath("api_key")
                : void openSetup(cloud?.api_key.provider ?? "anthropic")
            }
          >
            {cloud?.api_key.enabled ? M2_COPY.useApi : M2_COPY.setUp}
          </button>
        </div>
        <div className="choice stack">
          <h3>
            <Blocks />
            {M3_COPY.third}
          </h3>
          <p>{M3_COPY.description}</p>
          {!claudeDisclosure && !(appClients ?? []).some((c) => !c.revoked && c.app === "claude_desktop") && (
            <button className={buttonStyle} id="chooser-claude" onClick={startClaude}>
              Connect Claude Desktop
            </button>
          )}
        </div>
      </div>
    </aside>
  );
}
