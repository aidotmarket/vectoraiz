import { DiskBadge, VerificationBadge, type Reports } from "../components/CatalogStatus";
import type { CatalogFile } from "../lib/native";

export const filters = {
  all: "All", cleaned: "Cleaned", skipped: "Skipped", failed: "Failed", needs_attention: "Needs attention",
} as const;
const reasons: Record<string, string> = {
  unsupported_format: "Unsupported file format",
  unsupported_entry: "Unsupported file type",
  symlink_refused: "Symbolic link skipped",
  malformed_csv: "Invalid CSV structure",
  ambiguous_delimiter: "Could not identify the delimiter",
  unsupported_column_drop: "Cannot drop columns in this workbook",
  inspection_failed: "Could not inspect the file",
  too_large: "File exceeds the size limit",
  encrypted: "Password-protected file",
  binary_input: "Binary file",
  source_changed: "Input changed after preview",
  excluded_by_user: "Excluded from selection",
  private_storage: "Private storage",
  permission_denied: "Permission denied",
  access_unavailable: "Could not access the file",
  not_found: "File not found",
  insufficient_disk_space: "Insufficient disk space",
  readback_failed: "Readback detected remaining personal data",
  no_safe_outputs: "No safe outputs",
  output_overlap: "Output overlaps input",
  output_not_empty: "Output folder is not empty",
  cancelled: "Export cancelled",
  worker_failed: "Export worker failed",
};

export function actorName(actor: string) {
  return actor === "user" ? "You" : actor.replace(/^ai:/i, "AI: ");
}

export function policyName(mode: string) {
  return mode === "relational_tokens" ? "Relational tokens" : mode === "category_tags" ? "Category tags" : mode;
}

export function Outcome({ file }: { file: CatalogFile }) {
  const code = file.reason_code;
  return <p>{filters[file.outcome]}{code && <> · {reasons[code] ?? code.replaceAll("_", " ")} <small>({code})</small></>}</p>;
}

export function FileStatus({ file, reports }: { file: CatalogFile; reports: Reports }) {
  const checked = reports.get(file.output_dir)?.files.find(entry => entry.path === file.output_path);
  // A previous matching hash must not hide a later missing or changed file.
  const disk = checked?.disk_state === "modified_since_verification" ? checked.disk_state : file.disk_state;
  return <div className="actions">
    <VerificationBadge scope={file.verification_scope} kept={file.kept_columns_count} disk={disk} />
    {disk && disk !== "modified_since_verification" && <DiskBadge state={disk} />}
  </div>;
}
