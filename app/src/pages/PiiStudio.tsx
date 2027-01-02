import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { Home } from "./Home";
import { AiApps } from "../AiApps";
import type { AppState } from "../hooks/useApp";
import { VerificationBadge } from "../components/CatalogStatus";
import { CleanedOutputActions } from "../components/CleanedOutputActions";
import { AiHandoff } from "../components/AiHandoff";
import { PolicyReference } from "../components/PolicyReference";
import { EstateInventory } from "../components/EstateInventory";
import { TabList } from "../components/ui/Tabs";
import {
  aiControlSyncState, aiControlActionResult, piiListSources,
  type AiControl, type AiConfig,
  onPreviewStarted, onScrubProgress, pickPaths,
  piiScrubCancel, piiScrubPreview, piiScrubReceipt, piiScrubRun,
  type ColumnAction, type PiiScrubPolicy, type PiiScrubPreview,
  type ScrubProgress, type ScrubProvenanceReceipt,
} from "../lib/native";

const defaults: PiiScrubPolicy = {
  mode: "relational_tokens",
  column_actions: {},
  blocklist_terms: [],
  allowlist_terms: [],
  strip_office_metadata: true,
  neutralize_filenames: false,
  locale: null,
};

function terms(value: string) {
  return value.split(/[,\n]/).map((term) => term.trim()).filter(Boolean);
}

function message(error: unknown) {
  const reason = error instanceof Error ? error.message : String(error);
  const target = reason.match(/^readback_failed: (.+)$/)?.[1];
  if (target) {
    return `Zero-leak verification blocked export because a residual identifier was detected in ${target}. No files were written to your output folder.`;
  }
  switch (reason) {
    case "scrub_busy": return "A scan or export is already running. Wait for it to finish and try again.";
    case "preview_failed": return "Could not scan the selected sources. Check file access and try again.";
    case "output_not_empty": return "Choose an empty output folder.";
    case "output_overlap": return "Choose an output folder outside your sources.";
    case "invalid_source_selection": return "Check your sources for overlapping folders or files.";
    case "invalid_output": return "Choose a writable output folder.";
    case "private_storage": return "Choose a location outside vectorAIz’s private storage.";
    case "invalid_policy": return "Check your blocklist, allowlist and column settings.";
    case "insufficient_disk_space": return "Free up space on the output drive and try again.";
    case "policy_changed_refresh_preview": return "Refresh preview before exporting.";
    case "cancelled": return "Scan cancelled.";
    case "symlink_skipped": return "Symbolic link skipped. Choose the original file or folder.";
    case "not_found": return "File or folder missing. Check the location and try again.";
    case "access_unavailable": return "Check file access in macOS System Settings → Privacy & Security → Files and Folders.";
    default: return reason;
  }
}

function Counts({ counts }: { counts: Record<string, number> }) {
  return <span>{Object.entries(counts).map(([kind, count]) => `${kind} ${count}`).join(" · ") || "None"}</span>;
}

function Preview({ preview, policy, change }: {
  preview: PiiScrubPreview;
  policy: PiiScrubPolicy;
  change: (key: string, value: ColumnAction) => void;
}) {
  const [filter, setFilter] = useState<string>();
  const samples = preview.sample_diffs.filter((diff) => !filter || diff.column_key === filter);
  const detected = Object.values(preview.entity_counts).reduce((sum, n) => sum + n, 0);
  return (
    <section className="card stack">
      <h2>Preview</h2>
      <dl className="grid grid-cols-3 gap-3">
        {Object.entries({ "Files scanned": preview.files_scanned, "Files skipped": preview.files_skipped, "Total detections": detected }).map(([label, count]) => (
          <div className="rounded-lg border p-3" key={label}>
            <dt className="muted">{label}</dt>
            <dd className="text-xl font-semibold">{count}</dd>
          </div>
        ))}
      </dl>
      {preview.warnings.length > 0 && <ul className="list-disc pl-5">
        {preview.warnings.map((warning, i) => <li key={i}>{message(warning)}</li>)}
      </ul>}
      {preview.detected_columns.length > 0 && <>
        <h3>Detected columns</h3>
        <div className="table-scroll max-h-80">
          <table aria-label="Detected columns">
            <thead><tr><th>Column</th><th>Source</th><th>Detections</th><th>Action</th></tr></thead>
            <tbody>{preview.detected_columns.map((column) => (
              <tr key={column.column_key}>
                <td><button className="font-medium text-primary hover:underline" aria-pressed={filter === column.column_key}
                  onClick={() => setFilter(column.column_key)}>{column.name || "Unnamed column"}</button></td>
                <td>{column.column_key} · {column.file_kind}</td>
                <td><Counts counts={column.entity_counts} /></td>
                <td><select aria-label={`Action for ${column.name.trim() || "column"} (${column.column_key})`}
                  value={policy.column_actions[column.column_key] ?? column.action}
                  onChange={(event) => change(column.column_key, event.target.value as ColumnAction)}>
                  <option value="replace">Replace</option>
                  <option value="drop">Drop</option>
                  <option value="keep">Keep</option>
                </select></td>
              </tr>
            ))}</tbody>
          </table>
        </div>
      </>}
      <div className="actions justify-between">
        <h3>Before → After</h3>
        {filter && <button className="button" onClick={() => setFilter(undefined)}>Show all</button>}
      </div>
      {samples.length === 0 ? <p className="muted">No sample replacements to show.</p> :
        <div className="table-scroll max-h-96">
          <table aria-label="Before and after">
            <thead><tr><th>File</th><th>Location</th><th>Entity</th><th>Before</th><th>After</th></tr></thead>
            <tbody>{samples.map((diff, i) => (
              <tr key={i}>
                <td>{diff.file_label}</td><td>{diff.location}</td><td>{diff.entity_kind}</td>
                <td className="min-w-40 whitespace-pre-wrap break-all">{diff.before}</td>
                <td className="min-w-40 whitespace-pre-wrap break-all text-primary">{diff.after}</td>
              </tr>
            ))}</tbody>
          </table>
        </div>}
    </section>
  );
}

// Keep clipboard and control replies limited to the public provenance schema.
function receiptFields(receipt: ScrubProvenanceReceipt) {
  const fields: (keyof ScrubProvenanceReceipt)[] = [
    "status", "scrub_receipt_sha256", "source_manifest_sha256", "output_manifest_sha256",
    "policy_mode", "office_metadata_stripped", "files_processed", "files_skipped",
    "kept_columns_count", "allowlist_terms_count", "verification_scope", "columns_dropped_count", "tokens_replaced_by_kind", "zero_leak_readback_passed",
    "remaining_leaks_count", "engine_version", "completed_at", "error",
  ];
  return Object.fromEntries(fields.map((field) => [field, receipt[field]]));
}

function Receipt({ receipt, state, batchId }: {
  receipt: ScrubProvenanceReceipt;
  state: AppState;
  batchId?: string;
}) {
  const batch = state.cleanedOutputs.find((entry) => entry.id === batchId);
  const [feedback, setFeedback] = useState("");
  const verified = receipt.status === "done" && receipt.zero_leak_readback_passed && receipt.remaining_leaks_count === 0;
  async function copy() {
    try {
      const provenance = receiptFields(receipt);
      await navigator.clipboard.writeText(JSON.stringify(provenance, null, 2));
      setFeedback("Receipt copied.");
    } catch {
      setFeedback("Could not copy the receipt.");
    }
  }
  return (
    <section className="card stack" aria-label="Scrub receipt">
      <div className="actions justify-between">
        <h2>Clean export receipt</h2>
        {verified && (receipt.verification_scope || receipt.kept_columns_count)
          ? <VerificationBadge scope={receipt.verification_scope ?? "passed_with_exclusions"} kept={receipt.kept_columns_count ?? 0} />
          : <span className={verified ? "chip success" : "chip warning"}>
            {verified ? "Zero-Leak Verified" : receipt.status === "cancelled" ? "Cancelled" :
              receipt.remaining_leaks_count ? `Failed — ${receipt.remaining_leaks_count} leak${receipt.remaining_leaks_count === 1 ? "" : "s"} remaining` : "Failed — verification incomplete"}
          </span>}
      </div>
      {receipt.catalog_warning && <p role="alert">{receipt.catalog_warning}</p>}
      {receipt.error && <p role="alert">{message(receipt.error)}</p>}
      <p>{receipt.files_processed} files processed · {receipt.files_skipped} skipped · {receipt.columns_dropped_count} columns dropped</p>
      <p>Office metadata stripped — {receipt.office_metadata_stripped ? "Yes" : "No"}</p>
      <p>Tokens replaced — <Counts counts={receipt.tokens_replaced_by_kind} /></p>
      <dl className="space-y-2">
        {Object.entries({
          "Source manifest SHA-256": receipt.source_manifest_sha256,
          "Output manifest SHA-256": receipt.output_manifest_sha256,
          "Scrub receipt SHA-256": receipt.scrub_receipt_sha256,
        }).map(([label, hash]) => <div key={label}><dt className="muted">{label}</dt><dd className="break-all font-mono">{hash}</dd></div>)}
      </dl>
      <div className="actions">
        <button className="button" onClick={copy}>Copy Receipt JSON</button>
        <button className="button" onClick={() => state.viewCatalogRun(receipt.catalog_warning ? undefined : batchId)}>
          View results in Manage Data →
        </button>
        {verified && batch?.exists && <CleanedOutputActions state={state} batch={batch} receipt />}
        {verified && batchId && !batch?.exists && <p role="alert">
          {batch ? "Folder missing" : "This export is unavailable in Cleaned outputs."}
        </p>}
        <span role="status">{feedback}</span>
      </div>
    </section>
  );
}

function watchReceipt(jobId: string) {
  let timer: ReturnType<typeof setTimeout>;
  let deadline: ReturnType<typeof setTimeout>;
  let checking = false;
  let terminal = false;
  let disposed = false;
  let finish!: (receipt?: ScrubProvenanceReceipt) => void;
  let fail!: (cause: unknown) => void;
  const result = new Promise<ScrubProvenanceReceipt | undefined>((resolve, reject) => {
    finish = resolve;
    fail = reject;
  });

  async function poll() {
    checking = true;
    try {
      const receipt = await piiScrubReceipt(jobId);
      if (disposed) return;
      if (receipt) finish(receipt);
      else timer = setTimeout(poll, terminal ? 250 : 2000);
    } catch (cause) {
      fail(cause);
    } finally {
      checking = false;
    }
  }

  // Live progress extends the wait for large exports. Once the worker
  // finishes, allow a short grace period for the receipt to become visible.
  function progress(done: boolean) {
    if (terminal) return;
    terminal = done;
    clearTimeout(deadline);
    deadline = setTimeout(() => fail(new Error("Export receipt unavailable.")), done ? 10_000 : 300_000);
    if (done && !checking) {
      clearTimeout(timer);
      void poll();
    }
  }
  progress(false);
  timer = setTimeout(poll, 500);
  return {
    result, progress,
    dispose() {
      disposed = true;
      clearTimeout(timer);
      clearTimeout(deadline);
      finish();
    },
  };
}

export function PiiStudio({ state, control, onStart }: {
  state: AppState;
  control?: AiControl;
  onStart: (control: AiControl) => void;
}) {
  const { cleanAvailable, selectedSources: sources, setSelectedSources: setSources } = state;
  const { estate, setEstate, scrubBusy: busy, setScrubBusy: setBusy } = state;
  const [output, setOutput] = useState("");
  const [loaded, setLoaded] = useState(false);
  const scan = useRef<HTMLButtonElement>(null);
  const [policy, setPolicy] = useState(defaults);
  const [blocklist, setBlocklist] = useState("");
  const [allowlist, setAllowlist] = useState("");
  const [preview, setPreview] = useState<PiiScrubPreview>();
  const [stale, setStale] = useState(false);
  const [batchId, setBatchId] = useState<string>();
  const [receipt, setReceipt] = useState<ScrubProvenanceReceipt>();
  const [advanced, setAdvanced] = useState(false);
  const [error, setError] = useState("");
  const [jobId, setJobId] = useState<string>();
  const [progress, setProgress] = useState<ScrubProgress>();
  const busyRef = useRef(busy);
  busyRef.current = busy;
  const sourceResolveId = useRef<string | undefined>(undefined);
  const activeAction = useRef<string | undefined>(undefined);
  const active = useRef<string | undefined>(undefined);
  const previewGen = useRef(0);
  const prevSources = useRef(sources);
  const applyingConfig = useRef(false);
  const lastApplied = useRef<string | undefined>(undefined);
  const mounted = useRef(true);
  const dispose = useRef<(() => void) | undefined>(undefined);
  const receiptWatch = useRef<ReturnType<typeof watchReceipt> | undefined>(undefined);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      previewGen.current++;
      dispose.current?.();
      if (active.current) void piiScrubCancel(active.current).catch(() => {});
    };
  }, []);

  useEffect(() => {
    if (state.appSetup) setAdvanced(true);
  }, [state.appSetup]);

  function applyConfig(config: AiConfig) {
    applyingConfig.current = true;
    setSources(config.selected_sources);
    setOutput(config.output_folder);
    setPolicy(config.policy);
    setBlocklist(config.policy.blocklist_terms.join("\n"));
    setAllowlist(config.policy.allowlist_terms.join("\n"));
    state.navigate("Prepare Data");
    setError("");
    setLoaded(true);
    setPreview(undefined);
  }

  useEffect(() => {
    if (loaded) {
      scan.current?.focus();
      scan.current?.scrollIntoView?.({ block: "nearest" });
    }
  }, [loaded]);

  async function chooseOutput() {
    if (busyRef.current) return;
    setLoaded(false);
    busyRef.current = "picking";
    setBusy("picking");
    setError("");
    try {
      const paths = await pickPaths("output");
      if (!paths.length) return;
      setOutput(paths[0]);
      setPreview(undefined);
      setProgress(undefined);
      setReceipt(undefined);
    } catch (cause) {
      setError(message(cause));
    } finally {
      busyRef.current = undefined;
      setBusy(undefined);
    }
  }

  useLayoutEffect(() => {
    previewGen.current++;
    if (prevSources.current !== sources && !applyingConfig.current) {
      setPolicy(previous => Object.keys(previous.column_actions).length
        ? { ...previous, column_actions: {} } : previous);
    }
    prevSources.current = sources;
    if (!applyingConfig.current) {
      setLoaded(false);
    }
    applyingConfig.current = false;
    setPreview(undefined);
    setReceipt(undefined);
    setProgress(undefined);
  }, [sources, state.sources.unchecked]);

  function update(changes: Partial<PiiScrubPolicy>) {
    setLoaded(false);
    setPolicy({ ...policy, ...changes });
    setProgress(undefined);
    setStale(true);
    setReceipt(undefined);
  }

  function started({ job_id }: { job_id: string }) {
    active.current = job_id;
    setJobId(job_id);
    if (!mounted.current) void piiScrubCancel(job_id).catch(() => {});
  }

  async function process(exporting: boolean, aiActionId?: string) {
    if (busyRef.current || state.picker.busy) return;
    activeAction.current = aiActionId;
    busyRef.current = exporting ? "exporting" : "scanning";
    setBusy(busyRef.current);
    const gen = ++previewGen.current;
    const previewCurrent = () => mounted.current && gen === previewGen.current && sources === prevSources.current;
    setLoaded(false);
    setError("");
    setProgress(undefined);
    setReceipt(undefined);
    setBatchId(undefined);
    let unlisten: (() => void) | undefined;
    dispose.current = () => {
      unlisten?.();
      unlisten = undefined;
      receiptWatch.current?.dispose();
      receiptWatch.current = undefined;
    };
    try {
      if (!exporting) {
        setPreview(undefined);
        unlisten = await onPreviewStarted(job => {
          if (previewCurrent()) started(job);
          else void piiScrubCancel(job.job_id).catch(() => {});
        });
        if (!previewCurrent()) return;
        const result = await piiScrubPreview(state.sources.checkedSources, output, policy, state.sources.excludeFiles);
        if (!previewCurrent()) return;
        setPreview(result);
        setStale(false);
        return result;
      }
      if (!preview || stale) return;
      // The worker can finish before the run command returns its job ID.
      const pending: ScrubProgress[] = [];
      function receive(event: ScrubProgress) {
        if (!active.current) {
          pending.push(event);
          return;
        }
        if (event.job_id !== active.current) return;
        setProgress(event);
        receiptWatch.current?.progress(["done", "cancelled", "failed"].includes(event.phase));
      }
      unlisten = await onScrubProgress(receive);
      if (!mounted.current) return;
      const job = await piiScrubRun(preview.preview_id, policy, aiActionId);
      started(job);
      if (!mounted.current) return;
      setStale(true);
      receiptWatch.current = watchReceipt(job.job_id);
      pending.forEach(receive);
      pending.length = 0;
      const result = await receiptWatch.current.result;
      if (result) {
        setReceipt(result);
        setBatchId(job.job_id);
        if (result.status === "done" && result.zero_leak_readback_passed) {
          await state.refreshCleanedOutputs();
        }
      }
      return result;
    } catch (cause) {
      setError(message(cause));
      if (exporting) setStale(true);
    } finally {
      dispose.current?.();
      dispose.current = undefined;
      active.current = undefined;
      setJobId(undefined);
      busyRef.current = undefined;
      activeAction.current = undefined;
      setBusy(undefined);
    }
  }

  const actionId = control?.action_id ?? undefined;
  const [completion, setCompletion] = useState<{ id: string; result?: unknown; error?: string }>();
  const current = useRef<string | null>(null);
  const sent = useRef<string | null>(null);

  useEffect(() => {
    const action = control?.action;
    if (!action || !actionId || current.current === actionId) return;
    current.current = actionId;
    let cancel: (() => void) | undefined;
    function finishPicking() {
      if (sourceResolveId.current !== actionId) return;
      sourceResolveId.current = undefined;
      if (busyRef.current === "picking") {
        busyRef.current = undefined;
        setBusy(undefined);
      }
    }
    async function execute() {
      if (!action || busyRef.current || activeAction.current || state.picker.busy || state.running || state.installing || state.transferBusy) throw new Error("busy");
      if (action.kind === "navigate") {
        state.navigate(action.view);
        if (action.view === "Manage Data" && action.tab) state.setDataTab(action.tab);
        if (action.view === "Settings" && action.tab) state.setTab(action.tab);
        return;
      }
      if (action.kind === "publish_draft") {
        state.setPublishDraft(action.draft);
        state.navigate("Published Data");
        return;
      }
      if (action.kind === "index") {
        state.viewRawSources("#index-feedback");
        if (!state.sources.indexFolder || !state.sources.count) throw new Error("select_sources");
        if (state.models?.last_indexed_folder && state.models.last_indexed_folder !== state.folder) {
          state.setReplaceFolder(true);
          throw new Error("replacement_confirmation_required");
        }
        if (!state.models?.ready) {
          cancel = () => void state.cancelModels("transfer");
          const status = await state.acquireModels("download");
          cancel = undefined;
          if (!status?.ready || current.current !== actionId) throw new Error("model_unavailable");
        }
        cancel = () => void state.cancelModels("pipeline");
        const result = await state.indexFolder();
        cancel = undefined;
        if (!result) throw new Error("index_failed");
        const { completed, failed, skipped, total } = result;
        return { completed, failed, skipped, total };
      }
      if (action.kind === "search") {
        state.navigate("Search");
        state.setQuery(action.query);
        const { report, error } = await state.searchLibrary(action.query, action.indexed_folder);
        if (!report) throw new Error(error);
        return report;
      }
      state.navigate("Prepare Data");
      setError("");
      if (action.kind === "sources") {
        sourceResolveId.current = actionId;
        busyRef.current = "picking";
        setBusy("picking");
        try {
          const list = await piiListSources(action.sources);
          if (current.current !== actionId) return;
          if (active.current || (busyRef.current && busyRef.current !== "picking")) throw new Error("busy");
          if (!Array.isArray(list?.files)) throw new Error("source_listing_failed");
          setSources(action.sources, list);
          setOutput(action.output_folder ?? "");
          setPreview(undefined);
          setReceipt(undefined);
          setProgress(undefined);
        } finally {
          finishPicking();
        }
      } else if (action.kind === "policy") {
        update(action.policy);
        setBlocklist(action.policy.blocklist_terms.join("\n"));
        setAllowlist(action.policy.allowlist_terms.join("\n"));
      } else {
        const result = await process(action.kind === "scrub", actionId);
        if (!result) throw new Error(action.kind === "scrub" ? "scrub_failed" : "preview_failed");
      }
    }
    void execute().then(
      (result) => setCompletion({ id: actionId, result }),
      (cause) => setCompletion({ id: actionId, error: cause instanceof Error ? cause.message : "action_failed" }),
    );
    return () => {
      current.current = null;
      cancel?.();
      finishPicking();
      if (active.current && activeAction.current === actionId) {
        previewGen.current++;
        void piiScrubCancel(active.current).catch(() => {});
      }
    };
  }, [actionId]);

  // Acknowledge only after React commits the updated controls and result.
  // Rust resolves the preview ID against the prepared job and builds the socket summary.
  useEffect(() => {
    if (!control?.enabled) return;
    const list = state.sources.list;
    const snapshot = {
      view: state.view,
      data_tab: state.dataTab,
      settings_tab: state.tab,
      publish: {
        listing_preview: state.listingPreview,
        estate_preview: state.estatePreview,
        reason: state.listingReason,
        draft: state.publishDraft ?? null,
      },
      selected_sources: state.sources.checkedSources,
      output_folder: output || null,
      policy,
      files: list && { total_files: state.sources.count, total_bytes: state.sources.bytes, truncated: list.truncated },
      preview_id: preview && !stale ? preview.preview_id : null,
      receipt: receipt && { ...receiptFields(receipt), error: null },
      library: { indexed_folder: state.models?.last_indexed_folder ?? null, indexing: state.indexing },
      models: {
        ready: !!state.models?.ready,
        downloading: state.transferBusy,
        answer_ready: state.models?.answer?.state === "ready",
        search_model_verified: !!state.models?.search?.verified,
        answer_state: state.models?.answer?.state ?? "",
        needs_reindex: !!state.models?.needs_reindex,
      },
    };
    if (completion && completion.id === actionId && sent.current !== actionId) {
      sent.current = actionId;
      void aiControlActionResult(completion.id, snapshot, completion.result, completion.error).catch(() => {});
    } else {
      void aiControlSyncState(snapshot).catch(() => {});
    }
  }, [control?.enabled, completion, actionId, state.view, sources, state.sources.list, state.sources.unchecked,
    state.dataTab, state.tab, state.listingPreview, state.estatePreview, state.listingReason, state.publishDraft,
    state.models, state.indexing, state.transferBusy, output, policy, preview, stale, receipt]);

  return (
    <>
      {state.view === "Prepare Data" && <section className="view stack" aria-label="Prepare Data">
        <Home state={state} />
        {cleanAvailable && <>
          <TabList label="Data preparation" items={["Auto-Scrub PII", "Estate inventory"]}
            active={estate ? "Estate inventory" : "Auto-Scrub PII"} disabled={!!busy}
            idFor={(_, i) => i ? "estate" : "scrub"} select={(tab) => setEstate(tab === "Estate inventory")} />
          <div role="tabpanel" id="panel-estate" aria-labelledby="tab-estate" hidden={!estate}>
            {estate && <EstateInventory />}
          </div>
        </>}
        <div className={estate ? "hidden" : "stack"} role={cleanAvailable ? "tabpanel" : undefined}
          id={cleanAvailable ? "panel-scrub" : undefined}
          aria-labelledby={cleanAvailable ? "tab-scrub" : undefined} hidden={estate}>
          <header>
            <div className="actions justify-between">
              <h2 className="page-heading" id="scrub-heading" tabIndex={-1}>Auto-Scrub PII</h2>
              <button className="button" disabled={!!busy} onClick={() => state.navigate("Connect to My AI")}>Work with my AI</button>
            </div>
            <p className="muted">Your original files are never modified. vectorAIz writes a clean copy to your chosen output folder.</p>
          </header>
          <fieldset className="card stack" disabled={!!busy}>
            <h2>Clean output folder</h2>
            <div className="actions">
              <button className="button" onClick={chooseOutput}>Choose Clean Output Folder…</button>
              <span className="break-all muted">{output || "Choose an empty folder"}</span>
            </div>
          </fieldset>
          <fieldset className="card stack" disabled={!!busy}>
            <PolicyReference>{(info) => <>
              <div className="grid gap-3 lg:grid-cols-2">
                <div className="choice">
                  <div className="actions">
                    <label className="toggle"><input type="radio" name="mode" checked={policy.mode === "relational_tokens"}
                      onChange={() => update({ mode: "relational_tokens" })} />Consistent Relational Tokens</label>
                    {info("relational")}
                  </div>
                  <small>[PERSON_001], [EMAIL_001] keep cross-sheet joins intact.</small>
                </div>
                <div className="choice">
                  <div className="actions">
                    <label className="toggle"><input type="radio" name="mode" checked={policy.mode === "category_tags"}
                      onChange={() => update({ mode: "category_tags" })} />Category Tags</label>
                    {info("category")}
                  </div>
                  <small>[PERSON], [EMAIL] replace each value with its category.</small>
                </div>
                <div className="policy-terms">
                  <div className="actions"><label htmlFor="blocklist">Corporate Blocklist</label>{info("block")}</div>
                  <textarea id="blocklist" rows={3} placeholder="maria, supplier.example, wh2"
                    value={blocklist} onChange={(event) => {
                      setBlocklist(event.target.value);
                      update({ blocklist_terms: terms(event.target.value) });
                    }} />
                  <small>Separate staff names, supplier domains and warehouse IDs with commas or new lines. Matches inside maria_wh2 too.</small>
                </div>
                <div className="policy-terms">
                  <div className="actions"><label htmlFor="allowlist">Protected Allowlist</label>{info("allow")}</div>
                  <textarea id="allowlist" rows={3} placeholder="Nina Ricci, Melissa"
                    value={allowlist} onChange={(event) => {
                      setAllowlist(event.target.value);
                      update({ allowlist_terms: terms(event.target.value) });
                    }} />
                  <small>List brands, products or ingredients to preserve, separated by commas or new lines.</small>
                </div>
              </div>
              <div className="actions">
                <div className="actions">
                  <label className="toggle"><input type="checkbox" checked={policy.strip_office_metadata}
                    onChange={(event) => update({ strip_office_metadata: event.target.checked })} />Strip Office metadata &amp; comments</label>
                  {info("metadata")}
                </div>
                <div className="actions">
                  <label className="toggle"><input type="checkbox" checked={policy.neutralize_filenames}
                    onChange={(event) => update({ neutralize_filenames: event.target.checked })} />Replace all filenames with anonymous IDs</label>
                  {info("filenames")}
                </div>
                <div className="actions">
                  <label htmlFor="locale">Locale</label>{info("locale")}
                  <select id="locale" value={policy.locale ?? ""} onChange={(event) => update({ locale: (event.target.value || null) as PiiScrubPolicy["locale"] })}>
                    <option value="">Auto</option>
                    {["en-US", "en-GB", "de-DE", "fr-FR", "nl-NL"].map((locale) => <option key={locale}>{locale}</option>)}
                  </select>
                </div>
              </div>
              {Object.keys(policy.column_actions).length > 0 && !preview && <p className="muted">
                {Object.keys(policy.column_actions).length} column overrides will apply during preview.
              </p>}
            </>}</PolicyReference>
          </fieldset>
          {error && <p role="alert" className="whitespace-pre-wrap">{error}</p>}
          {busy === "scanning" && <p role="status">Scanning sources…</p>}
          {progress && <div role="status" className="stack">
            <p>{progress.phase} · {progress.files_done} / {progress.files_total} files · {progress.replacements_done} replacements</p>
            <progress aria-label="Export progress" className="w-full" max={progress.files_total || 1} value={progress.files_done} />
          </div>}
          {preview && <fieldset className="min-w-0" disabled={!!busy}>
            <Preview key={preview.preview_id} preview={preview} policy={policy}
              change={(key, action) => update({ column_actions: { ...policy.column_actions, [key]: action } })} />
          </fieldset>}
          <div className="actions">
            {loaded && <p role="status" className="ai-loaded">Loaded configuration from your AI</p>}
            <button ref={scan} className="button primary" disabled={!!busy || state.picker.busy || !sources.length || !state.sources.count || !output} onClick={() => process(false)}>
              {preview && stale ? "Refresh preview" : "Scan & Preview"}
            </button>
            <button className="button" disabled={!!busy || state.picker.busy || !preview?.files_scanned || stale} onClick={() => process(true)}>Run Clean Export</button>
            {(busy === "scanning" || busy === "exporting") &&
              <button className="button" disabled={!jobId} onClick={() => {
                previewGen.current++;
                if (jobId) void piiScrubCancel(jobId).then((cancelled) => {
                  if (!cancelled && active.current === jobId) receiptWatch.current?.progress(true);
                }).catch((cause) => setError(message(cause)));
              }}>Cancel</button>}
            {preview && stale && !busy && !receipt && <p role="status">Refresh preview before exporting.</p>}
          </div>
          {receipt && <Receipt receipt={receipt} state={state} batchId={batchId} />}
        </div>
      </section>}
      <section className="view stack" hidden={state.view !== "Connect to My AI"} aria-label="Connect to My AI">
        {state.view === "Connect to My AI" && <AiHandoff
          sources={state.sources.checkedSources} output={output} control={control}
          onStart={onStart} apply={applyConfig} disabled={!!busy || state.picker.busy} lastApplied={lastApplied}
        />}
        <details className="card stack" open={advanced} onToggle={(event) => setAdvanced(event.currentTarget.open)}>
          <summary>Advanced: Claude Desktop &amp; local MCP extensions</summary>
          <AiApps
            chooserOpen={state.chooserVisible}
            onDisclosure={state.setClaudeDisclosure}
            installing={state.installing}
            ready={!!state.models?.ready}
            setupRequest={state.appSetup}
            onClients={state.setAppClients}
            onSetupClose={state.finishClaude}
          />
        </details>
      </section>
    </>
  );
}
