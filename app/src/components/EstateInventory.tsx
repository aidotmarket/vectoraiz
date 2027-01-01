import { invoke } from "../lib/native";
import { usePicker } from "../hooks/usePicker";
import { readableFolder } from "../lib/desktop";
import { FolderOpen } from "lucide-react";
import { useEffect, useState } from "react";
import { EstateScanReview } from "./ListingReview";

type Completeness = "pending" | "complete" | "incomplete";
type Kind = "physical_file" | "message" | "attachment" | "skipped_entry";
type DateRange = [number | null, number | null];
type FolderCursor = [number, string];
type Root = { root_id: number; path: string; state: Completeness; walk: Completeness; reason?: string };
type Row = {
  item_id: number;
  root_id: number;
  parent_id?: number;
  relative_path?: string;
  source_path?: string;
  mime_part: number[];
  ordinal?: number;
  kind: Kind;
  format: string;
  size: number | null;
  modified: number | null;
  created: number | null;
  content_date: number | null;
  reason: string;
};
type Group = { root_id: number; name: string; files: number; bytes: number; unknown_sizes: number };
type Page = {
  roots: Root[];
  rows: Row[];
  traversals: { item_id: number; walk: Completeness }[];
  next_cursor: number | null;
  totals: {
    physical_files: number;
    physical_bytes: number;
    unknown_sizes: number;
    messages: number;
    attachments: number;
    created: DateRange;
    modified: DateRange;
    content: DateRange;
    by_folder: Group[];
    by_format: Group[];
    next_folder: FolderCursor | null;
    next_format: string | null;
  };
};

const savedGeneration = "vectoraiz.estate-inventory-generation";
const savedJob = "vectoraiz.estate-inventory-job";
const number = new Intl.NumberFormat();
const date = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeZone: "UTC" });
const kindLabel: Record<Kind, string> = {
  physical_file: "File", message: "Message", attachment: "Attachment", skipped_entry: "Skipped entry",
};
const stateLabel: Record<Completeness, string> = {
  pending: "In progress", complete: "Complete", incomplete: "Incomplete",
};
const reasonLabel: Record<string, string> = {
  unreadable: "Could not read this source", symlink: "Symlink skipped", interrupted: "Traversal interrupted",
  source_changed: "Source changed or is no longer available",
  root_unavailable: "Folder or mounted drive is unavailable",
  limit: "Extraction resource limit exceeded",
  malformed: "Malformed or corrupt source",
  worker_failed: "The inventory parser did not complete",
};
function displayDate(value: number | null) {
  if (value === null || Math.abs(value) > 8640000000000) return "Unknown";
  return date.format(value * 1000);
}
function range([first, last]: DateRange) {
  return first === last ? displayDate(first) : `${displayDate(first)} to ${displayDate(last)}`;
}
function failure(cause: unknown) {
  if (cause && typeof cause === "object" && "reason" in cause && typeof cause.reason === "string") {
    return cause.reason;
  }
  return "Could not complete the inventory request.";
}

function Groups({ groups, roots }: { groups: Group[]; roots?: Root[] }) {
  return <ul>{groups.map(group => <li key={JSON.stringify([group.root_id, group.name])}>
    {roots && `${roots.find(root => root.root_id === group.root_id)?.path ?? ""}${group.name ? "/" : ""}`}
    {group.name || (!roots && "Unknown")} — {number.format(group.files)} files, {number.format(group.bytes)} bytes
    {group.unknown_sizes > 0 && ` (${number.format(group.unknown_sizes)} sizes unknown)`}
  </li>)}</ul>;
}

function EstateFolder({index, root, disabled, update}: {
  index: number; root: string; disabled: boolean; update: (path: string) => void;
}) {
  const picker = usePicker(update, false, disabled);
  const label = `Folder ${index + 1}`;
  return <div className="stack">
    <div className="actions">
      <button type="button" disabled={disabled || picker.busy} onClick={() => void picker.choose("folder")}
        aria-label={`Choose folder ${index + 1}`}><FolderOpen />Choose Folder…</button>
      {root && <div><h3>{readableFolder(root).name}</h3><small>{readableFolder(root).path}</small></div>}
    </div>
    {picker.message && <p className="picker-message" aria-live="polite">{picker.message}</p>}
    {picker.fallback && <details>
      <summary>Enter a path instead</summary>
      <label>{label} <input value={root} disabled={disabled} onChange={event => update(event.target.value)} /></label>
    </details>}
  </div>;
}

export function EstateInventory() {
  const [roots, setRoots] = useState([""]);
  const [generation, setGeneration] = useState(() => localStorage.getItem(savedGeneration) ?? "");
  const [job, setJob] = useState(() => localStorage.getItem(savedJob) ?? undefined);
  const [page, setPage] = useState<Page>();
  const [cursor, setCursor] = useState<number | null>(null);
  const [folderCursor, setFolderCursor] = useState<FolderCursor | null>(null);
  const [formatCursor, setFormatCursor] = useState<string | null>(null);
  const [kind, setKind] = useState<Kind | "">("");
  const [rootFilter, setRootFilter] = useState("");
  const [refresh, setRefresh] = useState(0);
  const [starting, setStarting] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const [error, setError] = useState("");
  const [pageFailed, setPageFailed] = useState(false);
  const busy = starting || (!pageFailed && (!!job || !!page?.roots.some(root => root.state === "pending")));

  useEffect(() => {
    if (!generation) return;
    let active = true;
    let timer: number | undefined;
    async function load() {
      try {
        const view = await invoke<Page>("estate_inventory_page", {
          generation, cursor, filters: {
            kind: kind || null,
            root_id: rootFilter ? Number(rootFilter) : null,
            folder_cursor: folderCursor,
            format_cursor: formatCursor,
          },
        });
        if (!active) return;
        setPageFailed(false);
        setPage(view);
        if (view.roots.some(root => root.state === "pending")) timer = window.setTimeout(load, 750);
        else {
          setJob(undefined);
          setCancelling(false);
          localStorage.removeItem(savedJob);
        }
      } catch (cause) {
        if (active) {
          setPageFailed(true);
          setError(failure(cause));
        }
      }
    }
    void load();
    return () => { active = false; window.clearTimeout(timer); };
  }, [generation, cursor, kind, rootFilter, folderCursor, formatCursor, refresh]);

  async function start() {
    setError("");
    setStarting(true);
    try {
      const result = await invoke<{ job: string; generation: string }>("estate_inventory_start", {
        roots: roots.filter(path => path.trim().length > 0),
      });
      setPageFailed(false);
      setJob(result.job);
      localStorage.setItem(savedJob, result.job);
      setPage(undefined);
      setCursor(null);
      setFolderCursor(null);
      setFormatCursor(null);
      setRootFilter("");
      setGeneration(result.generation);
      localStorage.setItem(savedGeneration, result.generation);
    } catch (cause) {
      setError(failure(cause));
    } finally {
      setStarting(false);
    }
  }

  async function cancel() {
    setError("");
    setCancelling(true);
    try {
      await invoke("estate_inventory_cancel", { job });
      setRefresh(value => value + 1);
    } catch (cause) {
      setError(failure(cause));
      setCancelling(false);
    }
  }

  return <section className="card stack" aria-labelledby="estate-title">
    <h2 id="estate-title">Estate inventory</h2>
    <p>Choose the folders or mounted drives to inventory.</p>
    <form className="stack" onSubmit={event => { event.preventDefault(); void start(); }}>
      {roots.map((root, index) => <div key={index} className="stack">
        <EstateFolder index={index} root={root} disabled={busy}
          update={path => setRoots(values => values.map((value, i) => i === index ? path : value))} />
        {roots.length > 1 && <button type="button" disabled={busy}
          onClick={() => setRoots(values => values.filter((_, i) => i !== index))}>Remove folder {index + 1}</button>}
      </div>)}
      <div className="actions">
      <button type="button" disabled={roots.length >= 32 || busy}
        onClick={() => setRoots(values => [...values, ""])}>Add a folder</button>
      <button type="submit" className="primary" disabled={!roots.some(root => root.trim()) || busy}>{starting ? "Starting…" : "Start inventory"}</button>
      </div>
    </form>
    {job && <button disabled={cancelling} onClick={() => void cancel()}>{cancelling ? "Cancelling…" : "Cancel inventory"}</button>}
    {error && <p role="alert">{error}</p>}
    {generation && <button onClick={() => { setError(""); setRefresh(value => value + 1); }}>Refresh inventory</button>}
    {page && <>
      <ul aria-label="Inventory scope">{page.roots.map(root => <li key={root.root_id}>
        {root.path} — {stateLabel[root.state]}
        {root.state !== root.walk && ` (folder walk ${stateLabel[root.walk].toLowerCase()})`}
        {root.reason && `. ${reasonLabel[root.reason] ?? "Check the affected inventory entries"}.`}
      </li>)}</ul>
      {page.roots.some(root => root.state === "incomplete") && <p>Run a new inventory after reconnecting or removing the affected scope.</p>}
      <p aria-live="polite">
        {number.format(page.totals.physical_files)} files, {number.format(page.totals.physical_bytes)} bytes on disk
        {page.totals.unknown_sizes > 0 && ` (${number.format(page.totals.unknown_sizes)} sizes unknown)`}.
        {" "}{number.format(page.totals.messages)} messages, {number.format(page.totals.attachments)} attachments.
      </p>
      <dl>
        <dt>Filesystem creation dates (UTC)</dt><dd>{range(page.totals.created)}</dd>
        <dt>Filesystem modification dates (UTC)</dt><dd>{range(page.totals.modified)}</dd>
        <dt>Known content dates (UTC)</dt><dd>{range(page.totals.content)}</dd>
      </dl>
      <details>
        <summary>Disk totals by file type</summary>
        <Groups groups={page.totals.by_format} />
        {formatCursor && <button onClick={() => setFormatCursor(null)}>First file types</button>}
        {page.totals.next_format && <button onClick={() => setFormatCursor(page.totals.next_format)}>More file types</button>}
      </details>
      <details>
        <summary>Disk totals by folder</summary>
        <Groups groups={page.totals.by_folder} roots={page.roots} />
        {folderCursor && <button onClick={() => setFolderCursor(null)}>First folders</button>}
        {page.totals.next_folder && <button onClick={() => setFolderCursor(page.totals.next_folder)}>More folders</button>}
      </details>
      <label>Scope <select value={rootFilter} onChange={event => { setRootFilter(event.target.value); setCursor(null); }}>
        <option value="">All folders</option>
        {page.roots.map(root => <option value={root.root_id} key={root.root_id}>{root.path}</option>)}
      </select></label>
      <label>Entry type <select value={kind} onChange={event => { setKind(event.target.value as Kind | ""); setCursor(null); }}>
        <option value="">All entries</option>
        {Object.entries(kindLabel).map(([value, label]) => <option value={value} key={value}>{label}</option>)}
      </select></label>
      <table>
        <caption>Inventory entries</caption>
        <thead><tr><th>Path or part</th><th>Type</th><th>Bytes</th><th>Modified (UTC)</th><th>Content date (UTC)</th><th>Status</th></tr></thead>
        <tbody>
          {page.rows.map(row => <tr key={row.item_id}>
            <td>#{row.item_id} {row.relative_path === "" ? "Selected folder" : row.relative_path
              ?? `${row.source_path ?? "Mail"} · ${kindLabel[row.kind]} ${row.ordinal}${row.mime_part.length ? ` (${row.mime_part.join(".")})` : ""}`}</td>
            <td>{row.format}</td>
            <td>{row.size === null ? "Unknown" : number.format(row.size)}</td>
            <td>{displayDate(row.modified)}</td>
            <td>{displayDate(row.content_date)}</td>
            <td>{row.reason}{page.traversals.some(part => part.item_id === row.item_id && part.walk === "incomplete") && ". Incomplete traversal."}</td>
          </tr>)}
        </tbody>
      </table>
      {cursor !== null && <button onClick={() => setCursor(null)}>First entries</button>}
      {page.next_cursor !== null && <button onClick={() => setCursor(page.next_cursor)}>More entries</button>}
      {page.roots.every(root => root.state === "complete" && root.walk === "complete")
        && <EstateScanReview key={generation} generation={generation} />}
    </>}
  </section>;
}
