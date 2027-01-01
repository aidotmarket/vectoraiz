import {
  ArrowRight,
  CheckCircle2,
  Clock3,
  Database,
  Files,
  FolderOpen,
  Search,
  ShieldCheck,
  Store,
  TextQuote,
  Download,
} from "lucide-react";
import { outputLabel } from "../components/CleanedOutputActions";
import { ImportZone } from "../components/ImportZone";
import { M1_COPY, readableFolder } from "../lib/desktop";
import type { AppState } from "../hooks/useApp";

export function Home({ state }: { state: AppState }) {
  const {
    models,
    indexedCount,
    listingPreview,
    navigate,
    downloadSearch,
    transferBusy,
    installing,
    indexing,
    showFirstRunBrand,
    modelError,
    cloud,
    appClients,
  } = state;
  const latest = state.cleanedOutputs[0];
  const folder = models?.last_indexed_folder;
  const known = indexedCount?.folder === folder ? indexedCount : undefined;
  const { sources, picker } = state;
  const pending = sources.selectedSources.length > 0;
  const selection = pending && (!known || sources.indexFolder !== known.folder || sources.subset);
  const stats = [
    { label: "Folder", Icon: FolderOpen, value: selection ? readableFolder(sources.indexFolder).name || "Multiple folders" : folder ? readableFolder(folder).name : "None yet" },
    { label: "Files", Icon: Files, value: selection ? (sources.count === undefined ? "Listing…" : sources.count.toLocaleString() + " selected") : known?.count.toLocaleString() },
    { label: "Passages", Icon: TextQuote },
    {
      label: "Last indexed",
      Icon: Clock3,
      value: known?.indexedAt.toLocaleDateString(undefined, {
        month: "short",
        day: "numeric",
        year: "numeric",
      }),
    },
  ];
  const steps = [
    {
      label: "Download search model",
      Icon: Download,
      done: models?.ready,
      action: models?.ready || modelError ? () => navigate("Settings", undefined, "Models") : downloadSearch,
      disabled: transferBusy || installing || (!models && !modelError),
      hint: models?.ready
        ? "Ready"
        : transferBusy
          ? "In progress"
          : modelError
            ? "Check models"
            : "Get started",
    },
    {
      label: "Index a folder",
      Icon: Database,
      done: !!folder && !models?.needs_reindex && !indexing,
      action: () => {
        if (picker.busy || picker.fallback || state.running || state.modelBusy)
          document.getElementById("pick-folder")?.focus();
        else void picker.choose("folder");
      },
      hint: indexing
        ? "Indexing…"
        : models?.needs_reindex
          ? "Re-index needed"
          : folder
            ? "Indexed"
            : "Choose a folder",
    },
    {
      label: "Ask your library",
      Icon: Search,
      action: () => navigate("Ask", "#question"),
      hint: !models?.ready
        ? "Download the search model first"
        : !folder
          ? "Index a folder first"
          : models?.needs_reindex
            ? "Re-index first"
            : "Search or ask",
    },
    {
      label: "Clean data",
      Icon: ShieldCheck,
      action: () => navigate("Clean data"),
      hint: "Preview and remove personal data",
    },
    {
      label: "Publish",
      Icon: Store,
      action: () => (listingPreview ? navigate("Publish") : navigate("Settings", undefined, "About")),
      hint: listingPreview ? "Review your listing" : "Check availability",
    },
  ];
  return (
    <section className="view home" aria-label="Home">
      <header>
        <h2 className="page-heading">Your library</h2>
        <p className="muted">
          {folder
            ? "Search your documents or update the folder in your library."
            : "Choose a folder to make your documents searchable."}
        </p>
      </header>
      <div className="stats">
        {stats.map(({ label, Icon, value }) => (
          <section key={label} className="card stat">
            <h3>
              {label}
              <Icon />
            </h3>
            <div className="stat-value" title={value}>
              {!models && !modelError && !pending ? (
                <span className="skeleton" />
              ) : (
                (value ?? (
                  <span className="unknown" aria-label="Not available">
                    —
                  </span>
                ))
              )}
            </div>
          </section>
        ))}
      </div>
      {latest && <button className="card actions" onClick={() => state.viewCleanedOutput(latest.id)}>
        <ShieldCheck />
        <strong>Cleaned output</strong>
        <span>{readableFolder(latest.output_folder).name} · {latest.files_processed} files</span>
        <span className={latest.exists ? "chip success" : "chip warning"}>
          {outputLabel(latest)}
        </span>
        <ArrowRight />
      </button>}
      <div className="home-grid">
        <ImportZone state={state} />
        <section className="card stack next">
          <h2>Next steps</h2>
          <ul>
            {steps.map(({ label, Icon, action, hint, done, disabled }) => (
              <li key={label}>
                <button onClick={action} disabled={disabled || installing}>
                  <span className="step-icon">
                    <Icon />
                  </span>
                  <span>
                    {label}
                    <small>{hint}</small>
                  </span>
                  {done ? <CheckCircle2 className="complete" aria-label="Complete" /> : <ArrowRight />}
                </button>
              </li>
            ))}
          </ul>
        </section>
      </div>
      {models?.ready &&
        !folder &&
        cloud &&
        appClients &&
        !cloud.api_key.enabled &&
        !cloud.api_key.key_present &&
        !cloud.cleanup_pending &&
        !appClients.some((c) => !c.revoked) && (
          <div className="card stack first-run">
            <p>{M1_COPY.firstRun}</p>
            {showFirstRunBrand && <p>{M1_COPY.firstRunBrand}</p>}
          </div>
        )}
    </section>
  );
}
