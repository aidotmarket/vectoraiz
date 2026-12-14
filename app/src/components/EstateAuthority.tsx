import {useState} from "react";
import {invoke} from "@tauri-apps/api/core";

type ScopeEntry = {kind: "source" | "item" | "child"; id: number; revision: string};
type Scope = {scope: ScopeEntry[]; document_sha256: string};

export type EstateMandate = {
  role: "administrator" | "liquidator" | "trustee" | "broker";
  authority_statement: string;
  estate_id: string;
  estate_name: string;
  seller_name: string;
  scope: ScopeEntry[];
  valid_from: string;
  last_valid_day: string | null;
  document_sha256: string;
  document_ref: string;
  evidence_refs: string[];
  scope_and_basis_attested: boolean;
};

export type EstateCustodyEntry = {
  source: ScopeEntry;
  received_on: string;
  action: string;
  actor: string;
  recorded_at: string;
};

const initial = {
  estate_id: "", estate_name: "", seller_name: "", document_ref: "", evidence: "",
  authority_statement: "", valid_from: "", last_valid_day: "",
  role: "administrator" as EstateMandate["role"],
};

export function EstateAuthority({generation, itemIds, disabled, onReview, onError}: {
  generation: string;
  itemIds: number[];
  disabled: boolean;
  onReview: (mandate: EstateMandate, records: EstateCustodyEntry[]) => void;
  onError: (cause: unknown) => void;
}) {
  const [values, setValues] = useState(initial);
  const [scope, setScope] = useState<{key: string; value: Scope}>();
  const [custody, setCustody] = useState<Record<number, {received_on: string; action: string}>>({});
  const [attested, setAttested] = useState(false);
  const [checking, setChecking] = useState(false);
  const key = JSON.stringify([generation, itemIds, values.document_ref]);
  const reviewed = scope?.key === key ? scope.value : undefined;
  const sources = reviewed?.scope.filter(entry => entry.kind === "source") ?? [];
  const ready = reviewed && attested && values.estate_id.trim() && values.estate_name.trim()
    && values.seller_name.trim() && values.authority_statement.trim() && values.valid_from
    && sources.every(source => custody[source.id]?.received_on && custody[source.id]?.action.trim());

  function field<K extends keyof typeof initial>(name: K, value: (typeof initial)[K]) {
    setValues(previous => ({...previous, [name]: value}));
    setAttested(false);
  }

  function custodyField(source: number, name: "received_on" | "action", value: string) {
    setCustody(previous => ({...previous, [source]: {...(previous[source] ?? {received_on: "", action: ""}), [name]: value}}));
    setAttested(false);
  }

  async function checkScope() {
    setChecking(true);
    setAttested(false);
    setScope(undefined);
    try {
      const value = await invoke<Scope>("estate_authority_scope", {
        generation, itemIds, documentRef: values.document_ref.trim(),
      });
      setScope({key, value});
    } catch (cause) {
      onError(cause);
    } finally {
      setChecking(false);
    }
  }

  function review() {
    if (!reviewed || !ready) return;
    const {evidence, ...mandate} = values;
    const recorded_at = new Date().toISOString().replace(/\.\d{3}Z$/, "Z");
    onReview({
      ...mandate,
      document_ref: values.document_ref.trim(),
      scope: reviewed.scope,
      last_valid_day: values.last_valid_day || null,
      document_sha256: reviewed.document_sha256,
      evidence_refs: evidence.split(/\r?\n/).map(path => path.trim()).filter(Boolean),
      scope_and_basis_attested: true,
    }, sources.map(source => ({
      source, ...custody[source.id], actor: values.seller_name, recorded_at,
    })));
  }

  return <fieldset className="stack" disabled={disabled || checking}>
    <legend>Estate mandate and provenance</legend>
    <label>Local estate ID<input value={values.estate_id} onChange={event => field("estate_id", event.target.value)} /></label>
    <label>Estate name<input value={values.estate_name} onChange={event => field("estate_name", event.target.value)} /></label>
    <label>Seller name<input value={values.seller_name} onChange={event => field("seller_name", event.target.value)} /></label>
    <label>Role<select value={values.role} onChange={event => field("role", event.target.value as EstateMandate["role"])}>
      <option value="administrator">Administrator</option>
      <option value="liquidator">Liquidator</option>
      <option value="trustee">Trustee</option>
      <option value="broker">Broker</option>
    </select></label>
    <label>Public authority statement<textarea value={values.authority_statement} onChange={event => field("authority_statement", event.target.value)} /></label>
    <label>Valid from (UTC)<input type="date" value={values.valid_from} onChange={event => field("valid_from", event.target.value)} /></label>
    <label>Last valid day (UTC)<input type="date" min={values.valid_from || undefined} value={values.last_valid_day}
      onChange={event => field("last_valid_day", event.target.value)} />
      <small>Leave blank for an open-ended mandate with reconfirmation every 12 months.</small>
    </label>
    <label>Local mandate document path<input value={values.document_ref} onChange={event => field("document_ref", event.target.value)} /></label>
    <label>Local evidence paths, one per line<textarea value={values.evidence} onChange={event => field("evidence", event.target.value)} /></label>
    <button disabled={!itemIds.length || !values.document_ref.trim()} onClick={() => void checkScope()}>
      {checking ? "Checking scope…" : "Review scope and document hash"}
    </button>
    {reviewed && <>
      <p>Document SHA-256 <code>{reviewed.document_sha256}</code></p>
      <details>
        <summary>Covered inventory revisions</summary>
        <ul>{reviewed.scope.map(entry => <li key={JSON.stringify(entry)}>
          {entry.kind} {entry.id} · <code>{entry.revision}</code>
        </li>)}</ul>
      </details>
      {sources.map(source => <fieldset key={source.id} className="stack">
        <legend>Source {source.id} custody</legend>
        <label>Date received<input type="date" value={custody[source.id]?.received_on ?? ""}
          onChange={event => custodyField(source.id, "received_on", event.target.value)} /></label>
        <label>Custody action, transformation or exclusion<textarea value={custody[source.id]?.action ?? ""}
          onChange={event => custodyField(source.id, "action", event.target.value)} /></label>
      </fieldset>)}
      <label><input type="checkbox" checked={attested} onChange={event => setAttested(event.target.checked)} />
        I attest that the reviewed mandate covers this scope and that any retained personal data has a recorded disclosure basis.
      </label>
      <button disabled={!ready} onClick={review}>Confirm mandate and prepare exact preview</button>
    </>}
  </fieldset>;
}
