// The sign-in screen of a page a web gateway serves (design §2.24, "Through a
// web gateway"): the relay's QR code on a white card, its countdown, what is
// happening, and Refresh when it expired or the connection ended. Signed in,
// the transport goes to the client (`main.tsx`).
import { useEffect, useRef, useState } from "preact/hooks";
import { RelayTransport, type RelayPhase, type RelaySession } from "./relay";

const fmt = (s: number) => `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;

export function GatewayLogin({ onSignedIn, notice }: { onSignedIn: (t: RelayTransport, node: string, session: RelaySession) => void; notice?: string }) {
  const [phase, setPhase] = useState<RelayPhase>({ kind: "starting" });
  const [left, setLeft] = useState(0);
  const [run, setRun] = useState(0);
  const current = useRef<RelayTransport | null>(null);

  useEffect(() => {
    const t = new RelayTransport();
    current.current = t;
    let handed = false;
    t.onPhase = (p) => {
      if (current.current !== t) return;
      if (p.kind === "open") {
        handed = true;
        onSignedIn(t, p.node, p.session);
        return;
      }
      setPhase(p);
    };
    void t.start().catch((e) => setPhase({ kind: "ended", why: `Sign-in is not available: ${(e as Error).message}` }));
    return () => {
      current.current = null;
      if (!handed) t.close();
    };
  }, [run]);

  useEffect(() => {
    if (phase.kind !== "waiting") return;
    const tick = () => setLeft(Math.max(0, Math.round((phase.expiresAt - Date.now()) / 1000)));
    tick();
    const i = setInterval(tick, 1000);
    return () => clearInterval(i);
  }, [phase]);

  const dim = phase.kind !== "waiting";
  const status =
    phase.kind === "starting"
      ? "Preparing a secure sign-in…"
      : phase.kind === "connecting"
        ? "Approved. Connecting securely to your node…"
        : phase.kind === "ended"
          ? phase.why
          : "";
  return (
    <main class="gw-login">
      <div class="gw-box">
        <h1>Stitch</h1>
        <p class="gw-host">{location.host}</p>
        <div
          class={dim ? "gw-card dim" : "gw-card"}
          dangerouslySetInnerHTML={{ __html: phase.kind === "waiting" ? phase.svg : "" }}
        />
        <p class="gw-hint">Scan with your phone's Camera or Stitch app to choose a node and sign in</p>
        <p class="gw-timer">{phase.kind === "waiting" ? `Expires in ${fmt(left)}` : ""}</p>
        <p class="gw-state" role="status">
          {notice && (phase.kind === "starting" || phase.kind === "waiting") ? notice : status}
        </p>
        <button type="button" onClick={() => setRun((n) => n + 1)} disabled={phase.kind === "connecting"}>
          Refresh
        </button>
        <p class="gw-note">
          End-to-end encrypted: the relay only forwards what your node and this page say to each other, and never sees it. This page's code comes from {location.host}, which
          you trust for it as for any site.
        </p>
      </div>
    </main>
  );
}
