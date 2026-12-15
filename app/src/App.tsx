import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { AnswerText } from "./AnswerText";
import { AiApps, M3_COPY, type AppClient } from "./AiApps";
import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { version } from "../package.json";
import { repositoryLicenceName } from "./licence";
import { ListingReview } from "./components/ListingReview";
import { EstateInventory } from "./components/EstateInventory";

interface SkippedFolder { path: string; reason: string; previously_indexed_removed: number }
interface Progress { completed: number; failed: number; infrastructure_failed: number; failure_examples: string[]; skipped_folders?: SkippedFolder[]; seal_warnings?: string[]; infrastructure_examples: string[]; skipped: number; total: number; path: string; reason?: string }
function formatSkippedFolders(folders: SkippedFolder[]) {
  const skipped = folders.map(({path, reason, previously_indexed_removed: removed}) =>
    `${readableFolder(path).path} (${reason})${removed ? ` (${removed} previously indexed ${removed === 1 ? "file" : "files"} removed from search)` : ""}`);
  return `Skipped ${folders.length} ${folders.length === 1 ? "folder" : "folders"}: ${skipped.join("; ")}`;
}

export function formatIndexProgress(p: Progress) {
  const failures = p.failure_examples ?? [];
  const folders = p.skipped_folders ?? [];
  const remaining = Math.max(0, p.failed - failures.length - folders.length);
  const details = [`${p.completed + p.failed + p.skipped}/${p.total}`, `${p.completed} indexed`, `${p.skipped} skipped`, `${p.failed} failed`];
  if (p.path) details.push(readableFolder(p.path).path);
  if (p.reason) details.push(p.reason);
  if (failures.length) details.push(`Failed files: ${failures.join("; ")}${remaining ? `; and ${remaining} more` : ""}`);
  if (folders.length) details.push(formatSkippedFolders(folders));
  if (p.seal_warnings?.length) details.push(...p.seal_warnings);
  return details.join(" · ");
}

interface Hit { chunk: { chunk_id: string; doc_id: string; page: number; text: string }; score: number; file_name?: string | null }
interface SearchReport { hits: Hit[]; unavailable: string[]; lexical_degraded: boolean }
interface Citation { number: number; doc_id: string; page: number; file_name?: string | null }
interface SelfTestResult { status: string; version: string; os: string; arch: string }

interface ModelFile { name: string; file: string; size: number; sha256: string; license: string; source: string; verified: boolean; installed_bytes?: number; partial_bytes?: number }
interface AnswerTier { tier_index: number; min_ram_gb: number; pin: ModelFile; memory?: {bytes: number; measured: boolean; source: string | null} }
interface ModelsStatus { last_indexed_folder?: string; needs_reindex?: boolean; ready: boolean; files: ModelFile[]; search?: {pin: ModelFile; verified: boolean}; answer?: {state: "none" | "checking" | "ready" | "missing" | "failed"; pin?: ModelFile}; target?: {pin: ModelFile; state: string; progress?: ModelProgress}; offer?: AnswerTier[]; ram_bytes?: number }

export function readableFolder(folder: string) {
  const path = folder.startsWith("\\\\?\\UNC\\") ? "\\\\" + folder.slice(8) : folder.startsWith("\\\\?\\") ? folder.slice(4) : folder;
  return {path, name: path.replace(/[\\/]+$/, "").split(/[\\/]/).pop() || path};
}

const gb = (bytes: number) => `${(bytes / 1_000_000_000).toFixed(1)} GB`;
const size = (bytes: number) => bytes < 1_000_000_000 ? `${Math.ceil(bytes / 1_000_000)} MB` : gb(bytes);
// All M1 customer copy lives here for review.
export const M1_COPY = {
  searchModel: (bytes: number) => `Search model, ${size(bytes)}`,
  downloadSearch: (bytes: number) => `Download search model (${size(bytes)})`,
  searchNeeded: "Search model needed: download or import it first.",
  firstRun: "Your library is ready to search. vectorAIz has downloaded its search model (635 MB). You can add folders and search them now. Everything stays on this computer. Want written answers too? Choose how when you first ask a question.",
  firstRunBrand: "vectorAIz is made by ai.market. It is free and source-available (Elastic License 2.0), and your documents stay on this computer. If you choose, you can list data for sale on ai.market: listing is free, and ai.market earns a 5% commission only when a listing sells.",
  getAnswers: "Get written answers on this computer.",
  answerOffer: (tier: AnswerTier) => `Download an answer model (${size(tier.pin.size)}, uses about ${gb(tier.memory?.bytes ?? tier.pin.size)} of memory${tier.memory?.measured ? "" : " (estimate)"}). Your documents and questions never leave this computer. Works offline. Search keeps working without it.`,
  diskNeeded: (bytes: number) => `Disk space needed: ${size(Math.ceil(bytes * 1.1))}`,
  privacy: "Your documents and questions stay on this computer.",
  checking: "Checking your answer model",
  failed: "Your answer model could not be checked. Search still works. Choose an answer model below.",
  settings: "Answers on this computer",
  onComputer: "On this computer",
  add: "Add answer model",
  smaller: "Use a smaller model",
  turnOff: "Turn off",
  inUse: "In use",
  switch: (name: string) => `Switch to ${name}`,
  warning: (bytes: number) => `This model uses about 39 GB of memory on a Mac with ${Math.round(bytes / 2**30)} GB. A smaller model is available.`,
  switching: "Switching after the current search finishes",
  targetState: {downloading: "Downloading answer model", paused: "Download paused", checking: "Checking answer model", failed: "Answer model download failed"},
  delete: "Delete",
  deleteTitle: "Delete unused model?",
  freed: (bytes: number) => `Space freed: ${size(bytes)}`,
  partial: "The download will start over.",
  waitingIndex: "Waiting for indexing to finish",
  waitingSearch: "Waiting for the current search to finish",
  cancel: "Cancel",
  answered: "Answered on this computer",
  commandMessages: ["A download is running", "The search model cannot be deleted", "Turn off or switch the answer model before deleting it", "Delete cancelled", "Unknown model", "Unknown operation kind", "Answer tier unavailable for this computer", "Unknown answer tier", "Unsupported settings file", "Save migrated answer selection", "already installed"],
};
type Provider = "anthropic" | "openai";
interface CloudStatus { default: "local" | "api_key" | null; api_key: {enabled: boolean; provider: Provider | null; key_present: boolean; key_last4: string | null}; consent_current: boolean; consent_version_current: boolean; consent_provider?: Provider; cleanup_pending: boolean; stop_failed?: boolean; stopped?: boolean; message?: string }
interface Disclosure { version: string; strings: string[] }
export const M2_COPY = {
  chooser: "How should vectorAIz write answers?",
  local: "On this computer.",
  api: "With your API key.",
  apiDescription: "Use your own Anthropic or OpenAI key. Your question and the matching passages go to the provider you choose. Usage is billed to your API account.",
  chatgpt: "Using ChatGPT? The ChatGPT connection isn't ready in vectorAIz yet. Use an OpenAI API key instead.",
  search: "Search keeps working whichever you choose.",
  settings: "Answers with your API key",
  setup: "Use your Anthropic or OpenAI API key",
  setUp: "Set up", provider: "Provider", key: "API key", checking: "Checking your key", save: "Check and save key",
  replace: "Replace key", replaceNote: "If this key doesn't work, add it again.", change: "Change provider", cancel: "Cancel",
  stopping: "Stopping…",
  stop: (p: string) => `Stop using ${p}`, again: (p: string) => `Set up ${p} again`, addKey: (p: string) => `Add your ${p} API key`,
  answersNow: (p: string) => `Answers now use ${p}.`,
  changeNote: (p: string) => `Your ${p} key will be removed once the new key works.`,
  review: "Review and confirm",
  last4: (s: string) => `Saved key ending in ${s}`, stored: "Your key is stored in this computer's password store.",
  network: "Network activity", downloads: "Model downloads: huggingface.co, only while downloading",
  updates: "Update checks: github.com (aidotmarket release downloads)",
  destinations: {anthropic: "api.anthropic.com", openai: "api.openai.com"}, on: "On", off: "Off",
  proxy: "Connections use this computer's network and proxy settings.",
  answered: {local: "Answered on this computer", anthropic: "Answered by Anthropic", openai: "Answered by OpenAI"},
  limit: "Questions can be up to 2,000 characters.", retry: "Retry", restart: "Restart vectorAIz to set up a key again.",
  choose: "Answer path", useLocal: "Use on this computer", useApi: "Use your API key", cancelAnswer: "Cancel answer",
};
const providerName = (p: Provider) => p === "anthropic" ? "Anthropic" : "OpenAI";
interface ModelProgress { file: string; downloaded: number; total: number; attempt: number; retry?: boolean; stage?: "checking" | "verified" }
interface ImportResult { file: string; result: string }

interface UpdateCheck { available: boolean; version?: string }
interface UpdateProgress { stage: "downloading" | "installing"; downloaded?: number; total?: number }
interface InstallFailure { detail: string; currentVersionUnchanged?: boolean; checkAgain?: boolean }

type View = "Ask" | "Library" | "AI apps" | "Settings";

function NavIcon({view}: {view: View}) {
  const paths = {Ask: "M4 5h16v11H9l-5 4V5Z", Library: "M4 4h6v16H4zM14 4h6v16h-6z", "AI apps": "M8 3h8v5h5v8h-5v5H8v-5H3V8h5z", Settings: "M12 8a4 4 0 1 0 0 8 4 4 0 0 0 0-8ZM12 2v3m0 14v3M2 12h3m14 0h3M5 5l2 2m10 10 2 2M5 19l2-2M17 7l2-2"};
  return <svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.6"><path d={paths[view]} /></svg>;
}

export default function App() {
  const [indexedCount, setIndexedCount] = useState<{folder: string; count: number}>();
  const [view, setView] = useState<View>("Ask");
  const focusTarget = useRef<string | undefined>(undefined);
  const setupOrigin = useRef<{view: View; id: string}>({view: "Ask", id: "chooser-api"});
  const claudeOrigin = useRef<{view: View; id: string}>({view: "Ask", id: "chooser-claude"});
  function navigate(next: View, target?: string) { setShowFirstRunBrand(false); focusTarget.current = target; setView(next); }
  // Keep the request until an asynchronously rendered target is available.
  useLayoutEffect(() => {
    if (!focusTarget.current) return;
    const element = document.querySelector<HTMLElement>(focusTarget.current);
    if (element && !element.closest("[hidden]") && !element.matches(":disabled")) {
      element.focus(); element.scrollIntoView?.({block: "nearest"}); focusTarget.current = undefined;
    }
  });
  function addAnswerModel() {
    setShowSmaller(true); setAskState("no_answer");
    navigate("Settings", "[data-answer-tier] button:not(:disabled)");
  }
  function startClaude() {
    claudeOrigin.current = {view, id: "chooser-claude"};
    navigate("AI apps"); setAppSetup(n => n + 1);
  }
  function finishClaude(connected: boolean) {
    if (!connected) navigate(claudeOrigin.current.view, `#${claudeOrigin.current.id}`);
  }
  function importModels() { setShowImport(true); navigate("Settings", "#model-folder"); }
  function downloadSearch() { navigate("Settings", "#search-model-cancel, #model-feedback"); void acquireModels("download"); }

  const [result, setResult] = useState<SelfTestResult>();
  const [error, setError] = useState("");
  const [running, setRunning] = useState(false);
  const [answerRunning, setAnswerRunning] = useState(false);
  const answerActive = useRef(false);
  const [answerStreaming, setAnswerStreaming] = useState(false);
  const answerGeneration = useRef(0);
  const activeAnswerPath = useRef<"local" | "api_key" | null>(null);
  const [answeredBy, setAnsweredBy] = useState<"local" | Provider>("local");
  const [cloud, setCloud] = useState<CloudStatus>();
  const [setup, setSetup] = useState(false);
  const [provider, setProvider] = useState<Provider>("anthropic");
  const [disclosure, setDisclosure] = useState<Disclosure>();
  const [confirmed, setConfirmed] = useState(false);
  const [key, setKey] = useState("");
  const [keyBusy, setKeyBusy] = useState(false);
  const [cloudMessage, setCloudMessage] = useState("");
  const setupActive = useRef(false);
  const setupGeneration = useRef(0);
  const [stopping, setStopping] = useState(false);
  const [indexing, setIndexing] = useState(false);
  const [selfTestRunning, setSelfTestRunning] = useState(false);
  const [folder, setFolder] = useState("");
  const [replaceFolder, setReplaceFolder] = useState(false);
  const [query, setQuery] = useState("");
  const [progress, setProgress] = useState("");
  const [indexError, setIndexError] = useState("");
  const [indexProgress, setIndexProgress] = useState("");
  const [hits, setHits] = useState<Hit[]>([]);
  const [searchUnavailable, setSearchUnavailable] = useState<string[]>([]);
  const [lexicalDegraded, setLexicalDegraded] = useState(false);
  const [appClients, setAppClients] = useState<AppClient[]>();
  const [claudeDisclosure, setClaudeDisclosure] = useState(false);
  const [appSetup, setAppSetup] = useState(0);
  const [answer, setAnswer] = useState("");
  const [askState, setAskState] = useState("");
  const [showSmaller, setShowSmaller] = useState(false);
  const [answerOffers, setAnswerOffers] = useState<AnswerTier[]>();
  const [deleteFile, setDeleteFile] = useState<ModelFile>();
  const [deleteWaiting, setDeleteWaiting] = useState(false);
  const [citations, setCitations] = useState<Citation[]>([]);
  const [models, setModels] = useState<ModelsStatus>();
  const [modelBusy, setModelBusy] = useState(false);
  const modelBusyRef = useRef(false);
  const [modelError, setModelError] = useState("");
  const [modelProgress, setModelProgress] = useState("");
  const [downloadStates, setDownloadStates] = useState<Record<string, string>>({});
  const [modelMessage, setModelMessage] = useState("");
  const [importFolder, setImportFolder] = useState("");
  const [importResults, setImportResults] = useState<ImportResult[]>([]);
  const [showImport, setShowImport] = useState(false);
  const [retry, setRetry] = useState<"download" | "import" | "status">("status");
  const modelsChecked = useRef(false);
  const modelsRequest = useRef(0);
  const [selfTestError, setSelfTestError] = useState("");
  const buttonStyle = "button";
  const startupChecked = useRef(false);
  const updateBusy = useRef(false);
  const updateDismissed = useRef(false);
  const [availableVersion, setAvailableVersion] = useState<string>();
  const [checking, setChecking] = useState(false);
  const [installing, setInstalling] = useState(false);
  const pipelineDisabled = running || installing || !models?.ready;
  const transferBusy = modelBusy || models?.answer?.state === "checking" || !!(models?.target && ["downloading", "checking", "verified"].includes(models.target.state));
  const offered = models?.offer?.at(-1);
  useEffect(() => {
    // A fresh selection needs all offers; keep the snapshot during transfers.
    if (!models?.answer?.pin && !transferBusy) setAnswerOffers(undefined);
  }, [models?.answer?.pin, transferBusy]);
  useEffect(() => {
    if (!answerOffers && models?.offer && (showSmaller || ["no_answer", "failed"].includes(askState) || ["missing", "failed"].includes(models.answer?.state ?? ""))) {
      setAnswerOffers(models.offer.filter(tier => !showSmaller || tier.pin.size < (models.answer?.pin?.size ?? Infinity)).sort((a, b) => b.pin.size - a.pin.size));
    }
  }, [answerOffers, models, showSmaller, askState]);
  const [showFirstRunBrand, setShowFirstRunBrand] = useState(false);
  const brandChecked = useRef(false);
  useEffect(() => {
    if (view !== "Ask" || !models?.ready || !cloud || !appClients || brandChecked.current) return;
    brandChecked.current = true;
    if (models.ready && !models.last_indexed_folder && !cloud.api_key.enabled && !cloud.api_key.key_present && !cloud.cleanup_pending && !appClients.some(c => !c.revoked)) {
      // Record only when the first-run paragraph can actually be displayed.
      if (!localStorage.getItem("vectoraiz.brand-introduction-seen")) {
        setShowFirstRunBrand(true);
        localStorage.setItem("vectoraiz.brand-introduction-seen", "true");
      }
    }
  }, [view, models, cloud, appClients]);
  const [listingReason, setListingReason] = useState("Listing availability could not be checked. Try reopening Settings.");
  const [listingTestSwitch, setListingTestSwitch] = useState(false);
  const [listingPreview, setListingPreview] = useState(false);
  const [showListingReview, setShowListingReview] = useState(false);
  const [estatePreview, setEstatePreview] = useState(false);
  const [showEstateInventory, setShowEstateInventory] = useState(false);
  useEffect(() => {
    let active = true;
    const refresh = () => {
      void invoke<{reason: string; listing_authority_preview_v1?: boolean; estate_broker_preview_v1?: boolean; test_switch_on?: boolean; code?: string}>("listing_status").then(status => {
        if (active) setListingTestSwitch(status?.test_switch_on === true);
        if (active) setListingPreview(status?.listing_authority_preview_v1 === true && status.code === "REVIEW_REQUIRED");
        if (active) setEstatePreview(status?.estate_broker_preview_v1 === true && status.listing_authority_preview_v1 === true && status.code === "REVIEW_REQUIRED");
        if (active) setListingReason(typeof status?.reason === "string" ? status.reason : "Listing is unavailable.");
      }).catch(() => { if (active) {setListingPreview(false); setEstatePreview(false); setListingReason("Listing availability could not be checked. Try reopening Settings.");} });
    };
    refresh();
    const timer = window.setInterval(refresh, 5000);
    window.addEventListener("focus", refresh);
    return () => { active = false; window.clearInterval(timer); window.removeEventListener("focus", refresh); };
  }, [view]);
  const [thirdPartyNotices, setThirdPartyNotices] = useState<string>();
  const [aboutError, setAboutError] = useState("");
  async function openAbout(command: "open_product_page" | "third_party_notices") {
    setAboutError("");
    try {
      if (command === "third_party_notices") setThirdPartyNotices(await invoke<string>(command));
      else await invoke(command);
    } catch (cause) { setAboutError(String(cause)); }
  }
  const [updateMessage, setUpdateMessage] = useState("");
  const [installFailure, setInstallFailure] = useState<InstallFailure>();
  const [updateProgress, setUpdateProgress] = useState("");

  const checkForUpdates = useCallback(async (startup = false) => {
    if (updateBusy.current) return;
    updateBusy.current = true;
    setChecking(true); setUpdateMessage(""); setInstallFailure(undefined);
    try {
      const update = await invoke<UpdateCheck>("update_check", { startup });
      setAvailableVersion(update.available && !updateDismissed.current ? update.version : undefined);
      if (!startup && !update.available) setUpdateMessage("vectorAIz is up to date.");
    } catch {
      setAvailableVersion(undefined);
      if (!startup) setUpdateMessage("Couldn't check for updates. Try again later.");
    } finally {
      updateBusy.current = false;
      setChecking(false);
    }
  }, []);
  useEffect(() => {
    if (startupChecked.current) return;
    startupChecked.current = true;
    // Rust knows the process arguments and skips this check for all three test flags.
    void checkForUpdates(true);
  }, [checkForUpdates]);

  function dismissUpdate() {
    updateDismissed.current = true;
    setAvailableVersion(undefined); setInstallFailure(undefined);
  }
  async function installUpdate() {
    if (running || modelBusyRef.current || updateBusy.current || !availableVersion) return;
    updateBusy.current = true;
    setInstalling(true); setInstallFailure(undefined); setUpdateProgress("Downloading update…");
    let active = true;
    const channel = new Channel<UpdateProgress>();
    channel.onmessage = p => {
      if (!active) return;
      setUpdateProgress(p.stage === "installing"
        ? "Installing update…"
        : `Downloading update… ${p.downloaded ?? 0}${p.total ? ` / ${p.total}` : ""} bytes`);
    };
    try {
      await invoke("update_install", { progress: channel });
    } catch (cause) {
      setInstallFailure(typeof cause === "object" && cause !== null && "detail" in cause
        ? cause as InstallFailure : { detail: String(cause) });
    } finally {
      active = false;
      updateBusy.current = false;
      setInstalling(false); setUpdateProgress("");
    }
  }
  function requestIndexFolder() {
    if (models?.last_indexed_folder && readableFolder(models.last_indexed_folder).path !== readableFolder(folder).path) setReplaceFolder(true);
    else void indexFolder();
  }
  async function indexFolder() {
    setIndexing(true); setRunning(true); setIndexError(""); setIndexProgress("Scanning…"); if (!answerActive.current) { setAnswer(""); setCitations([]); setAskState(""); } setHits([]); setSearchUnavailable([]); setLexicalDegraded(false);
    let active = true;
    let receivedProgress = false;
    setIndexedCount(undefined);
    let counts = { completed: 0, skipped: 0, failed: 0, total: 0 };
    const channel = new Channel<Progress>();
    channel.onmessage = p => { if (active) { receivedProgress = true; counts = p; setIndexProgress(formatIndexProgress(p)); } };
    try {
      const result = await invoke<Progress>("pipeline_index", { folder, progress: channel });
      active = false;
      if (typeof result?.path === "string") setIndexProgress(formatIndexProgress(result));
      const next = await refreshModels();
      setIndexedCount(result?.failed === 0 && Number.isInteger(result.completed) && Number.isInteger(result.skipped) && result.completed + result.skipped === result.total && next?.last_indexed_folder ? {folder: next.last_indexed_folder, count: result.completed + result.skipped} : undefined);
    }
    catch (cause) {
      let detail = String(cause);
      let skippedFolders: SkippedFolder[] = [];
      if (typeof cause === "object" && cause !== null && "message" in cause && typeof cause.message === "string"
        && "skipped_folders" in cause && Array.isArray(cause.skipped_folders)) {
        detail = cause.message;
        skippedFolders = cause.skipped_folders;
      }
      setIndexError(detail.startsWith("Re-index did not finish") || detail.startsWith("Index published;") ? detail : !receivedProgress ? `Re-index did not finish: ${detail}` :
        `Re-index did not finish: ${counts.completed} indexed, ${counts.skipped} skipped, ${counts.failed} failed, ${counts.total} total; ${detail}`);
      setIndexProgress(skippedFolders.length ? formatSkippedFolders(skippedFolders) : "");
      if (detail.startsWith("Index published;")) await refreshModels().catch(() => undefined);
    }
    finally { active = false; setIndexing(false); setRunning(false); }
  }
  async function search() {
    setShowFirstRunBrand(false);
    setSearchUnavailable([]);
    setLexicalDegraded(false);
    setRunning(true); setError(""); setProgress("Searching…"); if (!answerActive.current) { setAnswer(""); setCitations([]); setAskState(""); }
    try {
      const report = await invoke<SearchReport>("pipeline_search", { query });
      setHits(report.hits);
      setSearchUnavailable(report.unavailable);
      setLexicalDegraded(report.lexical_degraded === true);
    }
    catch (cause) { setError(String(cause)); setProgress(""); }
    finally { setRunning(false); setProgress(""); }
  }
  async function ask() {
    setShowFirstRunBrand(false);
    if ([...query].length > 2000) { setError(M2_COPY.limit); return; }
    const cloudAsk = cloud?.default === "api_key";
    const generation = ++answerGeneration.current;
    answerActive.current = true; setAnswerStreaming(true);
    activeAnswerPath.current = cloudAsk ? "api_key" : "local";
    if (cloudAsk) setAnswerRunning(true); else setRunning(true);
    const unrecordedAnswer = !cloudAsk && models?.answer?.state === "ready" && models.answer.pin &&
      !models.files.some(file => file.sha256 === models.answer?.pin?.sha256 && file.verified);
    setError(""); setAnswer(""); setCitations([]); setProgress(unrecordedAnswer ? M1_COPY.checking : "Thinking…"); setHits([]); setSearchUnavailable([]); setLexicalDegraded(false); setAskState("");
    let active = true;
    const channel = new Channel<string>();
    channel.onmessage = token => {
      if (!active || generation !== answerGeneration.current) return;
      if (token) setProgress("");
      setAnswer(text => text + token);
    };
    try {
      const result = await invoke<{ kind: string; text?: string; citations?: Citation[]; reason?: string; message?: string; answered_by?: "local" | Provider }>("pipeline_ask", { question: query, tokens: channel });
      if (generation !== answerGeneration.current) return;
      setAskState(result.kind);
      if (result.kind === "answer") { setAnswer(result.text ?? ""); setCitations(result.citations ?? []); setAnsweredBy(result.answered_by ?? "local"); }
      else { setAnswer(""); setCitations([]); if (result.message) setError(result.message); }
      if (result.reason === "consent_required" && cloud?.api_key.provider) await openSetup(cloud.api_key.provider, true, true);
    } catch (cause) { if (generation === answerGeneration.current) {setAnswer(""); setCitations([]); setError(String(cause));} }
    finally { active = false; if (generation === answerGeneration.current) {answerActive.current = false; setAnswerStreaming(false); setAnswerRunning(false); if (!cloudAsk) setRunning(false); setProgress("");} }
  }
  async function cancelAnswer() {
    ++answerGeneration.current; answerActive.current = false; setAnswerStreaming(false);
    setAnswerRunning(false); setAnswer(""); setCitations([]); setAskState("cancelled"); setProgress("");
    await invoke("models_cancel", {kind: "cloud"});
  }
  async function refreshCloud() { const next = await invoke<CloudStatus>("cloud_status"); if (next) setCloud(next); return next; }
  useEffect(() => { void refreshCloud().catch(cause => setCloudMessage(String(cause))); }, []);
  async function openSetup(p: Provider = "anthropic", fromRecovery = false, requireDisclosure = false) {
    if (!setupActive.current || view === "Ask") {
      const active = document.activeElement as HTMLElement | null;
      setupOrigin.current = {view, id: view === "Ask" ? ((fromRecovery || askState === "cloud_error") ? "cloud-recovery" : "chooser-api") : active?.id || "api-setup"};
    }
    navigate("Settings", "#provider");
    const generation = ++setupGeneration.current;
    setDisclosure(undefined); setSetup(true); setupActive.current = true; setProvider(p); setKey(""); setCloudMessage("");
    setConfirmed(!requireDisclosure && !!cloud?.api_key.key_present && cloud.api_key.provider === p && !!cloud.consent_current);
    try { const text = await invoke<Disclosure>("api_key_disclosure", {provider: p}); if (generation === setupGeneration.current) setDisclosure(text); }
    catch (cause) { setCloudMessage(String(cause)); }
  }
  async function confirmKey() {
    if (!disclosure) return;
    const generation = setupGeneration.current;
    try {
      const result = await invoke<CloudStatus & {kind?: string; disclosure?: Disclosure}>("api_key_confirm", {provider, disclosureVersion: disclosure.version});
      if (generation !== setupGeneration.current) return;
      if (result.kind === "cloud_error") { setDisclosure(result.disclosure); setConfirmed(false); return; }
      setCloud(result); setConfirmed(true); focusTarget.current = "#api-key";
    } catch (cause) { if (generation === setupGeneration.current && setupActive.current) setCloudMessage(String(cause)); }
  }
  async function saveKey() {
    if (keyBusy) return;
    setKeyBusy(true); setCloudMessage("");
    try {
      const result = await invoke<CloudStatus & {kind?: string; reason?: string; answers_switched?: boolean}>("api_key_set", {provider, key});
      if (result.kind) {
        if (setupActive.current) {setCloudMessage(result.message ?? result.reason ?? ""); if (result.reason === "consent_required") setConfirmed(false);}
      } else {
        if (answerActive.current && cloud?.default === "api_key") { ++answerGeneration.current; answerActive.current = false; setAnswerStreaming(false); setAnswerRunning(false); setAnswer(""); setCitations([]); setAskState("cancelled"); setProgress(""); }
        setCloud(result); setCloudMessage([M2_COPY.stored, result.answers_switched ? M2_COPY.answersNow(providerName(provider)) : ""].filter(Boolean).join(" ")); setSetup(false); setupActive.current = false; focusTarget.current = "#provider-summary";}
      await refreshCloud();
    } catch (cause) { if (setupActive.current) setCloudMessage(String(cause)); }
    finally {setKey(""); setKeyBusy(false);}
  }
  async function closeSetup() {
    ++setupGeneration.current; setupActive.current = false; setSetup(false); setKey("");
    try { await invoke("models_cancel", {kind: "cloud_setup"}); }
    catch (cause) { if (String(cause) !== "already finished") setCloudMessage(String(cause)); }
    finally { await refreshCloud(); navigate(setupOrigin.current.view, `#${setupOrigin.current.id}`); }
  }
  async function cloudAction(command: "api_key_stop" | "api_key_cleanup_retry") {
    if (command === "api_key_stop" && answerActive.current && activeAnswerPath.current === "api_key") { ++answerGeneration.current; answerActive.current = false; setAnswerStreaming(false); setAnswerRunning(false); setAnswer(""); setCitations([]); setAskState("cancelled"); }
    if (command === "api_key_stop") setStopping(true);
    try {const next = await invoke<CloudStatus>(command); setCloud(next); setCloudMessage(next.message ?? "");}
    catch (cause) {setCloudMessage(String(cause)); await refreshCloud();}
    finally { setStopping(false); }
  }
  async function choosePath(path: "local" | "api_key") { const initiator = document.activeElement as HTMLElement | null; try {setCloud(await invoke<CloudStatus>("answer_path_set", {path})); setAskState(""); focusTarget.current = view === "Ask" ? "#question" : initiator?.id ? `#${initiator.id}, #provider-summary` : "#provider-summary";} catch (cause) { if (path === "api_key" && String(cause) === "consent_required" && cloud?.api_key.provider) await openSetup(cloud.api_key.provider, false, true); else {setCloudMessage(String(cause)); navigate("Settings", "#provider-summary");}} }
  async function runSelfTest() {
    setRunning(true); setSelfTestRunning(true);
    setResult(undefined);
    setSelfTestError("");
    try {
      setResult(await invoke<SelfTestResult>("self_test"));
    } catch (cause) {
      setSelfTestError(String(cause));
    } finally {
      setRunning(false); setSelfTestRunning(false);
    }
  }
  const refreshModels = useCallback(async () => {
    const request = ++modelsRequest.current;
    const status = await invoke<ModelsStatus>("models_status");
    if (request === modelsRequest.current) {
      setModels(status);
      if (!status) return status;
      setFolder(current => current || (status.last_indexed_folder ? readableFolder(status.last_indexed_folder).path : ""));
      setAskState(current => current === "checking" && ["ready", "failed"].includes(status.answer?.state ?? "") ? "" : current);
    }
    return status;
  }, []);
  useEffect(() => {
    if (modelsChecked.current) return;
    modelsChecked.current = true;
    void refreshModels().catch(cause => { setModelError(String(cause)); setRetry("status"); });
  }, [refreshModels]);

  useEffect(() => {
    let disposed = false;
    const registered = listen("models_changed", () => {
      void refreshCloud().catch(cause => setCloudMessage(String(cause)));
      void refreshModels().catch(cause => setModelError(String(cause)));
    });
    void registered.then(unlisten => { if (disposed) unlisten(); }).catch(cause => setModelError(String(cause)));
    return () => { disposed = true; void registered.then(unlisten => unlisten()).catch(() => {}); };
  }, [refreshModels]);

  const polling = ["downloading", "checking"].includes(models?.target?.state ?? "");
  useEffect(() => {
    if (!polling) return;
    // State transitions arrive as events. Progress is sampled twice a second.
    let disposed = false;
    let timer: ReturnType<typeof setTimeout>;
    const poll = async () => {
      try { await refreshModels(); }
      catch (cause) { if (!disposed) setModelError(String(cause)); }
      if (!disposed) timer = setTimeout(() => void poll(), 500);
    };
    timer = setTimeout(() => void poll(), 500);
    return () => { disposed = true; clearTimeout(timer); };
  }, [polling, refreshModels]);

  async function refreshAfterModelError(cause: unknown) {
    setModelError(String(cause));
    // Preserve the command error even if status itself cannot be read.
    await refreshModels().catch(() => {});
  }

  async function manageAnswer(command: "answer_add" | "answer_switch" | "answer_turn_off" | "delete_unused_model", args?: Record<string, unknown>) {
    if (modelBusyRef.current || installing) return;
    modelBusyRef.current = true; setModelBusy(true); setModelError("");
    try {
      const freed = await invoke<number | undefined>(command, args);
      await refreshModels(); await refreshCloud(); setAskState("");
      if (command === "delete_unused_model") { setModelMessage(M1_COPY.freed(freed ?? 0)); setDeleteFile(undefined); }
    } catch (cause) { await refreshAfterModelError(cause); }
    finally { modelBusyRef.current = false; setModelBusy(false); setDeleteWaiting(false); }
  }

  async function acquireModels(source: "download" | "import" | "status") {
    if (modelBusyRef.current || installing) return;
    modelBusyRef.current = true;
    setModelBusy(true); setModelMessage(""); setDownloadStates({}); setModelError(""); setModelProgress(""); setImportResults([]); setRetry(source);
    let active = true;
    let importFailed = false;
    try {
      if (source === "download") {
        const channel = new Channel<ModelProgress>();
        channel.onmessage = p => {
          if (!active) return;
          if (p.stage) {
            setModelProgress(p.stage === "checking" ? `Checking ${p.file}…` : `${p.file}: Verified`);
            setDownloadStates(states => ({ ...states, [p.file]: p.stage === "checking" ? "Checking…" : "Verified" }));
            return;
          }
          setModelProgress(`${p.file}: ${p.downloaded} / ${p.total} bytes · attempt ${p.attempt}${p.retry ? " · Retrying…" : ""}`);
          setDownloadStates(states => ({ ...states, [p.file]: p.downloaded === p.total ? "Downloaded" : "Downloading" }));
        };
        await invoke("models_download", { progress: channel });
      } else if (source === "import") {
        const results = await invoke<ImportResult[]>("models_import", { folder: importFolder });
        importFailed = results.some(result => !["imported", "already installed", "missing"].includes(result.result));
        setImportResults(results);
      }
      const status = await refreshModels();
      if (source !== "status" && status.ready && !importFailed) {
        setImportResults([]); setShowImport(false); setModelMessage(source === "import" ? "Models imported and verified." : "Models downloaded and verified.");
      }
    } catch (cause) { await refreshAfterModelError(cause); }
    finally {
      active = false; modelBusyRef.current = false; setModelBusy(false); setModelProgress("");
      setDownloadStates({});
    }
  }
  async function cancelModels(kind: "transfer" | "pipeline" = "transfer") {
    try { await invoke("models_cancel", { kind }); }
    catch (cause) { await refreshAfterModelError(cause); }
  }
  const chooserVisible = !!models?.ready && !!(cloud && !cloud.default);
  const chooser = chooserVisible ? (<aside className="chooser stack" aria-label={M2_COPY.chooser}>
      <h2>{M2_COPY.chooser}</h2><div className="choices"><div className="choice stack"><h3>{M2_COPY.local}</h3>
      {offered && <p>{M1_COPY.answerOffer(offered)}</p>}
      {(models.answer?.state === "ready" ? <button id="chooser-local" className={buttonStyle} onClick={() => void choosePath("local")}>{M2_COPY.useLocal}</button> : <button className={buttonStyle} disabled={transferBusy || installing} onClick={addAnswerModel}>{M1_COPY.add}</button>)}
      </div><div className="choice stack"><h3>{M2_COPY.api}</h3><p>{M2_COPY.apiDescription}</p><p>{M2_COPY.chatgpt}</p><p>{M2_COPY.search}</p>
      <button id="chooser-api" className={buttonStyle} disabled={keyBusy || installing} onClick={() => cloud?.api_key.enabled && cloud.consent_current ? void choosePath("api_key") : void openSetup(cloud?.api_key.provider ?? "anthropic")}>{cloud?.api_key.enabled ? M2_COPY.useApi : M2_COPY.setUp}</button>
      </div><div className="choice stack"><h3>{M3_COPY.third}</h3><p>{M3_COPY.description}</p>{!claudeDisclosure && !(appClients ?? []).some(c => !c.revoked && c.app === "claude_desktop") && <button className={buttonStyle} id="chooser-claude" onClick={startClaude}>Connect Claude Desktop</button>}
      </div></div>
    </aside>) : null;
  return <div className="app-shell">
    <aside className="sidebar">
      <div className="wordmark" aria-label="vectorAIz">vector<span>AI</span>z</div>
      <nav aria-label="Main navigation">{(["Ask", "Library", "AI apps", "Settings"] as View[]).map(item =>
        <a key={item} href={`#${item.toLowerCase().replace(" ", "-")}`} aria-current={view === item ? "page" : undefined} onClick={event => {event.preventDefault(); navigate(item);}}><NavIcon view={item} />{item}</a>
      )}</nav>
      <footer>Version {version}</footer>
    </aside>
    <main className="content">
      {listingTestSwitch && <div className="listing-test-switch" role="status">Test switch on — listing review preview</div>}
      <aside aria-label="Updates" aria-live="polite">
      {availableVersion && <div className="update-banner card">
        <p>vectorAIz {availableVersion} is available</p>
        <div className="actions">
          <button className="button primary" disabled={running || modelBusy || checking || installing || installFailure?.checkAgain} onClick={installUpdate}>Install and restart</button>
          <button className={buttonStyle} disabled={installing} onClick={dismissUpdate}>Later</button>
        </div>
        {installFailure && <div className="mt-3">
          <p>{installFailure.checkAgain ? "Check for updates again" : "The update could not be installed."}</p>
          {!installFailure.checkAgain && <p>{installFailure.detail}</p>}
          {installFailure.currentVersionUnchanged && <p>Your current version is unchanged.</p>}
        </div>}
        {updateProgress && <p>{updateProgress}</p>}
      </div>}
      </aside>
      {view === "Ask" && <section className="view stack" aria-label="Ask your library">
        <header><h1>Ask your library</h1>{models?.last_indexed_folder && <p className="muted library-summary" title={readableFolder(models.last_indexed_folder).path}>{readableFolder(models.last_indexed_folder).name}{indexedCount?.folder === models.last_indexed_folder ? ` · ${indexedCount.count}` : ""}</p>}</header>
        <div className="card stack">
          <label>Question or search <input id="question" className="bg-white text-slate-950 p-2 w-full" placeholder="Ask a question or search your library" value={query} onChange={event => setQuery(event.target.value)} /></label>
          <div className="actions">
            <button className={buttonStyle} disabled={pipelineDisabled || models?.needs_reindex || !query.trim()} onClick={search}>Search</button>
            <button className="button primary" disabled={pipelineDisabled || answerRunning || models?.needs_reindex || !query.trim()} onClick={ask}>Ask</button>
            {cloud?.default && <span className="chip">{cloud.default === "local" ? M2_COPY.answered.local : M2_COPY.answered[cloud.api_key.provider ?? "anthropic"]}</span>}
          </div>
          {error && <p role="alert">{error}</p>}
          <div role="status" aria-live="polite">
            {progress && <p>{progress}</p>}
            {lexicalDegraded && <p>{hits.length > 0 ? "Keyword search unavailable for some files; showing meaning-based results" : "Keyword search unavailable for some files"}</p>}
            {searchUnavailable.length > 0 && <p>Unavailable for search: {searchUnavailable.join(", ")}</p>}
          </div>
          {answerRunning && <button className={buttonStyle} onClick={() => void cancelAnswer()}>{M2_COPY.cancelAnswer}</button>}
          {askState === "cloud_error" && <div className="actions">{models?.answer?.state === "ready" && <button className={buttonStyle} onClick={() => void choosePath("local")}>{M2_COPY.useLocal}</button>}<button id="cloud-recovery" className={buttonStyle} onClick={() => void openSetup(cloud?.api_key.provider ?? "anthropic")}>{M2_COPY.setup}</button></div>}
          {models?.needs_reindex && <div className="notice warning stack"><p role="alert">Your library needs re-indexing for the new search model.</p><button className={buttonStyle} disabled={pipelineDisabled} onClick={() => {navigate("Library", folder.trim() ? "#index-feedback" : "#library-folder"); if (folder.trim()) requestIndexFolder();}}>Re-index</button></div>}
          {askState === "checking" && models?.answer?.state !== "checking" && <p>{M1_COPY.checking}</p>}
        </div>
        {(answer || askState === "answer" || answerStreaming) && <article className="card stack">
          {askState === "answer" && <p className="chip success">{M2_COPY.answered[answeredBy]}</p>}
          <div aria-live="polite"><AnswerText text={answer} streaming={answerStreaming} /></div>
          {citations.length > 0 && <><h2>Sources</h2><ol className="source-cards">{citations.map(citation => <li className="source-card" key={citation.number}>[{citation.number}] {citation.file_name || `Document ${citation.doc_id.slice(0, 8)}`} · Page {citation.page}</li>)}</ol></>}
        </article>}
        {hits.length > 0 && <section className="card stack"><h2>Matching passages</h2><ol className="stack">{hits.map(hit => <li key={hit.chunk.chunk_id}>{hit.chunk.text}<small> · {hit.file_name || `Document ${hit.chunk.doc_id.slice(0, 8)}`} · Page {hit.chunk.page}</small></li>)}</ol></section>}
        {models && !models.ready && <div className="card stack"><p>{M1_COPY.searchNeeded}</p><div className="actions"><button className="button primary" disabled={transferBusy || installing} onClick={downloadSearch}>{M1_COPY.downloadSearch(models.files[0]?.size ?? 0)}</button><button className={buttonStyle} disabled={transferBusy || installing} onClick={importModels}>Import from a folder</button></div></div>}
        {models?.ready && !models.last_indexed_folder && cloud && appClients && !cloud.api_key.enabled && !cloud.api_key.key_present && !cloud.cleanup_pending && !appClients.some(c => !c.revoked) && <div><p>{M1_COPY.firstRun}</p>{showFirstRunBrand && <p>{M1_COPY.firstRunBrand}</p>}</div>}
        {chooser}
      </section>}
      {view === "Library" && <section className="view stack" aria-label="Library"><h1>Library</h1>
        {models?.needs_reindex && <div className="notice warning"><p role="alert">Your library needs re-indexing for the new search model.</p><button className={buttonStyle} disabled={pipelineDisabled || !folder.trim()} onClick={requestIndexFolder}>Re-index</button></div>}
        <section className="card stack" aria-label="Folders"><h2>Folders</h2>
          {models?.last_indexed_folder && <p>{readableFolder(models.last_indexed_folder).path}</p>}
          <label>Folder <input id="library-folder" placeholder="Choose a folder to index" className="bg-white text-slate-950 p-2 w-full" value={folder} onChange={event => setFolder(event.target.value)} /></label>
          <div className="actions"><button className="button primary" disabled={pipelineDisabled || !folder.trim()} onClick={requestIndexFolder}>Index folder</button>{indexing && <button className={buttonStyle} onClick={() => void cancelModels("pipeline")}>Cancel indexing</button>}</div>
          <div id="index-feedback" tabIndex={-1} role="status" aria-live="polite">{indexProgress && <p>{indexProgress}</p>}</div>
          {indexError && <p role="alert">{indexError}</p>}
        </section>
      </section>}
      <section className="view" hidden={view !== "AI apps"} aria-label="AI apps">
        <h1>AI apps</h1>
        <AiApps chooserOpen={chooserVisible} onDisclosure={setClaudeDisclosure} installing={installing} ready={!!models?.ready} setupRequest={appSetup} onClients={setAppClients} onSetupClose={finishClaude} />
      </section>
      {view === "Settings" && <section className="view stack" aria-label="Settings"><h1>Settings</h1>
        <section id="answers" className="card stack" aria-label="Answers"><h2>Answers</h2>
          {chooser}
          {cloud?.default === "local" && <p>{M2_COPY.answered.local}</p>}
    {cloud?.api_key.enabled && models?.answer?.state === "ready" && <label>{M2_COPY.choose}<select id="answer-path" aria-label={M2_COPY.choose} value={cloud.default ?? ""} disabled={answerRunning} onChange={event => void choosePath(event.target.value as "local" | "api_key")}><option value="" disabled>{M2_COPY.choose}</option><option value="local">{M2_COPY.local}</option><option value="api_key">{M2_COPY.api}</option></select></label>}
    {models?.ready && <aside className="stack" aria-label={M2_COPY.settings}>
      <h2>{M2_COPY.settings}</h2>
      {cloud?.api_key.provider ? <>
        <p id="provider-summary" tabIndex={-1}>{providerName(cloud.api_key.provider)}{cloud.api_key.key_last4 ? ` · ${M2_COPY.last4(cloud.api_key.key_last4)}` : ""}</p>
        <div className="actions">
          <button id="api-setup" className={buttonStyle} disabled={keyBusy || stopping || installing || cloud.stop_failed} onClick={() => void openSetup(cloud.api_key.provider!)}>{!cloud.consent_current ? M2_COPY.review : cloud.api_key.key_present ? M2_COPY.replace : cloud.api_key.enabled ? M2_COPY.addKey(providerName(cloud.api_key.provider)) : M2_COPY.again(providerName(cloud.api_key.provider))}</button>
          {cloud.api_key.enabled && <button className={buttonStyle} disabled={stopping} onClick={() => void cloudAction("api_key_stop")}>{M2_COPY.stop(providerName(cloud.api_key.provider))}</button>}
        <button id="api-change" className={buttonStyle} disabled={keyBusy || stopping || installing || cloud.stop_failed} onClick={() => void openSetup(cloud.api_key.provider === "anthropic" ? "openai" : "anthropic")}>{M2_COPY.change}</button></div>
      </> : <><p id="provider-summary" tabIndex={-1}>{M2_COPY.setup}</p>{!chooserVisible && <button className={buttonStyle} disabled={keyBusy || installing || cloud?.stop_failed} id="api-setup" onClick={() => void openSetup()}>{M2_COPY.setUp}</button>}</>}
    {setup && <div className="stack" role="dialog" aria-label={M2_COPY.setup}>
      <label>{M2_COPY.provider}<select id="provider" aria-label={M2_COPY.provider} value={provider} disabled={keyBusy} onChange={event => void openSetup(event.target.value as Provider)}><option value="anthropic">Anthropic</option><option value="openai">OpenAI</option></select></label>
      <div className="actions setup-fields">{!confirmed ? <>
        {disclosure?.strings.slice(0, 4).map((line, index) => index === 0 ? <h2 key={line}>{line}</h2> : <p key={line}>{line}</p>)}
        {cloud?.api_key.provider && cloud.api_key.provider !== provider && <p>{M2_COPY.changeNote(providerName(cloud.api_key.provider))}</p>}
        <button className={buttonStyle} disabled={!disclosure || keyBusy} onClick={() => void confirmKey()}>{disclosure?.strings[4]}</button>
      </> : <>
        <label>{M2_COPY.key}<input id="api-key" className="bg-white text-slate-950 p-2 w-full" type="password" autoComplete="off" value={key} disabled={keyBusy} onChange={event => setKey(event.target.value)} /></label>
        {cloud?.api_key.key_present && <p>{M2_COPY.replaceNote}</p>}
        <button className={buttonStyle} disabled={keyBusy || !key.trim()} onClick={() => void saveKey()}>{keyBusy ? M2_COPY.checking : M2_COPY.save}</button>
      </>}
      <button className={buttonStyle} onClick={() => void closeSetup()}>{M2_COPY.cancel}</button></div>
    </div>}
      {cloud?.stop_failed && <p>{M2_COPY.restart}</p>}
      {stopping && <p role="status">{M2_COPY.stopping}</p>}
      {cloudMessage && <p role="status">{cloudMessage}</p>}
      {cloud?.cleanup_pending && cloud.message && cloud.message !== cloudMessage && <p role="status">{cloud.message}</p>}
      {cloud?.cleanup_pending && <button className={buttonStyle} onClick={() => void cloudAction("api_key_cleanup_retry")}>{M2_COPY.retry}</button>}
    </aside>}

        </section>
        <section id="models" className="card stack" aria-label="Models"><h2>Models</h2>
          {models?.ready && models.search && <p>{M1_COPY.searchModel(models.search.pin.size)} · {models.search.pin.name} · {models.search.pin.license} · Verified</p>}
    {(!models?.ready || importResults.length > 0) && <aside className="actions setup-fields">
      {!models && !modelError ? <p>Checking models…</p> : <>

      <ul>{(models?.search ? [models.search.pin] : models?.files.slice(0, 1))?.map(file => <li key={file.file} className="mb-3">
        <p>{M1_COPY.searchModel(file.size)} · {file.name} · {file.license} · {downloadStates[file.file] ?? ((file.verified || (file.sha256 === models?.search?.pin.sha256 && models?.search?.verified)) ? "Verified" : "Needed")}</p>
        <span className="muted">{file.source}</span>
      </li>)}</ul>
      <button className={buttonStyle} disabled={transferBusy || installing || !models} onClick={() => void acquireModels("download")}>{M1_COPY.downloadSearch(models?.files[0]?.size ?? 0)}</button>
      {!models?.ready && <button className={buttonStyle} disabled={transferBusy || installing} onClick={importModels}>Import from a folder</button>}
      {showImport && !models?.ready && <>
        <label>Model folder <input id="model-folder" className="bg-white text-slate-950 p-2 w-full" placeholder="Absolute path to the model folder" value={importFolder} onChange={event => setImportFolder(event.target.value)} /></label>
        <button className={buttonStyle} disabled={transferBusy || installing || !importFolder.trim()} onClick={() => void acquireModels("import")}>Import models</button>
      </>}
      {modelBusy && !models?.ready && <button id="search-model-cancel" className={buttonStyle} onClick={() => void cancelModels()}>Cancel</button>}
      <div id="model-feedback" tabIndex={-1} aria-live="polite">
        {modelProgress && <p>{modelProgress}</p>}
        {importResults.map(result => <p key={result.file}>{result.file}: {result.result}</p>)}
      </div>
      {(modelError || (importResults.length > 0 && !models?.ready)) && <button className={buttonStyle} disabled={transferBusy || installing} onClick={() => void acquireModels(retry)}>Retry</button>}
      </>}
    </aside>}
    {models?.ready && <aside className="stack" aria-label={M1_COPY.settings}>
      <h2>{M1_COPY.settings}</h2>
      {models.answer?.pin && <>
        <p>{models.answer.pin.name}</p>
        <div className="actions"><button className={buttonStyle} disabled={transferBusy || installing} onClick={() => {setAnswerOffers(undefined);setShowSmaller(value => !value);}}>{M1_COPY.smaller}</button>
        <button className={buttonStyle} disabled={transferBusy || installing} onClick={() => void manageAnswer("answer_turn_off")}>{M1_COPY.turnOff}</button></div>
      </>}
      {models.answer?.state === "checking" && <p>{M1_COPY.checking}</p>}
      {(["missing", "failed"].includes(models.answer?.state ?? "") || askState === "failed") && <p>{M1_COPY.failed}</p>}
      {models.answer?.state === "ready" && models.answer.pin && !answerOffers?.some(t => t.pin.sha256 === models.answer?.pin?.sha256) && <div><p>{models.answer.pin.name}</p><button className={buttonStyle} disabled>{M1_COPY.inUse}</button></div>}
      {answerOffers && answerOffers.length > 0 && <>
        <h3>{M1_COPY.getAnswers}</h3><p>{M1_COPY.onComputer}</p>
        {answerOffers.map(tier => <div className="choice stack" key={tier.tier_index} data-answer-tier={tier.tier_index}>
          <p>{tier.pin.name}</p><p>{M1_COPY.answerOffer(tier)}</p><p>{M1_COPY.diskNeeded(tier.pin.size)}</p><p>{M1_COPY.privacy}</p>
          <button className="button primary" disabled={transferBusy || installing || (models.answer?.state === "ready" && tier.pin.sha256 === models.answer.pin?.sha256)} onClick={() => void manageAnswer(models.answer?.pin ? "answer_switch" : "answer_add", {tierIndex: tier.tier_index})}>{(models.answer?.state === "ready" && tier.pin.sha256 === models.answer.pin?.sha256) ? M1_COPY.inUse : models.files.some(f => f.sha256 === tier.pin.sha256 && f.verified && (f.installed_bytes ?? 0) >= tier.pin.size) ? M1_COPY.switch(tier.pin.name) : `${M1_COPY.add} · ${size(tier.pin.size)}`}</button>
        </div>)}
      </>}
      {models.answer?.pin?.name === "qwen3.6-35b-a3b" && (models.ram_bytes ?? 0) >= 32 * 2**30 && (models.ram_bytes ?? 0) < 64 * 2**30 && <p>{M1_COPY.warning(models.ram_bytes ?? 0)}</p>}
      {models.target && <div aria-live="polite"><p>{models.target.pin.name} · {models.target.state === "verified" ? M1_COPY.switching : M1_COPY.targetState[models.target.state as keyof typeof M1_COPY.targetState]}</p>
        {models.target.progress?.total && <p>{size(models.target.progress.downloaded ?? 0)} / {size(models.target.progress.total)}</p>}
      </div>}
      {transferBusy && <button className={buttonStyle} onClick={() => void cancelModels()}>{M1_COPY.cancel}</button>}
      {models.files.filter(file => file.sha256 !== models.search?.pin.sha256 && file.sha256 !== models.answer?.pin?.sha256 && ((file.installed_bytes ?? 0) + (file.partial_bytes ?? 0) > 0)).map(file => <div key={file.sha256}>
        <span>{file.name} · {size((file.installed_bytes ?? 0) + (file.partial_bytes ?? 0))}</span>
        <button className={buttonStyle} disabled={transferBusy || installing} onClick={() => setDeleteFile(file)}>{M1_COPY.delete}</button>
      </div>)}
      {showImport && importResults.length === 0 && <>
        <label>Model folder <input id="model-folder" className="bg-white text-slate-950 p-2 w-full" value={importFolder} onChange={event => setImportFolder(event.target.value)} /></label>
        <button className={buttonStyle} disabled={transferBusy || installing || !importFolder.trim()} onClick={() => void acquireModels("import")}>Import models</button>
      </>}
      {!showImport && <button className={buttonStyle} disabled={transferBusy || installing} onClick={importModels}>Import from a folder</button>}
    </aside>}

          {modelError && <p>{modelError}</p>}{modelMessage && <p>{modelMessage}</p>}
        </section>
        <section className="card stack" aria-label="Updates"><h2>Updates</h2><p>Version {version}</p>
          <button className="button primary" disabled={checking || installing} onClick={() => void checkForUpdates()}>Check for updates</button>
          {updateMessage && <p>{updateMessage}</p>}
        </section>
        <section className="card stack" aria-label="Listing availability"><h2>Listing availability</h2>
          <p aria-live="polite">{listingReason}</p>
          <p>Local indexing, search and answers remain available.</p>
          {listingPreview && <button onClick={() => setShowListingReview(value => !value)} aria-expanded={showListingReview}>Review what your buyer receives</button>}
          {estatePreview && <button onClick={() => setShowEstateInventory(value => !value)} aria-expanded={showEstateInventory}>Inventory an estate</button>}
        </section>
        {listingPreview && showListingReview && <ListingReview />}
        {estatePreview && showEstateInventory && <EstateInventory />}
        <section className="card stack" aria-label="About"><h2>About</h2>
          <p>vectorAIz <span>by ai.market</span></p>
          <p>Version {version}</p>
          <p>{repositoryLicenceName}</p>
          <a href="https://ai.market/vectoraiz" onClick={event => {event.preventDefault(); void openAbout("open_product_page");}}>https://ai.market/vectoraiz</a>
          <button className={buttonStyle} disabled={installing} onClick={() => void openAbout("third_party_notices")}>Third-party notices</button>
          {thirdPartyNotices !== undefined && <pre tabIndex={0} aria-label="Third-party notices">{thirdPartyNotices}</pre>}
          {aboutError && <p role="alert">{aboutError}</p>}
        </section>
        <details className="card stack"><summary>Network activity and diagnostics</summary>
    <aside className="stack" aria-label={M2_COPY.network}><h2>{M2_COPY.network}</h2><p>{M2_COPY.downloads}</p><p>{M2_COPY.updates}</p>
      {cloud?.api_key.provider && <p>{M2_COPY.destinations[cloud.api_key.provider]} · {cloud.api_key.enabled && cloud.consent_current ? M2_COPY.on : M2_COPY.off}</p>}
      <p>{M2_COPY.proxy}</p>
      <p>{M3_COPY.network}</p>
    </aside>

          <button className={buttonStyle} disabled={running || installing || modelBusy} onClick={runSelfTest}>{selfTestRunning ? "Running…" : "Run self-test"}</button>
          {selfTestError && <p>{selfTestError}</p>}
          <div role="status" aria-live="polite">{result && <pre>{JSON.stringify(result, null, 2)}</pre>}</div>
        </details>
      </section>}
    {replaceFolder && <div className="modal card stack" role="dialog" aria-modal="true" aria-label="Replace library folder?">
      <p>Replace {readableFolder(models?.last_indexed_folder ?? "").path} with {readableFolder(folder).path}?</p>
      <p>The documents in {readableFolder(models?.last_indexed_folder ?? "").path} will leave your library.</p>
      <button autoFocus disabled={pipelineDisabled} onClick={() => {setReplaceFolder(false); void indexFolder();}}>Replace folder</button>
      <button onClick={() => setReplaceFolder(false)}>Cancel</button>
    </div>}
    {deleteFile && <div className="modal card stack" role="dialog" aria-label={M1_COPY.deleteTitle}>
      <p>{M1_COPY.deleteTitle}</p><p>{M1_COPY.freed((deleteFile.installed_bytes ?? 0) + (deleteFile.partial_bytes ?? 0))}</p>
      {!!deleteFile.partial_bytes && <p>{M1_COPY.partial}</p>}
      {deleteWaiting && <p>{indexing ? M1_COPY.waitingIndex : M1_COPY.waitingSearch}</p>}
      <div className="actions"><button className={buttonStyle} disabled={deleteWaiting} onClick={() => {setDeleteWaiting(true); void manageAnswer("delete_unused_model", {sha256: deleteFile.sha256});}}>{M1_COPY.delete}</button>
      <button className={buttonStyle} onClick={() => { if (deleteWaiting) void cancelModels(); else setDeleteFile(undefined); }}>{M1_COPY.cancel}</button></div>
    </div>}

    </main>
  </div>;
}
