export const FOCUSABLE_SELECTOR = [
  "button:not([disabled])",
  "[href]",
  "input:not([disabled])",
  "select:not([disabled])",
  "textarea:not([disabled])",
  '[tabindex]:not([tabindex="-1"])',
].join(",");

export function nextFocusIndex(current: number, total: number, shiftKey: boolean): number {
  if (total <= 0) return -1;
  if (shiftKey) {
    return current <= 0 ? total - 1 : current - 1;
  }
  return current < 0 || current >= total - 1 ? 0 : current + 1;
}

export function shouldCloseOnBackdrop(
  target: EventTarget | null,
  currentTarget: EventTarget | null,
  closeOnBackdrop: boolean,
): boolean {
  return closeOnBackdrop && target === currentTarget;
}
