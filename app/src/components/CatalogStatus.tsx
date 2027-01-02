import { useState } from "react";
import {
  catalogVerifyFolder, type CleanedOutput, type DiskState, type FolderVerification, type VerificationScope,
} from "../lib/native";

type FileState = DiskState | "unverified";
const states: Record<FileState, [string, string]> = {
  present: ["Present", "success"],
  possibly_changed: ["Possibly changed", "warning"],
  missing: ["Missing", "danger"],
  unavailable: ["Unavailable", "neutral"],
  modified_since_verification: ["Modified since verification", "danger"],
  unverified: ["Unverified", "neutral"],
};

export function DiskBadge({ state }: { state: FileState }) {
  const [label, color] = states[state];
  return <span className={`chip ${color}`}>{label}</span>;
}

export function VerificationBadge({ scope, kept, disk }: {
  scope: VerificationScope;
  kept: number;
  disk?: FileState;
}) {
  if (disk === "modified_since_verification") return <DiskBadge state={disk} />;
  if (scope === "review_required") return <span className="chip danger">Review required</span>;
  if (scope === "unchecked") return <span className="chip neutral">Unchecked</span>;
  if (scope === "passed_with_exclusions" || kept > 0) {
    return <span className="chip warning">Passed with exclusions ({kept} kept columns)</span>;
  }
  return <span className="chip success">Readback passed</span>;
}

export type Reports = Map<string, FolderVerification>;

export function FolderBadge({ report }: { report: FolderVerification }) {
  const changed = report.files.some(file => file.disk_state === "modified_since_verification");
  return <VerificationBadge scope={report.verification_scope} kept={report.kept_columns_count}
    disk={changed ? "modified_since_verification" : undefined} />;
}

export function OutputBadge({ batch, report }: { batch: CleanedOutput; report?: FolderVerification }) {
  if (report && !report.verified) return <FolderBadge report={report} />;
  if (!batch.exists) return <span className="chip warning">Folder missing</span>;
  if (report) return <FolderBadge report={report} />;
  if (batch.verification_scope || batch.kept_columns_count) {
    return <VerificationBadge scope={batch.verification_scope ?? "passed_with_exclusions"}
      kept={batch.kept_columns_count ?? 0} />;
  }
  return <span className="chip success">Zero-Leak Verified</span>;
}

export function VerifyFolder({ folder, reports, save }: {
  folder: string;
  reports: Reports;
  save: (folder: string, report: FolderVerification) => void;
}) {
  const [checking, setChecking] = useState(false);
  const [failed, setFailed] = useState(false);
  const report = reports.get(folder);
  async function verify() {
    setFailed(false);
    setChecking(true);
    try {
      save(folder, await catalogVerifyFolder(folder));
    } catch {
      setFailed(true);
    } finally {
      setChecking(false);
    }
  }

  return <>
    <button className="button" disabled={checking} onClick={verify}>
      {checking ? "Verifying…" : "Verify folder"}
    </button>
    {failed && <p role="alert">Could not verify this folder.</p>}
    {report && !failed && <div className="catalog-result" aria-live="polite">
      <p>{report.verified ? "Folder hashes match" : "Folder verification failed"} · {report.files.length} checked</p>
      {report.mixed_relational_runs && <p className="notice warning">
        Mixed relational runs {report.run_ids.join(", ")}. Relational tokens such as [PERSON_001] from different
        runs cannot be safely joined across files.
      </p>}
      {report.files.filter(file => file.disk_state !== "present").map(file =>
        <div key={file.path} className="actions"><DiskBadge state={file.disk_state} /> {file.path}</div>)}
    </div>}
  </>;
}
