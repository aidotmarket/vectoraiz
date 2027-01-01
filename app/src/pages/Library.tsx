import { useEffect, useState } from "react";
import { Dialog } from "../components/ui/Dialog";
import { TabList } from "../components/ui/Tabs";
import { filePreview, libraryFiles, type FilePreview, type LibraryFile, type LibraryPage } from "../lib/native";
import { Folder, CheckCircle2, RefreshCw, Database } from "lucide-react";
import { ImportZone } from "../components/ImportZone";
import type { AppState } from "../hooks/useApp";
import { readableFolder } from "../lib/desktop";

export function Library({ state }: { state: AppState }) {
  const { models, indexedCount, indexing } = state;
  const folder = models?.last_indexed_folder;
  const known = indexedCount?.folder === folder ? indexedCount : undefined;
  return (
    <section className="view stack library" aria-label="Library">
      <header>
        <h2 className="page-heading">Your documents</h2>
        <p className="muted">
          {folder
            ? "Index the same folder to refresh it, or choose another folder to replace it."
            : "Index a folder to search its documents and ask questions."}
        </p>
      </header>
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
      <ImportZone state={state} />
    </section>
  );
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

function PreviewDialog({ file, close }: { file: LibraryFile; close: () => void }) {
  const [sheet, setSheet] = useState<string>();
  const [sheets, setSheets] = useState<string[]>([]);
  const [offset, setOffset] = useState(0);
  const [preview, setPreview] = useState<FilePreview>();
  useEffect(() => {
    let current = true;
    setPreview(undefined);
    void filePreview({ fileId: file.file_id, sheet, offset, limit: 50_000 }).then((result) => {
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
  }, [file.file_id, sheet, offset]);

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
