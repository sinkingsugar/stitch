// A thread's context size as lists say it (the node's `window::context_said`):
// its conversation now, in tokens (an estimate), beside its model's window
// where known, so a thread past its window shows plainly.

/** A count of tokens, short: 950, 1.5k, 312k, 1.1M. */
export function shortTokens(n: number): string {
  const one = (x: number, unit: string) => `${x.toFixed(1).replace(/\.0$/, "")}${unit}`;
  if (n < 1_000) return String(n);
  if (n < 10_000) return one(n / 1e3, "k");
  if (n < 999_500) return `${Math.round(n / 1e3)}k`;
  return one(n / 1e6, "M");
}

/** `~1.1M / 1M tokens`, past the window `~1.1M / 1M tokens (over)`, its
 * window unknown `~312k tokens`; "" when the node did not say. */
export function contextSaid(t: { context_tokens?: number | null; context_window?: number | null }): string {
  const n = t.context_tokens;
  if (n == null) return "";
  const w = t.context_window;
  if (w == null) return `~${shortTokens(n)} tokens`;
  return `~${shortTokens(n)} / ${shortTokens(w)} tokens${n > w ? " (over)" : ""}`;
}

/** Whether the thread is past its model's window. */
export const overWindow = (t: { context_tokens?: number | null; context_window?: number | null }): boolean =>
  t.context_tokens != null && t.context_window != null && t.context_tokens > t.context_window;
