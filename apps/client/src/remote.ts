// The remote web client (design §2.24, "Remote browser login"): served under
// the node's public name to a browser a device of the user's approved. The
// page asks the node whether it is such a session (`GET /_stitch/session`),
// offers signing out, and goes back to the login page as soon as its session
// is revoked or ends.
import { computed, signal } from "@preact/signals";
import { checkTemplate } from "./appshim/protocol";

export type RemoteSession = {
  remote: true;
  id: string;
  label: string;
  expires_at: string;
  read_only: boolean;
};

/** Where this page is: not known yet, the local client, a remote browser, or a
 * page a web gateway serves (`relay.ts`: signed in through its QR code). */
export type Where = "unknown" | "local" | "remote" | "gateway";
export const where = signal<Where>("unknown");

/** A gateway's app origins (`/_stitch/session`'s `apps`: `https://*.<host>`), where
 * it serves the app shim (design §2.24, "Apps through a web gateway"); null when it
 * offers none (apps then show a notice). */
export const gatewayApps = signal<string | null>(null);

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

/** Asks the node where this page is. Only an explicit `{remote: false}` makes it local;
 * a network error, another status or an answer that does not read stays unknown (asked
 * again on the next connection). */
export async function loadSession(): Promise<void> {
  const r = await ask();
  if (!r || !r.ok) return;
  let j: unknown;
  try {
    j = await r.json();
  } catch {
    return;
  }
  const o = j as { remote?: unknown; id?: unknown; gateway?: unknown; apps?: unknown } | null;
  if (o && o.gateway === true) {
    gatewayApps.value = checkTemplate(o.apps);
    where.value = "gateway";
  }
  else if (o && o.remote === true && typeof o.id === "string") {
    remoteSession.value = o as unknown as RemoteSession;
    where.value = "remote";
  } else if (o && o.remote === false) where.value = "local";
}

/** After the socket closed: a remote session revoked or ended (or a page not known
 * to be local) goes back to the login page on a 401. */
export async function probeSession(): Promise<void> {
  if (where.peek() === "local" || where.peek() === "gateway") return;
  await ask();
}

/** On each connection: a page whose place is not known yet asks again. */
export function onConnected(): void {
  if (where.peek() === "unknown") void loadSession();
}

/** A gateway page's sign-out (the relay's `logout`), set when it signs in. */
let gatewaySignOut: (() => Promise<void>) | null = null;
export function setGatewaySignOut(f: (() => Promise<void>) | null): void {
  gatewaySignOut = f;
}

/** Signs this browser out, what it kept cleared, then shows the login page. */
export async function signOut(): Promise<void> {
  if (where.peek() === "gateway") {
    await gatewaySignOut?.();
    return;
  }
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
