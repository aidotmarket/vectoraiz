import { useCallback, useEffect, useRef, useState, type RefObject } from "react";
import { Channel, invoke } from "../lib/native";
import type { UpdateCheck, UpdateProgress, InstallFailure } from "../lib/desktop";

export function useUpdates(running: boolean, modelBusyRef: RefObject<boolean>) {
  const startupChecked = useRef(false);
  const updateBusy = useRef(false);
  const updateDismissed = useRef(false);
  const [availableVersion, setAvailableVersion] = useState<string>();
  const [checking, setChecking] = useState(false);
  const [installing, setInstalling] = useState(false);
  const [updateMessage, setUpdateMessage] = useState("");
  const [installFailure, setInstallFailure] = useState<InstallFailure>();
  const [updateProgress, setUpdateProgress] = useState("");

  const checkForUpdates = useCallback(async (startup = false) => {
    if (updateBusy.current) return;
    updateBusy.current = true;
    setChecking(true);
    setUpdateMessage("");
    setInstallFailure(undefined);
    try {
      const update = await invoke<UpdateCheck>("update_check", { startup });
      setAvailableVersion(update.available && !updateDismissed.current ? update.version : undefined);
      if (!startup && !update.available) setUpdateMessage("vectorAIz is up to date.");
    } catch {
      setAvailableVersion(undefined);
      if (!startup) setUpdateMessage("Couldn't check for updates. Try again later.");
    } finally {
      updateBusy.current = false;
      setChecking(false);
    }
  }, []);
  useEffect(() => {
    if (startupChecked.current) return;
    startupChecked.current = true;
    // Rust knows the process arguments and skips this check for all three test flags.
    void checkForUpdates(true);
  }, [checkForUpdates]);

  function dismissUpdate() {
    updateDismissed.current = true;
    setAvailableVersion(undefined);
    setInstallFailure(undefined);
  }
  async function installUpdate() {
    if (running || modelBusyRef.current || updateBusy.current || !availableVersion) return;
    updateBusy.current = true;
    setInstalling(true);
    setInstallFailure(undefined);
    setUpdateProgress("Downloading update…");
    let active = true;
    const channel = new Channel<UpdateProgress>();
    channel.onmessage = (p) => {
      if (!active) return;
      setUpdateProgress(
        p.stage === "installing"
          ? "Installing update…"
          : `Downloading update… ${p.downloaded ?? 0}${p.total ? ` / ${p.total}` : ""} bytes`,
      );
    };
    try {
      await invoke("update_install", { progress: channel });
    } catch (cause) {
      setInstallFailure(
        typeof cause === "object" && cause !== null && "detail" in cause
          ? (cause as InstallFailure)
          : { detail: String(cause) },
      );
    } finally {
      active = false;
      updateBusy.current = false;
      setInstalling(false);
      setUpdateProgress("");
    }
  }
  return {
    availableVersion,
    checking,
    installing,
    updateMessage,
    installFailure,
    updateProgress,
    checkForUpdates,
    dismissUpdate,
    installUpdate,
  };
}
