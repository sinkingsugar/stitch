// An app shown through a web gateway (design §2.24, "Apps through a web
// gateway"): framed from the gateway's app origin (`appshim/`), its requests
// answered over the relay for this one version. The app's code never runs on
// this page's origin; the frame gets a port that reaches its own app alone.
import { signal } from "@preact/signals";
import { useEffect, useRef, useState } from "preact/hooks";
import { type AppFetcher, appOrigin, SHIM_PAGE, SHIM_V, servePort, shimMessage } from "../appshim/protocol";
import { gatewayApps } from "../remote";

let fetcher: AppFetcher | null = null;
/** The relay's `app_fetch`, while this page is signed in through a gateway (null: none). */
export function useRelayApps(f: AppFetcher | null) {
  fetcher = f;
}

/** A pinned app open over the page (through a gateway a tab of its own has no
 * relay to ask through, so it opens here): its version and name; null: none. */
export const pinnedApp = signal<{ manifest: string; name: string } | null>(null);

/** The pinned app `pinnedApp` names, over the whole page, with a Close button. */
export function PinnedAppOverlay() {
  const p = pinnedApp.value;
  useEffect(() => {
    if (!p) return;
    const k = (e: KeyboardEvent) => e.key === "Escape" && (pinnedApp.value = null);
    addEventListener("keydown", k);
    return () => removeEventListener("keydown", k);
  }, [p]);
  if (!p) return null;
  const origin = appOrigin(gatewayApps.value, p.manifest, location.host);
  return (
    <div class="appoverlay" role="dialog" aria-label={p.name}>
      {origin ? (
        <GatewayAppFrame key={p.manifest} manifest={p.manifest} name={p.name} origin={origin} full onClose={() => (pinnedApp.value = null)} />
      ) : (
        <div class="appframe">
          <div class="apphead">
            <span class="appname">▣ {p.name}</span>
            <span class="grow" />
            <button onClick={() => (pinnedApp.value = null)}>Close</button>
          </div>
          <div class="appwait remote-app">Apps are available on the local client or mobile app.</div>
        </div>
      )}
    </div>
  );
}

export function GatewayAppFrame({
  manifest,
  name,
  origin,
  full,
  onClose,
}: {
  manifest: string;
  name: string | null;
  origin: string;
  /** Filling its container (the pinned overlay), not sized by the app. */
  full?: boolean;
  onClose?: () => void;
}) {
  const frame = useRef<HTMLIFrameElement>(null);
  const [tall, setTall] = useState(false);
  const [fit, setFit] = useState<number | null>(null);
  const [failed, setFailed] = useState<string | null>(null);
  useEffect(() => {
    let close: (() => void) | null = null;
    const on = (e: MessageEvent) => {
      // Only this frame's window, on the origin it was given.
      if (e.source !== frame.current?.contentWindow || e.origin !== origin) return;
      const m = shimMessage(e.data);
      if (!m) return;
      if (m.type === "stitch-shim:ready") {
        if (!fetcher) return setFailed("not signed in");
        close?.();
        const ch = new MessageChannel();
        close = servePort(ch.port1, manifest, fetcher);
        frame.current.contentWindow!.postMessage({ type: "stitch-shim:open", v: SHIM_V, entry: "/" }, origin, [ch.port2]);
      } else if (m.type === "stitch-shim:resize") setFit(m.height);
      else setFailed(m.why);
    };
    window.addEventListener("message", on);
    return () => {
      window.removeEventListener("message", on);
      close?.();
    };
  }, [manifest, origin]);
  return (
    <div class="appframe">
      <div class="apphead">
        <span class="appname">▣ {name ?? "app"}</span>
        <span class="grow" />
        {!full && <button onClick={() => setTall(!tall)}>{tall ? "Smaller" : "Taller"}</button>}
        {onClose && <button onClick={onClose}>Close</button>}
      </div>
      {failed ? (
        <div class="appwait remote-app">{failed}</div>
      ) : (
        // The gateway's app origin, one per version: none of this page's
        // authority, a sandbox as on this machine (no top navigation).
        <iframe
          ref={frame}
          src={origin + SHIM_PAGE}
          title={name ?? "app"}
          style={full ? undefined : { height: fit !== null && !tall ? `${fit}px` : tall ? "760px" : "380px" }}
          sandbox="allow-scripts allow-same-origin allow-forms allow-popups allow-downloads allow-modals"
          referrerpolicy="no-referrer"
          loading={full ? "eager" : "lazy"}
        />
      )}
    </div>
  );
}
