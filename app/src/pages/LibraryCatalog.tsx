import { useEffect, useState } from "react";
import { TabList } from "../components/ui/Tabs";
import { RevealOutput } from "../components/CleanedOutputActions";
import { FolderBadge, VerificationBadge, VerifyFolder, type Reports } from "../components/CatalogStatus";
import { readableFolder } from "../lib/desktop";
import {
  catalogFiles, catalogRuns, catalogSweep, type CatalogFile, type CatalogRun,
} from "../lib/native";
import { sameFolder, type AppState } from "../hooks/useApp";
import { actorName, policyName, FileStatus, Outcome, filters } from "./CatalogDetails";
import { FileInspector } from "./FileInspector";

const lenses = ["Runs", "Files", "Needs attention"] as const;
type Lens = typeof lenses[number];
type Filter = keyof typeof filters;
const pageSize = 50;
type Sweep = Awaited<ReturnType<typeof catalogSweep>>;

export type CatalogProps = {
  state: AppState;
  preview: (batchId: string, relativePath: string) => void;
};

function RunRow({ run, state, open }: {
  state: AppState;
  run: CatalogRun;
  open: () => void;
}) {
  const batch = state.cleanedOutputs.find(item => item.exists && item.id === run.run_id
    && sameFolder(item.output_folder, run.output_dir));
  const report = state.folderReports.get(run.output_dir);
  return <li className="catalog-row stack">
    <div className="actions justify-between">
      <h3>{readableFolder(run.output_dir).name}</h3>
      {report ? <FolderBadge report={report} />
        : <VerificationBadge scope={run.verification_scope} kept={run.kept_columns_count} />}
    </div>
    <p>{new Date(run.completed_at ?? run.started_at).toLocaleString()} · {actorName(run.actor)} · {policyName(run.policy_mode)}
      {run.status !== "completed" && <> · {run.status}</>}</p>
    <p className="muted">{run.cleaned_count} cleaned · {run.skipped_count} skipped · {run.failed_count} failed · {run.kept_columns_count} kept columns</p>
    <div className="actions">
      <button className="button" onClick={open}>View files</button>
      {batch && <>
        <RevealOutput state={state} batch={batch} />
        <button className="button" disabled={!!state.scrubBusy || !state.models || state.running || state.installing || state.modelBusy}
          onClick={() => state.indexCleanedOutput(batch, false)}>Index output</button>
      </>}
      <VerifyFolder folder={run.output_dir} reports={state.folderReports} save={state.saveFolderReport} />
    </div>
  </li>;
}

function FileTable({ files, reports, select }: {
  files: CatalogFile[];
  reports: Reports;
  select: (file: CatalogFile) => void;
}) {
  return <table className="catalog-files" aria-label="Catalog files">
    <thead><tr>
      <th scope="col">Input (contains original data)</th>
      <th scope="col">Cleaned output</th>
      <th scope="col">Outcome</th>
      <th scope="col">Verification &amp; disk</th>
    </tr></thead>
    <tbody>{files.map(file => <tr key={file.id} onClick={() => select(file)}>
      <td><button className="text-primary text-left font-medium hover:underline">
        {readableFolder(file.source_path).name}
      </button></td>
      <td>{file.output_path ? readableFolder(file.output_path).name : "—"}</td>
      <td><Outcome file={file} />
        <span className="chip neutral" title={file.run_id}>Run {file.run_id.slice(0, 8)}</span>
      </td>
      <td><FileStatus file={file} reports={reports} /></td>
    </tr>)}</tbody>
  </table>;
}

export function LibraryCatalog(props: CatalogProps) {
  const { state } = props;
  const [lens, setLens] = useState<Lens>(state.catalogRun ? "Files" : "Runs");
  const [runId, setRunId] = useState(state.catalogRun);
  const [filter, setFilter] = useState<Filter>("all");
  const [search, setSearch] = useState("");
  const [offset, setOffset] = useState(0);
  const [result, setResult] = useState<{ lens: Lens; rows: CatalogRun[] | CatalogFile[] }>();
  const [error, setError] = useState(false);
  const [selected, setSelected] = useState<CatalogFile>();
  const [check, setCheck] = useState(0);
  const [sweep, setSweep] = useState<{ counts: Sweep; time: Date }>();
  const [sweepError, setSweepError] = useState(false);
  const [attention, setAttention] = useState(0);
  const runs = lens === "Runs";
  const needsAttention = lens === "Needs attention";
  const page = result?.lens === lens ? result.rows : undefined;

  useEffect(() => {
    let current = true;
    setSweepError(false);
    setSweep(undefined);
    void catalogSweep().then(counts => {
      if (!current) return;
      if (typeof counts?.present !== "number") throw new Error();
      setSweep({ counts, time: new Date() });
    }).catch(() => { if (current) setSweepError(true); });
    return () => { current = false; };
  }, [check]);

  // Slice 1 returns arrays without totals. Count the same filter as the tab,
  // including recorded exclusions and live disk issues, without double counting.
  useEffect(() => {
    let current = true;
    async function count() {
      let total = 0;
      while (current) {
        const files = await catalogFiles({ filter: "needs_attention", offset: total, limit: 200 });
        if (!Array.isArray(files)) throw new Error();
        total += files.length;
        if (files.length < 200) {
          if (current) setAttention(total);
          break;
        }
      }
    }
    void count().catch(() => { if (current) setAttention(0); });
    return () => { current = false; };
  }, [check]);

  useEffect(() => {
    let current = true;
    setResult(undefined);
    setError(false);
    const query = { search: search.trim(), offset, limit: pageSize + 1 };
    const request = runs ? catalogRuns(query) : catalogFiles({
      ...query, runId: needsAttention ? undefined : runId, filter: needsAttention ? "needs_attention" : filter,
    });
    void request.then(rows => {
      if (!current) return;
      if (!Array.isArray(rows)) throw new Error();
      if (!rows.length && offset) setOffset(0);
      else setResult({ lens, rows });
    }).catch(() => { if (current) setError(true); });
    return () => { current = false; };
  }, [lens, runs, needsAttention, runId, filter, search, offset, check]);

  function selectLens(next: Lens, id?: string) {
    setLens(next);
    setRunId(id);
    setSearch("");
    setFilter("all");
    setOffset(0);
  }

  return <section className="card stack library-catalog" aria-label="File and process catalog">
    <div className="actions justify-between">
      <TabList label="Catalog views" items={lenses} active={lens} select={selectLens}
        idFor={(_, i) => `catalog-${i}`}
        renderLabel={tab => <>{tab}{tab === "Needs attention" && attention > 0 &&
          <span className="chip warning">{attention}</span>}</>} />
      <button className="button" disabled={state.installing} onClick={() => setCheck(value => value + 1)}>Check files</button>
    </div>
    <div className="actions muted" aria-live="polite">
      {sweepError ? "Could not check files." : !sweep ? "Checking files…" : <>
        <span>Last checked {sweep.time.toLocaleTimeString()}</span>
        <span>Present {sweep.counts.present}</span>
        <span>Possibly changed {sweep.counts.possibly_changed}</span>
        <span>Missing {sweep.counts.missing}</span>
        <span>Unavailable {sweep.counts.unavailable}</span>
      </>}
    </div>
    {lenses.map((tab, i) => <div key={tab} role="tabpanel" className="stack" hidden={tab !== lens}
      id={`panel-catalog-${i}`} aria-labelledby={`tab-catalog-${i}`}>
      {tab === lens && <>
        {needsAttention && <p className="muted">Review skipped or failed files, kept columns and outputs that may have changed, are missing or are unavailable.</p>}
        <input type="search" aria-label={runs ? "Search runs" : "Search files"}
          placeholder={runs ? "Search runs by folder, actor or run ID" : "Search input and output paths"}
          value={search} onChange={event => { setSearch(event.target.value); setOffset(0); }} />
        {lens === "Files" && <div className="actions catalog-filters">
          {(Object.keys(filters) as Filter[]).map(key => <button key={key} className="chip"
            aria-pressed={key === filter} onClick={() => { setFilter(key); setOffset(0); }}>{filters[key]}</button>)}
          {runId && <span className="chip">Run {runId}
            <button onClick={() => { setRunId(undefined); setOffset(0); }}>Clear filter</button>
          </span>}
        </div>}
        {error && <p className="muted">Could not load the catalog.</p>}
        {!error && !page && <p className="muted">Loading {lens.toLowerCase()}…</p>}
        {page?.length === 0 && <p className="muted">
          {search || runId || filter !== "all" ? "No matching results." : runs
            ? "No catalog runs yet. Runs created before this catalog existed cannot be reconstructed automatically. Earlier exports remain in Cleaned outputs."
            : needsAttention ? "No files need attention." : "No files in the catalog yet."}
        </p>}
        {page && page.length > 0 && <>
          {runs ? <ol aria-label="Catalog runs">{(page as CatalogRun[]).slice(0, pageSize).map(run =>
            <RunRow key={run.run_id} run={run} state={state}
              open={() => {
                selectLens("Files", run.run_id);
                document.getElementById("tab-catalog-1")?.focus();
              }} />)}</ol>
            : <FileTable files={(page as CatalogFile[]).slice(0, pageSize)} reports={state.folderReports} select={setSelected} />}
          {(offset > 0 || page.length > pageSize) && <div className="actions">
            <button className="button" disabled={!offset} onClick={() => setOffset(offset - pageSize)}>Previous {runs ? "runs" : "files"}</button>
            <span className="muted">{offset + 1}–{offset + Math.min(page.length, pageSize)}</span>
            <button className="button" disabled={page.length <= pageSize} onClick={() => setOffset(offset + pageSize)}>Next {runs ? "runs" : "files"}</button>
          </div>}
        </>}
      </>}
    </div>)}
    {selected && <FileInspector {...props} file={selected} close={() => setSelected(undefined)} />}
  </section>;
}
