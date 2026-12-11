// An app shown through a web gateway (design §2.24, "Apps through a web
// gateway"): framed from the gateway's app origin (`appshim/`), its requests
// answered over the relay for this one version. The app's code never runs on
// this page's origin; the frame gets a port that reaches its own app alone.
import { useEffect, useRef, useState } from "preact/hooks";
import { type AppFetcher, SHIM_PAGE, SHIM_V, servePort, shimMessage } from "../appshim/protocol";

let fetcher: AppFetcher | null = null;
/** The relay's `app_fetch`, while this page is signed in through a gateway (null: none). */
export function useRelayApps(f: AppFetcher | null) {
  fetcher = f;
}

export function GatewayAppFrame({ manifest, name, origin }: { manifest: string; name: string | null; origin: string }) {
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
        <button onClick={() => setTall(!tall)}>{tall ? "Smaller" : "Taller"}</button>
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
          style={{ height: fit !== null && !tall ? `${fit}px` : tall ? "760px" : "380px" }}
          sandbox="allow-scripts allow-same-origin allow-forms allow-popups allow-downloads allow-modals"
          referrerpolicy="no-referrer"
          loading="lazy"
        />
      )}
    </div>
  );
}
