import { useEffect, useId, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";

const rules = {
  relational: {
    title: "Consistent Relational Tokens",
    summary: "Each person gets a distinct token that stays consistent across sheets and files.",
    detail: "Use this when you need to join records. The same detected value gets the same numbered token throughout one export. People with different names remain distinct.",
    examples: [["Alice Smith", "[PERSON_001]"], ["Bob Lee", "[PERSON_002]"]],
  },
  category: {
    title: "Category Tags",
    summary: "Collapse every detected value of a given kind into a single label.",
    detail: "Choose this for maximum collapse. All detected people share one tag, so you lose the ability to join records by individual name.",
    examples: [["Alice Smith", "[PERSON]"], ["Bob Lee", "[PERSON]"]],
  },
  block: {
    title: "Corporate Blocklist",
    summary: "Force replacement of staff, client and supplier names, internal domains, project codes and warehouse IDs. The blocklist always overrides the allowlist.",
    detail: "Enter literal terms separated by commas or new lines. Matching ignores case and finds terms inside longer strings. For example, add maria, wh2 and acme to catch identifiers joined by underscores.",
    examples: [["maria_wh2", "Both maria and wh2 replaced"], ["acme_q4_report", "acme replaced"]],
  },
  allow: {
    title: "Protected Allowlist",
    summary: "Protect brand names, product lines and ingredients such as Nina Ricci and Melissa.",
    detail: "Use this for phrases that could look like personal names. The detector preserves matching phrases unless a blocklist term overlaps them. Check the preview for mixed uses of the same word.",
    examples: [["Nina Ricci", "Nina Ricci"], ["Melissa", "Melissa"]],
  },
  metadata: {
    title: "Strip Office metadata & comments",
    summary: "Remove hidden authors, last-saved-by details, company names, revision authors and comments.",
    detail: "Word, Excel, PowerPoint and PDF files can contain identifying details outside their visible text. Enable this to remove these details from clean copies. The preview reports files that cannot be rebuilt safely.",
    examples: [["Last saved by Alice Smith", "Author field removed"], ["Reviewer comment", "Comment removed"]],
  },
  filenames: {
    title: "Replace all filenames with anonymous IDs",
    summary: "By default, files keep their original names with -cleaned added before the extension. Personal names and blocklist terms are scrubbed. Check this box to replace every filename with dataset-000001, dataset-000002, and so on.",
    detail: "By default, the export adds -cleaned to each filename and scrubs personal names and blocklist terms in filenames and subfolders. If names collide, it adds a number before -cleaned. Check this box for filenames like dataset-000001 and dataset-000002. Anonymous IDs keep the file extension and put all files in the output folder.",
    examples: [["Hannah_Abbott_memo.md", "[PERSON_001]_memo-cleaned.md"], ["report.csv", "dataset-000001.csv"]],
  },
  locale: {
    title: "Locale",
    summary: "Auto scans EN, DE, FR and NL. Pick a locale to prioritize that region’s formats.",
    detail: "Select the region that best fits your data, especially for ambiguous phone numbers. Use Auto for mixed sources and review the sample replacements before exporting.",
    examples: [["US phone in en-US", "Phone token"], ["Mixed European numbers", "Auto checks regional formats"]],
  },
};

type Rule = keyof typeof rules;
type OpenRule = (rule: Rule) => void;

function Info({ rule, open }: { rule: Rule; open: OpenRule }) {
  const id = useId();
  const trigger = useRef<HTMLButtonElement>(null);
  const bubble = useRef<HTMLDivElement>(null);
  const [visible, setVisible] = useState(false);
  const { title, summary, examples } = rules[rule];

  useLayoutEffect(() => {
    if (!visible) return;
    const position = () => {
      const anchor = trigger.current!.getBoundingClientRect();
      const panel = bubble.current!;
      const { width, height } = panel.getBoundingClientRect();
      panel.style.left = Math.max(12, Math.min(anchor.left - 16, window.innerWidth - width - 12)) + "px";
      panel.style.top = (anchor.bottom + height <= window.innerHeight - 12
        ? anchor.bottom : Math.max(12, anchor.top - height)) + "px";
    };
    const close = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        if (bubble.current?.contains(document.activeElement)) trigger.current?.focus();
        setVisible(false);
      }
    };
    position();
    window.addEventListener("keydown", close);
    window.addEventListener("resize", position);
    window.addEventListener("scroll", position, true);
    return () => {
      window.removeEventListener("keydown", close);
      window.removeEventListener("resize", position);
      window.removeEventListener("scroll", position, true);
    };
  }, [visible]);

  return (
    <span className="policy-info" onMouseEnter={() => setVisible(true)} onMouseLeave={() => setVisible(false)}
      onFocus={() => setVisible(true)} onBlur={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget) && !bubble.current?.contains(event.relatedTarget))
          setVisible(false);
      }}>
      <button ref={trigger} aria-label={"Info about " + title} aria-expanded={visible}
        aria-controls={visible ? id : undefined} onClick={() => setVisible(true)}
        onKeyDown={(event) => {
          if (event.key === "Tab" && !event.shiftKey && visible) {
            event.preventDefault();
            bubble.current?.querySelector("button")?.focus();
          }
        }}>ⓘ</button>
      {visible && createPortal(
        <div className="policy-bubble" ref={bubble} id={id} role="group" aria-label={title}>
          <strong>{title}</strong>
          <p>{summary}</p>
          {examples.map(([before, after]) => <small key={before}>{before} → {after}</small>)}
          <button onClick={() => { setVisible(false); open(rule); }}>Learn more / View full explanation</button>
        </div>, document.body)}
    </span>
  );
}

export function PolicyReference({ children }: { children: (info: (rule: Rule) => ReactNode) => ReactNode }) {
  const [active, setActive] = useState<Rule>();
  const panel = useRef<HTMLElement>(null);
  const toggle = useRef<HTMLButtonElement>(null);
  const id = useId();
  useEffect(() => {
    if (!active) return;
    const target = panel.current?.querySelector<HTMLElement>("[data-active]");
    target?.focus({ preventScroll: true });
    target?.scrollIntoView?.({ block: "nearest" });
  }, [active]);
  function close() {
    setActive(undefined);
    toggle.current?.focus();
  }
  return <>
    <div className="actions justify-between">
      <h2>Replacement policy</h2>
      <button ref={toggle} className="button" aria-expanded={!!active} aria-controls={id}
        onClick={() => active ? close() : setActive("relational")}>How replacement policies work</button>
    </div>
    {children((rule) => <Info rule={rule} open={setActive} />)}
    <section ref={panel} id={id} hidden={!active} className="policy-reference stack"
      aria-label="Replacement Policy Reference">
      <div className="actions justify-between">
        <h2>Replacement Policy Reference</h2>
        <button className="button" onClick={close}>Close reference</button>
      </div>
      {Object.entries(rules).map(([key, rule]) => (
        <article key={key} tabIndex={-1} data-active={key === active ? "" : undefined}>
          <h3>{rule.title}</h3>
          <p>{rule.detail}</p>
          <table aria-label={rule.title}>
            <thead><tr><th>Before</th><th>After</th></tr></thead>
            <tbody>{rule.examples.map(([before, after]) => <tr key={before}><td>{before}</td><td>{after}</td></tr>)}</tbody>
          </table>
        </article>
      ))}
    </section>
  </>;
}
