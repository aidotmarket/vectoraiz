import { FilePlus2, FolderOpen, Upload, Folder, LoaderCircle } from "lucide-react";
import { M1_COPY, readableFolder } from "../lib/desktop";
import type { AppState } from "../hooks/useApp";
import { SourceList } from "./SourceList";
import { Progress } from "./ui/Progress";

export function ImportZone({ state }: { state: AppState }) {
  const {
    picker,
    models,
    folder,
    setFolder,
    running,
    installing,
    pipelineDisabled,
    indexing,
    indexMeter,
    indexProgress,
    indexError,
    cancelModels,
    requestIndexFolder,
    view,
    modelError,
    sources,
    modelBusy,
    modelProgress,
    modelMeter,
    downloadAndIndex,
    navigate,
  } = state;
  const disabled = !!state.scrubBusy || running || installing || picker.busy || modelBusy;
  const selected = readableFolder(folder);
  const existing =
    models?.last_indexed_folder && readableFolder(models.last_indexed_folder).path === selected.path;
  const completed = indexMeter && indexMeter.completed + indexMeter.failed + indexMeter.skipped;
  const pending = sources.selectedSources.length > 0;
  const showSelection = pending || (!!folder.trim() && !picker.manual && (!existing || view === "Prepare Data"));
  const download = pending && models && !models.ready;
  const actions = (
    <div className="actions index-actions">
      {pending && <button className="button" onClick={() => navigate("Prepare Data", "#scrub-heading")}>
        Clean personal data →
      </button>}
      {pending && sources.list && !folder ? (
        <p className="muted">Search indexing expects files under one folder. Clean personal data → handles multi-folder selections.</p>
      ) : pending && sources.count === 0 ? (
        <p className="muted">Check at least one file to index.</p>
      ) : (!pending || sources.list) && (
        <button
          className="button primary"
          disabled={disabled || (!download && pipelineDisabled) || !folder.trim()}
          onClick={download ? downloadAndIndex : requestIndexFolder}
        >
          {download ? "Download search model & index" : pending && sources.subset ? "Index selected files" : "Index folder"}
        </button>
      )}
      {indexing && (
        <button className="button" onClick={() => void cancelModels("pipeline")}>
          Cancel indexing
        </button>
      )}
      {pending && modelBusy && (
        <div className="stack w-full" aria-live="polite">
          <Progress value={modelMeter?.downloaded} total={modelMeter?.total} label="Model download" />
          <p>{modelProgress || "Preparing search model…"}</p>
          <button className="button" onClick={() => void cancelModels()}>Cancel download</button>
        </div>
      )}
    </div>
  );
  return (
    <section className="card stack import" aria-label="Folders">
      <h2>{existing ? "Update your library" : "Import documents"}</h2>
      <div className={picker.dragging ? "drop-zone dragging" : "drop-zone"}>
        <div className="drop-icon">
          {picker.busy ? <LoaderCircle className="animate-spin" /> : <Upload />}
        </div>
        <h3>{picker.dragging ? "Drop your files or folder here" : "Drag and drop files or a folder here"}</h3>
        <p>Choose files to clean or index.</p>
        <div className="actions">
          <button
            id="pick-folder"
            className="button primary"
            disabled={disabled}
            onClick={() => void picker.choose("folder")}
          >
            <FolderOpen />
            Choose Folder…
          </button>
          <button className="button" disabled={disabled} onClick={() => void picker.choose("files")}>
            <FilePlus2 />
            Choose Files…
          </button>
        </div>
      </div>
      {picker.message && (
        <p aria-live="polite" className="picker-message whitespace-pre-line">
          {picker.message}
        </p>
      )}
      <details open={picker.manual} onToggle={(event) => picker.setManual(event.currentTarget.open)}>
        <summary>Enter a path instead</summary>
        <label>
          Folder{" "}
          <input
            id="library-folder"
            disabled={disabled}
            placeholder="Choose a folder to index"
            value={folder}
            onChange={(event) => setFolder(event.target.value)}
          />
        </label>
      </details>
      {showSelection && (
        <div className="selection stack">
          <div className="actions">
            <Folder />
            <div>
              <h3>{selected.name || "Selected sources"}</h3>
              {folder && !pending && <small title={selected.path}>{selected.path}</small>}
            </div>
          </div>
          {sources.selectedSources.map(path => <div key={path} className="actions justify-between">
            <span className="break-all">{path}</span>
            <button className="button" disabled={disabled} aria-label={`Remove ${path}`}
              onClick={() => state.setSelectedSources(sources.selectedSources.filter(source => source !== path))}>
              Remove
            </button>
          </div>)}
          <SourceList sources={sources} disabled={disabled} />
        </div>
      )}
      {actions}
      {pending && modelError && <p role="alert">{modelError}</p>}
      {!pending && models && !models.ready && <p className="muted">{M1_COPY.searchNeeded}</p>}
      {!models && <p>{modelError || "Checking models…"}</p>}
      {models?.needs_reindex && !pending && (
        <div className="notice warning stack">
          <p>Your library needs re-indexing for the new search model.</p>
          <button
            className="button"
            disabled={disabled || pipelineDisabled || !folder.trim()}
            onClick={requestIndexFolder}
          >
            Re-index
          </button>
        </div>
      )}
      <div id="index-feedback" tabIndex={-1} role="status" aria-live="polite">
        {indexing && <Progress value={completed} total={indexMeter?.total} label="Indexing files" />}
        {indexProgress && <p>{indexProgress}</p>}
      </div>
      {indexError && <p role="alert">{indexError}</p>}
      {/permission denied|access denied|operation not permitted/i.test(indexProgress) && (
        <p className="muted">
          Access refused. Check System Settings → Privacy &amp; Security → Files and Folders.
        </p>
      )}
    </section>
  );
}
