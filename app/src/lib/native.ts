import type { View } from "./desktop";
import type { Tab } from "../components/ui/Tabs";
import { invoke as tauriInvoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview, type DragDropEvent } from "@tauri-apps/api/webview";

export { Channel } from "@tauri-apps/api/core";
export { listen };

type Command =
  | "models_status"
  | "models_cancel"
  | "models_import"
  | "models_download"
  | "pipeline_search"
  | "pipeline_ask"
  | "pipeline_index"
  | "self_test"
  | "answer_add"
  | "answer_switch"
  | "answer_turn_off"
  | "delete_unused_model"
  | "cloud_status"
  | "answer_path_set"
  | "api_key_disclosure"
  | "api_key_confirm"
  | "api_key_set"
  | "api_key_stop"
  | "api_key_cleanup_retry"
  | "update_check"
  | "update_install"
  | "open_product_page"
  | "third_party_notices"
  | "app_status"
  | "app_disclosure"
  | "app_connect_claude"
  | "app_connect_other"
  | "app_confirm"
  | "app_test_connection"
  | "app_disconnect"
  | "app_path_set"
  | "app_access_retry"
  | "app_show_extension"
  | "listing_status"
  | "listing_sources"
  | "listing_rebuild"
  | "listing_invalidate"
  | "listing_review"
  | "get_listing_handoff"
  | "pii_pick_folder"
  | "pii_pick_files"
  | "pii_pick_output_folder"
  | "pii_resolve_paths"
  | "pii_list_sources"
  | "ai_control_start"
  | "ai_control_status"
  | "ai_control_respond"
  | "ai_control_disconnect"
  | "ai_control_sync_state"
  | "ai_control_action_result"
  | "pii_prepare_ai_handoff"
  | "pii_load_ai_handoff"
  | "pii_scrub_preview"
  | "pii_scrub_run"
  | "pii_scrub_cancel"
  | "pii_scrub_receipt"
  | "library_files"
  | "file_preview"
  | "catalog_runs"
  | "catalog_files"
  | "catalog_file_history"
  | "catalog_add_note"
  | "catalog_set_tag"
  | "catalog_sweep"
  | "catalog_verify_folder"
  | "cleaned_outputs_list"
  | "cleaned_outputs_remove"
  | "clean_file_preview"
  | "reveal_in_finder"
  | "estate_inventory_start"
  | "estate_inventory_cancel"
  | "estate_inventory_page"
  | "estate_scan_page"
  | "estate_scan_start"
  | "estate_scan_cancel"
  | "estate_authority_scope"
  | "estate_review_authority"
  | "estate_stage_review"
  | "estate_review_invalidate"
  | "estate_withdraw_authority"
  | "estate_review_preview"
  | "estate_review_accept"
  | "estate_review_load"
  | "estate_transfer"
  | "estate_stage_cancel";

export function invoke<T>(command: Command, args?: Record<string, unknown>) {
  return args ? tauriInvoke<T>(command, args) : tauriInvoke<T>(command);
}

export type ResolvedPaths = { resolved: string[]; rejected: string[]; rejection_reasons: string[] };
export const piiResolvePaths = (paths: string[]) => invoke<ResolvedPaths>("pii_resolve_paths", { paths });
export const piiPickFolder = () => invoke<string | null>("pii_pick_folder");
export const piiPickFiles = () => invoke<string[]>("pii_pick_files");
export const piiPickOutputFolder = () => invoke<string | null>("pii_pick_output_folder");

type Rejection = { path: string; reason: string };
type Resolution = { resolved: string[]; rejected: Rejection[] };

// Apollo's first picker build returns bare paths. Also accept the named fields.
export async function resolvePaths(paths: string[], validateOutput = false): Promise<Resolution> {
  const result = validateOutput
    ? await invoke<ResolvedPaths>("pii_resolve_paths", { paths, validateOutput })
    : await piiResolvePaths(paths);
  if (!Array.isArray(result?.resolved) || !Array.isArray(result.rejected))
    throw new Error("Folder choice is not available in this version");
  return {
    resolved: result.resolved,
    rejected: result.rejected.map((item, index) =>
      typeof item === "string" ? { path: item, reason: result.rejection_reasons?.[index] ?? "Access refused" } : item,
    ),
  };
}

export async function pickPaths(kind: "folder" | "output" | "files") {
  if (kind !== "files") {
    const result = await (kind === "output" ? piiPickOutputFolder() : piiPickFolder());
    if (result === null) return [];
    const path = typeof result === "string" ? result : (result as { path?: string })?.path;
    if (path === undefined) throw new Error("Folder choice is not available in this version");
    return path ? [path] : [];
  }
  const result = await piiPickFiles();
  const paths = Array.isArray(result) ? result : (result as { paths?: string[] })?.paths;
  if (!Array.isArray(paths)) throw new Error("Folder choice is not available in this version");
  return paths;
}

export function onDrop(handler: (event: DragDropEvent) => void) {
  return getCurrentWebview().onDragDropEvent((event) => handler(event.payload));
}

export type SourceList = {
  total_files: number;
  total_bytes: number;
  truncated: boolean;
  files: { path: string; relative_path: string; name: string; kind: string; size_bytes: number }[];
};

export type AiGuide = { guide_path: string; config_path: string; prompt: string; guide_markdown: string };
export type PublishDraft = {
  title: string;
  brief: string;
  description: string;
  category: string;
  tags: string;
};

export type AiAction =
  | { kind: "navigate"; view: "Manage Data"; tab?: "Raw" | "Fixed" | "Published" }
  | { kind: "navigate"; view: "Settings"; tab?: Tab }
  | { kind: "navigate"; view: Exclude<View, "Manage Data" | "Settings">; tab?: never }
  | { kind: "publish_draft"; draft: PublishDraft }
  | { kind: "sources"; sources: string[]; output_folder: string | null }
  | { kind: "policy"; policy: PiiScrubPolicy }
  | { kind: "preview" | "scrub" | "index" }
  | { kind: "search"; query: string; indexed_folder: string };

export type AiControl = {
  enabled: boolean;
  pending_request: { request_id: string; agent_name: string; summary: string } | null;
  agent_name: string | null;
  explanation: string | null;
  activity: string[];
  action_id: string | null;
  action: AiAction | null;
};

export type AiStart = Omit<AiGuide, "config_path"> & { socket_path: string; state: AiControl };
export const aiControlStart = (selectedSources: string[], outputFolder: string | null) =>
  invoke<AiStart>("ai_control_start", { selectedSources, outputFolder });
export const aiControlStatus = () => invoke<AiControl>("ai_control_status");
export const aiControlRespond = (requestId: string, allow: boolean) =>
  invoke<AiControl>("ai_control_respond", { requestId, allow });
export const aiControlDisconnect = () => invoke<void>("ai_control_disconnect");
export const aiControlSyncState = (snapshot: object) => invoke<void>("ai_control_sync_state", { snapshot });
export const aiControlActionResult = (actionId: string, snapshot: object, result?: unknown, error?: string) =>
  invoke<void>("ai_control_action_result", { actionId, snapshot, result, error });
export const onAiControl = (handler: (state: AiControl) => void) =>
  listen<AiControl>("ai-control-state", ({ payload }) => handler(payload));

export type AiConfig = { selected_sources: string[]; output_folder: string; policy: PiiScrubPolicy };
type AiLoad = { found: false } | { found: true; modified_ms?: number; config: AiConfig };

export const piiListSources = (paths: string[]) => invoke<SourceList>("pii_list_sources", { paths });
export const piiPrepareAiHandoff = () => invoke<AiGuide>("pii_prepare_ai_handoff");
export const piiLoadAiHandoff = (pastedJson?: string) =>
  invoke<AiLoad>("pii_load_ai_handoff", pastedJson === undefined ? undefined : { pastedJson });

export type ColumnAction = "replace" | "drop" | "keep";
export type PiiScrubPolicy = {
  mode: "relational_tokens" | "category_tags";
  column_actions: Record<string, ColumnAction>;
  blocklist_terms: string[];
  allowlist_terms: string[];
  strip_office_metadata: boolean;
  neutralize_filenames: boolean;
  locale: "en-US" | "en-GB" | "de-DE" | "fr-FR" | "nl-NL" | null;
};

type Counts = Record<string, number>;
export type PiiScrubPreview = {
  preview_id: string;
  resolved_source_roots: string[];
  resolved_output_dir: string;
  files_scanned: number;
  files_skipped: number;
  datasets: { file_kind: string; column_keys: string[]; entity_counts: Counts }[];
  detected_columns: {
    column_key: string;
    file_kind: string;
    name: string;
    entity_counts: Counts;
    action: ColumnAction;
  }[];
  entity_counts: Counts;
  sample_diffs: {
    column_key: string | null;
    file_label: string;
    location: string;
    entity_kind: string;
    before: string;
    after: string;
  }[];
  warnings: string[];
};

type Started = { job_id: string };
export type ScrubProgress = Started & {
  phase: string;
  files_done: number;
  files_total: number;
  replacements_done: number;
};
export type ScrubProvenanceReceipt = {
  status: string;
  scrub_receipt_sha256: string;
  source_manifest_sha256: string;
  output_manifest_sha256: string;
  policy_mode: string;
  office_metadata_stripped: boolean;
  files_processed: number;
  files_skipped: number;
  columns_dropped_count: number;
  kept_columns_count?: number;
  allowlist_terms_count?: number | null;
  verification_scope?: VerificationScope;
  catalog_warning?: string;
  tokens_replaced_by_kind: Counts;
  zero_leak_readback_passed: boolean;
  remaining_leaks_count: number;
  engine_version: string;
  completed_at: string;
  error: string | null;
};

export type CleanedOutput = Pick<ScrubProvenanceReceipt,
  "completed_at" | "files_processed" | "files_skipped" | "tokens_replaced_by_kind" |
  "policy_mode" | "scrub_receipt_sha256" | "output_manifest_sha256"
> & {
  id: string;
  kept_columns_count?: number;
  allowlist_terms_count?: number | null;
  verification_scope?: VerificationScope;
  output_folder: string;
  source_roots: string[];
  exists: boolean;
};

export type VerificationScope = "readback_passed" | "passed_with_exclusions" | "review_required" | "unchecked";
export type DiskState = "present" | "possibly_changed" | "modified_since_verification" | "missing" | "unavailable";
type CatalogPage = { offset?: number; limit?: number; search?: string };
type CatalogTarget = "run" | "file" | "folder";
export type CatalogRun = {
  discovery_scope: string;
  run_id: string; status: string; actor: string; started_at: string; completed_at: string | null;
  output_dir: string; source_roots_json: string[]; policy_mode: string; verification_scope: VerificationScope;
  kept_columns_count: number; cleaned_count: number; skipped_count: number; failed_count: number;
};
export type CatalogFile = {
  output_dir: string; policy_mode: string; metadata_stripped: boolean;
  id: number; run_id: string; source_path: string; source_sha256: string | null;
  output_path: string | null; output_sha256: string | null; outcome: "cleaned" | "skipped" | "failed";
  reason_code: string | null; disk_state?: DiskState; verification_scope: VerificationScope;
  kept_columns_count: number; kept_columns_coords_json: { column: number; output_index: number; sheet: number | null }[]; dropped_columns_count: number;
  entity_counts_json: Counts; completed_at: string; actor: string;
};
type Annotation = { target_kind: CatalogTarget; target_key: string; author: string; created_at: string };
export type CatalogHistory = {
  files: CatalogFile[];
  notes: (Annotation & { id: number; body: string; supersedes_id: number | null })[];
  tags: (Annotation & { tag: string })[];
};
export type FolderVerification = {
  verified: boolean; mixed_relational_runs: boolean; run_ids: string[];
  kept_columns_count: number; verification_scope: VerificationScope;
  files: { path: string; disk_state: DiskState | "unverified" }[];
};

export const catalogRuns = (page: CatalogPage = {}) => invoke<CatalogRun[]>("catalog_runs", page);
export const catalogFiles = (page: CatalogPage & {
  runId?: string; filter?: "all" | "cleaned" | "skipped" | "failed" | "needs_attention";
} = {}) => invoke<CatalogFile[]>("catalog_files", page);
export const catalogFileHistory = (key: string) => invoke<CatalogHistory>("catalog_file_history", { key });
export const catalogAddNote = (targetKind: CatalogTarget, targetKey: string, body: string, supersedesId?: number) =>
  invoke<number>("catalog_add_note", { targetKind, targetKey, body, supersedesId });
export const catalogSetTag = (targetKind: CatalogTarget, targetKey: string, tag: string, remove = false) =>
  invoke<void>("catalog_set_tag", { targetKind, targetKey, tag, remove });
export const catalogSweep = (runId?: string) =>
  invoke<Record<"present" | "possibly_changed" | "missing" | "unavailable", number>>("catalog_sweep", { runId });
export const catalogVerifyFolder = (outputFolder: string) =>
  invoke<FolderVerification>("catalog_verify_folder", { outputFolder });

export const cleanedOutputsList = () => invoke<CleanedOutput[]>("cleaned_outputs_list");
export const cleanedOutputsRemove = (id: string) => invoke<void>("cleaned_outputs_remove", { id });
export const revealInFinder = (batchId: string) => invoke<void>("reveal_in_finder", { batchId });
export const cleanFilePreview = (args: {
  batchId: string; relativePath: string; sheet?: number; offset?: number; limit?: number;
}) => invoke<FilePreview>("clean_file_preview", args);

export const piiScrubPreview = (sourceRoots: string[], outputDir: string, policy: PiiScrubPolicy, excludeFiles?: string[]) =>
  invoke<PiiScrubPreview>("pii_scrub_preview", { sourceRoots, outputDir, policy, excludeFiles });
export const piiScrubRun = (previewId: string, policy: PiiScrubPolicy | null, aiActionId?: string) =>
  invoke<Started>("pii_scrub_run", aiActionId ? { previewId, policy, aiActionId } : { previewId, policy });
export const piiScrubCancel = (jobId: string) => invoke<boolean>("pii_scrub_cancel", { jobId });
export const piiScrubReceipt = (jobId: string) =>
  invoke<ScrubProvenanceReceipt | null>("pii_scrub_receipt", { jobId });
export const onPreviewStarted = (handler: (job: Started) => void) =>
  listen<Started>("pii-scrub-preview-started", ({ payload }) => handler(payload));
export const onScrubProgress = (handler: (progress: ScrubProgress) => void) =>
  listen<ScrubProgress>("pii-scrub-progress", ({ payload }) => handler(payload));

export type LibraryFile = {
  file_id: string;
  name: string;
  folder: string | null;
  kind: string;
  size_bytes: number;
  passages: number;
  indexed_at: string | null;
  status: "indexed" | "unavailable";
};
export type LibraryPage = { total: number; files: LibraryFile[] };
export type FilePreview =
  | { kind: "table"; sheets: string[]; columns: string[]; rows: string[][]; total_rows: number }
  | { kind: "text"; text: string; truncated: boolean }
  | { kind: "none"; reason: string };

type Pagination = { offset: number; limit: number };
export const libraryFiles = (args: Pagination) => invoke<LibraryPage>("library_files", args);
export const filePreview = (args: Pagination & { path?: string; fileId?: string; sheet?: string }) =>
  invoke<FilePreview>("file_preview", args);
