export interface ToastLike {
  readonly isError: boolean;
}

export function partitionToasts<T extends ToastLike>(items: readonly T[]): {
  readonly errors: readonly T[];
  readonly notices: readonly T[];
} {
  return {
    errors: items.filter((item) => item.isError),
    notices: items.filter((item) => !item.isError),
  };
}
