import { desktopHandoffOf, type DesktopHandoffRef } from "./screen/state";

export interface GrantableQuestion {
  id?: string;
  grant?: string[] | null;
  desktop_handoff?: DesktopHandoffRef | null;
}

/** What answering "Always" grants for a question: empty when "Always" would
 * grant nothing (so the button is hidden, matching iOS and TUI). Falls back to
 * the attention list when a thread row came from an older node without `grant`. */
export function grantOf(
  q: GrantableQuestion | null | undefined,
  fallback?: readonly { id: string; grant?: string[] | null }[],
): string[] {
  if (!q || desktopHandoffOf(q)) return [];
  const raw = Array.isArray(q.grant)
    ? q.grant
    : q.id
      ? fallback?.find((x) => x.id === q.id)?.grant
      : undefined;
  return Array.isArray(raw) ? raw.filter((s): s is string => typeof s === "string" && s.length > 0) : [];
}

/** Tooltip for the "Always" button, naming what it grants. */
export function alwaysTitle(grant: readonly string[]): string {
  return `Allow, and from then on: ${grant.join(", ")}`;
}
