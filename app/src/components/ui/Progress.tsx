export function Progress({ value, total, label }: { value?: number; total?: number; label: string }) {
  return <progress aria-label={label} value={total ? value : undefined} max={total || 1} />;
}
