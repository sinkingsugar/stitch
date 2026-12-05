// The remote web client (design §2.24, "Remote browser login"): served under
// the node's public name to a browser a device of the user's approved. The
// page asks the node whether it is such a session (`GET /_stitch/session`),
// offers signing out, and goes back to the login page as soon as its session
// is revoked or ends.
import { computed, signal } from "@preact/signals";

export type RemoteSession = {
  remote: true;
  id: string;
  label: string;
  expires_at: string;
  read_only: boolean;
};

/** Where this page is: not known yet, the local client, or a remote browser. */
export type Where = "unknown" | "local" | "remote";
export const where = signal<Where>("unknown");

/** This page's remote session; null on the local client (or before it is known). */
export const remoteSession = signal<RemoteSession | null>(null);

/** A remote session that may only read. */
export const readOnly = computed(() => remoteSession.value?.read_only === true);

const SESSION = "/_stitch/session";

/** The node's answer; a 401 (a remote session gone) goes back to the login page at once. */
async function ask(): Promise<Response | null> {
  try {
    const r = await fetch(SESSION, { credentials: "same-origin", cache: "no-store" });
    if (r.status === 401) location.reload();
    return r;
  } catch {
    return null;
  }
}

/** Asks the node once at start. */
export async function loadSession(): Promise<void> {
  const r = await ask();
  if (!r || !r.ok) {
    // Unreachable or refused: the local client's server answers this, so
    // treat it as local (a remote node refuses what a local page asks).
    if (where.peek() === "unknown") where.value = "local";
    return;
  }
  try {
    const j = (await r.json()) as { remote?: boolean } & Partial<RemoteSession>;
    if (j && j.remote === true) {
      remoteSession.value = j as RemoteSession;
      where.value = "remote";
    } else where.value = "local";
  } catch {
    where.value = "local";
  }
}

/** After the socket closed: a remote session revoked or ended goes back to the login page. Asked whatever is known. */
export async function probeSession(): Promise<void> {
  if (where.peek() === "local") return;
  await ask();
}

/** Signs this browser out, what it kept cleared, then shows the login page. */
export async function signOut(): Promise<void> {
  let ok = false;
  try {
    const r = await fetch("/_stitch/logout", { method: "POST", credentials: "same-origin", cache: "no-store" });
    ok = r.ok || r.status === 401;
  } catch {
    ok = false;
  }
  if (!ok) {
    alert("Signing out did not work; try again.");
    return;
  }
  try { localStorage.clear(); } catch { /* none */ }
  try { sessionStorage.clear(); } catch { /* none */ }
  location.reload();
}

/** Whether an app's address is on this machine's `.localhost` server, which a remote browser cannot reach. */
export function isLocalAppUrl(url: string): boolean {
  try {
    const h = new URL(url, location.href).hostname;
    return h === "localhost" || h.endsWith(".localhost");
  } catch {
    return false;
  }
}
