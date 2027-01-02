import { sameFolder, type AppState } from "../hooks/useApp";
import { readableFolder } from "../lib/desktop";
import { OutputBadge } from "./CatalogStatus";

export function ListingDatasets({ state }: { state: AppState }) {
  const { selectedSources, cleanedOutputs, models, indexing, draftFolder } = state;
  const indexed = models?.last_indexed_folder;
  const folders = [...selectedSources, ...cleanedOutputs.map(batch => batch.output_folder)];
  if (indexed) folders.push(indexed);
  const datasets = folders.filter((path, index) => !folders.slice(0, index).some(other => sameFolder(other, path)));
  return (
    <section className="card stack" aria-label="Datasets for ai.market">
      <h2>Datasets for ai.market</h2>
      {state.cleanedError && <p role="alert">{state.cleanedError}</p>}
      {!datasets.length && <p>Choose files or a folder in Prepare Data to get started.</p>}
      {datasets.map(path => {
        const batch = cleanedOutputs.find(item => sameFolder(item.output_folder, path));
        const report = batch && state.folderReports.get(batch.output_folder);
        const ready = sameFolder(indexed, path) && !indexing && !models?.needs_reindex
          && batch?.exists !== false && report?.verified !== false;
        const staged = ready && state.listingPreview && sameFolder(draftFolder, path);
        return <div key={path} className="actions justify-between">
          <div className="min-w-0">
            <h3>{readableFolder(path).name}</h3>
            <small className="break-all">{readableFolder(path).path}</small>
          </div>
          {batch && <OutputBadge batch={batch} report={report} />}
          <span className={ready ? "chip success" : "chip"}>
            {staged ? "Draft staged" : ready
              ? state.listingPreview ? "Indexed — ready to prepare" : "Indexed — ready when publishing is enabled"
              : "Not published"}
          </span>
        </div>;
      })}
      {state.view === "Manage Data" && <button className="button" onClick={() => state.navigate("Published Data")}>
        Open Published Data
      </button>}
    </section>
  );
}
