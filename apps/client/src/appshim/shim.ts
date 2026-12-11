// The shim page on an app's origin (design §2.24, "Apps through a web gateway"),
// served by the gateway at `/.stitch/shim.html` with this script. Framed by the
// client's page alone (the gateway's `frame-ancestors`), it says `ready`, takes
// the client's `open` (a MessagePort bound to one app version), registers the
// origin's service worker, and loads the app in a frame of its own; then it
// carries the service worker's requests to the port and the app's resizes to
// the client. It holds nothing of the user's: what the app is comes over the
// port, from the node, through the client.
import { checkRequest, SHIM_SW, SHIM_V, type ShimAnswer, type ShimOpen } from "./protocol";

const NO_WORKER = "This browser does not let the app's frame run a service worker (a private window, or third-party storage blocked), so the app cannot be shown here.";

function fail(why: string, to: string) {
  document.body.textContent = why;
  window.parent.postMessage({ type: "stitch-shim:failed", why }, to);
}

function start() {
  const body = document.body;
  body.style.margin = "0";
  body.style.font = "14px system-ui, sans-serif";
  if (window.parent === window) {
    body.textContent = "This page shows a Stitch app inside the Stitch page.";
    return;
  }
  let opened = false;
  window.addEventListener("message", (e: MessageEvent) => {
    if (opened || e.source !== window.parent) return;
    // The gateway's CSP lets only its page frame this one; where the browser
    // says who that is, it must be who speaks.
    const ancestors = (location as Location & { ancestorOrigins?: DOMStringList }).ancestorOrigins;
    if (ancestors && ancestors.length > 0 && ancestors[0] !== e.origin) return;
    const m = e.data as Partial<ShimOpen> | null;
    const port = e.ports[0];
    if (!m || m.type !== "stitch-shim:open" || m.v !== SHIM_V || !port) return;
    if (typeof m.entry !== "string" || !m.entry.startsWith("/") || m.entry.startsWith("//")) return;
    opened = true;
    void open(port, e.origin, m.entry);
  });
  window.parent.postMessage({ type: "stitch-shim:ready", v: SHIM_V }, "*");
}

async function open(port: MessagePort, parent: string, entry: string) {
  const sw = navigator.serviceWorker;
  if (!sw) return fail(NO_WORKER, parent);
  // The service worker's requests, to the client's page; its answers back.
  const waiting = new Map<number, MessagePort>();
  let next = 1;
  port.onmessage = (e: MessageEvent) => {
    const a = e.data as ShimAnswer;
    const reply = waiting.get(a?.id);
    if (!reply) return;
    waiting.delete(a.id);
    if ("body" in a && a.body instanceof ArrayBuffer) reply.postMessage(a, [a.body]);
    else reply.postMessage(a);
    reply.close();
  };
  port.start();
  sw.addEventListener("message", (e: MessageEvent) => {
    const m = e.data as { type?: unknown; request?: unknown } | null;
    const reply = e.ports[0];
    if (!m || !reply) return;
    // Opened: this page serves (the service worker asks before it sends).
    if (m.type === "stitch-sw:probe") {
      reply.postMessage({ serving: true });
      reply.close();
      return;
    }
    if (m.type !== "stitch-sw:fetch") return;
    const r = checkRequest(m.request);
    if (typeof r === "string") {
      reply.postMessage({ id: 0, error: r });
      return;
    }
    // Renumbered here: the port's ids are this page's.
    const id = next++;
    waiting.set(id, reply);
    const transfer: Transferable[] = r.body ? [r.body] : [];
    port.postMessage({ ...r, id }, transfer);
  });
  sw.startMessages();
  try {
    await sw.register(SHIM_SW, { scope: "/" });
    await sw.ready;
  } catch (e) {
    return fail(`${NO_WORKER} (${(e as Error).message})`, parent);
  }
  const frame = document.createElement("iframe");
  frame.title = "app";
  frame.style.border = "0";
  frame.style.display = "block";
  frame.style.width = "100%";
  frame.style.height = "100vh";
  frame.setAttribute("allow", "fullscreen; clipboard-write");
  // The app's height, from its bridge, to the client's page.
  window.addEventListener("message", (e: MessageEvent) => {
    const d = e.data as { type?: unknown; height?: unknown } | null;
    if (e.source !== frame.contentWindow || e.origin !== location.origin) return;
    if (!d || d.type !== "stitch:resize" || typeof d.height !== "number" || !Number.isFinite(d.height)) return;
    window.parent.postMessage({ type: "stitch-shim:resize", height: d.height }, parent);
  });
  frame.src = entry;
  document.body.appendChild(frame);
}

if (document.body) start();
else document.addEventListener("DOMContentLoaded", start);
