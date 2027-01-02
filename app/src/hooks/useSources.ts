import { useCallback, useEffect, useRef, useState } from "react";
import { piiListSources, type SourceList } from "../lib/native";

function indexRoot(paths: string[], list?: SourceList) {
  if (!paths.length) return "";
  const files = new Set(list?.files.map((file) => file.path));
  const roots = paths.map((path) => {
    if (!files.has(path)) return path;
    return path.slice(0, path.lastIndexOf("/"));
  });
  // Only use a selected folder or a direct parent, never a broad common ancestor.
  return roots.find((root) => root && roots.every((path) => path === root || path.startsWith(root + "/"))) ?? "";
}

export function useSources() {
  const [selectedSources, setPaths] = useState<string[]>([]);
  const [list, setList] = useState<SourceList>();
  const [error, setError] = useState("");
  const [unchecked, setUnchecked] = useState<string[]>([]);
  const listed = useRef<string[]>(undefined);
  const setSelectedSources = useCallback((paths: string[], initialList?: SourceList) => {
    const next = [...new Set(paths)];
    listed.current = initialList ? next : undefined;
    setPaths(next);
    setList(initialList);
    setError("");
    setUnchecked([]);
  }, []);

  useEffect(() => {
    if (!selectedSources.length || listed.current === selectedSources) return;
    let current = true;
    void piiListSources(selectedSources).then((result) => {
      if (!current) return;
      if (!Array.isArray(result?.files)) throw new Error("File listing unavailable");
      setList(result);
    }).catch((cause) => {
      if (current) setError(String(cause));
    });
    return () => { current = false; };
  }, [selectedSources]);

  const checked = list?.files.filter((file) => !unchecked.includes(file.path)) ?? [];
  const count = list && list.total_files - unchecked.length;
  const bytes = list && list.total_bytes - list.files.reduce(
    (sum, file) => sum + (unchecked.includes(file.path) ? file.size_bytes : 0), 0,
  );
  const indexFolder = list?.truncated && selectedSources.length > 1 ? "" : indexRoot(selectedSources, list);
  const subset = selectedSources.length > 0 &&
    (selectedSources.length > 1 || selectedSources[0] !== indexFolder || unchecked.length > 0);
  const includeFiles = subset && !list?.truncated ? checked.map((file) => file.path) : undefined;
  const excludeFiles = list?.truncated && unchecked.length ? unchecked : undefined;
  const checkedSources = unchecked.length && !list?.truncated ? checked.map((file) => file.path) : selectedSources;
  function toggle(path: string) {
    setUnchecked((current) => current.includes(path) ? current.filter((item) => item !== path) : [...current, path]);
  }
  return {
    selectedSources, setSelectedSources, checkedSources, list, error, count, bytes,
    unchecked, toggle, indexFolder, subset, includeFiles, excludeFiles,
  };
}

export type Sources = ReturnType<typeof useSources>;
