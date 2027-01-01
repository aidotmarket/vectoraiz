import { useEffect, useRef, useState, type RefObject } from "react";
import { piiLoadAiHandoff, resolvePaths, type AiConfig, type AiStart } from "../lib/native";
import { Dialog } from "./ui/Dialog";

const errors: Record<string, string> = {
  invalid_ai_config: "Check the JSON against the guide, including all policy fields and allowed values.",
  ai_config_too_large: "The configuration must be under 1 MiB.",
  unsafe_ai_config: "Use a regular ai-config.json file without symbolic links.",
  ai_config_unavailable: "Could not read the configuration. Check access to ~/.vectoraiz.",
  invalid_output: "Choose an empty output folder.",
  output_not_empty: "Choose an empty output folder.",
  output_overlap: "Choose an output folder outside your sources.",
  invalid_source_selection: "Choose distinct sources without overlapping folders.",
};

export function AiHandoff({ guide, lastApplied, apply, close }: {
  guide: AiStart;
  lastApplied: RefObject<string>;
  apply: (config: AiConfig) => void;
  close: () => void;
}) {
  const [feedback, setFeedback] = useState("");
  const [error, setError] = useState("");
  const [pasted, setPasted] = useState("");
  const [loading, setLoading] = useState(false);
  const active = useRef(false);
  const checking = useRef(false);
  const applyRef = useRef(apply);
  applyRef.current = apply;

  async function copy(text: string) {
    try {
      await navigator.clipboard.writeText(text);
      if (active.current) setFeedback("Prompt copied.");
    } catch {
      if (active.current) setFeedback("Select the prompt below to copy it manually.");
    }
  }

  async function load(manual: boolean, text?: string) {
    if (checking.current) return;
    checking.current = true;
    if (manual) {
      setLoading(true);
      setError("");
    }
    try {
      const result = await piiLoadAiHandoff(text);
      if (!active.current) return;
      if (!result.found) {
        if (manual) setError("Waiting for ~/.vectoraiz/ai-config.json.");
        return;
      }
      const signature = JSON.stringify([result.modified_ms, result.config]);
      if (!manual && signature === lastApplied.current) return;
      const { selected_sources, output_folder, policy } = result.config;
      const paths = [...selected_sources, output_folder];
      const { resolved, rejected } = await resolvePaths(paths, true);
      if (!active.current) return;
      if (rejected.length || resolved.length !== paths.length)
        throw new Error("Check access to each source and the output folder.");
      const output = resolved.pop()!;
      if (text === undefined) lastApplied.current = signature;
      applyRef.current({ selected_sources: resolved, output_folder: output, policy });
    } catch (cause) {
      if (!active.current) return;
      const code = cause instanceof Error ? cause.message : String(cause);
      setError(errors[code] ?? code);
    } finally {
      checking.current = false;
      if (active.current && manual) setLoading(false);
    }
  }

  useEffect(() => {
    active.current = true;
    void copy(guide.prompt);
    const timer = setInterval(() => void load(false), 1500);
    return () => {
      active.current = false;
      clearInterval(timer);
    };
  }, [guide]);

  return <Dialog label="Work with my AI" onCancel={close}>
    <div className="actions justify-between">
      <h2>Work with my AI</h2>
      <button className="button" onClick={close}>Close</button>
    </div>
    <p>Paste this prompt into your local AI. You’ll be asked to approve its request.</p>
    <p className="ai-prompt">{guide.prompt}</p>
    <div className="actions">
      <button className="button primary" onClick={() => copy(guide.prompt)}>Copy prompt</button>
      <span role="status">{feedback}</span>
    </div>
    <details>
      <summary>Browser AI and saved configuration</summary>
      <button className="ai-browser" onClick={() => copy(
        "Ask me the four questions below, then return only the finished JSON for me to paste into vectorAIz.\n\n" +
        guide.guide_markdown.replace(/## Live local control[\s\S]*?## Current paths/, "## Current paths")
      )}>Copy self-contained browser prompt</button>
      <button className="button" disabled={loading} onClick={() => load(true)}>Load from my AI</button>
      <div>Paste JSON from browser AI</div>
      <textarea className="w-full mt-2" aria-label="Paste JSON from browser AI" rows={6}
        value={pasted} onChange={(event) => setPasted(event.target.value)} />
      <button className="button" disabled={!pasted.trim() || loading} onClick={() => load(true, pasted)}>Apply</button>
    </details>
    {error && <p role="alert">{error}</p>}
  </Dialog>;
}
