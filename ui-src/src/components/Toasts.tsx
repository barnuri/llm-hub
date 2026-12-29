export interface ToastItem {
  readonly id: number;
  readonly message: string;
  readonly isError: boolean;
}

interface ToastsProps {
  readonly items: readonly ToastItem[];
}

export function Toasts({ items }: ToastsProps) {
  const errors = items.filter((toast) => toast.isError);
  const notices = items.filter((toast) => !toast.isError);

  return (
    <div className="toasts">
      <div
        className="toasts-group toasts-errors"
        aria-live="assertive"
        aria-atomic="false"
        aria-relevant="additions"
      >
        {errors.map((toast) => (
          <div key={toast.id} className="toast error" role="alert">
            {toast.message}
          </div>
        ))}
      </div>
      <div
        className="toasts-group toasts-notices"
        aria-live="polite"
        aria-atomic="false"
        aria-relevant="additions"
      >
        {notices.map((toast) => (
          <div key={toast.id} className="toast">
            {toast.message}
          </div>
        ))}
      </div>
    </div>
  );
}
