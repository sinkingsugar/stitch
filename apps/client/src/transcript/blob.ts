// Images: the node serves them to this origin alone at `/_stitch/blob/<hash>`
// (apps/blob.rs) and takes pasted ones at `POST /_stitch/blob`. Through a web
// gateway (`relay.ts`) there is no such address: blobs come and go over the
// relay's channel, shown from object URLs this page keeps (and revokes when it
// ends).
import { signal } from "@preact/signals";
import type { FileRef, ImageRef } from "../payload";
import { MAX_RELAY_FILE, safeMime } from "../relay";

/** Stand-ins for `?mock`: hash -> URL. */
export const mockBlobs = new Map<string, string>();

/** The relay's blob calls, while this page is signed in through a gateway. */
export interface RelayBlobs {
  blobGet(hash: string): Promise<Blob>;
  blobPut(name: string | null, bytes: Uint8Array): Promise<{ hash: string; type: string; bytes: number }>;
}
let relay: RelayBlobs | null = null;
/** Object URLs of blobs read through the relay: a signal, so what shows one draws again when it comes. */
const relayUrls = signal<ReadonlyMap<string, string>>(new Map());
const loading = new Set<string>();
/** Every object URL this page made, revoked when it signs out. */
const made = new Set<string>();
/** What an image shows while it loads through the relay: a transparent pixel. */
const PIXEL = "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";

/** Blobs go through the gateway's relay from now on (null: back to the node's address). */
export function useRelayBlobs(r: RelayBlobs | null) {
  relay = r;
}

export function objectUrl(b: Blob): string {
  const u = URL.createObjectURL(b);
  made.add(u);
  return u;
}

/** Revokes every object URL this page made (signing out, a relay that ended). */
export function revokeBlobUrls() {
  for (const u of made) URL.revokeObjectURL(u);
  made.clear();
  loading.clear();
  relayUrls.value = new Map();
}

function remember(hash: string, url: string) {
  const m = new Map(relayUrls.peek());
  m.set(hash, url);
  relayUrls.value = m;
}

function load(hash: string) {
  if (!relay || loading.has(hash)) return;
  loading.add(hash);
  relay.blobGet(hash).then(
    (b) => remember(hash, objectUrl(b)),
    () => loading.delete(hash),
  );
}

export const blobUrl = (hash: string) => {
  const m = mockBlobs.get(hash);
  if (m) return m;
  if (relay) {
    const u = relayUrls.value.get(hash);
    if (u) return u;
    load(hash);
    return PIXEL;
  }
  return `/_stitch/blob/${hash}`;
};

/** A file staged in the composer (an image has a preview). */
export interface Staged extends ImageRef {
  /** Where to show it while composing (images). */
  preview: string | null;
  bytes: number;
}

export const isImage = (type: string) => type.startsWith("image/");

/** A blob's download address, named. */
export const fileUrl = (f: { hash: string; name: string | null }) =>
  relay ? "#" : blobUrl(f.hash) + (mockBlobs.has(f.hash) ? "" : "?name=" + encodeURIComponent(f.name ?? "file"));

/** Whether files are downloaded through the relay (a click, not a link). */
export const viaRelay = () => relay !== null;

/** Downloads a file through the relay, under its name. */
export async function downloadFile(f: FileRef): Promise<void> {
  if (!relay) return;
  const b = await relay.blobGet(f.hash);
  const u = objectUrl(new Blob([b], { type: "application/octet-stream" }));
  const a = document.createElement("a");
  a.href = u;
  a.download = f.name ?? "file";
  document.body.appendChild(a);
  a.click();
  a.remove();
}

/** What `Request::Chat` takes for a staged file: the hash, with its name. */
export const attachmentArg = (s: { hash: string; name: string | null }) =>
  s.hash + (s.name ? "#" + encodeURIComponent(s.name) : "");

export const sizeText = (n: number) =>
  n < 1024 ? `${n} B` : n < 1 << 20 ? `${(n / 1024).toFixed(0)} KB` : `${(n / (1 << 20)).toFixed(1)} MB`;

export const MAX_FILE = 50 << 20;
export { MAX_RELAY_FILE };

/** Stores a file the user pasted, dropped or picked; the node names it by hash,
 * which `Request::Chat` takes as an attachment (with its name). */
export async function upload(file: Blob, name: string | null): Promise<Staged> {
  if (file.size > MAX_FILE) throw new Error(`${name ?? "file"}: more than 50 MB`);
  const mock = new URLSearchParams(location.search).has("mock");
  if (mock) {
    const preview = URL.createObjectURL(file);
    const hash = "blake3:mock-" + Math.random().toString(16).slice(2);
    mockBlobs.set(hash, preview);
    const type = file.type || "application/octet-stream";
    return { hash, type, name, preview: isImage(type) ? preview : null, bytes: file.size };
  }
  if (relay) {
    if (file.size > MAX_RELAY_FILE) throw new Error(`${name ?? "file"}: more than 14 MB through the gateway`);
    const j = await relay.blobPut(name, new Uint8Array(await file.arrayBuffer()));
    // A preview only of what the node found to be a raster image, typed as
    // the node said (never the browser's `File.type`); anything else has
    // none, and is only ever a download.
    let preview: string | null = null;
    const mime = safeMime(j.type);
    if (mime !== "application/octet-stream") {
      preview = objectUrl(new Blob([file], { type: mime }));
      remember(j.hash, preview);
    }
    return { hash: j.hash, type: j.type, name, preview, bytes: j.bytes };
  }
  const r = await fetch("/_stitch/blob?name=" + encodeURIComponent(name ?? "file"), { method: "POST", body: file, credentials: "same-origin" });
  if (!r.ok) throw new Error(`${name ?? "file"} not taken: ${await r.text()}`);
  const j = (await r.json()) as { hash: string; type: string; bytes: number };
  return { hash: j.hash, type: j.type, name, preview: isImage(j.type) ? URL.createObjectURL(file) : null, bytes: j.bytes };
}
