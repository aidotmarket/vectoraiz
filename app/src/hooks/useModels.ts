import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type RefObject,
  type Dispatch,
  type SetStateAction,
} from "react";
import { Channel, invoke, listen } from "../lib/native";
import {
  M1_COPY, readableFolder,
  type AnswerTier,
  type ModelFile,
  type ModelsStatus,
  type ModelProgress,
  type ImportResult,
  type View,
} from "../lib/desktop";
import type { Tab } from "../components/ui/Tabs";
import { usePicker } from "./usePicker";

interface ModelOptions {
  installing: boolean;
  modelBusyRef: RefObject<boolean>;
  view: View;
  tab: Tab;
  askState: string;
  setAskState: Dispatch<SetStateAction<string>>;
  setFolder: Dispatch<SetStateAction<string>>;
  refreshCloud: () => Promise<unknown>;
  setCloudMessage: (message: string) => void;
}

export function useModels({
  modelBusyRef,
  installing,
  view,
  tab,
  askState,
  setAskState,
  setFolder,
  refreshCloud,
  setCloudMessage,
}: ModelOptions) {
  const [modelMeter, setModelMeter] = useState<ModelProgress>();
  const [showSmaller, setShowSmaller] = useState(false);
  const [answerOffers, setAnswerOffers] = useState<AnswerTier[]>();
  const [deleteFile, setDeleteFile] = useState<ModelFile>();
  const [deleteWaiting, setDeleteWaiting] = useState(false);
  const [models, setModels] = useState<ModelsStatus>();
  const [modelBusy, setModelBusy] = useState(false);
  const [modelError, setModelError] = useState("");
  const [modelProgress, setModelProgress] = useState("");
  const [downloadStates, setDownloadStates] = useState<Record<string, string>>({});
  const [modelMessage, setModelMessage] = useState("");
  const [importFolder, setImportFolder] = useState("");
  const [importResults, setImportResults] = useState<ImportResult[]>([]);
  const [showImport, setShowImport] = useState(false);
  const [retry, setRetry] = useState<"download" | "import" | "status">("status");
  const modelsChecked = useRef(false);
  const modelsRequest = useRef(0);
  const transferBusy =
    modelBusy ||
    models?.answer?.state === "checking" ||
    !!(models?.target && ["downloading", "checking", "verified"].includes(models.target.state));
  const offered = models?.offer?.at(-1);
  const modelPicker = usePicker(setImportFolder, false, transferBusy || installing);
  useLayoutEffect(() => {
    if (modelPicker.fallback && showImport && view === "Settings" && tab === "Install Models") {
      document.getElementById("model-folder")?.focus();
    }
  }, [modelPicker.fallback, showImport, view, tab]);
  useEffect(() => {
    // A fresh selection needs all offers; keep the snapshot during transfers.
    if (!models?.answer?.pin && !transferBusy) setAnswerOffers(undefined);
  }, [models?.answer?.pin, transferBusy]);
  useEffect(() => {
    if (
      !answerOffers &&
      models?.offer &&
      (showSmaller ||
        ["no_answer", "failed"].includes(askState) ||
        ["missing", "failed"].includes(models.answer?.state ?? ""))
    ) {
      setAnswerOffers(
        models.offer
          .filter((tier) => !showSmaller || tier.pin.size < (models.answer?.pin?.size ?? Infinity))
          .sort((a, b) => b.pin.size - a.pin.size),
      );
    }
  }, [answerOffers, models, showSmaller, askState]);
  const refreshModels = useCallback(async () => {
    const request = ++modelsRequest.current;
    const status = await invoke<ModelsStatus>("models_status");
    if (request === modelsRequest.current) {
      setModels(status);
      if (!status) return status;
      setFolder(
        (current) =>
          current || (status.last_indexed_folder ? readableFolder(status.last_indexed_folder).path : ""),
      );
      setAskState((current) =>
        current === "checking" && ["ready", "failed"].includes(status.answer?.state ?? "") ? "" : current,
      );
    }
    return status;
  }, []);
  useEffect(() => {
    if (modelsChecked.current) return;
    modelsChecked.current = true;
    void refreshModels().catch((cause) => {
      setModelError(String(cause));
      setRetry("status");
    });
  }, [refreshModels]);

  useEffect(() => {
    let disposed = false;
    const registered = listen("models_changed", () => {
      void refreshCloud().catch((cause) => setCloudMessage(String(cause)));
      void refreshModels().catch((cause) => setModelError(String(cause)));
    });
    void registered
      .then((unlisten) => {
        if (disposed) unlisten();
      })
      .catch((cause) => setModelError(String(cause)));
    return () => {
      disposed = true;
      void registered.then((unlisten) => unlisten()).catch(() => {});
    };
  }, [refreshModels]);

  const polling = ["downloading", "checking"].includes(models?.target?.state ?? "");
  useEffect(() => {
    if (!polling) return;
    // State transitions arrive as events. Progress is sampled twice a second.
    let disposed = false;
    let timer: ReturnType<typeof setTimeout>;
    const poll = async () => {
      try {
        await refreshModels();
      } catch (cause) {
        if (!disposed) setModelError(String(cause));
      }
      if (!disposed) timer = setTimeout(() => void poll(), 500);
    };
    timer = setTimeout(() => void poll(), 500);
    return () => {
      disposed = true;
      clearTimeout(timer);
    };
  }, [polling, refreshModels]);

  async function refreshAfterModelError(cause: unknown) {
    setModelError(String(cause));
    // Preserve the command error even if status itself cannot be read.
    await refreshModels().catch(() => {});
  }

  async function manageAnswer(
    command: "answer_add" | "answer_switch" | "answer_turn_off" | "delete_unused_model",
    args?: Record<string, unknown>,
  ) {
    if (modelBusyRef.current || installing) return;
    modelBusyRef.current = true;
    setModelBusy(true);
    setModelError("");
    try {
      const freed = await invoke<number | undefined>(command, args);
      await refreshModels();
      await refreshCloud();
      setAskState("");
      if (command === "delete_unused_model") {
        setModelMessage(M1_COPY.freed(freed ?? 0));
        setDeleteFile(undefined);
      }
    } catch (cause) {
      await refreshAfterModelError(cause);
    } finally {
      modelBusyRef.current = false;
      setModelBusy(false);
      setDeleteWaiting(false);
    }
  }

  async function acquireModels(source: "download" | "import" | "status") {
    if (modelBusyRef.current || installing) return;
    modelBusyRef.current = true;
    setModelBusy(true);
    setModelMessage("");
    setDownloadStates({});
    setModelError("");
    setModelMeter(undefined);
    setModelProgress("");
    setImportResults([]);
    setRetry(source);
    let active = true;
    let importFailed = false;
    try {
      if (source === "download") {
        const channel = new Channel<ModelProgress>();
        channel.onmessage = (p) => {
          if (!active) return;
          if (p.stage) {
            setModelMeter(undefined);
            setModelProgress(p.stage === "checking" ? `Checking ${p.file}…` : `${p.file}: Verified`);
            setDownloadStates((states) => ({
              ...states,
              [p.file]: p.stage === "checking" ? "Checking…" : "Verified",
            }));
            return;
          }
          setModelMeter(p);
          setModelProgress(
            `${p.file}: ${p.downloaded} / ${p.total} bytes · attempt ${p.attempt}${p.retry ? " · Retrying…" : ""}`,
          );
          setDownloadStates((states) => ({
            ...states,
            [p.file]: p.downloaded === p.total ? "Downloaded" : "Downloading",
          }));
        };
        await invoke("models_download", { progress: channel });
      } else if (source === "import") {
        const results = await invoke<ImportResult[]>("models_import", { folder: importFolder });
        importFailed = results.some(
          (result) => !["imported", "already installed", "missing"].includes(result.result),
        );
        setImportResults(results);
      }
      const status = await refreshModels();
      if (source !== "status" && status.ready && !importFailed) {
        setImportResults([]);
        setShowImport(false);
        setModelMessage(
          source === "import" ? "Models imported and verified." : "Models downloaded and verified.",
        );
      }
      return status;
    } catch (cause) {
      await refreshAfterModelError(cause);
    } finally {
      active = false;
      modelBusyRef.current = false;
      setModelBusy(false);
      setModelMeter(undefined);
      setModelProgress("");
      setDownloadStates({});
    }
  }
  async function cancelModels(kind: "transfer" | "pipeline" = "transfer") {
    try {
      await invoke("models_cancel", { kind });
    } catch (cause) {
      await refreshAfterModelError(cause);
    }
  }
  return {
    models,
    modelBusy,
    modelError,
    modelProgress,
    modelMeter,
    downloadStates,
    modelMessage,
    transferBusy,
    offered,
    answerOffers,
    setAnswerOffers,
    setShowSmaller,
    deleteFile,
    setDeleteFile,
    deleteWaiting,
    setDeleteWaiting,
    importFolder,
    setImportFolder,
    importResults,
    showImport,
    setShowImport,
    modelPicker,
    retry,
    refreshModels,
    manageAnswer,
    acquireModels,
    cancelModels,
  };
}
