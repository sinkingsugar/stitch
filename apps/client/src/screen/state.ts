import { signal } from "@preact/signals";

export interface ScreenOpenOpts {
  node: string | null;
  handoff?: string | null;
  target?: string | null;
  reason?: string | null;
  thread?: string | null;
}

export interface ParsedHandoff {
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
 * Parses the structured marker emitted by `desktop_handoff`:
 * `[desktop-handoff:<node>:<handoff_id>:<target_id>]`
 */
export function parseDesktopHandoff(text?: string | null): ParsedHandoff | null {
  if (!text) return null;
  const m = text.match(/\[desktop-handoff:([^:\]]+):([^:\]]+):([^\]]+)\]/);
  if (!m || !m[1] || !m[2] || !m[3]) return null;
  return { node: m[1], handoff: m[2], target: m[3] };
}
