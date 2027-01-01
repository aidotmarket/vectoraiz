import { useLayoutEffect, useRef, type ReactNode } from "react";

export function Dialog({
  label,
  children,
  onCancel,
}: {
  label: string;
  children: ReactNode;
  onCancel: () => void;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  useLayoutEffect(() => {
    const dialog = ref.current!;
    if (dialog.showModal) dialog.showModal();
    else dialog.setAttribute("open", "");
    return () => dialog.close?.();
  }, []);
  return (
    <dialog
      ref={ref}
      className="card stack modal"
      role="dialog"
      aria-modal="true"
      aria-label={label}
      onCancel={(event) => {
        event.preventDefault();
        onCancel();
      }}
    >
      {children}
    </dialog>
  );
}
