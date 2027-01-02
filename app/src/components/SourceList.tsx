import type { Sources } from "../hooks/useSources";
import { readableFolder } from "../lib/desktop";

function size(bytes: number) {
  const units = ["B", "KB", "MB", "GB", "TB", "PB"];
  let unit = 0;
  while (bytes >= 1000 && unit < units.length - 1) {
    bytes /= 1000;
    unit++;
  }
  return bytes.toLocaleString(undefined, { maximumFractionDigits: 1 }) + " " + units[unit];
}

export function SourceList({ sources, disabled }: { sources: Sources; disabled?: boolean }) {
  const { selectedSources, list, count, bytes, unchecked, toggle, error } = sources;
  if (!selectedSources.length) return null;
  if (error) return <p role="alert">Could not list files. {error}</p>;
  if (!list) return <p aria-live="polite">Listing files…</p>;
  const folder = selectedSources.length === 1 && selectedSources[0] === sources.indexFolder;
  return (
    <div className="source-list">
      <p aria-live="polite">
        {count} {count === 1 ? "file" : "files"} selected
        {folder && " in " + readableFolder(selectedSources[0]).name} ({size(bytes!)})
      </p>
      {list.files.length > 0 && <ul aria-label="Selected files">
        {list.files.map((file) => (
          <li key={file.path}>
            <label>
              <input type="checkbox" disabled={disabled} checked={!unchecked.includes(file.path)} onChange={() => toggle(file.path)} />
              <span>{file.relative_path}</span>
            </label>
            <span className="chip">{file.kind}</span>
            <small>{size(file.size_bytes)}</small>
          </li>
        ))}
      </ul>}
      {list.truncated && <p className="muted">and {list.total_files - list.files.length} more files</p>}
    </div>
  );
}
