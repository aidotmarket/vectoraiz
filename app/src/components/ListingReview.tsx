import {EstateAuthority, type EstateMandate, type EstateCustodyEntry} from "./EstateAuthority";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { invoke, type PublishDraft } from "../lib/native";

interface Current { pack_id: string; generation: string; review_hash: string }
interface Entry { location: string; kind: string; value: string | null; warning: boolean }
interface Review { staged_artifacts?: {artifact: string}[]; metadata_inventory: Entry[]; projection_inventory?: Entry[]; warnings: string[]; exclusions: string[]; accepted_review_hash: string | null }
interface Source { source: string; artifact: string; format: string; supported: boolean; refusal?: string | null; projection_summary?: {mandatory_drops: Record<string, number>; hidden_locations: string[]; included_pdf_segments?: {invisible: number; off_page: number}; warning?: string} }
interface Sources { pack_id: string; sources: Source[]; protected_columns: string[] }
interface Built { current: Current; review: Review; source_mapping?: Record<string, string> }
const PAGE = 50;
const failure = (cause: unknown) => typeof cause === "object" && cause !== null && "reason" in cause ? String(cause.reason) : String(cause);
function editable(entry: Entry, protectedColumns: string[] | undefined) {
  const key = entry.location;
  return entry.value !== null && ((key.startsWith("projection/") && entry.kind.endsWith(": included")) || (entry.kind === "text" && (key === "README.md" || key === "examples/query.py" || key.startsWith("originals-0001.zip!document-")))
    || ((entry.kind === "Office text" || entry.kind === "Office typed value") && key.endsWith("/text") && !key.includes("}numLit[") && !key.includes("}numCache["))
    || (entry.kind === "Office attribute" && ["name", "displayName", "descr", "title", "tooltip", "errorTitle", "error", "promptTitle", "prompt", "text"].some(attribute => key.endsWith(`/@{}${attribute}`)))
    || key === "examples/query.json/query"
    || ((key.startsWith("documents.parquet/column/") || key.startsWith("chunks.parquet/column/")) && key.endsWith("/name") && protectedColumns !== undefined && !protectedColumns.includes(entry.value))
    || (key.startsWith("documents.parquet/id/") && key.endsWith("/column/2"))
    || (key.startsWith("chunks.parquet/id/") && key.endsWith("/column/4")));
}

function ProjectionSummary({summary}: {summary: NonNullable<Source["projection_summary"]>}) {
  const [search, setSearch] = useState("");
  const [page, setPage] = useState(0);
  const locations = summary.hidden_locations.filter(location => location.toLocaleLowerCase().includes(search.toLocaleLowerCase()));
  return <details><summary>Private extraction counts and hidden locations ({summary.hidden_locations.length} hidden nodes)</summary>
    <p>{Object.entries(summary.mandatory_drops).map(([category, count]) => `${category}: ${count}`).join("; ")}</p>
    {summary.included_pdf_segments && <p>Included PDF segments: invisible {summary.included_pdf_segments.invisible}; off-page {summary.included_pdf_segments.off_page}. {summary.warning}</p>}
    <label>Find hidden locations<input type="search" value={search} onChange={event => {setSearch(event.target.value); setPage(0);}} /></label>
    <ul>{locations.slice(page * PAGE, (page + 1) * PAGE).map(location => <li key={location}>{location}: hidden, omitted by default</li>)}</ul>
    <button disabled={page === 0} onClick={() => setPage(value => value - 1)}>Previous hidden locations</button>
    <button disabled={(page + 1) * PAGE >= locations.length} onClick={() => setPage(value => value + 1)}>More hidden locations</button>
  </details>;
}

function ListingDraft({ current, artifacts, draft }: {
  current: Current;
  artifacts: {artifact: string}[];
  draft?: PublishDraft;
}) {
  const [handoff, setHandoff] = useState("");
  const [busy, setBusy] = useState(false);
  const [feedback, setFeedback] = useState("");
  async function prepare(form: HTMLFormElement) {
    const draft = Object.fromEntries(new FormData(form));
    setBusy(true);
    setFeedback("");
    setHandoff("");
    try {
      const result = await invoke<{handoff: string}>("get_listing_handoff", {
        current,
        request: {
          draft,
          target: {type: "gateway", names: artifacts.map(file => file.artifact.slice(file.artifact.lastIndexOf("/") + 1))},
        },
      });
      setHandoff(result.handoff);
    } catch (cause) {
      setFeedback(failure(cause));
    } finally {
      setBusy(false);
    }
  }

  return <section className="stack" aria-label="ai.market draft">
    <h3>Prepare an ai.market draft</h3>
    <p>Use this handoff with the matching package in your paired Gateway. The draft stays local until you submit it on ai.market.</p>
    <form className="stack" onSubmit={event => {
      event.preventDefault();
      void prepare(event.currentTarget);
    }} onChange={() => {setHandoff(""); setFeedback("");}}>
      <fieldset className="stack" disabled={busy}>
        <label>Title<input name="title" required maxLength={255} defaultValue={draft?.title} /></label>
        <label>Brief<textarea name="brief" maxLength={4000} defaultValue={draft?.brief} /></label>
        <label>Description<textarea name="description" maxLength={10000} defaultValue={draft?.description} /></label>
        <label>Category<input name="category" maxLength={200} defaultValue={draft?.category} /></label>
        <label>Tags<input name="tags" maxLength={1000} defaultValue={draft?.tags} /></label>
        <label><input type="checkbox" required />I checked the data provenance and have the rights to list this package.</label>
        <button className="button primary" type="submit">{busy ? "Preparing draft…" : "Prepare listing handoff"}</button>
      </fieldset>
    </form>
    {handoff && <>
      <textarea aria-label="Listing handoff" readOnly value={handoff} />
      <button className="button" onClick={async () => {
        try {
          await navigator.clipboard.writeText(handoff);
          setFeedback("Handoff copied.");
        } catch {
          setFeedback("Select the handoff above to copy it manually.");
        }
      }}>Copy listing handoff</button>
    </>}
    {feedback && <p role="status">{feedback}</p>}
  </section>;
}

export function ListingReview({ onStaged, draft }: { onStaged: (staged: boolean) => void; draft?: PublishDraft }) {
  const [sources, setSources] = useState<Sources>();
  const [sourceSearch, setSourceSearch] = useState("");
  const [sourcePage, setSourcePage] = useState(0);
  const [excluded, setExcluded] = useState<string[]>([]);
  const [includeHidden, setIncludeHidden] = useState(false);
  const [privateProjection, setPrivateProjection] = useState(false);
  const [terms, setTerms] = useState("");
  const [edits, setEdits] = useState<Record<string, string>>({});
  const [built, setBuilt] = useState<Built>();
  const [dirty, setDirty] = useState(true);
  const [confirmed, setConfirmed] = useState(false);
  const [search, setSearch] = useState("");
  const [page, setPage] = useState(0);
  const [warningPage, setWarningPage] = useState(0);
  const [editing, setEditing] = useState<{entry: Entry; index: number; value: string}>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [message, setMessage] = useState("");
  const heading = useRef<HTMLHeadingElement>(null);
  const alive = useRef(true);
  const mutation = useRef(0);
  const invalidation = useRef<Promise<unknown>>(Promise.resolve());
  useLayoutEffect(() => { if (built) heading.current?.focus(); }, [built?.current.generation]);
  async function load() {
    setBusy(true); setError("");
    try { const result = await invoke<Sources>("listing_sources"); if (alive.current) setSources(result); }
    catch (cause) { if (alive.current) setError(failure(cause)); }
    finally { if (alive.current) setBusy(false); }
  }
  useEffect(() => { alive.current = true; void load(); return () => { alive.current = false; }; }, []);

  function changed() {
    onStaged(false);
    mutation.current++; setDirty(true); setConfirmed(false); setMessage("Changes need a new preview. Previous acceptance is invalidated.");
    if (built && !dirty) {
      invalidation.current = invoke("listing_invalidate", {current: built.current}).catch(cause => {
        if (alive.current) setError(failure(cause));
      });
    }
  }
  async function rebuild() {
    if (!sources) return;
    const version = mutation.current;
    setBusy(true); setError(""); setConfirmed(false); setMessage("");
    try {
      await invalidation.current;
      const result = await invoke<Built>("listing_rebuild", {packId: sources.pack_id, changes: {edits, exclusions: excluded, identity_terms: terms.split(/\r?\n/).map(term => term.trim()).filter(Boolean), origin: built?.current ?? null, include_hidden: includeHidden}});
      if (!alive.current || version !== mutation.current) return;
      onStaged(result.review.accepted_review_hash === result.current.review_hash);
      setBuilt(result); setDirty(false); setPage(0); setWarningPage(0); setSearch(""); setMessage("Preview rebuilt from delivered bytes. Review the full inventory before accepting.");
    } catch (cause) { if (alive.current) {onStaged(false); setDirty(true); setError(failure(cause));} }
    finally { if (alive.current) setBusy(false); }
  }
  async function accept() {
    if (!built || dirty || !confirmed) return;
    const version = mutation.current;
    setBusy(true); setError("");
    try {
      const review = await invoke<Review>("listing_review", {current: built.current, accept: true});
      if (alive.current && version === mutation.current) {
        const accepted = review.accepted_review_hash === built.current.review_hash;
        onStaged(accepted);
        setBuilt({...built, review});
        setMessage(accepted ? "This exact generation is accepted for transfer. Destination checks still apply." : "");
      }
    } catch (cause) { if (alive.current) { onStaged(false); setDirty(true); setConfirmed(false); setError(failure(cause)); } }
    finally { if (alive.current) setBusy(false); }
  }
  const needle = search.toLocaleLowerCase();
  const entries = (privateProjection ? built?.review.projection_inventory : built?.review.metadata_inventory)?.filter(entry => `${entry.location} ${entry.kind} ${entry.value ?? "Unknown / absent"}`.toLocaleLowerCase().includes(needle)) ?? [];
  const warnings = built?.review.warnings.filter(warning => warning.toLocaleLowerCase().includes(needle)) ?? [];
  const sourceEntries = sources?.sources.filter(source => `${source.source} ${source.format} ${built?.source_mapping?.[source.source] ?? source.artifact} ${source.refusal ?? ""}`.toLocaleLowerCase().includes(sourceSearch.toLocaleLowerCase())) ?? [];
  const unsupported = sources?.sources.some(source => !source.supported && !excluded.includes(source.source));
  const allExcluded = sources?.sources.every(source => excluded.includes(source.source));
  return <section className="card stack" aria-labelledby="listing-review-title" aria-busy={busy}>
    <h2 id="listing-review-title">What your buyer receives</h2>
    <p>The seller attests: chunks, embeddings and metadata; no source files are delivered.</p>
    <p>This private review shows the actual delivered files and metadata. Source documents stay on this computer. Names inside the content can identify their source.</p>
    {error && <p role="alert">{error}</p>}
    {!sources && <button disabled={busy} onClick={() => void load()}>Retry loading documents</button>}
    {sources && <>
      <fieldset disabled={busy}><legend>Documents to include</legend>
        <p>Exclude unsupported source documents. These source names and their neutral-name mapping stay private.</p>
        <label>Find source documents<input type="search" value={sourceSearch} onChange={event => {setSourceSearch(event.target.value); setSourcePage(0);}} /></label>
        <p>{sourceEntries.length} source documents</p>
        {sourceEntries.slice(sourcePage * PAGE, (sourcePage + 1) * PAGE).map(source => <div key={source.source}><label>
          <input type="checkbox" checked={!excluded.includes(source.source)} onChange={event => {changed(); setExcluded(old => event.target.checked ? old.filter(value => value !== source.source) : [...old, source.source]);}} />
          Include {source.source} → {built?.source_mapping?.[source.source] ?? source.artifact} ({source.supported ? "supported" : `unsupported: ${source.refusal ?? "exclude or re-ingest"}`})
        </label><span> Source format: {source.format.toUpperCase()}</span>{source.projection_summary && <ProjectionSummary summary={source.projection_summary} />}</div>)}
        <button disabled={sourcePage === 0} onClick={() => setSourcePage(value => value - 1)}>Previous documents</button>
        <button disabled={(sourcePage + 1) * PAGE >= sourceEntries.length} onClick={() => setSourcePage(value => value + 1)}>More documents</button>
        <label><input type="checkbox" checked={includeHidden} onChange={event => {changed(); setIncludeHidden(event.target.checked);}} />Include supported hidden content (omitted by default). Rebuild and review its private locations before accepting.</label>
        <label>Private identity terms, one per line<textarea value={terms} onChange={event => {changed(); setTerms(event.target.value);}} /></label>
      </fieldset>
      {unsupported && <p>Unsupported source documents block rebuilding until you exclude them.</p>}
      <button disabled={busy || unsupported || allExcluded || !!editing} onClick={() => void rebuild()}>{busy ? "Working…" : "Rebuild purchaser preview"}</button>
    </>}
    {built && <>
      <h3 ref={heading} tabIndex={-1}>Delivered inventory</h3>
      <p>Generation {built.current.generation}. {built.review.metadata_inventory.length} complete values and locations; {built.review.warnings.length} warnings. Unknown measurements are shown explicitly.</p>
      {dirty && <p>Changes pending: rebuild before accepting or transferring.</p>}
      <label><input type="checkbox" checked={privateProjection} onChange={event => {setPrivateProjection(event.target.checked); setPage(0);}} />Show private projection nodes and omissions</label>
      {privateProjection && <p>Private source projection: inclusion status and mandatory omissions. These records are separate from the delivered inventory.</p>}
      <label>Search delivered inventory<input type="search" value={search} onChange={event => {setSearch(event.target.value); setPage(0); setWarningPage(0);}} /></label>
      <ul aria-label="Delivered warnings">{warnings.slice(warningPage * PAGE, (warningPage + 1) * PAGE).map((warning, index) => <li key={index}>Warning: {warning}</li>)}</ul>
      <button disabled={warningPage === 0} onClick={() => setWarningPage(value => value - 1)}>Previous warnings</button>
      <button disabled={(warningPage + 1) * PAGE >= warnings.length} onClick={() => setWarningPage(value => value + 1)}>More warnings</button>
      <p aria-live="polite">{entries.length} matching entries; {warnings.length} matching warnings. Page {page + 1} of {Math.max(1, Math.ceil(entries.length / PAGE))}.</p>
      <ol start={page * PAGE + 1}>
        {entries.slice(page * PAGE, (page + 1) * PAGE).map((entry, index) => <li key={`${entry.location}:${entry.kind}:${index}`}>
          <strong>{entry.location}</strong> <span>({entry.kind})</span>
          {entry.warning && <p>Warning: identity or confidential-looking content at this location. You may accept it or edit/exclude and rebuild.</p>}
          <pre tabIndex={0}>{entry.value ?? "Unknown / absent"}</pre>
          {privateProjection && entry.location.startsWith("projection/") && entry.value !== null && <label><input type="checkbox" checked={!excluded.includes(entry.location)} disabled={busy} onChange={event => {changed(); setExcluded(old => event.target.checked ? old.filter(v => v !== entry.location) : [...old, entry.location]);}} />Retain this projection node (hidden content also requires inclusion above)</label>}
          {editable(entry, sources?.protected_columns) && <button id={`listing-edit-${index}`} disabled={busy} onClick={() => setEditing({entry, index, value: edits[entry.location] ?? entry.value ?? ""})}>Edit {entry.location}</button>}
        </li>)}
      </ol>
      <button disabled={page === 0} onClick={() => setPage(value => value - 1)}>Previous inventory page</button>
      <button disabled={(page + 1) * PAGE >= entries.length} onClick={() => setPage(value => value + 1)}>Next inventory page</button>
      {editing && <fieldset disabled={busy}><legend>Edit reviewed value at {editing.entry.location}</legend>
        <label>Replacement value<textarea autoFocus value={editing.value} onChange={event => setEditing({...editing, value: event.target.value})} /></label>
        <button onClick={() => {changed(); setEdits(old => ({...old, [editing.entry.location]: editing.value})); const index = editing.index; setEditing(undefined); document.getElementById(`listing-edit-${index}`)?.focus();}}>Apply change and require rebuild</button>
        <button onClick={() => {const index = editing.index; setEditing(undefined); document.getElementById(`listing-edit-${index}`)?.focus();}}>Cancel edit</button>
      </fieldset>}
      <label><input type="checkbox" checked={confirmed} disabled={busy || dirty || !!editing} onChange={event => setConfirmed(event.target.checked)} />I reviewed the complete purchaser inventory and accept its warnings and unknown values.</label>
      <button disabled={busy || dirty || !confirmed || !!editing || !!built.review.accepted_review_hash} onClick={() => void accept()}>Accept this exact generation</button>
      {built.review.accepted_review_hash && !dirty && <p>Accepted review: {built.review.accepted_review_hash}</p>}
      {!dirty && built.review.accepted_review_hash === built.current.review_hash && !!built.review.staged_artifacts?.length &&
        // A new draft resets the handoff and requires a fresh manual attestation.
        <ListingDraft key={JSON.stringify([built.current.generation, draft])} draft={draft}
          current={built.current} artifacts={built.review.staged_artifacts} />}
    </>}
    <p role="status">{message}</p>
  </section>;
}

type ScanRow = { id: number; item_id: number; entity: string | null; location: string | null; reason: string | null };
type ScanPage = {
  run: string | null;
  state: "" | "pending" | "complete" | "interrupted" | "stale";
  findings: number;
  exclusions: number;
  scanned_items: number;
  rows: ScanRow[];
  next_cursor: number | null;
};

const estateEntities: Record<string, string> = {
  person: "Person name", email: "Email address", phone: "Phone number", iban: "IBAN",
  address: "Address", national_id: "National identifier", personal_column: "Personal data column",
  labelled_candidate: "Labelled identifier needs review",
};

export function EstateScanReview({ generation }: { generation: string }) {
  const [locale, setLocale] = useState("en-US");
  const [page, setPage] = useState<ScanPage>();
  const [cursor, setCursor] = useState<number | null>(null);
  const [refresh, setRefresh] = useState(0);
  const [working, setWorking] = useState(false);
  const [error, setError] = useState("");

  useEffect(() => {
    let active = true;
    let timer: number | undefined;
    async function read() {
      try {
        const view = await invoke<ScanPage>("estate_scan_page", { generation, cursor });
        if (!active) return;
        setPage(view);
        if (view.state === "pending") timer = window.setTimeout(read, 1000);
      } catch (cause) {
        if (active) setError(failure(cause));
      }
    }
    void read();
    return () => { active = false; window.clearTimeout(timer); };
  }, [generation, cursor, refresh]);

  async function start() {
    setWorking(true);
    setError("");
    try {
      await invoke("estate_scan_start", { generation, locale });
      setPage(undefined);
      setCursor(null);
      setRefresh(value => value + 1);
    } catch (cause) {
      setError(failure(cause));
    } finally {
      setWorking(false);
    }
  }

  async function cancel() {
    if (!page?.run) return;
    setError("");
    try {
      await invoke("estate_scan_cancel", { job: page.run });
    } catch (cause) {
      setError(failure(cause));
    }
  }

  return <section aria-label="Offline personal-data scan">
    <h3>Offline personal-data scan</h3>
    <label>Primary locale <select value={locale} onChange={event => setLocale(event.target.value)}
      disabled={working || page?.state === "pending"}>
      <option value="en-US">English (US)</option><option value="en-GB">English (UK)</option>
      <option value="de-DE">German</option><option value="fr-FR">French</option><option value="nl-NL">Dutch</option>
    </select></label>
    <button disabled={working || page?.state === "pending"} onClick={() => void start()}>
      {page?.run ? "Scan again" : "Start offline scan"}
    </button>
    {page?.state === "pending" && <button onClick={() => void cancel()}>Cancel scan</button>}
    {error && <p role="alert">{error}</p>}
    <div aria-live="polite">
      {page?.state === "pending" && <p>Scanning the inventory locally…</p>}
      {page?.state === "interrupted" && <p>Scan interrupted. Start a fresh scan to review the inventory.</p>}
      {page?.state === "stale" && <p>The inventory or scanner changed. Refresh the inventory and scan again.</p>}
      {page?.state === "complete" && <>
        <p>{page.scanned_items} items scanned. {page.exclusions} items excluded.</p>
        {page.scanned_items > 0 && <p>{page.findings ? `${page.findings} findings` : "No findings in scanned content"}</p>}
      </>}
    </div>
    {!!page?.rows.length && <table>
      <caption>Private scan report</caption>
      <thead><tr><th>Inventory item</th><th>Location</th><th>Finding or exclusion</th></tr></thead>
      <tbody>{page.rows.map(row => <tr key={row.id}><td>{row.item_id}</td>
        <td>{row.location ?? "Whole item"}</td>
        <td>{row.reason ?? estateEntities[row.entity ?? ""] ?? "Review required"}</td>
      </tr>)}</tbody>
    </table>}
    {page?.state === "complete" && page.run && <EstatePackageReview key={page.run} generation={generation} scanRun={page.run} />}
    {cursor !== null && <button onClick={() => setCursor(null)}>First findings</button>}
    {page?.next_cursor != null && <button onClick={() => setCursor(page.next_cursor)}>More findings</button>}
  </section>;
}

type EstateInventoryChoice = {
  item_id: number;
  root_id: number;
  source_path?: string;
  relative_path?: string;
  format: string;
  kind: string;
  ordinal?: number;
  content_date: number | null;
  mime_part: number[];
};
type EstateChoices = { rows: EstateInventoryChoice[]; next_cursor: number | null };
type EstateCard = Record<string, unknown> & { document_count: number; table_count: number; scan_outcome: "no_findings" | "findings_reviewed" };
type EstateReviewResult = {
  current: Current;
  review: Review & { estate: { authority_revision: string; card: EstateCard; zip: { size: number; sha256: string }; sample: { mode: "none" | "standalone"; name?: string; sha256?: string } } };
  member_index: { version: number; members: { name: string; kind: string; parent_message?: string; content_date?: string }[] };
};
type EstateMember = { name: string; value: string; next_member: number | null; sample_transform_count: number };
type EstateFilters = { root: string; folder: string; format: string; from: string; until: string; findingIds: string };

const blankEstateFilters: EstateFilters = { root: "", folder: "", format: "", from: "", until: "", findingIds: "" };

const savedEstateReview = "vectoraiz.estate-review";

function EstatePackageReview({generation, scanRun}: {generation: string; scanRun: string}) {
  const [filters, setFilters] = useState(blankEstateFilters);
  const [query, setQuery] = useState(blankEstateFilters);
  const [choices, setChoices] = useState<EstateChoices>();
  const [cursor, setCursor] = useState<number | null>(null);
  const [selection, setSelection] = useState<EstateInventoryChoice[]>([]);
  const [description, setDescription] = useState("");
  const [sourceDescription, setSourceDescription] = useState("");
  const [identityTerms, setIdentityTerms] = useState("");
  const [destinationScope, setDestinationScope] = useState("");
  const [dateFrom, setDateFrom] = useState("");
  const [dateUntil, setDateUntil] = useState("");
  const [sample, setSample] = useState("");
  const [table, setTable] = useState("");
  const [result, setResult] = useState<EstateReviewResult>();
  const [member, setMember] = useState<EstateMember>();
  const [memberNumber, setMemberNumber] = useState(0);
  const [confirmed, setConfirmed] = useState(false);
  const [working, setWorking] = useState<"stage" | "accept" | "transfer" | "preview" | "edit" | "load" | "withdraw">();
  const [withdrawalRevision, setWithdrawalRevision] = useState<string>();
  const [route, setRoute] = useState<"package" | "gateway" | "bucket">("package");
  const [destination, setDestination] = useState("");
  const [bucket, setBucket] = useState("");
  const [region, setRegion] = useState("");
  const [error, setError] = useState("");
  const [receipt, setReceipt] = useState("");

  useEffect(() => {
    let active = true;
    const after = query.from ? Date.parse(query.from) / 1000 : null;
    const before = query.until ? Date.parse(query.until) / 1000 + 86399 : null;
    void invoke<EstateChoices>("estate_inventory_page", {
      generation, cursor, filters: {
        status: "extracted", root_id: query.root ? Number(query.root) : null,
        folder: query.folder || null, format: query.format.trim().toLowerCase() || null,
        content_from: after, content_to: before,
      },
    }).then(page => { if (active) setChoices(page); })
      .catch(cause => { if (active) setError(failure(cause)); });
    return () => { active = false; };
  }, [generation, cursor, query]);

  useEffect(() => {
    let active = true;
    const saved = localStorage.getItem(savedEstateReview);
    if (!saved) return;
    let reference: {generation: string; scanRun: string; current: Current};
    try {
      reference = JSON.parse(saved);
    } catch {
      localStorage.removeItem(savedEstateReview);
      return;
    }
    if (reference?.generation !== generation || reference?.scanRun !== scanRun) return;
    setWorking("load");
    void invoke<EstateReviewResult>("estate_review_load", {current: reference.current})
      .then(review => { if (active) setResult(review); })
      .catch(cause => {
        if (!active) return;
        if (typeof cause === "object" && cause && "code" in cause && cause.code === "STALE_GENERATION") {
          localStorage.removeItem(savedEstateReview);
        }
        setError(failure(cause));
      }).finally(() => { if (active) setWorking(undefined); });
    return () => { active = false; };
  }, [generation, scanRun]);

  async function stage(mandate: EstateMandate, custodyRecords: EstateCustodyEntry[]) {
    setWorking("stage"); setError(""); setReceipt("");
    const inputs = {
      selection: {
        item_ids: selection.map(row => row.item_id),
        identity_terms: identityTerms.split(/\r?\n/).map(term => term.trim()).filter(Boolean),
        destination_scope: destinationScope.trim() || null,
      },
      card_edits: {description, source_description: sourceDescription, date_from: dateFrom || null, date_until: dateUntil || null},
      sample_choice: sample ? {mode: "standalone", item_id: Number(sample), table: table ? Number(table) : null} : {mode: "none"},
    };
    try {
      const authority = await invoke<{stamp: {revision: string}}>("estate_review_authority", {
        generation, mandate, custodyRecords, inputs,
      });
      const staged = await invoke<EstateReviewResult>("estate_stage_review", {
        generation, selection: inputs.selection, cardEdits: inputs.card_edits,
        sampleChoice: inputs.sample_choice, authorityRevision: authority.stamp.revision,
      });
      setResult(staged); setMember(undefined); setMemberNumber(0); setConfirmed(false);
      localStorage.setItem(savedEstateReview, JSON.stringify({generation, scanRun, current: staged.current}));
    } catch (cause) {
      setError(failure(cause));
    } finally { setWorking(undefined); }
  }

  async function edit() {
    if (!result) return;
    setWorking("edit"); setError("");
    try {
      await invoke("estate_review_invalidate", {current: result.current});
      localStorage.removeItem(savedEstateReview);
      setResult(undefined); setMember(undefined); setConfirmed(false); setReceipt("");
    } catch (cause) {
      if (typeof cause === "object" && cause && "code" in cause && cause.code === "STALE_GENERATION") {
        localStorage.removeItem(savedEstateReview);
        setResult(undefined); setMember(undefined); setConfirmed(false); setReceipt("");
      } else {
        setError(failure(cause));
      }
    } finally { setWorking(undefined); }
  }

  async function withdraw() {
    if (!result || withdrawalRevision !== result.review.estate.authority_revision) return;
    setWorking("withdraw"); setError("");
    try {
      await invoke("estate_withdraw_authority", {generation, revision: withdrawalRevision});
      setWithdrawalRevision(undefined);
      localStorage.removeItem(savedEstateReview);
      setResult(undefined); setMember(undefined); setConfirmed(false); setReceipt("");
    } catch (cause) {
      setError(failure(cause));
    } finally { setWorking(undefined); }
  }

  async function preview(index: number, publicSample = false) {
    if (!result) return;
    setWorking("preview"); setError("");
    try {
      const view = await invoke<EstateMember>("estate_review_preview", {
        current: result.current, member: index, sample: publicSample,
      });
      setMember(view); setMemberNumber(index);
    } catch (cause) { setError(failure(cause)); }
    finally { setWorking(undefined); }
  }

  async function accept() {
    if (!result || !confirmed) return;
    setWorking("accept"); setError("");
    try {
      const review = await invoke<EstateReviewResult["review"]>("estate_review_accept", {current: result.current});
      setResult({...result, review});
    } catch (cause) { setError(failure(cause)); }
    finally { setWorking(undefined); }
  }

  async function transfer() {
    if (!result?.review.accepted_review_hash) return;
    setWorking("transfer"); setError(""); setReceipt("");
    try {
      const target = route === "bucket"
        ? {kind: route, endpoint: destination.trim(), bucket: bucket.trim(), region: region.trim()}
        : route === "gateway"
          ? {kind: route, gateway_source: destination.trim()}
          : {kind: route, directory: destination.trim()};
      const stored = await invoke<{destination: string}>("estate_transfer", {current: result.current, target});
      setReceipt(stored.destination);
    } catch (cause) { setError(failure(cause)); }
    finally { setWorking(undefined); }
  }

  const findingIds = new Set(query.findingIds.split(/[,\s]+/).filter(Boolean).map(Number));
  const rows = choices?.rows.filter(row => !findingIds.size || findingIds.has(row.item_id)) ?? [];
  const selectedSample = selection.find(row => row.item_id === Number(sample));
  const sourceLabels = [...new Set(selection.map(row => row.root_id))].sort((a, b) => a - b).map(root => {
    const item = selection.find(row => row.root_id === root);
    return item?.relative_path ?? item?.source_path ?? "";
  });
  const card = result?.review.estate.card;

  function filterField(key: keyof EstateFilters, value: string) {
    setFilters(previous => ({...previous, [key]: value}));
  }

  function toggle(row: EstateInventoryChoice, checked: boolean) {
    if (!checked && Number(sample) === row.item_id) { setSample(""); setTable(""); }
    setSelection(previous => checked ? [...previous, row] : previous.filter(item => item.item_id !== row.item_id));
  }

  return <section className="stack" aria-label="Reviewed estate package" aria-busy={!!working}>
    <h3>Reviewed estate package</h3>
    <p>The ZIP contains reviewed derived text, table values, a data card and a member index.</p>
    {error && <p role="alert">{error}</p>}
    {!result && <>
      <form className="stack" onSubmit={event => {
        event.preventDefault(); setChoices(undefined); setCursor(null); setQuery({...filters});
      }}>
        <fieldset disabled={!!working}>
          <legend>Filter inventory</legend>
          <label>Folder within root<input value={filters.folder} onChange={event => filterField("folder", event.target.value)} /></label>
          <label>Root number<input type="number" min="1" value={filters.root} onChange={event => filterField("root", event.target.value)} /></label>
          <label>File extension<input value={filters.format} onChange={event => filterField("format", event.target.value)} /></label>
          <label>Content date from<input type="date" value={filters.from} onChange={event => filterField("from", event.target.value)} /></label>
          <label>Content date through<input type="date" value={filters.until} onChange={event => filterField("until", event.target.value)} /></label>
          <label>Inventory IDs from the scan report<input value={filters.findingIds} onChange={event => filterField("findingIds", event.target.value)} /></label>
          <button type="submit">Apply filters</button>
        </fieldset>
      </form>
      <fieldset disabled={!!working}>
        <legend>Items for the ZIP</legend>
        {choices && rows.length === 0 && <p>No matching entries on this page.</p>}
        {rows.map(row => <label key={row.item_id}>
          <input type="checkbox" checked={selection.some(item => item.item_id === row.item_id)}
            onChange={event => toggle(row, event.target.checked)} />
          {row.source_path ?? row.relative_path ?? row.kind} · {row.kind} · {row.format} · item {row.item_id}
        </label>)}
        {cursor !== null && <button onClick={() => setCursor(null)}>First entries</button>}
        {choices?.next_cursor != null && <button onClick={() => setCursor(choices.next_cursor)}>More entries</button>}
        <p>{selection.length} selected</p>
        {!!selection.length && <button onClick={() => { setSelection([]); setSample(""); setTable(""); }}>Clear selection</button>}
      </fieldset>
      <fieldset disabled={!!working}>
        <legend>Data card</legend>
        <label>Description<textarea value={description} onChange={event => setDescription(event.target.value)} /></label>
        <label>Source description<textarea value={sourceDescription} onChange={event => setSourceDescription(event.target.value)} /></label>
        <label>Private names to keep out of the release, one per line<textarea value={identityTerms} onChange={event => setIdentityTerms(event.target.value)} /></label>
        <label>Reviewed date range start<input type="date" value={dateFrom} onChange={event => setDateFrom(event.target.value)} /></label>
        <label>Reviewed date range end<input type="date" value={dateUntil} onChange={event => setDateUntil(event.target.value)} /></label>
        <label>Reviewed destination scope <input value={destinationScope} onChange={event => setDestinationScope(event.target.value)} />
          <small>For retained data, enter the exact scope from the retention decision.</small>
        </label>
        <label>Standalone public sample<select value={sample} onChange={event => {setSample(event.target.value); setTable("");}}>
          <option value="">None</option>
          {selection.map(row => <option key={row.item_id} value={row.item_id}>{row.source_path ?? row.relative_path ?? row.kind} · item {row.item_id}</option>)}
        </select></label>
        {selectedSample?.format === "xlsx" && <label>Sheet number<input type="number" min="1" value={table} onChange={event => setTable(event.target.value)} /></label>}
      </fieldset>
      <EstateAuthority key={selection.map(item => item.item_id).join(",")}
        generation={generation} itemIds={selection.map(item => item.item_id)}
        sourceLabels={sourceLabels}
        disabled={!!working} onReview={(mandate, records) => void stage(mandate, records)}
        onError={cause => setError(failure(cause))} />
      {working === "stage" && <button onClick={() => {
        void invoke("estate_stage_cancel", {generation}).catch(cause => setError(failure(cause)));
      }}>Cancel preparation</button>}
    </>}
    {result && card && <>
      <p>{card.document_count} documents and {card.table_count} tables. {card.scan_outcome === "no_findings" ? "No findings in scanned content." : "Scan findings were reviewed."}</p>
      <p>ZIP SHA-256 <code>{result.review.estate.zip.sha256}</code></p>
      {withdrawalRevision === result.review.estate.authority_revision ? <div className="stack" role="group" aria-label="Confirm mandate withdrawal">
        <p>Withdrawal permanently blocks release under this mandate.</p>
        <button disabled={!!working} onClick={() => void withdraw()}>Confirm withdrawal</button>
        <button disabled={!!working} onClick={() => setWithdrawalRevision(undefined)}>Cancel withdrawal</button>
      </div> : <button disabled={!!working} onClick={() => setWithdrawalRevision(result.review.estate.authority_revision)}>Withdraw local mandate</button>}
      <details open><summary>Exact data card</summary><pre>{JSON.stringify(card, null, 2)}</pre></details>
      <details><summary>Exact member index</summary><pre>{JSON.stringify(result.member_index, null, 2)}</pre></details>
      <label>ZIP member<select value={memberNumber} disabled={!!working} onChange={event => void preview(Number(event.target.value))}>
        {result.member_index.members.map((entry, i) => <option value={i} key={entry.name}>{entry.name}</option>)}
      </select></label>
      <button disabled={!!working} onClick={() => void preview(memberNumber)}>Read selected member</button>
      {result.review.estate.sample.mode === "standalone" && <button disabled={!!working} onClick={() => void preview(0, true)}>
        Read {result.review.estate.sample.name}
      </button>}
      {member && <>
        <h4>{member.name}</h4>
        {member.name === "sample.csv" && <p>{member.sample_transform_count} formula prefixes inserted in this sample.</p>}
        <pre tabIndex={0}>{member.value}</pre>
      </>}
      <label><input type="checkbox" checked={confirmed} disabled={!!working || !!result.review.accepted_review_hash}
        onChange={event => setConfirmed(event.target.checked)} />I reviewed the exact ZIP contents, data card and sample choice.</label>
      <button disabled={!!working || !confirmed || !!result.review.accepted_review_hash} onClick={() => void accept()}>Accept this exact generation</button>
      <button disabled={!!working} onClick={() => void edit()}>Change selection or card</button>
      {result.review.accepted_review_hash && <fieldset disabled={!!working}>
        <legend>Export accepted ZIP</legend>
        <label>Destination type<select value={route} onChange={event => {
          const value = event.target.value;
          if (value === "package" || value === "gateway" || value === "bucket") {
            setRoute(value); setDestination(""); setReceipt("");
          }
        }}>
          <option value="package">Local folder</option><option value="gateway">Paired Gateway folder</option><option value="bucket">Bucket</option>
        </select></label>
        <label>{route === "bucket" ? "Bucket endpoint" : "Full folder path"}<input value={destination}
          onChange={event => {setDestination(event.target.value); setReceipt("");}} /></label>
        {route === "bucket" && <>
          <label>Bucket<input value={bucket} onChange={event => setBucket(event.target.value)} /></label>
          <label>Signing region<input value={region} onChange={event => setRegion(event.target.value)} /></label>
        </>}
        <button disabled={!destination.trim() || (route === "bucket" && (!bucket.trim() || !region.trim()))}
          onClick={() => void transfer()}>{working === "transfer" ? "Verifying destination…" : "Export and verify"}</button>
      </fieldset>}
      {receipt && <p role="status">Verified destination {receipt}</p>}
    </>}
  </section>;
}
