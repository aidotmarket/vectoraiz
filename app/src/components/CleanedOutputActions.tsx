import { useState } from "react";
import { sameFolder, type AppState } from "../hooks/useApp";
import { revealInFinder, type CleanedOutput } from "../lib/native";

export function isIndexed(state: AppState, batch: CleanedOutput) {
  return batch.exists && !state.indexing && !state.models?.needs_reindex
    && sameFolder(state.models?.last_indexed_folder, batch.output_folder);
}

export function RevealOutput({ state, batch }: { state: AppState; batch: CleanedOutput }) {
  const [error, setError] = useState("");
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
    <button className="button" onClick={reveal}>Reveal in Finder</button>
    {error && <span role="alert">{error}</span>}
  </>;
}

export function CleanedOutputActions({ state, batch, receipt = false }: {
  state: AppState;
  batch: CleanedOutput;
  receipt?: boolean;
}) {
  const indexed = isIndexed(state, batch);
  const disabled = !!state.scrubBusy || !state.models || state.running || state.installing || state.modelBusy;

  return <>
    {receipt && <button className="button" onClick={() => state.viewCleanedOutput(batch.id)}>
      View cleaned files in Manage Data →
    </button>}
    <RevealOutput state={state} batch={batch} />
    <button className="button primary" disabled={disabled}
      onClick={() => state.indexCleanedOutput(batch, receipt && state.listingPreview)}>
      {receipt
        ? state.listingPreview ? "Index & prepare for ai.market →" : "Index cleaned files →"
        : state.models?.ready ? "Index cleaned output" : "Download search model & index cleaned output"}
    </button>
    {!receipt && state.listingPreview && <button className="button" disabled={disabled}
      onClick={() => indexed ? state.openListingReview() : state.indexCleanedOutput(batch, true)}>
      {indexed ? "Prepare for ai.market →" : "Index & prepare for Market →"}
    </button>}
  </>;
}
