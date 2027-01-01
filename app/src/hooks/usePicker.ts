import { useCallback, useEffect, useRef, useState } from "react";
import { onDrop, pickPaths, resolvePaths } from "../lib/native";

const unavailable = "Folder choice is not available in this version";
const accessHelp = "Access refused. Check System Settings → Privacy & Security → Files and Folders.";
const folderOnly =
  "Choose one folder. vectorAIz can index one folder at a time, including the files inside it.";

export function usePicker(onChoose: (path: string) => void, acceptDrops: boolean, disabled: boolean) {
  const [dragging, setDragging] = useState(false);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");
  const [fallback, setFallback] = useState(false);
  const [manual, setManual] = useState(false);
  const [dropped, setDropped] = useState(false);
  const active = useRef(false);

  const choose = useCallback(
    async (kind: "folder" | "files" | "drop", paths?: string[]) => {
      if (active.current || disabled) return;
      active.current = true;
      setBusy(true);
      setMessage("");
      try {
        const selection = paths ?? (await pickPaths(kind === "files" ? "files" : "folder"));
        if (!selection.length) return;
        const { resolved, rejected } = await resolvePaths(selection);
        if (rejected.length || !resolved.length) {
          setMessage([...rejected.map((item) => `${item.path} — ${item.reason}`), accessHelp].join("\n"));
        } else if (kind === "files") {
          setMessage("Choose the folder containing your files. Individual files cannot be indexed separately.");
        } else if (selection.length !== 1 || resolved.length !== 1) {
          setMessage(folderOnly);
        } else {
          setFallback(false);
          setDropped(kind === "drop");
          setManual(false);
          onChoose(resolved[0]);
        }
      } catch (error) {
        const detail = String(error);
        if (
          /not found|unknown command|not allowed|denied by|unavailable in this version|not available in this version|not registered|not permitted to invoke/i.test(
            detail,
          )
        ) {
          setFallback(true);
          setMessage(unavailable);
        } else if (/access|permission denied|not permitted|path unavailable/i.test(detail))
          setMessage(accessHelp);
        else setMessage(detail);
      } finally {
        setBusy(false);
        active.current = false;
      }
    },
    [onChoose, disabled],
  );

  useEffect(() => {
    if (!acceptDrops || disabled || !("__TAURI_INTERNALS__" in window)) return;
    let disposed = false;
    const subscription = onDrop((event) => {
      if (disposed) return;
      setDragging(event.type === "enter" || event.type === "over");
      if (event.type === "drop") void choose("drop", event.paths);
    });
    void subscription.catch(() => {
      if (!disposed) setMessage("Drag and drop is unavailable. Use Choose Folder… instead.");
    });
    return () => {
      disposed = true;
      setDragging(false);
      void subscription.then((unlisten) => unlisten()).catch(() => {});
    };
  }, [acceptDrops, choose, disabled]);

  return { choose, dragging, busy, message, fallback, manual, setManual, dropped };
}
