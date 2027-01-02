import { useEffect, useRef, useState } from "react";
import {
  aiControlStart, piiPrepareAiHandoff, piiLoadAiHandoff, resolvePaths, type AiConfig, type AiControl,
} from "../lib/native";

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

const livePrompt = "Read ~/.vectoraiz/WORK_WITH_MY_AI.md and connect to ~/.vectoraiz/control.sock to help me configure and run vectorAIz.";

export function AiHandoff({ sources, output, control, onStart, apply, disabled }: {
  sources: string[];
  output: string;
  control?: AiControl;
  onStart: (control: AiControl) => void;
  apply: (config: AiConfig) => void;
  disabled: boolean;
}) {
  const [prompt, setPrompt] = useState(livePrompt);
  const [connecting, setConnecting] = useState(false);
  const [watching, setWatching] = useState(false);
  const [browserPrompt, setBrowserPrompt] = useState("");
  const [feedback, setFeedback] = useState("");
  const [error, setError] = useState("");
  const [pasted, setPasted] = useState("");
  const [loading, setLoading] = useState(false);
  const active = useRef(false);
  const checking = useRef(false);
  const applyRef = useRef(apply);
  applyRef.current = apply;

  async function copy(browser = false) {
    setConnecting(true);
    setError("");
    setFeedback("");
    setBrowserPrompt("");
    let text: string;
    try {
      if (browser) {
        const guide = await piiPrepareAiHandoff();
        text = "Ask me the four questions below, then return only the finished JSON for me to paste into vectorAIz.\n\n" +
          guide.guide_markdown.replace(/## Live local control[\s\S]*?## Current paths/, "## Current paths");
      } else {
        const start = await aiControlStart(sources, output || null);
        onStart(start.state);
        text = start.prompt;
        setPrompt(text);
        setWatching(true);
      }
    } catch {
      setError("Could not prepare the AI guide. Check access to ~/.vectoraiz and try again.");
      return;
    } finally {
      setConnecting(false);
    }
    try {
      await navigator.clipboard.writeText(text);
      if (active.current) setFeedback("Prompt copied.");
    } catch {
      if (active.current) {
        if (browser) setBrowserPrompt(text);
        setFeedback(browser ? "Select the browser prompt below to copy it manually." : "Select the line above to copy it manually.");
      }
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
      const { selected_sources, output_folder, policy } = result.config;
      const paths = [...selected_sources, output_folder];
      const { resolved, rejected } = await resolvePaths(paths, true);
      if (!active.current) return;
      if (rejected.length || resolved.length !== paths.length)
        throw new Error("Check access to each source and the output folder.");
      const output = resolved.pop()!;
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
    const waiting = watching && !control?.agent_name && !control?.pending_request && control?.enabled && !disabled;
    const timer = waiting ? setInterval(() => void load(false), 1500) : undefined;
    return () => {
      active.current = false;
      clearInterval(timer);
    };
  }, [watching, control?.agent_name, control?.pending_request, control?.enabled, disabled]);

  return <section className="card stack connect-card" aria-label="Connect a local AI">
    <h2>Connect your AI to vectorAIz</h2>
    <ol className="list-decimal pl-5">
      <li>Copy the line below to prepare your local connection.</li>
      <li>Paste it into Claude, Gemini, or OpenAI with local file and terminal access.</li>
      <li>Review the request in vectorAIz and choose Allow or Deny.</li>
    </ol>
    <p className="ai-prompt">{prompt}</p>
    <div className="actions">
      <button className="button primary" disabled={disabled || connecting} onClick={() => copy()}>Copy one line</button>
      {feedback && <span role="status">{feedback}</span>}
    </div>
    <details>
      <summary>Browser AI and saved configuration</summary>
      <p>For a browser chat, copy the full prompt and paste the returned JSON here.</p>
      <button className="ai-browser" disabled={disabled || connecting} onClick={() => copy(true)}>Copy self-contained browser prompt</button>
      {browserPrompt && <textarea aria-label="Browser prompt" readOnly value={browserPrompt} rows={6} />}
      <button className="button" disabled={disabled || loading} onClick={() => load(true)}>Load from my AI</button>
      <div>Paste JSON from browser AI</div>
      <textarea className="w-full mt-2" aria-label="Paste JSON from browser AI" rows={6}
        value={pasted} onChange={(event) => setPasted(event.target.value)} />
      <button className="button" disabled={disabled || !pasted.trim() || loading} onClick={() => load(true, pasted)}>Apply</button>
    </details>
    {error && <p role="alert">{error}</p>}
  </section>;
}
