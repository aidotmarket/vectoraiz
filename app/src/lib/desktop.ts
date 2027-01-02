export interface SkippedFolder {
  path: string;
  reason: string;
  previously_indexed_removed: number;
}
export interface Progress {
  completed: number;
  failed: number;
  infrastructure_failed: number;
  failure_examples: string[];
  skipped_folders?: SkippedFolder[];
  seal_warnings?: string[];
  infrastructure_examples: string[];
  skipped: number;
  total: number;
  path: string;
  reason?: string;
}
export function formatSkippedFolders(folders: SkippedFolder[]) {
  const skipped = folders.map(
    ({ path, reason, previously_indexed_removed: removed }) =>
      `${readableFolder(path).path} (${reason})${removed ? ` (${removed} previously indexed ${removed === 1 ? "file" : "files"} removed from search)` : ""}`,
  );
  return `Skipped ${folders.length} ${folders.length === 1 ? "folder" : "folders"}: ${skipped.join("; ")}`;
}

export function formatIndexProgress(p: Progress) {
  const failures = p.failure_examples ?? [];
  const folders = p.skipped_folders ?? [];
  const remaining = Math.max(0, p.failed - failures.length - folders.length);
  const details = [
    `${p.completed + p.failed + p.skipped}/${p.total}`,
    `${p.completed} indexed`,
    `${p.skipped} skipped`,
    `${p.failed} failed`,
  ];
  if (p.path) details.push(readableFolder(p.path).path);
  if (p.reason) details.push(p.reason);
  if (failures.length)
    details.push(`Failed files: ${failures.join("; ")}${remaining ? `; and ${remaining} more` : ""}`);
  if (folders.length) details.push(formatSkippedFolders(folders));
  if (p.seal_warnings?.length) details.push(...p.seal_warnings);
  return details.join(" · ");
}

export interface Hit {
  chunk: { chunk_id: string; doc_id: string; page: number; text: string };
  score: number;
  file_name?: string | null;
}
export interface SearchReport {
  hits: Hit[];
  unavailable: string[];
  lexical_degraded: boolean;
}
export interface Citation {
  number: number;
  doc_id: string;
  page: number;
  file_name?: string | null;
}
export interface SelfTestResult {
  status: string;
  version: string;
  os: string;
  arch: string;
}

export interface ModelFile {
  name: string;
  file: string;
  size: number;
  sha256: string;
  license: string;
  source: string;
  verified: boolean;
  installed_bytes?: number;
  partial_bytes?: number;
}
export interface AnswerTier {
  tier_index: number;
  min_ram_gb: number;
  pin: ModelFile;
  memory?: { bytes: number; measured: boolean; source: string | null };
}
export interface ModelsStatus {
  last_indexed_folder?: string;
  needs_reindex?: boolean;
  ready: boolean;
  files: ModelFile[];
  search?: { pin: ModelFile; verified: boolean };
  answer?: { state: "none" | "checking" | "ready" | "missing" | "failed"; pin?: ModelFile };
  target?: { pin: ModelFile; state: string; progress?: ModelProgress };
  offer?: AnswerTier[];
  ram_bytes?: number;
}

export function readableFolder(folder: string) {
  const path = folder.startsWith("\\\\?\\UNC\\")
    ? "\\\\" + folder.slice(8)
    : folder.startsWith("\\\\?\\")
      ? folder.slice(4)
      : folder;
  return {
    path,
    name:
      path
        .replace(/[\\/]+$/, "")
        .split(/[\\/]/)
        .pop() || path,
  };
}

const gb = (bytes: number) => `${(bytes / 1_000_000_000).toFixed(1)} GB`;
export const size = (bytes: number) =>
  bytes < 1_000_000_000 ? `${Math.ceil(bytes / 1_000_000)} MB` : gb(bytes);
// All M1 customer copy lives here for review.
export const M1_COPY = {
  searchModel: (bytes: number) => `Search model, ${size(bytes)}`,
  downloadSearch: (bytes: number) => `Download search model (${size(bytes)})`,
  searchNeeded: "Search model needed: download or import it first.",
  firstRun:
    "Your library is ready to search. vectorAIz has downloaded its search model (635 MB). You can add folders and search them now. Everything stays on this computer. Want written answers too? Choose how when you first ask a question.",
  firstRunBrand:
    "vectorAIz is made by ai.market. It is free and source-available (Elastic License 2.0), and your documents stay on this computer. If you choose, you can list data for sale on ai.market: listing is free, and ai.market earns a 5% commission only when a listing sells.",
  getAnswers: "Get written answers on this computer.",
  answerOffer: (tier: AnswerTier) =>
    `Download an answer model (${size(tier.pin.size)}, uses about ${gb(tier.memory?.bytes ?? tier.pin.size)} of memory${tier.memory?.measured ? "" : " (estimate)"}). Your documents and questions never leave this computer. Works offline. Search keeps working without it.`,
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
  warning: (bytes: number) =>
    `This model uses about 39 GB of memory on a Mac with ${Math.round(bytes / 2 ** 30)} GB. A smaller model is available.`,
  switching: "Switching after the current search finishes",
  targetState: {
    downloading: "Downloading answer model",
    paused: "Download paused",
    checking: "Checking answer model",
    failed: "Answer model download failed",
  },
  delete: "Delete",
  deleteTitle: "Delete unused model?",
  freed: (bytes: number) => `Space freed: ${size(bytes)}`,
  partial: "The download will start over.",
  waitingIndex: "Waiting for indexing to finish",
  waitingSearch: "Waiting for the current search to finish",
  cancel: "Cancel",
  answered: "Answered on this computer",
  commandMessages: [
    "A download is running",
    "The search model cannot be deleted",
    "Turn off or switch the answer model before deleting it",
    "Delete cancelled",
    "Unknown model",
    "Unknown operation kind",
    "Answer tier unavailable for this computer",
    "Unknown answer tier",
    "Unsupported settings file",
    "Save migrated answer selection",
    "already installed",
  ],
};
export type Provider = "anthropic" | "openai";
export interface CloudStatus {
  default: "local" | "api_key" | null;
  api_key: { enabled: boolean; provider: Provider | null; key_present: boolean; key_last4: string | null };
  consent_current: boolean;
  consent_version_current: boolean;
  consent_provider?: Provider;
  cleanup_pending: boolean;
  stop_failed?: boolean;
  stopped?: boolean;
  message?: string;
}
export interface Disclosure {
  version: string;
  strings: string[];
}
export const M2_COPY = {
  chooser: "How should vectorAIz write answers?",
  local: "On this computer.",
  api: "With your API key.",
  apiDescription:
    "Use your own Anthropic or OpenAI key. Your question and the matching passages go to the provider you choose. Usage is billed to your API account.",
  chatgpt:
    "Using ChatGPT? The ChatGPT connection isn't ready in vectorAIz yet. Use an OpenAI API key instead.",
  search: "Search keeps working whichever you choose.",
  settings: "Answers with your API key",
  setup: "Use your Anthropic or OpenAI API key",
  setUp: "Set up",
  provider: "Provider",
  key: "API key",
  checking: "Checking your key",
  save: "Check and save key",
  replace: "Replace key",
  replaceNote: "If this key doesn't work, add it again.",
  change: "Change provider",
  cancel: "Cancel",
  stopping: "Stopping…",
  stop: (p: string) => `Stop using ${p}`,
  again: (p: string) => `Set up ${p} again`,
  addKey: (p: string) => `Add your ${p} API key`,
  answersNow: (p: string) => `Answers now use ${p}.`,
  changeNote: (p: string) => `Your ${p} key will be removed once the new key works.`,
  review: "Review and confirm",
  last4: (s: string) => `Saved key ending in ${s}`,
  stored: "Your key is stored in this computer's password store.",
  network: "Network activity",
  downloads: "Model downloads: huggingface.co, only while downloading",
  updates: "Update checks: github.com (aidotmarket release downloads)",
  destinations: { anthropic: "api.anthropic.com", openai: "api.openai.com" },
  on: "On",
  off: "Off",
  proxy: "Connections use this computer's network and proxy settings.",
  answered: {
    local: "Answered on this computer",
    anthropic: "Answered by Anthropic",
    openai: "Answered by OpenAI",
  },
  limit: "Questions can be up to 2,000 characters.",
  retry: "Retry",
  restart: "Restart vectorAIz to set up a key again.",
  choose: "Answer path",
  useLocal: "Use on this computer",
  useApi: "Use your API key",
  cancelAnswer: "Cancel answer",
};
export const providerName = (p: Provider) => (p === "anthropic" ? "Anthropic" : "OpenAI");
export interface ModelProgress {
  file: string;
  downloaded: number;
  total: number;
  attempt: number;
  retry?: boolean;
  stage?: "checking" | "verified";
}
export interface ImportResult {
  file: string;
  result: string;
}

export interface UpdateCheck {
  available: boolean;
  version?: string;
}
export interface UpdateProgress {
  stage: "downloading" | "installing";
  downloaded?: number;
  total?: number;
}
export interface InstallFailure {
  detail: string;
  currentVersionUnchanged?: boolean;
  checkAgain?: boolean;
}
export type View = "Prepare Data" | "Manage Data" | "Published Data" | "Search" | "Connect to My AI" | "Settings";
