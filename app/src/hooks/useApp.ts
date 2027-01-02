import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import {
  Channel, invoke, resolvePaths, cleanedOutputsList, cleanedOutputsRemove,
  type CleanedOutput, type SourceList, type FolderVerification,
} from "../lib/native";
import {
  formatSkippedFolders,
  formatIndexProgress,
  readableFolder,
  M1_COPY,
  M2_COPY,
  providerName,
  type View,
  type SkippedFolder,
  type Progress,
  type Hit,
  type SearchReport,
  type Citation,
  type SelfTestResult,
  type Provider,
  type CloudStatus,
  type Disclosure,
} from "../lib/desktop";
import type { AppClient } from "../AiApps";
import type { Tab } from "../components/ui/Tabs";
import { usePicker } from "./usePicker";
import { useSources } from "./useSources";
import { useUpdates } from "./useUpdates";
import { useModels } from "./useModels";
import { usePublishing } from "./usePublishing";

export function sameFolder(left: string | null | undefined, right: string) {
  const normalize = (path: string) => readableFolder(path).path.replace(/\/+$/, "");
  return !!left && normalize(left) === normalize(right);
}

export function useApp() {
  const [cleanedOutputs, setCleanedOutputs] = useState<CleanedOutput[]>([]);
  const [folderReports, setFolderReports] = useState(new Map<string, FolderVerification>());
  function saveFolderReport(folder: string, report: FolderVerification) {
    setFolderReports(previous => new Map(previous).set(folder, report));
  }
  const [cleanedError, setCleanedError] = useState("");
  const [expandedOutput, setExpandedOutput] = useState<string>();
  const outputRequest = useRef(0);
  const refreshCleanedOutputs = useCallback(async () => {
    const request = ++outputRequest.current;
    try {
      const batches = await cleanedOutputsList();
      if (request !== outputRequest.current) return;
      if (!Array.isArray(batches)) throw new Error();
      setCleanedOutputs(batches);
      setCleanedError("");
    } catch {
      if (request === outputRequest.current) setCleanedError("Could not load cleaned outputs.");
    }
  }, []);

  async function removeCleanedOutput(id: string) {
    try {
      await cleanedOutputsRemove(id);
      await refreshCleanedOutputs();
    } catch {
      setCleanedError("Could not remove this output from the list.");
    }
  }

  function viewCleanedOutput(id: string) {
    setExpandedOutput(id);
    navigate("Manage Data", "#focused-cleaned-output");
  }

  const [indexedCount, setIndexedCount] = useState<{ folder: string; count: number; indexedAt: Date }>();
  const [view, setView] = useState<View>("Prepare Data");
  const [dataTab, setDataTab] = useState<"Raw" | "Fixed" | "Published">("Fixed");
  const [estate, setEstate] = useState(false);
  const [scrubBusy, setScrubBusy] = useState<"picking" | "scanning" | "exporting">();
  const [catalogRun, setCatalogRun] = useState<string>();
  useEffect(() => {
    if (view === "Prepare Data" || view === "Manage Data" || view === "Published Data") void refreshCleanedOutputs();
  }, [view, refreshCleanedOutputs]);
  const focusTarget = useRef<string | undefined>(undefined);
  const setupOrigin = useRef<{ view: View; id: string }>({ view: "Search", id: "chooser-api" });
  const claudeOrigin = useRef<{ view: View; id: string }>({ view: "Search", id: "chooser-claude" });
  const [tab, setTab] = useState<Tab>("Install Models");
  const content = useRef<HTMLElement>(null);
  function navigate(next: View, target?: string, section?: Tab) {
    if (next === "Prepare Data") setEstate(false);
    if (next === "Manage Data") setDataTab("Fixed");
    setCatalogRun(undefined);
    setShowFirstRunBrand(false);
    focusTarget.current = target;
    if (next === "Settings") setTab(section ?? "Install Models");
    if (content.current) content.current.scrollTop = 0;
    setView(next);
  }
  function viewRawSources(target: "#pick-folder" | "#index-feedback") {
    navigate("Manage Data", target);
    setDataTab("Raw");
  }
  function viewCatalogRun(runId?: string) {
    navigate("Manage Data", runId ? "#tab-catalog-1" : "#tab-catalog-0");
    setCatalogRun(runId);
  }
  // Keep the request until an asynchronously rendered target is available.
  useLayoutEffect(() => {
    if (!focusTarget.current) return;
    const element = document.querySelector<HTMLElement>(focusTarget.current);
    if (element && !element.closest("[hidden]") && !element.matches(":disabled")) {
      element.focus();
      element.scrollIntoView?.({ block: "nearest" });
      focusTarget.current = undefined;
    }
  });
  function addAnswerModel() {
    setShowSmaller(true);
    setAskState("no_answer");
    navigate("Settings", "[data-answer-tier] button:not(:disabled)", "Install Models");
  }
  function startClaude() {
    claudeOrigin.current = { view, id: "chooser-claude" };
    navigate("Connect to My AI");
    setAppSetup((n) => n + 1);
  }
  function finishClaude(connected: boolean) {
    if (!connected) navigate(claudeOrigin.current.view, `#${claudeOrigin.current.id}`, "Prerequisites & Connections");
  }
  const [cleanAvailable, setCleanAvailable] = useState(false);
  useEffect(() => {
    // An empty resolution checks availability without opening a panel or reading a folder.
    let disposed = false;
    void resolvePaths([])
      .then(() => {
        if (!disposed) setCleanAvailable(true);
      })
      .catch(() => {});
    return () => {
      disposed = true;
    };
  }, []);
  async function importModels() {
    navigate("Settings", "#model-picker", "Install Models");
    setShowImport(true);
    await modelPicker.choose("folder");
  }
  function downloadSearch() {
    navigate("Settings", "#search-model-cancel, #model-feedback", "Install Models");
    void acquireModels("download");
  }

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
  const sources = useSources();
  const { selectedSources, setSelectedSources } = sources;
  const [savedFolder, setSavedFolder] = useState("");
  const folder = selectedSources.length ? sources.indexFolder : savedFolder;
  const [pendingIndex, setPendingIndex] = useState<string[]>();
  const [replaceFolder, setReplaceFolder] = useState(false);
  const [query, setQuery] = useState("");
  const [progress, setProgress] = useState("");
  const [indexError, setIndexError] = useState("");
  const [indexMeter, setIndexMeter] = useState<Progress>();

  const [searched, setSearched] = useState(false);
  const [indexProgress, setIndexProgress] = useState("");
  const [hits, setHits] = useState<Hit[]>([]);
  const [searchUnavailable, setSearchUnavailable] = useState<string[]>([]);
  const [lexicalDegraded, setLexicalDegraded] = useState(false);
  const [appClients, setAppClients] = useState<AppClient[]>();
  const [claudeDisclosure, setClaudeDisclosure] = useState(false);
  const [appSetup, setAppSetup] = useState(0);
  const [answer, setAnswer] = useState("");
  const [askState, setAskState] = useState("");

  const [citations, setCitations] = useState<Citation[]>([]);

  const modelBusyRef = useRef(false);

  const [selfTestError, setSelfTestError] = useState("");
  const buttonStyle = "button";
  const updates = useUpdates(running, modelBusyRef);
  const { installing } = updates;
  const modelState = useModels({
    modelBusyRef,
    installing,
    view,
    tab,
    askState,
    setAskState,
    setFolder: setSavedFolder,
    refreshCloud,
    setCloudMessage,
  });
  const { models, setShowSmaller, setShowImport, modelPicker, acquireModels, refreshModels } = modelState;
  const publishing = usePublishing(view, models?.last_indexed_folder);

  const pipelineDisabled = running || installing || !models?.ready;

  const [showFirstRunBrand, setShowFirstRunBrand] = useState(false);
  const brandChecked = useRef(false);
  useEffect(() => {
    if (
      (view !== "Search" && view !== "Prepare Data") ||
      !models?.ready ||
      !cloud ||
      !appClients ||
      brandChecked.current
    )
      return;
    brandChecked.current = true;
    if (
      models.ready &&
      !models.last_indexed_folder &&
      !cloud.api_key.enabled &&
      !cloud.api_key.key_present &&
      !cloud.cleanup_pending &&
      !appClients.some((c) => !c.revoked)
    ) {
      // Record only when the first-run paragraph can actually be displayed.
      if (!localStorage.getItem("vectoraiz.brand-introduction-seen")) {
        setShowFirstRunBrand(true);
        localStorage.setItem("vectoraiz.brand-introduction-seen", "true");
      }
    }
  }, [view, models, cloud, appClients]);

  const [thirdPartyNotices, setThirdPartyNotices] = useState<string>();
  const [aboutError, setAboutError] = useState("");
  async function openAbout(command: "open_product_page" | "third_party_notices") {
    setAboutError("");
    try {
      if (command === "third_party_notices") setThirdPartyNotices(await invoke<string>(command));
      else await invoke(command);
    } catch (cause) {
      setAboutError(String(cause));
    }
  }

  async function downloadAndIndex() {
    const status = await acquireModels("download");
    if (status?.ready) setPendingIndex(selectedSources);
  }

  useEffect(() => {
    if (!pendingIndex) return;
    setPendingIndex(undefined);
    if (pendingIndex === selectedSources && !pipelineDisabled) requestIndexFolder();
  }, [pendingIndex]);

  function requestIndexFolder() {
    if (pipelineDisabled || !folder.trim() || (selectedSources.length && !sources.count)) return;
    if (
      models?.last_indexed_folder &&
      readableFolder(models.last_indexed_folder).path !== readableFolder(folder).path
    )
      setReplaceFolder(true);
    else void indexFolder();
  }
  function openListingReview() {
    publishing.setShowListingReview(true);
    navigate("Published Data");
  }

  async function indexCleanedOutput(batch: CleanedOutput, prepareListing: boolean) {
    if (scrubBusy || !batch.exists || running || installing || modelBusyRef.current || !models) return;
    const target = batch.output_folder;
    selectSources([target]);
    viewRawSources("#index-feedback");
    if (!models.ready && !(await acquireModels("download"))?.ready) return;
    await indexFolder(target, prepareListing);
  }

  async function indexFolder(cleanedFolder?: string, prepareListing = false) {
    const target = cleanedFolder ?? folder;
    setIndexMeter(undefined);
    setSearched(false);
    setIndexing(true);
    setRunning(true);
    setIndexError("");
    setIndexProgress("Scanning…");
    if (!answerActive.current) {
      setAnswer("");
      setCitations([]);
      setAskState("");
    }
    setHits([]);
    setSearchUnavailable([]);
    setLexicalDegraded(false);
    let active = true;
    let receivedProgress = false;
    setIndexedCount(undefined);
    let counts = { completed: 0, skipped: 0, failed: 0, total: 0 };
    const channel = new Channel<Progress>();
    channel.onmessage = (p) => {
      if (active) {
        receivedProgress = true;
        counts = p;
        setIndexMeter(p);
        setIndexProgress(formatIndexProgress(p));
      }
    };
    try {
      const useSelection = !cleanedFolder && selectedSources.length > 0 && folder === sources.indexFolder;
      const result = await invoke<Progress>("pipeline_index", {
        folder: target, progress: channel,
        includeFiles: useSelection ? sources.includeFiles : undefined,
        excludeFiles: useSelection ? sources.excludeFiles : undefined,
      });
      active = false;
      publishing.setDraftFolder(undefined);
      if (typeof result?.path === "string") setIndexProgress(formatIndexProgress(result));
      const next = await refreshModels();
      setSavedFolder(target);
      setIndexedCount(
        result?.failed === 0 &&
          Number.isInteger(result.completed) &&
          Number.isInteger(result.skipped) &&
          result.completed + result.skipped === result.total &&
          next?.last_indexed_folder
          ? {
              folder: next.last_indexed_folder,
              count: result.completed + result.skipped,
              indexedAt: new Date(),
            }
          : undefined,
      );
      if (prepareListing && result?.failed === 0 && !next?.needs_reindex && sameFolder(next?.last_indexed_folder, target)) {
        openListingReview();
      }
      return result;
    } catch (cause) {
      let detail = String(cause);
      if (typeof cause === "object" && cause && "error" in cause && cause.error === "catalog_verification_failed") {
        const report = "verification" in cause ? cause.verification as FolderVerification : undefined;
        const problem = report?.files?.find(file => file.disk_state !== "present");
        const state = report?.mixed_relational_runs ? "mixed relational runs"
          : problem?.disk_state.replaceAll("_", " ") ?? "unverified";
        const file = problem && problem.path !== target ? " (" + problem.path + ")" : "";
        detail = "Verification failed for " + target + file + " (" + state + "). Use Verify folder in Manage Data before indexing again.";
      }
      let skippedFolders: SkippedFolder[] = [];
      if (
        typeof cause === "object" &&
        cause !== null &&
        "message" in cause &&
        typeof cause.message === "string" &&
        "skipped_folders" in cause &&
        Array.isArray(cause.skipped_folders)
      ) {
        detail = cause.message;
        skippedFolders = cause.skipped_folders;
      }
      if (/permission denied|access denied|operation not permitted|access refused/i.test(detail)) {
        detail += " · Access refused. Check System Settings → Privacy & Security → Files and Folders.";
      }
      setIndexError(
        detail.startsWith("Re-index did not finish") || detail.startsWith("Index published;")
          ? detail
          : !receivedProgress
            ? `Re-index did not finish: ${detail}`
            : `Re-index did not finish: ${counts.completed} indexed, ${counts.skipped} skipped, ${counts.failed} failed, ${counts.total} total; ${detail}`,
      );
      setIndexProgress(skippedFolders.length ? formatSkippedFolders(skippedFolders) : "");
      if (detail.startsWith("Index published;")) {
        publishing.setDraftFolder(undefined);
        await refreshModels().catch(() => undefined);
      }
    } finally {
      active = false;
      setIndexing(false);
      setRunning(false);
    }
  }
  async function searchLibrary(query: string, expectedIndexedFolder?: string) {
    setShowFirstRunBrand(false);
    setSearchUnavailable([]);
    setLexicalDegraded(false);
    setRunning(true);
    setError("");
    setProgress("Searching…");
    setSearched(false);
    if (!answerActive.current) {
      setAnswer("");
      setCitations([]);
      setAskState("");
    }
    try {
      const report = await invoke<SearchReport>("pipeline_search", { query, expectedIndexedFolder });
      setHits(report.hits);
      setSearched(true);
      setSearchUnavailable(report.unavailable);
      setLexicalDegraded(report.lexical_degraded === true);
      return { report };
    } catch (cause) {
      if (String(cause) === "unverified_index") {
        setHits([]);
        setError("Index a verified clean export (without kept columns or allowlist exemptions) before searching from your AI.");
        return { error: "unverified_index" };
      }
      setError(String(cause));
      return { error: "search_failed" };
    } finally {
      setRunning(false);
      setProgress("");
    }
  }
  async function ask() {
    setShowFirstRunBrand(false);
    if ([...query].length > 2000) {
      setError(M2_COPY.limit);
      return;
    }
    const cloudAsk = cloud?.default === "api_key";
    const generation = ++answerGeneration.current;
    answerActive.current = true;
    setAnswerStreaming(true);
    setSearched(false);
    activeAnswerPath.current = cloudAsk ? "api_key" : "local";
    if (cloudAsk) setAnswerRunning(true);
    else setRunning(true);
    const unrecordedAnswer =
      !cloudAsk &&
      models?.answer?.state === "ready" &&
      models.answer.pin &&
      !models.files.some((file) => file.sha256 === models.answer?.pin?.sha256 && file.verified);
    setError("");
    setAnswer("");
    setCitations([]);
    setProgress(unrecordedAnswer ? M1_COPY.checking : "Thinking…");
    setHits([]);
    setSearchUnavailable([]);
    setLexicalDegraded(false);
    setAskState("");
    let active = true;
    const channel = new Channel<string>();
    channel.onmessage = (token) => {
      if (!active || generation !== answerGeneration.current) return;
      if (token) setProgress("");
      setAnswer((text) => text + token);
    };
    try {
      const result = await invoke<{
        kind: string;
        text?: string;
        citations?: Citation[];
        reason?: string;
        message?: string;
        answered_by?: "local" | Provider;
      }>("pipeline_ask", { question: query, tokens: channel });
      if (generation !== answerGeneration.current) return;
      setAskState(result.kind);
      if (result.kind === "answer") {
        setAnswer(result.text ?? "");
        setCitations(result.citations ?? []);
        setAnsweredBy(result.answered_by ?? "local");
      } else {
        setAnswer("");
        setCitations([]);
        if (result.message) setError(result.message);
      }
      if (result.reason === "consent_required" && cloud?.api_key.provider)
        await openSetup(cloud.api_key.provider, true, true);
    } catch (cause) {
      if (generation === answerGeneration.current) {
        setAnswer("");
        setCitations([]);
        setError(String(cause));
      }
    } finally {
      active = false;
      if (generation === answerGeneration.current) {
        answerActive.current = false;
        setAnswerStreaming(false);
        setAnswerRunning(false);
        if (!cloudAsk) setRunning(false);
        setProgress("");
      }
    }
  }
  async function cancelAnswer() {
    ++answerGeneration.current;
    answerActive.current = false;
    setAnswerStreaming(false);
    setAnswerRunning(false);
    setAnswer("");
    setCitations([]);
    setAskState("cancelled");
    setProgress("");
    await invoke("models_cancel", { kind: "cloud" });
  }
  async function refreshCloud() {
    const next = await invoke<CloudStatus>("cloud_status");
    if (next) setCloud(next);
    return next;
  }
  useEffect(() => {
    void refreshCloud().catch((cause) => setCloudMessage(String(cause)));
  }, []);
  async function openSetup(p: Provider = "anthropic", fromRecovery = false, requireDisclosure = false) {
    if (!setupActive.current || view === "Search") {
      const active = document.activeElement as HTMLElement | null;
      setupOrigin.current = {
        view,
        id:
          view === "Search"
            ? fromRecovery || askState === "cloud_error"
              ? "cloud-recovery"
              : "chooser-api"
            : active?.id || "api-setup",
      };
    }
    navigate("Settings", "#provider", "Prerequisites & Connections");
    const generation = ++setupGeneration.current;
    setDisclosure(undefined);
    setSetup(true);
    setupActive.current = true;
    setProvider(p);
    setKey("");
    setCloudMessage("");
    setConfirmed(
      !requireDisclosure &&
        !!cloud?.api_key.key_present &&
        cloud.api_key.provider === p &&
        !!cloud.consent_current,
    );
    try {
      const text = await invoke<Disclosure>("api_key_disclosure", { provider: p });
      if (generation === setupGeneration.current) setDisclosure(text);
    } catch (cause) {
      setCloudMessage(String(cause));
    }
  }
  async function confirmKey() {
    if (!disclosure) return;
    const generation = setupGeneration.current;
    try {
      const result = await invoke<CloudStatus & { kind?: string; disclosure?: Disclosure }>(
        "api_key_confirm",
        { provider, disclosureVersion: disclosure.version },
      );
      if (generation !== setupGeneration.current) return;
      if (result.kind === "cloud_error") {
        setDisclosure(result.disclosure);
        setConfirmed(false);
        return;
      }
      setCloud(result);
      setConfirmed(true);
      focusTarget.current = "#api-key";
    } catch (cause) {
      if (generation === setupGeneration.current && setupActive.current) setCloudMessage(String(cause));
    }
  }
  async function saveKey() {
    if (keyBusy) return;
    setKeyBusy(true);
    setCloudMessage("");
    try {
      const result = await invoke<
        CloudStatus & { kind?: string; reason?: string; answers_switched?: boolean }
      >("api_key_set", { provider, key });
      if (result.kind) {
        if (setupActive.current) {
          setCloudMessage(result.message ?? result.reason ?? "");
          if (result.reason === "consent_required") setConfirmed(false);
        }
      } else {
        if (answerActive.current && cloud?.default === "api_key") {
          ++answerGeneration.current;
          answerActive.current = false;
          setAnswerStreaming(false);
          setAnswerRunning(false);
          setAnswer("");
          setCitations([]);
          setAskState("cancelled");
          setProgress("");
        }
        setCloud(result);
        setCloudMessage(
          [M2_COPY.stored, result.answers_switched ? M2_COPY.answersNow(providerName(provider)) : ""]
            .filter(Boolean)
            .join(" "),
        );
        setSetup(false);
        setupActive.current = false;
        focusTarget.current = "#provider-summary";
      }
      await refreshCloud();
    } catch (cause) {
      if (setupActive.current) setCloudMessage(String(cause));
    } finally {
      setKey("");
      setKeyBusy(false);
    }
  }
  async function closeSetup() {
    ++setupGeneration.current;
    setupActive.current = false;
    setSetup(false);
    setKey("");
    try {
      await invoke("models_cancel", { kind: "cloud_setup" });
    } catch (cause) {
      if (String(cause) !== "already finished") setCloudMessage(String(cause));
    } finally {
      await refreshCloud();
      navigate(setupOrigin.current.view, `#${setupOrigin.current.id}`, "Prerequisites & Connections");
    }
  }
  async function cloudAction(command: "api_key_stop" | "api_key_cleanup_retry") {
    if (command === "api_key_stop" && answerActive.current && activeAnswerPath.current === "api_key") {
      ++answerGeneration.current;
      answerActive.current = false;
      setAnswerStreaming(false);
      setAnswerRunning(false);
      setAnswer("");
      setCitations([]);
      setAskState("cancelled");
    }
    if (command === "api_key_stop") setStopping(true);
    try {
      const next = await invoke<CloudStatus>(command);
      setCloud(next);
      setCloudMessage(next.message ?? "");
    } catch (cause) {
      setCloudMessage(String(cause));
      await refreshCloud();
    } finally {
      setStopping(false);
    }
  }
  async function choosePath(path: "local" | "api_key") {
    const initiator = document.activeElement as HTMLElement | null;
    try {
      setCloud(await invoke<CloudStatus>("answer_path_set", { path }));
      setAskState("");
      focusTarget.current =
        view === "Search"
          ? "#question"
          : initiator?.id
            ? `#${initiator.id}, #provider-summary`
            : "#provider-summary";
    } catch (cause) {
      if (path === "api_key" && String(cause) === "consent_required" && cloud?.api_key.provider)
        await openSetup(cloud.api_key.provider, false, true);
      else {
        setCloudMessage(String(cause));
        navigate("Settings", "#provider-summary", "Prerequisites & Connections");
      }
    }
  }
  async function runSelfTest() {
    setRunning(true);
    setSelfTestRunning(true);
    setResult(undefined);
    setSelfTestError("");
    try {
      setResult(await invoke<SelfTestResult>("self_test"));
    } catch (cause) {
      setSelfTestError(String(cause));
    } finally {
      setRunning(false);
      setSelfTestRunning(false);
    }
  }

  const chooserVisible = !!models?.ready && !!(cloud && !cloud.default);
  const selectFolder = useCallback((path: string) => {
    setSelectedSources([]);
    setSavedFolder(path);
    setIndexError("");
    setIndexProgress("");
  }, [setSelectedSources]);
  const selectSources = useCallback((paths: string[], list?: SourceList) => {
    setSelectedSources(paths, list);
    setIndexError("");
    setIndexProgress("");
  }, [setSelectedSources]);
  const picker = usePicker(
    selectFolder,
    view === "Prepare Data" || (view === "Manage Data" && dataTab === "Raw"),
    running || installing || replaceFolder || modelState.modelBusy || !!scrubBusy,
    selectSources,
  );
  return {
    ...updates,
    ...modelState,
    ...publishing,
    openListingReview,
    view,
    navigate,
    catalogRun,
    viewCatalogRun,
    viewRawSources,
    folderReports,
    saveFolderReport,
    content,
    tab,
    setTab,
    dataTab,
    setDataTab,
    estate,
    setEstate,
    scrubBusy,
    setScrubBusy,
    picker,
    indexedCount,
    indexMeter,
    result,
    error,
    running,
    answerRunning,
    answerStreaming,
    answeredBy,
    cloud,
    setup,
    provider,
    disclosure,
    confirmed,
    key,
    setKey,
    keyBusy,
    cloudMessage,
    stopping,
    indexing,
    selfTestRunning,
    folder,
    setFolder: selectFolder,
    sources,
    selectedSources,
    setSelectedSources: selectSources,
    downloadAndIndex,
    replaceFolder,
    setReplaceFolder,
    query,
    setQuery,
    progress,
    indexError,
    indexProgress,
    hits,
    searchUnavailable,
    lexicalDegraded,
    appClients,
    claudeDisclosure,
    setClaudeDisclosure,
    appSetup,
    setAppClients,
    answer,
    askState,
    citations,
    cleanAvailable,
    selfTestError,
    buttonStyle,
    pipelineDisabled,
    showFirstRunBrand,
    thirdPartyNotices,
    aboutError,
    searched,
    chooserVisible,
    addAnswerModel,
    startClaude,
    finishClaude,
    importModels,
    downloadSearch,
    openAbout,
    requestIndexFolder,
    indexFolder,
    cleanedOutputs,
    cleanedError,
    expandedOutput,
    refreshCleanedOutputs,
    removeCleanedOutput,
    viewCleanedOutput,
    indexCleanedOutput,
    search: () => searchLibrary(query),
    searchLibrary,
    acquireModels,
    ask,
    cancelAnswer,
    openSetup,
    confirmKey,
    saveKey,
    closeSetup,
    cloudAction,
    choosePath,
    runSelfTest,
  };
}

export type AppState = ReturnType<typeof useApp>;
