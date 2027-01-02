import { useEffect, useState } from "react";
import { Dialog } from "../components/ui/Dialog";
import { RevealOutput } from "../components/CleanedOutputActions";
import { VerifyFolder, type Reports } from "../components/CatalogStatus";
import { sameFolder } from "../hooks/useApp";
import {
  catalogAddNote, catalogFileHistory, catalogRuns, catalogSetTag, type CatalogFile, type CatalogHistory,
} from "../lib/native";
import { actorName, FileStatus, Outcome, policyName } from "./CatalogDetails";
import type { CatalogProps } from "./LibraryCatalog";

function Timeline({ files, reports }: { files: CatalogFile[]; reports: Reports }) {
  const [discovery, setDiscovery] = useState<Map<string, string>>(new Map());
  useEffect(() => {
    let current = true;
    // The history join omits discovery_scope. Resolve each distinct run once.
    async function load() {
      const scopes = new Map<string, string>();
      for (const id of new Set(files.map(file => file.run_id))) {
        if (!current) return;
        const runs = await catalogRuns({ search: id }).catch(() => []);
        const scope = Array.isArray(runs) && runs.find(run => run.run_id === id)?.discovery_scope;
        if (scope) scopes.set(id, scope);
      }
      if (current) setDiscovery(scopes);
    }
    void load();
    return () => { current = false; };
  }, [files]);

  return <section className="stack">
    <h3>Run timeline</h3>
    <ol>
      {files.map(file => {
        const scope = discovery.get(file.run_id);
        return <li key={file.id} className="catalog-row stack">
          <div className="actions">
            <span className="chip neutral">{actorName(file.actor)}</span>
            <time dateTime={file.completed_at}>{new Date(file.completed_at).toLocaleString()}</time>
          </div>
          <p>Run {file.run_id} · {policyName(file.policy_mode)}</p>
          <p>Discovery scope · {scope === "selected_roots" ? "Selected roots" : scope === "filtered" ? "Filtered" : scope ?? "Unavailable"}</p>
          <Outcome file={file} />
          <FileStatus file={file} reports={reports} />
          <p>Replacements · {Object.entries(file.entity_counts_json).map(([kind, count]) =>
            `${kind} ${count}`).join(" · ") || "None"}</p>
          <p>{file.dropped_columns_count} dropped · {file.kept_columns_count} kept · Metadata stripped {file.metadata_stripped ? "Yes" : "No"}</p>
          {file.kept_columns_coords_json.map(({ sheet, column, output_index }) =>
            <small key={`${sheet}-${column}`}>{sheet != null && `Sheet ${sheet} · `}Input column {column + 1} → output column {output_index + 1}</small>)}
        </li>;
      })}
    </ol>
  </section>;
}

type Note = CatalogHistory["notes"][number];

function Annotations({ history, hash, refresh }: {
  history: CatalogHistory;
  hash: string | null;
  refresh: () => void;
}) {
  const [tag, setTag] = useState("");
  const [body, setBody] = useState("");
  const [editing, setEditing] = useState<Note>();
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  const superseded = new Set(history.notes.map(note => note.supersedes_id));

  async function save(change: () => Promise<unknown>) {
    setSaving(true);
    setError("");
    try {
      await change();
      refresh();
    } catch {
      setError("Could not save this change. Check the length or reload the file history.");
    } finally {
      setSaving(false);
    }
  }

  return <>
    <section className="stack">
      <h3>Tags</h3>
      <div className="actions">
        {history.tags.map(item => <span className="chip neutral" key={JSON.stringify([item.target_kind, item.target_key, item.tag, item.author])}>
          {item.tag}
          {item.author === "user" ? <button aria-label={`Remove tag ${item.tag}`} disabled={saving}
            onClick={() => save(() => catalogSetTag(item.target_kind, item.target_key, item.tag, true))}>×</button>
            : <small>{actorName(item.author)}</small>}
        </span>)}
      </div>
      {hash ? <form className="actions" onSubmit={event => {
        event.preventDefault();
        void save(async () => {
          await catalogSetTag("file", hash, tag.trim());
          setTag("");
        });
      }}>
        <input aria-label="New tag" placeholder="New tag" value={tag} maxLength={128}
          disabled={saving} onChange={event => setTag(event.target.value)} />
        <button className="button" disabled={saving || !tag.trim()}>Add tag</button>
      </form> : <p className="muted">New tags and notes require a file hash.</p>}
    </section>
    <section className="stack">
      <h3>Notes</h3>
      <p className="muted">Notes stay local on this Mac and are never included in buyer packages. An authorized local AI assistant can read them while connected.</p>
      {history.notes.map(note => <article key={note.id} className="catalog-row stack">
        <div className="actions">
          <span className="chip neutral">{actorName(note.author)}</span>
          <time dateTime={note.created_at}>{new Date(note.created_at).toLocaleString()}</time>
          {superseded.has(note.id) && <small>Superseded</small>}
        </div>
        <p className="whitespace-pre-wrap">{note.body}</p>
        {note.author === "user" && !superseded.has(note.id) && <button className="button" disabled={saving}
          onClick={() => { setEditing(note); setBody(note.body); }}>Edit / Supersede</button>}
      </article>)}
      {(hash || editing) && <>
        <label>{editing ? "Superseding note" : "Add note"}
          <textarea rows={3} value={body} maxLength={8192} disabled={saving} onChange={event => setBody(event.target.value)} />
        </label>
        <div className="actions">
          <button className="button primary" disabled={saving || !body.trim()} onClick={() => save(async () => {
            await catalogAddNote(editing?.target_kind ?? "file", editing?.target_key ?? hash!, body.trim(), editing?.id);
            setEditing(undefined);
            setBody("");
          })}>{editing ? "Save superseding note" : "Save note"}</button>
          {editing && <button className="button" disabled={saving}
            onClick={() => { setEditing(undefined); setBody(""); }}>Cancel edit</button>}
        </div>
      </>}
      {error && <p role="alert">{error}</p>}
    </section>
  </>;
}

export function FileInspector({ file, state, preview, close }: CatalogProps & {
  file: CatalogFile;
  close: () => void;
}) {
  const reports = state.folderReports;
  const [history, setHistory] = useState<CatalogHistory>();
  const [revision, setRevision] = useState(0);
  const [error, setError] = useState(false);
  useEffect(() => {
    let current = true;
    setError(false);
    void catalogFileHistory(String(file.id)).then(result => {
      if (current) setHistory(result);
    }).catch(() => { if (current) setError(true); });
    return () => { current = false; };
  }, [file.id, revision]);

  const batch = state.cleanedOutputs.find(item => item.exists && item.id === file.run_id
    && sameFolder(item.output_folder, file.output_dir));
  const root = file.output_dir.replace(/\/+$/, "") + "/";
  const relative = file.output_path?.startsWith(root) ? file.output_path.slice(root.length) : undefined;
  return <Dialog label="File timeline and notes" onCancel={close}>
    <div className="file-inspector stack">
      <div className="actions justify-between">
        <h2>File timeline and notes</h2>
        <button onClick={close}>Close</button>
      </div>
      <div className="catalog-path">
        <h3>Original input (may contain personal data)</h3>
        <p>{file.source_path}</p>
        <small>SHA-256 {file.source_sha256 ?? "Unavailable"}</small>
      </div>
      <div className="catalog-path">
        <h3>Cleaned output</h3>
        <p>{file.output_path ?? "No cleaned output"}</p>
        {file.output_path && <small>SHA-256 {file.output_sha256 ?? "Unavailable"}</small>}
      </div>
      <FileStatus file={file} reports={reports} />
      <div className="actions">
        {batch && relative && <button className="button" onClick={() => preview(batch.id, relative)}>
          Preview cleaned file
        </button>}
        {batch && <RevealOutput state={state} batch={batch} />}
        {file.output_dir && <VerifyFolder folder={file.output_dir} reports={reports} save={state.saveFolderReport} />}
      </div>
      {error && <p role="alert">Could not load file history.</p>}
      {!history && !error && <p className="muted">Loading file history…</p>}
      {history && <>
        <Timeline files={history.files} reports={reports} />
        <Annotations history={history} hash={file.source_sha256 ?? file.output_sha256}
          refresh={() => setRevision(value => value + 1)} />
      </>}
    </div>
  </Dialog>;
}
