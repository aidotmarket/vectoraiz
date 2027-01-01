import { Folder, CheckCircle2, RefreshCw, Database } from "lucide-react";
import { ImportZone } from "../components/ImportZone";
import type { AppState } from "../hooks/useApp";
import { readableFolder } from "../lib/desktop";

export function Library({ state }: { state: AppState }) {
  const { models, indexedCount, indexing } = state;
  const folder = models?.last_indexed_folder;
  const known = indexedCount?.folder === folder ? indexedCount : undefined;
  return (
    <section className="view stack library" aria-label="Library">
      <header>
        <h2 className="page-heading">Your documents</h2>
        <p className="muted">
          {folder
            ? "Index the same folder to refresh it, or choose another folder to replace it."
            : "Index a folder to search its documents and ask questions."}
        </p>
      </header>
      {folder && (
        <section className="card stack indexed">
          <h2>
            <Database />
            Indexed folder
          </h2>
          <div className="table-scroll">
            <table>
              <thead>
                <tr>
                  <th scope="col">Folder</th>
                  <th scope="col">Files</th>
                  <th scope="col">Last indexed</th>
                  <th scope="col">Status</th>
                </tr>
              </thead>
              <tbody>
                <tr>
                  <td>
                    <div className="folder-cell">
                      <Folder />
                      <div>
                        <h3>{readableFolder(folder).name}</h3>
                        <small>{readableFolder(folder).path}</small>
                      </div>
                    </div>
                  </td>
                  <td>{known?.count.toLocaleString() ?? "—"}</td>
                  <td>{known?.indexedAt.toLocaleString() ?? "—"}</td>
                  <td>
                    {indexing || models.needs_reindex ? (
                      <span className="chip warning">
                        <RefreshCw />
                        {indexing ? "Indexing…" : "Re-index needed"}
                      </span>
                    ) : (
                      <span className="chip success">
                        <CheckCircle2 />
                        Indexed
                      </span>
                    )}
                  </td>
                </tr>
              </tbody>
            </table>
          </div>
        </section>
      )}
      <ImportZone state={state} />
    </section>
  );
}
