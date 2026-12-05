// The remote web client (design §2.24, "Remote browser login"): served under
// the node's public name to a browser a device of the user's approved. The
// page asks the node whether it is such a session (`GET /_stitch/session`),
// offers signing out, and goes back to the login page as soon as its session
// is revoked or ends.
import { signal } from "@preact/signals";

export type RemoteSession = {
  remote: true;
  id: string;
  label: string;
  expires_at: string;
  read_only: boolean;
};

/** This page's remote session; null on the local client (or before it is known). */
export const remoteSession = signal<RemoteSession | null>(null);

const SESSION = "/_stitch/session";

/** Asks the node once at start. */
export async function loadSession(): Promise<void> {
  try {
    const r = await fetch(SESSION, { credentials: "same-origin", cache: "no-store" });
    if (!r.ok) return;
    const j = (await r.json()) as { remote?: boolean } & Partial<RemoteSession>;
    if (j && j.remote === true) remoteSession.value = j as RemoteSession;
  } catch {
    /* the local client, or offline: nothing to show */
  }
}

/** After the socket closed: a remote session revoked or ended goes back to the login page. */
export async function probeSession(): Promise<void> {
  if (!remoteSession.peek()) return;
  try {
    const r = await fetch(SESSION, { credentials: "same-origin", cache: "no-store" });
    if (r.status === 401) location.reload();
  } catch {
    /* unreachable: the socket's retries go on */
  }
}

/** Signs this browser out, then shows the login page. */
export async function signOut(): Promise<void> {
  try {
    await fetch("/_stitch/logout", { method: "POST", credentials: "same-origin", cache: "no-store" });
  } finally {
    location.reload();
  }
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
