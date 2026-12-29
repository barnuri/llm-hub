import { useEffect, useRef, type KeyboardEvent, type ReactNode } from "react";

import { FOCUSABLE_SELECTOR, nextFocusIndex } from "./modalA11y";

interface ModalProps {
  readonly title: string;
  readonly confirmLabel?: string;
  readonly danger?: boolean;
  readonly children: ReactNode;
  readonly onConfirm: () => void;
  readonly onCancel: () => void;
}

export function Modal({ title, confirmLabel = "Confirm", danger = false, children, onConfirm, onCancel }: ModalProps) {
  const dialogRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const previous = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const dialog = dialogRef.current;
    if (dialog) {
      (dialog.querySelector<HTMLElement>(FOCUSABLE_SELECTOR) ?? dialog).focus();
    }
    return () => previous?.focus();
  }, []);

  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.key === "Escape") {
      e.stopPropagation();
      onCancel();
      return;
    }
    const dialog = dialogRef.current;
    if (e.key !== "Tab" || !dialog) return;
    const focusables = Array.from(dialog.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR));
    const current = focusables.indexOf(document.activeElement as HTMLElement);
    const next = nextFocusIndex(current, focusables.length, e.shiftKey);
    e.preventDefault();
    (focusables[next] ?? dialog).focus();
  };

  return (
    <div className="modal-backdrop">
      <div
        ref={dialogRef}
        className="modal"
        role="dialog"
        aria-modal="true"
        aria-label={title}
        tabIndex={-1}
        onKeyDown={onKeyDown}
      >
        <h3>{title}</h3>
        <div>{children}</div>
        <div className="modal-actions">
          <button type="button" className="btn" onClick={onCancel}>
            Cancel
          </button>
          <button type="button" className={danger ? "btn danger" : "btn primary"} onClick={onConfirm}>
            {confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
