import { useEffect, useState } from "react";
import { Dialog } from "../components/ui/Dialog";
import { TabList } from "../components/ui/Tabs";
import {
  cleanFilePreview, filePreview, libraryFiles, piiListSources,
  type CleanedOutput, type FilePreview, type LibraryFile, type LibraryPage, type SourceList,
} from "../lib/native";
import { Folder, CheckCircle2, RefreshCw, Database } from "lucide-react";
import { ListingDatasets } from "../components/ListingDatasets";
import { ImportZone } from "../components/ImportZone";
import { CleanedOutputActions, isIndexed } from "../components/CleanedOutputActions";
import { OutputBadge } from "../components/CatalogStatus";
import { LibraryCatalog } from "./LibraryCatalog";
import { sameFolder, type AppState } from "../hooks/useApp";
import { readableFolder } from "../lib/desktop";

const dataTabs = ["Raw", "Fixed", "Published"] as const;

export function Library({ state }: { state: AppState }) {
  const [preview, setPreview] = useState<CleanedPreview>();
  const { dataTab, setDataTab } = state;
  return (
    <section className="view stack library" aria-label="Manage Data">
      <TabList label="Data lifecycle" items={dataTabs} active={dataTab} select={setDataTab} />
      {dataTabs.map(tab => (
        <div key={tab} role="tabpanel" className="stack" id={`panel-${tab}`} aria-labelledby={`tab-${tab}`} hidden={tab !== dataTab}>
          {tab === dataTab && tab === "Fixed" && <>
            <LibraryCatalog key={state.catalogRun} state={state}
              preview={(batchId, relative_path) => setPreview({ batchId, relative_path, name: readableFolder(relative_path).name })} />
            {preview && <PreviewDialog file={preview} close={() => setPreview(undefined)} />}
            <CleanedOutputs state={state} />
          </>}
          {tab === dataTab && tab === "Raw" && <>
            <h2>Input sources</h2>
            {state.selectedSources.length > 0 && state.cleanedOutputs.some((batch) => batch.exists)
              && !state.cleanedOutputs.some((batch) => batch.exists && state.selectedSources.length === 1
                && sameFolder(state.selectedSources[0], batch.output_folder)) &&
              <p className="notice warning">Indexing here uses your selected inputs. To index verified files, choose a batch under Cleaned outputs.</p>}
            <ImportZone state={state} />
          </>}
          {tab === dataTab && tab === "Published" && <>
            <ListingDatasets state={state} />
            <IndexedLibrary state={state} />
          </>}
        </div>
      ))}
    </section>
  );
}

function IndexedLibrary({ state }: { state: AppState }) {
  const { models, indexedCount, indexing } = state;
  const folder = models?.last_indexed_folder;
  const known = indexedCount?.folder === folder ? indexedCount : undefined;
  return (
    <>
      <h2>Indexed library</h2>
      {folder && (
        <section className="card stack indexed">
          <h2>
            <Database />
            Indexed folder
          </h2>
          <div className="table-scroll">
            <table aria-label="Indexed folder">
              <thead>
                <tr>
                  <th scope="col">Folder</th>
                  <th scope="col">Files</th>
                  <th scope="col">Last indexed</th>
                  <th scope="col">Status</th>
                </tr>
              </thead>
              <tbody>
                <tr>
                  <td>
                    <div className="folder-cell">
                      <Folder />
                      <div>
                        <h3>{readableFolder(folder).name}</h3>
                        <small>{readableFolder(folder).path}</small>
                      </div>
                    </div>
                  </td>
                  <td>{known?.count.toLocaleString() ?? "—"}</td>
                  <td>{known?.indexedAt.toLocaleString() ?? "—"}</td>
                  <td>
                    {indexing || models.needs_reindex ? (
                      <span className="chip warning">
                        <RefreshCw />
                        {indexing ? "Indexing…" : "Re-index needed"}
                      </span>
                    ) : (
                      <span className="chip success">
                        <CheckCircle2 />
                        Indexed
                      </span>
                    )}
                  </td>
                </tr>
              </tbody>
            </table>
          </div>
        </section>
      )}
      {folder && !indexing && <Files key={folder} />}
      {!folder && <p className="muted">No folder indexed yet.</p>}
    </>
  );
}

function CleanedOutputs({ state }: { state: AppState }) {
  return (
    <section className="stack" aria-label="Cleaned outputs">
      <h2>Cleaned outputs</h2>
      {state.cleanedError && <p role="alert">{state.cleanedError}</p>}
      {!state.cleanedOutputs.length && !state.cleanedError && <div className="card actions">
        <p className="muted">Verified exports will appear here after you clean your files.</p>
        <button className="button" onClick={() => state.navigate("Prepare Data", "#scrub-heading")}>Clean data</button>
      </div>}
      {state.cleanedOutputs.map((batch) => <OutputCard key={batch.id} state={state} batch={batch} />)}
    </section>
  );
}

function OutputCard({ state, batch }: { state: AppState; batch: CleanedOutput }) {
  const focused = state.expandedOutput === batch.id;
  const [expanded, setExpanded] = useState(focused);
  const indexed = isIndexed(state, batch);
  const tokens = Object.values(batch.tokens_replaced_by_kind).reduce((sum, count) => sum + count, 0);
  return (
    <article className="card stack" id={focused ? "focused-cleaned-output" : undefined} tabIndex={-1}>
      <div className="actions justify-between">
        <h3>{readableFolder(batch.output_folder).name}</h3>
        <OutputBadge batch={batch} report={state.folderReports.get(batch.output_folder)} />
        {indexed && <span className="chip success">Indexed &amp; Ready</span>}
      </div>
      <p className="muted break-all">{batch.output_folder}</p>
      <p>Cleaned from {batch.source_roots.map((root) => readableFolder(root).name).join(", ")}</p>
      <p className="muted">{new Date(batch.completed_at).toLocaleString()} · {batch.files_processed} files · {tokens.toLocaleString()} tokens replaced</p>
      <div className="actions">
        {batch.exists && <>
          <button className="button" aria-expanded={expanded} onClick={() => setExpanded(!expanded)}>
            {expanded ? "Hide cleaned files" : "View cleaned files"}
          </button>
          <CleanedOutputActions state={state} batch={batch} />
        </>}
        <button className="button" title="Keep files on disk" onClick={() => void state.removeCleanedOutput(batch.id)}>
          Remove from list
        </button>
      </div>
      {expanded && batch.exists && <CleanedFiles batch={batch} />}
    </article>
  );
}

function CleanedFiles({ batch }: { batch: CleanedOutput }) {
  const [list, setList] = useState<SourceList>();
  const [failed, setFailed] = useState(false);
  const [selected, setSelected] = useState<SourceList["files"][number]>();
  useEffect(() => {
    let current = true;
    void piiListSources([batch.output_folder]).then((result) => {
      if (!current) return;
      if (Array.isArray(result?.files)) setList(result);
      else setFailed(true);
    }).catch(() => { if (current) setFailed(true); });
    return () => { current = false; };
  }, [batch.output_folder]);

  if (failed) return <p role="alert">Could not list cleaned files.</p>;
  if (!list) return <p role="status">Loading cleaned files…</p>;
  // Neutralized exports use dataset-000001 rather than the -cleaned suffix.
  const files = list.files.filter((file) => /(?:-cleaned|^dataset-\d+)(?:\.[^.]+)?$/i.test(file.name));
  return <>
    {list.truncated && <p className="chip warning">File list truncated</p>}
    {!files.length ? <p className="muted">No cleaned files found.</p> :
      <div className="table-scroll max-h-[45vh]">
        <table aria-label="Cleaned files">
          <thead><tr><th scope="col">File</th><th scope="col">Type</th><th scope="col">Size</th></tr></thead>
          <tbody>{files.map((file) => (
            <tr key={file.relative_path}>
              <td><button className="text-primary text-left font-medium hover:underline"
                onClick={() => setSelected(file)}>{file.relative_path}</button></td>
              <td>{file.kind}</td>
              <td>{file.size_bytes.toLocaleString()} B</td>
            </tr>
          ))}</tbody>
        </table>
      </div>}
    {selected && <PreviewDialog file={{ ...selected, batchId: batch.id }} close={() => setSelected(undefined)} />}
  </>;
}

function Pagination({ offset, size, total, label, change }: {
  offset: number;
  size: number;
  total: number;
  label: string;
  change: (offset: number) => void;
}) {
  if (total <= size) return null;
  return (
    <div className="actions">
      <button className="button" disabled={!offset} onClick={() => change(offset - size)}>Previous {label}</button>
      <span className="muted">{offset + 1}–{Math.min(offset + size, total)} of {total}</span>
      <button className="button" disabled={offset + size >= total} onClick={() => change(offset + size)}>Next {label}</button>
    </div>
  );
}

const fileLimit = 50;

function Files() {
  const [offset, setOffset] = useState(0);
  const [page, setPage] = useState<LibraryPage>();
  const [error, setError] = useState(false);
  const [selected, setSelected] = useState<LibraryFile>();
  useEffect(() => {
    let current = true;
    setPage(undefined);
    setError(false);
    void libraryFiles({ offset, limit: fileLimit }).then((result) => {
      if (!current) return;
      if (!Array.isArray(result?.files)) setError(true);
      else if (offset && offset >= result.total) setOffset(0);
      else setPage(result);
    }).catch(() => { if (current) setError(true); });
    return () => { current = false; };
  }, [offset]);

  return (
    <section className="card stack" aria-label="Files">
      <h2>Files</h2>
      {error && <p className="muted">The file list is unavailable.</p>}
      {!page && !error && <p role="status">Loading files…</p>}
      {page?.total === 0 && <p className="muted">No indexed files.</p>}
      {page && page.total > 0 && <>
        <div className="table-scroll">
          <table aria-label="Files">
            <thead><tr>
              {["Name", "Folder", "Type", "Size", "Passages", "Indexed", "Status"].map((label) =>
                <th scope="col" key={label}>{label}</th>)}
            </tr></thead>
            <tbody>
              {page.files.map((file) => (
                <tr key={file.file_id} className="cursor-pointer" onClick={() => setSelected(file)}>
                  <td><button className="text-primary text-left font-medium hover:underline">{file.name}</button></td>
                  <td>{file.folder ?? "—"}</td>
                  <td>{file.kind || "—"}</td>
                  <td className="whitespace-nowrap">{file.size_bytes.toLocaleString()} B</td>
                  <td>{file.passages.toLocaleString()}</td>
                  <td>{file.indexed_at ? new Date(file.indexed_at).toLocaleString() : "—"}</td>
                  <td><span className={file.status === "indexed" ? "chip success" : "chip warning"}>{file.status}</span></td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        <Pagination offset={offset} size={fileLimit} total={page.total} label="files" change={setOffset} />
      </>}
      {selected && <PreviewDialog file={selected} close={() => setSelected(undefined)} />}
    </section>
  );
}

// The native reader caps tables at 200 rows and text at 50,000 characters.
const rowLimit = 200;

type CleanedPreview = Pick<SourceList["files"][number], "name" | "relative_path"> & { batchId: string };

function PreviewDialog({ file, close }: {
  file: LibraryFile | CleanedPreview;
  close: () => void;
}) {
  const [sheet, setSheet] = useState<string>();
  const [sheets, setSheets] = useState<string[]>([]);
  const [offset, setOffset] = useState(0);
  const [preview, setPreview] = useState<FilePreview>();
  useEffect(() => {
    let current = true;
    setPreview(undefined);
    const request = "file_id" in file
      ? filePreview({ fileId: file.file_id, sheet, offset, limit: 50_000 })
      : cleanFilePreview({
          batchId: file.batchId, relativePath: file.relative_path,
          sheet: sheet ? sheets.indexOf(sheet) : undefined, offset, limit: 50_000,
        });
    void request.then((result) => {
      if (current) {
        setSheets(result.kind === "table" ? result.sheets : []);
        setPreview(result);
      }
    }).catch(() => {
      if (current) {
        setSheets([]);
        setPreview({ kind: "none", reason: "Preview unavailable" });
      }
    });
    return () => { current = false; };
  }, [file, sheet, offset]);

  const table = preview?.kind === "table" && <>
    <div className="table-scroll max-h-[55vh]">
      <table aria-label="File contents">
        <thead><tr>{preview.columns.map((name, i) => <th scope="col" key={i}>{name}</th>)}</tr></thead>
        <tbody>{preview.rows.map((row, i) => (
          <tr key={i}>{row.map((cell, j) => <td key={j} className="whitespace-pre-wrap">{cell}</td>)}</tr>
        ))}</tbody>
      </table>
    </div>
    <Pagination offset={offset} size={rowLimit} total={preview.total_rows} label="rows" change={setOffset} />
  </>;
  const selected = sheet ?? sheets[0];
  return (
    <Dialog label="File Preview" onCancel={close}>
      <div className="actions justify-between">
        <h2>{file.name}</h2>
        <button onClick={close}>Close</button>
      </div>
      {!preview && <p role="status">Loading preview…</p>}
      {preview?.kind === "none" && <p className="muted">{preview.reason.replaceAll("_", " ")}</p>}
      {preview?.kind === "text" && <>
        {preview.truncated && <p className="chip warning">Preview truncated</p>}
        <pre className="overflow-auto whitespace-pre-wrap">{preview.text}</pre>
      </>}
      {sheets.length > 1 ? <>
        <TabList label="Sheets" items={sheets} active={selected}
          className="tabs max-w-full overflow-x-auto" idFor={(_, i) => `sheet-${i}`}
          select={(name) => { setSheet(name); setOffset(0); }} />
        {sheets.map((name, i) => (
          <div key={name} role="tabpanel" id={`panel-sheet-${i}`}
            aria-labelledby={`tab-sheet-${i}`} hidden={name !== selected}>
            {name === selected && table}
          </div>
        ))}
      </> : table}
    </Dialog>
  );
}
