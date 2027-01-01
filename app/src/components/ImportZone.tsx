import { FilePlus2, FolderOpen, Upload, Folder, LoaderCircle } from "lucide-react";
import { M1_COPY, readableFolder } from "../lib/desktop";
import type { AppState } from "../hooks/useApp";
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
  } = state;
  const disabled = running || installing || picker.busy;
  const selected = readableFolder(folder);
  const existing =
    models?.last_indexed_folder && readableFolder(models.last_indexed_folder).path === selected.path;
  const completed = indexMeter && indexMeter.completed + indexMeter.failed + indexMeter.skipped;
  const actions = (
    <div className="actions index-actions">
      <button
        className="button primary"
        disabled={pipelineDisabled || !folder.trim() || picker.busy}
        onClick={requestIndexFolder}
      >
        Index folder
      </button>
      {indexing && (
        <button className="button" onClick={() => void cancelModels("pipeline")}>
          Cancel indexing
        </button>
      )}
    </div>
  );
  const showSelection = !!folder.trim() && !picker.manual && (!existing || view === "Home");
  return (
    <section className="card stack import" aria-label="Folders">
      <h2>{existing ? "Update your library" : "Import documents"}</h2>
      <div className={picker.dragging ? "drop-zone dragging" : "drop-zone"}>
        <div className="drop-icon">
          {picker.busy ? <LoaderCircle className="animate-spin" /> : <Upload />}
        </div>
        <h3>{picker.dragging ? "Drop your folder here" : "Drag and drop a folder here"}</h3>
        <p>Index one folder at a time.</p>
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
      {picker.fallback && (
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
      )}
      {showSelection && (
        <div className="selection">
          <Folder />
          <div>
            <h3>{selected.name}</h3>
            <small title={selected.path}>{selected.path}</small>
          </div>
          {view === "Home" && !indexing && actions}
        </div>
      )}
      {picker.dropped && (
        <p className="muted">
          Only folders can be indexed. If you dropped a file, choose its folder instead.
        </p>
      )}
      {models && !models.ready && <p className="muted">{M1_COPY.searchNeeded}</p>}
      {!models && <p>{modelError || "Checking models…"}</p>}
      {models?.needs_reindex && (
        <div className="notice warning stack">
          <p>Your library needs re-indexing for the new search model.</p>
          <button
            className="button"
            disabled={pipelineDisabled || !folder.trim() || picker.busy}
            onClick={requestIndexFolder}
          >
            Re-index
          </button>
        </div>
      )}
      {(!showSelection || view === "Library" || indexing) && actions}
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
