import { useEffect, useState } from "react";
import { aiControlDisconnect, aiControlRespond, aiControlStatus, onAiControl, type AiControl } from "./lib/native";
import {
  Database,
  Search,
  ShieldCheck,
  Blocks,
  Store,
  Settings as SettingsIcon,
  ChevronLeft,
  ChevronRight,
  CircleCheck,
  Download,
  LoaderCircle,
  RefreshCw,
  FolderSync,
  Trash2,
} from "lucide-react";
import { version } from "../package.json";
import { ListingDatasets } from "./components/ListingDatasets";
import { ListingReview } from "./components/ListingReview";
import { PiiStudio } from "./pages/PiiStudio";
import { EstateInventory } from "./components/EstateInventory";
import { Dialog } from "./components/ui/Dialog";
import { Progress } from "./components/ui/Progress";
import { useApp, type AppState } from "./hooks/useApp";
import { M1_COPY, readableFolder, type View } from "./lib/desktop";
import { Library } from "./pages/Library";
import { Ask } from "./pages/Ask";
import { Settings } from "./pages/Settings";
import logo from "./vectoraiz-logo.png";

export { readableFolder, formatIndexProgress, M1_COPY, M2_COPY } from "./lib/desktop";

const icons = {
  "Prepare Data": ShieldCheck,
  "Manage Data": Database,
  "Published Data": Store,
  Search,
  "Connect to My AI": Blocks,
  Settings: SettingsIcon,
};

function Sidebar({ state, collapsed, toggle }: { state: AppState; collapsed: boolean; toggle: () => void }) {
  const { view, navigate, installing } = state;
  const items = Object.keys(icons) as View[];
  return (
    <aside className="sidebar">
      <div className="wordmark">
        <span className="mark">
          <img src={logo} alt="" />
        </span>
        <span>vectorAIz</span>
      </div>
      <nav aria-label="Main navigation">
        {items.map((item) => {
          const Icon = icons[item];
          return (
            <a
              key={item}
              className={item === "Connect to My AI" ? "connect-ai" : undefined}
              href={`#${item.toLowerCase().replaceAll(" ", "-")}`}
              aria-label={item}
              title={collapsed ? item : undefined}
              aria-current={view === item ? "page" : undefined}
              onClick={(event) => {
                event.preventDefault();
                navigate(item);
              }}
            >
              <Icon />
              <span>{item}</span>
            </a>
          );
        })}
      </nav>
      <footer title={`Version ${version}`}>Version {version}</footer>
      <button
        className="collapse-toggle"
        disabled={installing}
        aria-label={collapsed ? "Expand sidebar" : "Collapse sidebar"}
        aria-expanded={!collapsed}
        onClick={toggle}
      >
        {collapsed ? <ChevronRight /> : <ChevronLeft />}
        <span>Collapse</span>
      </button>
    </aside>
  );
}

function TopBar({ state, control }: { state: AppState; control?: AiControl }) {
  const request = control?.pending_request;
  const [error, setError] = useState("");
  async function respond(allow: boolean) {
    if (!request) return;
    setError("");
    try {
      await aiControlRespond(request.request_id, allow);
    } catch {
      setError("The authorization request expired. Ask your AI to reconnect.");
    }
  }
  const { view, models, modelError, indexing, indexMeter, availableVersion, transferBusy, navigate } = state;
  const done = indexMeter && indexMeter.completed + indexMeter.failed + indexMeter.skipped;
  return (
    <header className="top-bar">
      <h1>{view}</h1>
      <div className="status" aria-live="polite">
        {control?.agent_name && <button className="chip ai-control" onClick={() => void aiControlDisconnect()}>
          Controlled by {control.agent_name} · Disconnect
        </button>}
        {availableVersion && (
          <span className="chip">
            <RefreshCw />
            Update available
          </span>
        )}
        {indexing && (
          <span className="chip">
            <LoaderCircle className="animate-spin" />
            Indexing {indexMeter && `${done} / ${indexMeter.total}`}
            <Progress value={done} total={indexMeter?.total} label="Indexing files" />
          </span>
        )}
        {transferBusy ? (
          <span className="chip">
            <LoaderCircle className="animate-spin" />
            Preparing models
          </span>
        ) : models?.ready ? (
          <span className="chip success">
            <CircleCheck />
            {models.answer?.state === "ready" ? "Models ready" : "Search model ready"}
          </span>
        ) : models || modelError ? (
          <a
            className="chip"
            href="#models"
            onClick={(event) => {
              event.preventDefault();
              navigate("Settings", undefined, "Install Models");
            }}
          >
            <Download />
            {modelError ? "Check models" : "Search model needed"}
          </a>
        ) : (
          <span className="chip">
            <LoaderCircle className="animate-spin" />
            Checking models…
          </span>
        )}
      </div>
      {control?.agent_name && control.explanation && <p className="ai-activity" role="status">
        <strong>AI activity</strong> {control.explanation}
      </p>}
      {request && <Dialog label="Allow AI Control" onCancel={() => void respond(false)}>
        <h2>Do you allow your AI to control vectorAIz?</h2>
        <p className="break-words"><strong>{request.agent_name}</strong> · {request.summary}</p>
        <p className="muted">This agent can select files, run cleaning and indexing, and read library search results for up to two hours. Disconnect at any time.</p>
        <div className="actions">
          <button className="button primary" onClick={() => void respond(true)}>Allow AI Control</button>
          <button className="button" onClick={() => void respond(false)}>Deny</button>
        </div>
        {error && <p role="alert">{error}</p>}
      </Dialog>}
    </header>
  );
}

function Publish({ state }: { state: AppState }) {
  const {
    publishDraft,
    listingReason,
    listingPreview,
    estatePreview,
    showListingReview,
    showEstateInventory,
    setShowListingReview,
    setShowEstateInventory,
  } = state;
  return (
    <section className="view stack publish" aria-label="Published Data">
      <ListingDatasets state={state} />
      {publishDraft && <section className="card stack" aria-label="Local listing draft">
        <h2>Local listing draft</h2>
        <p>This draft stays on your computer. Review it and click to submit it yourself.</p>
        <dl>
          <dt>Title</dt><dd>{publishDraft.title}</dd>
          <dt>Brief</dt><dd className="whitespace-pre-wrap">{publishDraft.brief}</dd>
          <dt>Description</dt><dd className="whitespace-pre-wrap">{publishDraft.description}</dd>
          <dt>Category</dt><dd>{publishDraft.category}</dd>
          <dt>Tags</dt><dd>{publishDraft.tags}</dd>
        </dl>
      </section>}
      <section className="card stack" aria-label="Listing readiness">
        <h2>Before listing on ai.market</h2>
        <ul className="list-disc pl-5">
          <li>Document where the data came from and keep the provenance receipt.</li>
          <li>Confirm you have the rights and permissions to share and sell the data.</li>
          <li>Check the cleaned export receipt for a passed zero-leak readback and zero remaining leaks.</li>
          <li>Index the intended folder and review the exact package your buyer will receive.</li>
        </ul>
      </section>
      <section className="card stack" aria-label="Listing availability">
        <h2>
          <Store />
          Listing availability
        </h2>
        <p aria-live="polite">{listingReason}</p>
        {listingPreview
          ? <p>Review and accept a package to prepare a draft for ai.market.</p>
          : <p>Live listing submission opens when enabled. You can prepare your data locally now.</p>}
        <div className="actions">
          {listingPreview && (
            <button onClick={() => setShowListingReview((value) => !value)} aria-expanded={showListingReview}>
              Review what your buyer receives
            </button>
          )}
          {estatePreview && (
            <button
              onClick={() => setShowEstateInventory((value) => !value)}
              aria-expanded={showEstateInventory}
            >
              Inventory an estate
            </button>
          )}
        </div>
      </section>
      {listingPreview && showListingReview && <ListingReview
        key={state.models?.last_indexed_folder}
        draft={publishDraft}
        onStaged={(staged) => state.setDraftFolder(staged ? state.models?.last_indexed_folder : undefined)}
      />}
      {estatePreview && showEstateInventory && <EstateInventory />}
    </section>
  );
}

function Dialogs({ state }: { state: AppState }) {
  const {
    replaceFolder,
    setReplaceFolder,
    models,
    folder,
    pipelineDisabled,
    indexFolder,
    deleteFile,
    deleteWaiting,
    indexing,
    buttonStyle,
    setDeleteWaiting,
    manageAnswer,
    cancelModels,
    setDeleteFile,
  } = state;
  return (
    <>
      {replaceFolder && (
        <Dialog label="Replace library folder?" onCancel={() => setReplaceFolder(false)}>
          <h2>
            <FolderSync />
            Replace library folder?
          </h2>
          <p>
            Replace {readableFolder(models?.last_indexed_folder ?? "").path} with{" "}
            {readableFolder(folder).path}?
          </p>
          <p>
            The documents in {readableFolder(models?.last_indexed_folder ?? "").path} will leave your library.
          </p>
          <div className="actions">
            <button
              className="button primary"
              autoFocus
              disabled={pipelineDisabled}
              onClick={() => {
                setReplaceFolder(false);
                void indexFolder();
              }}
            >
              Replace folder
            </button>
            <button onClick={() => setReplaceFolder(false)}>Cancel</button>
          </div>
        </Dialog>
      )}
      {deleteFile && (
        <Dialog
          label={M1_COPY.deleteTitle}
          onCancel={() => {
            if (deleteWaiting) void cancelModels();
            else setDeleteFile(undefined);
          }}
        >
          <h2>
            <Trash2 />
            {M1_COPY.deleteTitle}
          </h2>
          <p>{M1_COPY.freed((deleteFile.installed_bytes ?? 0) + (deleteFile.partial_bytes ?? 0))}</p>
          {!!deleteFile.partial_bytes && <p>{M1_COPY.partial}</p>}
          {deleteWaiting && <p>{indexing ? M1_COPY.waitingIndex : M1_COPY.waitingSearch}</p>}
          <div className="actions">
            <button
              className={buttonStyle}
              disabled={deleteWaiting}
              onClick={() => {
                setDeleteWaiting(true);
                void manageAnswer("delete_unused_model", { sha256: deleteFile.sha256 });
              }}
            >
              {M1_COPY.delete}
            </button>
            <button
              className={buttonStyle}
              onClick={() => {
                if (deleteWaiting) void cancelModels();
                else setDeleteFile(undefined);
              }}
            >
              {M1_COPY.cancel}
            </button>
          </div>
        </Dialog>
      )}
    </>
  );
}

export default function App() {
  const state = useApp();
  const [control, setControl] = useState<AiControl>();
  useEffect(() => {
    let disposed = false;
    let received = false;
    const subscription = onAiControl((next) => {
      received = true;
      if (!disposed) setControl(next);
    });
    void subscription.then(async () => {
      const current = await aiControlStatus();
      if (!disposed && !received) setControl(current);
    }).catch(() => {});
    return () => {
      disposed = true;
      void subscription.then((unlisten) => unlisten()).catch(() => {});
    };
  }, []);
  const [collapsed, setCollapsed] = useState(false);
  const {
    view,
    listingTestSwitch,
    availableVersion,
    running,
    modelBusy,
    checking,
    installing,
    installFailure,
    installUpdate,
    buttonStyle,
    dismissUpdate,
    updateProgress,
    content,
  } = state;
  return (
    <div className={collapsed ? "app-shell collapsed" : "app-shell"}>
      <Sidebar state={state} collapsed={collapsed} toggle={() => setCollapsed(!collapsed)} />
      <TopBar state={state} control={control} />
      <main className="content" ref={content}>
        {listingTestSwitch && (
          <div className="listing-test-switch" role="status">
            Test switch on — listing review preview
          </div>
        )}
        <aside aria-label="Updates" aria-live="polite">
          {availableVersion && (
            <div className="update-banner card">
              <p>vectorAIz {availableVersion} is available</p>
              <div className="actions">
                <button
                  className="button primary"
                  disabled={running || modelBusy || checking || installing || installFailure?.checkAgain}
                  onClick={installUpdate}
                >
                  Install and restart
                </button>
                <button className={buttonStyle} disabled={installing} onClick={dismissUpdate}>
                  Later
                </button>
              </div>
              {installFailure && (
                <div className="mt-3">
                  <p>
                    {installFailure.checkAgain
                      ? "Check for updates again"
                      : "The update could not be installed."}
                  </p>
                  {!installFailure.checkAgain && <p>{installFailure.detail}</p>}
                  {installFailure.currentVersionUnchanged && <p>Your current version is unchanged.</p>}
                </div>
              )}
              {updateProgress && <p>{updateProgress}</p>}
            </div>
          )}
        </aside>
        <PiiStudio state={state} control={control} onStart={setControl} />
        {view === "Manage Data" && <Library state={state} />}
        {view === "Search" && <Ask state={state} />}
        {view === "Published Data" && <Publish state={state} />}
        {view === "Settings" && <Settings state={state} control={control} />}
        <Dialogs state={state} />
      </main>
    </div>
  );
}
