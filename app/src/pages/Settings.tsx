import { Database, KeyRound, Monitor, RefreshCw, Info, HardDrive, FolderOpen, Download } from "lucide-react";
import { version } from "../../package.json";
import { repositoryLicenceName } from "../licence";
import { M3_COPY } from "../AiApps";
import { M1_COPY, M2_COPY, providerName, readableFolder, size, type Provider } from "../lib/desktop";
import type { AiControl } from "../lib/native";
import type { AppState } from "../hooks/useApp";
import { AnswerChoices } from "../components/AnswerChoices";
import { Dialog } from "../components/ui/Dialog";
import { Progress } from "../components/ui/Progress";
import { Tabs, tabs, tabIds } from "../components/ui/Tabs";

function Answers({ state }: { state: AppState }) {
  const {
    models,
    cloud,
    answerRunning,
    choosePath,
    buttonStyle,
    keyBusy,
    stopping,
    installing,
    openSetup,
    cloudAction,
    chooserVisible,
    setup,
    provider,
    disclosure,
    confirmed,
    confirmKey,
    key,
    setKey,
    saveKey,
    closeSetup,
    cloudMessage,
  } = state;
  return (
    <section id="answers" className="card stack" aria-label="Answers">
      <h2>
        <Monitor />
        Answers
      </h2>
      <AnswerChoices state={state} />
      {!models?.ready && <p>{models ? M1_COPY.searchNeeded : "Checking models…"}</p>}
      {cloud?.default === "local" && <p>{M2_COPY.answered.local}</p>}
      {cloud?.api_key.enabled && models?.answer?.state === "ready" && (
        <label>
          {M2_COPY.choose}
          <select
            id="answer-path"
            aria-label={M2_COPY.choose}
            value={cloud.default ?? ""}
            disabled={answerRunning}
            onChange={(event) => void choosePath(event.target.value as "local" | "api_key")}
          >
            <option value="" disabled>
              {M2_COPY.choose}
            </option>
            <option value="local">{M2_COPY.local}</option>
            <option value="api_key">{M2_COPY.api}</option>
          </select>
        </label>
      )}
      {models?.ready && (
        <aside className="stack" aria-label={M2_COPY.settings}>
          <h2>
            <KeyRound />
            {M2_COPY.settings}
          </h2>
          {cloud?.api_key.provider ? (
            <>
              <p id="provider-summary" tabIndex={-1}>
                {providerName(cloud.api_key.provider)}
                {cloud.api_key.key_last4 ? ` · ${M2_COPY.last4(cloud.api_key.key_last4)}` : ""}
              </p>
              <div className="actions">
                <button
                  id="api-setup"
                  className={buttonStyle}
                  disabled={keyBusy || stopping || installing || cloud.stop_failed}
                  onClick={() => void openSetup(cloud.api_key.provider!)}
                >
                  {!cloud.consent_current
                    ? M2_COPY.review
                    : cloud.api_key.key_present
                      ? M2_COPY.replace
                      : cloud.api_key.enabled
                        ? M2_COPY.addKey(providerName(cloud.api_key.provider))
                        : M2_COPY.again(providerName(cloud.api_key.provider))}
                </button>
                {cloud.api_key.enabled && (
                  <button
                    className={buttonStyle}
                    disabled={stopping}
                    onClick={() => void cloudAction("api_key_stop")}
                  >
                    {M2_COPY.stop(providerName(cloud.api_key.provider))}
                  </button>
                )}
                <button
                  id="api-change"
                  className={buttonStyle}
                  disabled={keyBusy || stopping || installing || cloud.stop_failed}
                  onClick={() =>
                    void openSetup(cloud.api_key.provider === "anthropic" ? "openai" : "anthropic")
                  }
                >
                  {M2_COPY.change}
                </button>
              </div>
            </>
          ) : (
            <>
              <p id="provider-summary" tabIndex={-1}>
                {M2_COPY.setup}
              </p>
              {!chooserVisible && (
                <button
                  className={buttonStyle}
                  disabled={keyBusy || installing || cloud?.stop_failed}
                  id="api-setup"
                  onClick={() => void openSetup()}
                >
                  {M2_COPY.setUp}
                </button>
              )}
            </>
          )}
          {setup && (
            <Dialog label={M2_COPY.setup} onCancel={() => void closeSetup()}>
              <h2>{M2_COPY.settings}</h2>
              <label>
                {M2_COPY.provider}
                <select
                  id="provider"
                  aria-label={M2_COPY.provider}
                  value={provider}
                  disabled={keyBusy}
                  onChange={(event) => void openSetup(event.target.value as Provider)}
                >
                  <option value="anthropic">Anthropic</option>
                  <option value="openai">OpenAI</option>
                </select>
              </label>
              <div className="actions setup-fields">
                {cloudMessage && <p role="status">{cloudMessage}</p>}
                {!confirmed ? (
                  <>
                    {disclosure?.strings
                      .slice(0, 4)
                      .map((line, index) =>
                        index === 0 ? <h2 key={line}>{line}</h2> : <p key={line}>{line}</p>,
                      )}
                    {cloud?.api_key.provider && cloud.api_key.provider !== provider && (
                      <p>{M2_COPY.changeNote(providerName(cloud.api_key.provider))}</p>
                    )}
                    <button
                      className="button primary"
                      disabled={!disclosure || keyBusy}
                      onClick={() => void confirmKey()}
                    >
                      {disclosure?.strings[4]}
                    </button>
                  </>
                ) : (
                  <>
                    <label>
                      {M2_COPY.key}
                      <input
                        id="api-key"
                        className="bg-white text-slate-950 p-2 w-full"
                        type="password"
                        autoComplete="off"
                        value={key}
                        disabled={keyBusy}
                        onChange={(event) => setKey(event.target.value)}
                      />
                    </label>
                    {cloud?.api_key.key_present && <p>{M2_COPY.replaceNote}</p>}
                    <button
                      className="button primary"
                      disabled={keyBusy || !key.trim()}
                      onClick={() => void saveKey()}
                    >
                      {keyBusy ? M2_COPY.checking : M2_COPY.save}
                    </button>
                  </>
                )}
                <button className={buttonStyle} onClick={() => void closeSetup()}>
                  {M2_COPY.cancel}
                </button>
              </div>
            </Dialog>
          )}
          {cloud?.stop_failed && <p>{M2_COPY.restart}</p>}
          {stopping && <p role="status">{M2_COPY.stopping}</p>}
          {!setup && cloudMessage && <p role="status">{cloudMessage}</p>}
          {cloud?.cleanup_pending && cloud.message && cloud.message !== cloudMessage && (
            <p role="status">{cloud.message}</p>
          )}
          {cloud?.cleanup_pending && (
            <button className={buttonStyle} onClick={() => void cloudAction("api_key_cleanup_retry")}>
              {M2_COPY.retry}
            </button>
          )}
        </aside>
      )}
    </section>
  );
}

function Models({ state }: { state: AppState }) {
  const {
    models,
    importResults,
    modelError,
    downloadStates,
    buttonStyle,
    transferBusy,
    installing,
    acquireModels,
    importModels,
    showImport,
    importFolder,
    setImportFolder,
    modelPicker,
    modelBusy,
    cancelModels,
    modelProgress,
    retry,
    setAnswerOffers,
    setShowSmaller,
    askState,
    answerOffers,
    manageAnswer,
    setDeleteFile,
    modelMessage,
    modelMeter,
  } = state;
  const importFields = (
    <>
      {modelPicker.message && (
        <p aria-live="polite" className="picker-message">
          {modelPicker.message}
        </p>
      )}
      {modelPicker.fallback ? (
        <details open>
          <summary>Enter a path instead</summary>
          <label>
            Model folder{" "}
            <input
              id="model-folder"
              className="bg-white text-slate-950 p-2 w-full"
              placeholder="Absolute path to the model folder"
              value={importFolder}
              onChange={(event) => setImportFolder(event.target.value)}
            />
          </label>
        </details>
      ) : (
        <>
          {importFolder && (
            <p>
              <strong>{readableFolder(importFolder).name}</strong>
              <br />
              <small>{readableFolder(importFolder).path}</small>
            </p>
          )}
          <button
            id="model-picker"
            className="button"
            disabled={transferBusy || installing || modelPicker.busy}
            onClick={importModels}
          >
            <FolderOpen />
            Choose Folder…
          </button>
        </>
      )}
      <button
        className="button primary"
        disabled={transferBusy || installing || modelPicker.busy || !importFolder.trim()}
        onClick={() => void acquireModels("import")}
      >
        Import models
      </button>
    </>
  );
  return (
    <section id="models" className="card stack" aria-label="Models">
      <h2>
        <Database />
        Models
      </h2>
      <p>Install the search model to index and search locally. Add an answer model for offline answers.</p>
      {state.cloud?.default === "local" && <p>{M2_COPY.answered.local}</p>}
      {models?.answer?.state === "ready" && state.cloud?.default !== "local" && (
        <button className="button" disabled={state.answerRunning || installing} onClick={() => void state.choosePath("local")}>
          {M2_COPY.useLocal}
        </button>
      )}
      {models?.ready && models.search && (
        <p>
          {M1_COPY.searchModel(models.search.pin.size)} · {models.search.pin.name} ·{" "}
          {models.search.pin.license} · Verified
        </p>
      )}
      {(!models?.ready || importResults.length > 0) && (
        <aside className="actions setup-fields">
          {!models && !modelError ? (
            <p>Checking models…</p>
          ) : (
            <>
              <ul>
                {(models?.search ? [models.search.pin] : models?.files.slice(0, 1))?.map((file) => (
                  <li key={file.file} className="mb-3">
                    <p>
                      {M1_COPY.searchModel(file.size)} · {file.name} · {file.license} ·{" "}
                      {downloadStates[file.file] ??
                        (file.verified ||
                        (file.sha256 === models?.search?.pin.sha256 && models?.search?.verified)
                          ? "Verified"
                          : "Needed")}
                    </p>
                    <span className="muted">{file.source}</span>
                  </li>
                ))}
              </ul>
              <button
                className="button primary"
                disabled={transferBusy || installing || !models}
                onClick={() => void acquireModels("download")}
              >
                <Download />
                {M1_COPY.downloadSearch(models?.files[0]?.size ?? 0)}
              </button>
              {!models?.ready && !showImport && (
                <button className={buttonStyle} disabled={transferBusy || installing} onClick={importModels}>
                  Import from a folder
                </button>
              )}
              {showImport && !models?.ready && <>{importFields}</>}
              {modelBusy && !models?.ready && (
                <button id="search-model-cancel" className={buttonStyle} onClick={() => void cancelModels()}>
                  Cancel
                </button>
              )}
              <div id="model-feedback" tabIndex={-1} aria-live="polite">
                {modelMeter && (
                  <Progress value={modelMeter.downloaded} total={modelMeter.total} label="Model download" />
                )}
                {modelProgress && <p>{modelProgress}</p>}
                {importResults.map((result) => (
                  <p key={result.file}>
                    {result.file}: {result.result}
                  </p>
                ))}
              </div>
              {(modelError || (importResults.length > 0 && !models?.ready)) && (
                <button
                  className={buttonStyle}
                  disabled={transferBusy || installing}
                  onClick={() => void acquireModels(retry)}
                >
                  Retry
                </button>
              )}
            </>
          )}
        </aside>
      )}
      {models?.ready && (
        <aside className="stack" aria-label={M1_COPY.settings}>
          <h2>
            <HardDrive />
            {M1_COPY.settings}
          </h2>
          {models.answer?.state === "ready" &&
            models.answer.pin &&
            !answerOffers?.some((t) => t.pin.sha256 === models.answer?.pin?.sha256) && (
              <div className="model-row">
                <p>{models.answer.pin.name}</p>
                <button className={buttonStyle} disabled>
                  {M1_COPY.inUse}
                </button>
              </div>
            )}
          {models.answer?.pin && (
            <>
              {(models.answer.state !== "ready" ||
                answerOffers?.some((t) => t.pin.sha256 === models.answer?.pin?.sha256)) && (
                <p>{models.answer.pin.name}</p>
              )}
              <div className="actions">
                <button
                  className={buttonStyle}
                  disabled={transferBusy || installing}
                  onClick={() => {
                    setAnswerOffers(undefined);
                    setShowSmaller((value) => !value);
                  }}
                >
                  {M1_COPY.smaller}
                </button>
                <button
                  className={buttonStyle}
                  disabled={transferBusy || installing}
                  onClick={() => void manageAnswer("answer_turn_off")}
                >
                  {M1_COPY.turnOff}
                </button>
              </div>
            </>
          )}
          {models.answer?.state === "none" && !answerOffers?.length && state.offered && (
            <button className="button" disabled={transferBusy || installing} onClick={state.addAnswerModel}>
              {M1_COPY.add}
            </button>
          )}
          {models.answer?.state === "checking" && <p>{M1_COPY.checking}</p>}
          {(["missing", "failed"].includes(models.answer?.state ?? "") || askState === "failed") && (
            <p>{M1_COPY.failed}</p>
          )}

          {answerOffers && answerOffers.length > 0 && (
            <>
              <h3>{M1_COPY.getAnswers}</h3>
              <p>{M1_COPY.onComputer}</p>
              {answerOffers.map((tier) => (
                <div className="choice stack" key={tier.tier_index} data-answer-tier={tier.tier_index}>
                  <p>{tier.pin.name}</p>
                  <p>{M1_COPY.answerOffer(tier)}</p>
                  <p>{M1_COPY.diskNeeded(tier.pin.size)}</p>
                  <p>{M1_COPY.privacy}</p>
                  <button
                    className="button primary"
                    disabled={
                      transferBusy ||
                      installing ||
                      (models.answer?.state === "ready" && tier.pin.sha256 === models.answer.pin?.sha256)
                    }
                    onClick={() =>
                      void manageAnswer(models.answer?.pin ? "answer_switch" : "answer_add", {
                        tierIndex: tier.tier_index,
                      })
                    }
                  >
                    {models.answer?.state === "ready" && tier.pin.sha256 === models.answer.pin?.sha256
                      ? M1_COPY.inUse
                      : models.files.some(
                            (f) =>
                              f.sha256 === tier.pin.sha256 &&
                              f.verified &&
                              (f.installed_bytes ?? 0) >= tier.pin.size,
                          )
                        ? M1_COPY.switch(tier.pin.name)
                        : `${M1_COPY.add} · ${size(tier.pin.size)}`}
                  </button>
                </div>
              ))}
            </>
          )}
          {models.answer?.pin?.name === "qwen3.6-35b-a3b" &&
            (models.ram_bytes ?? 0) >= 32 * 2 ** 30 &&
            (models.ram_bytes ?? 0) < 64 * 2 ** 30 && <p>{M1_COPY.warning(models.ram_bytes ?? 0)}</p>}
          {models.target && (
            <div aria-live="polite">
              <p>
                {models.target.pin.name} ·{" "}
                {models.target.state === "verified"
                  ? M1_COPY.switching
                  : M1_COPY.targetState[models.target.state as keyof typeof M1_COPY.targetState]}
              </p>
              {models.target.progress?.total && (
                <Progress
                  value={models.target.progress.downloaded}
                  total={models.target.progress.total}
                  label="Answer model download"
                />
              )}
              {models.target.progress?.total && (
                <p>
                  {size(models.target.progress.downloaded ?? 0)} / {size(models.target.progress.total)}
                </p>
              )}
            </div>
          )}
          {transferBusy && (
            <button className={buttonStyle} onClick={() => void cancelModels()}>
              {M1_COPY.cancel}
            </button>
          )}
          {models.files
            .filter(
              (file) =>
                file.sha256 !== models.search?.pin.sha256 &&
                file.sha256 !== models.answer?.pin?.sha256 &&
                (file.installed_bytes ?? 0) + (file.partial_bytes ?? 0) > 0,
            )
            .map((file) => (
              <div key={file.sha256}>
                <span>
                  {file.name} · {size((file.installed_bytes ?? 0) + (file.partial_bytes ?? 0))}
                </span>
                <button
                  className={buttonStyle}
                  disabled={transferBusy || installing}
                  onClick={() => setDeleteFile(file)}
                >
                  {M1_COPY.delete}
                </button>
              </div>
            ))}
          {showImport && importResults.length === 0 && <>{importFields}</>}
          {!showImport && (
            <button className={buttonStyle} disabled={transferBusy || installing} onClick={importModels}>
              Import from a folder
            </button>
          )}
        </aside>
      )}

      {modelError && (
        <p aria-live="polite" className="picker-message">
          {modelError}
        </p>
      )}
      {modelMessage && <p>{modelMessage}</p>}
    </section>
  );
}

function About({ state }: { state: AppState }) {
  const {
    thirdPartyNotices,
    aboutError,
    openAbout,
    buttonStyle,
    installing,
    cloud,
    running,
    modelBusy,
    selfTestRunning,
    runSelfTest,
    selfTestError,
    result,
    listingReason,
    listingPreview,
    navigate,
  } = state;
  return (
    <div className="stack">
      <section className="card stack" aria-label="About">
        <h2>
          <Info />
          About
        </h2>
        <p>
          vectorAIz <span>by ai.market</span>
        </p>
        <p>Version {version}</p>
        <p>{repositoryLicenceName}</p>
        <a
          href="https://ai.market/vectoraiz"
          onClick={(event) => {
            event.preventDefault();
            void openAbout("open_product_page");
          }}
        >
          https://ai.market/vectoraiz
        </a>
        <button
          className={buttonStyle}
          disabled={installing}
          onClick={() => void openAbout("third_party_notices")}
        >
          Third-party notices
        </button>
        {thirdPartyNotices !== undefined && (
          <pre tabIndex={0} aria-label="Third-party notices">
            {thirdPartyNotices}
          </pre>
        )}
        {aboutError && <p role="alert">{aboutError}</p>}
      </section>
      <section className="card stack" aria-label="Listing availability">
        <h2>Listing availability</h2>
        <p aria-live="polite">{listingReason}</p>
        <p>Local indexing, search and answers remain available.</p>
        {listingPreview && (
          <button className="button" onClick={() => navigate("Published Data")}>
            Open Published Data
          </button>
        )}
      </section>
      <details className="card stack">
        <summary>Network activity and diagnostics</summary>
        <aside className="stack" aria-label={M2_COPY.network}>
          <h2>{M2_COPY.network}</h2>
          <p>{M2_COPY.downloads}</p>
          <p>{M2_COPY.updates}</p>
          {cloud?.api_key.provider && (
            <p>
              {M2_COPY.destinations[cloud.api_key.provider]} ·{" "}
              {cloud.api_key.enabled && cloud.consent_current ? M2_COPY.on : M2_COPY.off}
            </p>
          )}
          <p>{M2_COPY.proxy}</p>
          <p>{M3_COPY.network}</p>
        </aside>

        <button className={buttonStyle} disabled={running || installing || modelBusy} onClick={runSelfTest}>
          {selfTestRunning ? "Running…" : "Run self-test"}
        </button>
        {selfTestError && <p>{selfTestError}</p>}
        <div role="status" aria-live="polite">
          {result && <pre>{JSON.stringify(result, null, 2)}</pre>}
        </div>
      </details>
    </div>
  );
}

function Connections({ state, control }: { state: AppState; control?: AiControl }) {
  return (
    <>
      <section className="card stack" aria-label="Connections">
        <h2>ai.market</h2>
        <p>{state.listingReason}</p>
        <button className="button" onClick={() => state.navigate("Published Data")}>Open Published Data</button>
        <h3>AI control</h3>
        <p>{control?.agent_name ? `Controlled by ${control.agent_name}` : control?.pending_request
          ? "Waiting for your approval" : control?.enabled ? "Waiting for an AI to connect" : "Disconnected"}</p>
        <button className="button" onClick={() => state.navigate("Connect to My AI")}>Connect to My AI</button>
        <h3>File permissions</h3>
        <p>Allow access to your chosen files and folders in System Settings → Privacy &amp; Security → Files and Folders.</p>
        <h3>Offline runtime</h3>
        <p>{state.models?.ready ? "Local search model ready" : state.modelError || (state.models ? M1_COPY.searchNeeded : "Checking models…")}</p>
        <p>{state.models?.answer?.state === "ready" ? "Local answer model ready" : "Local answers need an installed answer model."}</p>
      </section>
      <Answers state={state} />
    </>
  );
}

export function Settings({ state, control }: { state: AppState; control?: AiControl }) {
  const { tab, setTab, checking, installing, checkForUpdates, updateMessage } = state;
  return (
    <section className="view stack settings" aria-label="Settings">
      <Tabs active={tab} select={setTab} disabled={installing} />
      {tabs.map((name) => (
        <div
          key={name}
          role="tabpanel"
          className="stack"
          id={`panel-${tabIds[name]}`}
          aria-labelledby={`tab-${tabIds[name]}`}
          hidden={name !== tab}
        >
          {name === tab && (
            <>
              {tab === "Prerequisites & Connections" && <Connections state={state} control={control} />}
              {tab === "Install Models" && <Models state={state} />}
              {tab === "General & About" && (
                <section className="card stack" aria-label="Updates">
                  <h2>
                    <RefreshCw />
                    Updates
                  </h2>
                  <p>Version {version}</p>
                  <button
                    className="button primary"
                    disabled={checking || installing}
                    onClick={() => void checkForUpdates()}
                  >
                    Check for updates
                  </button>
                  {updateMessage && <p>{updateMessage}</p>}
                </section>
              )}
              {tab === "General & About" && <About state={state} />}
            </>
          )}
        </div>
      ))}
    </section>
  );
}
