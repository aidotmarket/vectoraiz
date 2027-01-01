import { useState } from "react";
import { sameFolder, type AppState } from "../hooks/useApp";
import { revealInFinder, type CleanedOutput } from "../lib/native";

export function outputLabel(batch: CleanedOutput) {
  if (!batch.exists) return "Folder missing";
  if (batch.kept_columns_count) return `Passed with exclusions · ${batch.kept_columns_count} kept`;
  return batch.verification_scope === "readback_passed" ? "Readback passed at export" : "Zero-Leak Verified";
}

export function isIndexed(state: AppState, batch: CleanedOutput) {
  return batch.exists && !state.indexing && !state.models?.needs_reindex
    && sameFolder(state.models?.last_indexed_folder, batch.output_folder);
}

export function CleanedOutputActions({ state, batch, receipt = false }: {
  state: AppState;
  batch: CleanedOutput;
  receipt?: boolean;
}) {
  const [error, setError] = useState("");
  const indexed = isIndexed(state, batch);
  const disabled = !state.models || state.running || state.installing || state.modelBusy;
  async function reveal() {
    setError("");
    try {
      await revealInFinder(batch.id);
    } catch {
      setError("Could not reveal this folder in Finder.");
      void state.refreshCleanedOutputs();
    }
  }

  return <>
    {receipt && <button className="button" onClick={() => state.viewCleanedOutput(batch.id)}>
      View cleaned files in Library →
    </button>}
    <button className="button" onClick={reveal}>Reveal in Finder</button>
    <button className="button primary" disabled={disabled}
      onClick={() => state.indexCleanedOutput(batch, receipt && state.listingPreview)}>
      {receipt
        ? state.listingPreview ? "Index & prepare for Publish →" : "Index cleaned files →"
        : state.models?.ready ? "Index cleaned output" : "Download search model & index cleaned output"}
    </button>
    {!receipt && state.listingPreview && <button className="button" disabled={disabled}
      onClick={() => indexed ? state.navigate("Publish") : state.indexCleanedOutput(batch, true)}>
      {indexed ? "Publish to ai.market →" : "Index & prepare for Market →"}
    </button>}
    {error && <span role="alert">{error}</span>}
  </>;
}
