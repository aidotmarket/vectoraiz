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
  | "pii_pick_output_folder"
  | "library_files"
  | "file_preview"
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
  return tauriInvoke<T>(command, args);
}

type Rejection = { path: string; reason: string };
type Resolution = { resolved: string[]; rejected: Rejection[] };

// Apollo's first picker build returns bare paths. Also accept the named fields.
export async function resolvePaths(paths: string[]): Promise<Resolution> {
  const result = await tauriInvoke<{ resolved: string[]; rejected: (string | Rejection)[]; rejection_reasons?: string[] }>(
    "pii_resolve_paths",
    { paths },
  );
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
    const command = kind === "output" ? "pii_pick_output_folder" : "pii_pick_folder";
    const result = await tauriInvoke<{ path: string | null } | string | null>(command);
    if (result === null) return [];
    const path = typeof result === "string" ? result : result?.path;
    if (path === undefined) throw new Error("Folder choice is not available in this version");
    return path ? [path] : [];
  }
  const result = await tauriInvoke<{ paths: string[] } | string[]>("pii_pick_files");
  const paths = Array.isArray(result) ? result : result?.paths;
  if (!Array.isArray(paths)) throw new Error("Folder choice is not available in this version");
  return paths;
}

export function onDrop(handler: (event: DragDropEvent) => void) {
  return getCurrentWebview().onDragDropEvent((event) => handler(event.payload));
}
