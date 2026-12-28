import { render } from "preact";
import "./style.css";
import "./home/overview.css";
import { App } from "./app";
import { WsConn, type Api, type Sock } from "./conn";
import { MockConn } from "./mock";
import { applyRoute, current, init, select } from "./store";
import { openNewRoom } from "./room/state";
import { start } from "./nav";
import { peek } from "./sidebar/Sidebar";
import { GatewayLogin } from "./GatewayLogin";
import type { RelayTransport, RelaySession } from "./relay";
import { revokeBlobUrls, useRelayBlobs } from "./transcript/blob";
import { useRelayApps } from "./transcript/GatewayApp";

import { loadSession, remoteSession, setGatewaySignOut, where } from "./remote";

const q = new URLSearchParams(location.search);
const root = document.getElementById("app")!;

function boot(api: Api) {
  init(api);
  render(<App />, root);
  start(applyRoute);
  // `?mock&open=<thread>` opens a thread of the mock (screenshots; `&unfold` unfolds its digest).
  const open = q.get("open");
  if (open && q.has("mock")) setTimeout(() => void select(open), 300);
  if (open && q.has("top")) setTimeout(() => { const t = document.querySelector(".transcript"); if (t) t.scrollTop = 0; }, 1500);
  const hover = q.get("hover");
  if (hover && q.has("mock")) setTimeout(() => peek(hover), 800);
  // `?mock&newroom` opens the New Room dialog (with `open=<thread>`: "Pull in model…" on it), for screenshots.
  if (q.has("mock") && q.has("newroom"))
    setTimeout(() => openNewRoom(open ? { from: { id: open, title: current.value?.title ?? open } } : {}), 900);
}

/** A page a web gateway serves (design §2.24, "Through a web gateway"): the QR
 * screen until a node signs it in, then the client over the relay. When the
 * relay ends (signed out, revoked, expired, a frame that does not open), what
 * the page kept goes and it starts over at a new code. */
function gateway(notice?: string) {
  const signedIn = (t: RelayTransport, _node: string, session: RelaySession) => {
    remoteSession.value = { remote: true, ...session };
    useRelayBlobs(t);
    useRelayApps((app, r) => t.appFetch(app, r));
    setGatewaySignOut(() => t.logout());
    t.onPhase = (p) => {
      if (p.kind !== "ended") return;
      useRelayBlobs(null);
      useRelayApps(null);
      revokeBlobUrls();
      setGatewaySignOut(null);
      try { localStorage.clear(); } catch { /* none */ }
      try { sessionStorage.clear(); } catch { /* none */ }
      // The client's state is the page's: a fresh page, at a new code.
      location.replace(location.pathname + "#signed-out");
      location.reload();
    };
    boot(new WsConn(() => t.socket() as Sock, false));
  };
  render(<GatewayLogin onSignedIn={signedIn} notice={notice} />, root);
}

if (q.has("mock")) {
  where.value = "local";
  boot(new MockConn());
} else {
  void loadSession().then(() => {
    if (where.peek() === "gateway") {
      const out = location.hash === "#signed-out";
      if (out) history.replaceState(null, "", location.pathname + location.search);
      gateway(out ? "Signed out. Scan a new code to sign in again." : undefined);
    } else boot(new WsConn());
  });
}
