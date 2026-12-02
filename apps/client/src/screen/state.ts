import { signal } from "@preact/signals";

export interface ScreenOpenOpts {
  node: string | null;
  handoff?: string | null;
  target?: string | null;
  reason?: string | null;
  thread?: string | null;
}

/**
 * Typed server-supplied metadata for a desktop handoff question.
 * Display text (`command` / `title`) is never parsed to classify approvals.
 */
export interface DesktopHandoffRef {
  node: string;
  handoff: string;
  target: string;
}

export const activeScreen = signal<ScreenOpenOpts | null>(null);

export function openScreen(opts: ScreenOpenOpts) {
  activeScreen.value = opts;
}

export function closeScreen() {
  activeScreen.value = null;
}

/**
 * Extracts typed server-supplied desktop handoff metadata from a question
 * object. Returns null for any ordinary approval regardless of its text.
 */
export function desktopHandoffOf(
  q: { desktop_handoff?: DesktopHandoffRef | null } | null | undefined,
): DesktopHandoffRef | null {
  const h = q?.desktop_handoff;
  if (!h || !h.node || !h.handoff || !h.target) return null;
  return h;
}
