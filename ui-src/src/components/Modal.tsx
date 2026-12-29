import { useEffect, useRef, type MouseEvent, type ReactNode } from "react";

import { FOCUSABLE_SELECTOR, nextFocusIndex, shouldCloseOnBackdrop } from "./modalA11y";

interface ModalProps {
  title: string;
  children: ReactNode;
  onConfirm: () => void;
  onCancel: () => void;
  confirmLabel?: string;
  cancelLabel?: string;
  danger?: boolean;
  busy?: boolean;
  /** When true, clicking the dimmed backdrop cancels the modal. Default false to avoid accidental destructive cancels. */
  closeOnBackdrop?: boolean;
}

export function Modal({
  title,
  children,
  onConfirm,
  onCancel,
  confirmLabel = "Confirm",
  cancelLabel = "Cancel",
  danger,
  busy,
  closeOnBackdrop = false,
}: ModalProps) {
  const dialogRef = useRef<HTMLDivElement>(null);
  const previousActive = useRef<HTMLElement | null>(null);

  useEffect(() => {
    previousActive.current =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const dialog = dialogRef.current;
    if (dialog) {
      const focusables = dialog.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR);
      (focusables[0] ?? dialog).focus();
    }
    return () => {
      previousActive.current?.focus();
    };
  }, []);

  const onKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    if (e.key === "Escape") {
      e.stopPropagation();
      if (!busy) onCancel();
      return;
    }
    if (e.key !== "Tab") return;
    const dialog = dialogRef.current;
    if (!dialog) return;
    const focusables = Array.from(dialog.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR));
    if (focusables.length === 0) {
      e.preventDefault();
      dialog.focus();
      return;
    }
    const active = document.activeElement as HTMLElement | null;
    const current = active ? focusables.indexOf(active) : -1;
    const next = nextFocusIndex(current, focusables.length, e.shiftKey);
    if (next < 0) return;
    // Trap focus inside the dialog (including when focus escaped or is on the container).
    if (e.shiftKey && (current === 0 || current === -1)) {
      e.preventDefault();
      focusables[next].focus();
    } else if (!e.shiftKey && (current === focusables.length - 1 || current === -1)) {
      e.preventDefault();
      focusables[next].focus();
    }
  };

  const onBackdropClick = (e: MouseEvent<HTMLDivElement>) => {
    if (!busy && shouldCloseOnBackdrop(e.target, e.currentTarget, closeOnBackdrop)) {
      onCancel();
    }
  };

  return (
    <div
      className="modal-overlay"
      onClick={onBackdropClick}
    >
      <div
        ref={dialogRef}
        className="modal"
        role="dialog"
        aria-modal={true}
        aria-label={title}
        tabIndex={-1}
        onKeyDown={onKeyDown}
      >
        <div className="modal-head">
          <span className="modal-title">{title}</span>
        </div>
        <div className="modal-body">{children}</div>
        <div className="modal-actions">
          <button className="btn" onClick={onCancel} disabled={busy}>
            {cancelLabel}
          </button>
          <button
            className={danger ? "btn btn-danger" : "btn btn-primary"}
            onClick={onConfirm}
            disabled={busy}
          >
            {busy ? "..." : confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
