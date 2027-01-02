import type { KeyboardEvent, ReactNode } from "react";

export const tabs = ["Install Models", "Prerequisites & Connections", "General & About"] as const;
export const tabIds = {
  "Install Models": "install-models",
  "Prerequisites & Connections": "prerequisites-connections",
  "General & About": "general-about",
};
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
  return <TabList label="Settings" items={tabs} idFor={(tab) => tabIds[tab]} active={active} select={select} disabled={disabled} />;
}

export function TabList<T extends string>({
  label, items, active, select, disabled, className = "tabs", idFor = (item) => item, renderLabel,
}: {
  label: string;
  items: readonly T[];
  active: T;
  select: (item: T) => void;
  disabled?: boolean;
  className?: string;
  idFor?: (item: T, index: number) => string;
  renderLabel?: (item: T) => ReactNode;
}) {
  function move(event: KeyboardEvent, index: number) {
    const targets: Record<string, number> = {
      ArrowRight: (index + 1) % items.length,
      ArrowLeft: (index + items.length - 1) % items.length,
      Home: 0,
      End: items.length - 1,
    };
    const next = targets[event.key];
    if (next === undefined) return;
    event.preventDefault();
    select(items[next]);
    document.getElementById(`tab-${idFor(items[next], next)}`)?.focus();
  }
  return (
    <div role="tablist" aria-label={label} className={className}>
      {items.map((tab, index) => (
        <button
          key={tab}
          type="button"
          role="tab"
          id={`tab-${idFor(tab, index)}`}
          aria-selected={tab === active}
          aria-controls={`panel-${idFor(tab, index)}`}
          tabIndex={active === tab ? 0 : -1}
          disabled={disabled}
          onKeyDown={(event) => move(event, index)}
          onClick={() => select(tab)}
        >
          {renderLabel ? renderLabel(tab) : tab}
        </button>
      ))}
    </div>
  );
}
