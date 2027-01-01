import type { KeyboardEvent } from "react";

export const tabs = ["Answers", "Models", "Updates", "About"] as const;
export type Tab = (typeof tabs)[number];

export function Tabs({
  active,
  select,
  disabled,
}: {
  active: Tab;
  select: (tab: Tab) => void;
  disabled: boolean;
}) {
  function move(event: KeyboardEvent, index: number) {
    const targets: Record<string, number> = {
      ArrowRight: (index + 1) % tabs.length,
      ArrowLeft: (index + tabs.length - 1) % tabs.length,
      Home: 0,
      End: tabs.length - 1,
    };
    const next = targets[event.key];
    if (next === undefined) return;
    event.preventDefault();
    select(tabs[next]);
    document.getElementById(`tab-${tabs[next]}`)?.focus();
  }
  return (
    <div role="tablist" aria-label="Settings" className="tabs">
      {tabs.map((tab, index) => (
        <button
          key={tab}
          type="button"
          role="tab"
          id={`tab-${tab}`}
          aria-selected={tab === active}
          aria-controls={`panel-${tab}`}
          tabIndex={active === tab ? 0 : -1}
          disabled={disabled}
          onKeyDown={(event) => move(event, index)}
          onClick={() => select(tab)}
        >
          {tab}
        </button>
      ))}
    </div>
  );
}
