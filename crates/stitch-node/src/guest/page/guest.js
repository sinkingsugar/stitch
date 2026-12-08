// The Linux guest's page (design §2.32), served by the node on its loopback
// bridge and loaded in a hidden web view the host app lends. It is kept
// dumb: it boots unkernel's kernel as the node says and relays, over one
// WebSocket, the node's requests (boot, mount, spawn, exec, a pty's input,
// size, signals, close) and the guest's side (a pty's output and end, the
// work folder's file operations, which the node answers). The guest's
// network is a Wisp connection of its own to the node (`wisp`).
//
// Frames: JSON text, and binary for a pty's bytes: [kind u8][pty u32 LE]
// [data], kind 1 output (page to node), 2 input (node to page).

import { checkSupport, createKernel, resetDataDisk } from "./sdk/web.mjs";

const base = new URL(".", location.href);
const wsBase = base.href.replace(/^http/, "ws");
const ws = new WebSocket(wsBase + "ws");
ws.binaryType = "arraybuffer";

let vm = null;
const ptys = new Map();
const pending = new Map();
let nextRid = 1;
// The kernel's console, kept for a boot that fails.
let consoleTail = "";
const dec = new TextDecoder();
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// The data disk (OPFS, this origin's: the node serves each guest from a
// port of its own), made again from the template first when asked; the
// worker of a page closed just before may still hold it a moment.
async function dataDisk(d) {
  if (!d) return [];
  try {
    await navigator.storage?.persist?.();
  } catch {}
  if (d.reset) {
    for (let i = 0; ; i++) {
      try {
        await resetDataDisk({ backend: "opfs" });
        break;
      } catch (e) {
        if (i >= 40) throw new Error(`resetting the data disk: ${e?.message ?? e}`);
        await sleep(250);
      }
    }
  }
  return [{ kind: "data", template: "bundled", backend: "opfs", size: d.size }];
}

const send = (o) => {
  if (ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(o));
};
const say = (msg) => send({ t: "log", msg: String(msg) });
addEventListener("error", (e) => say(`page error: ${e.message}`));
addEventListener("unhandledrejection", (e) => say(`page rejection: ${e.reason?.stack ?? e.reason}`));

const b64enc = (u8) => {
  let s = "";
  for (let i = 0; i < u8.length; i += 0x8000) s += String.fromCharCode.apply(null, u8.subarray(i, i + 0x8000));
  return btoa(s);
};
const b64dec = (s) => Uint8Array.from(atob(s), (c) => c.charCodeAt(0));

function frame(kind, id, data) {
  const b = new Uint8Array(5 + data.length);
  b[0] = kind;
  new DataView(b.buffer).setUint32(1, id, true);
  b.set(data, 5);
  return b;
}

// The work folder's file system, answered by the node.
function call(m, op, args) {
  const rid = nextRid++;
  return new Promise((resolve, reject) => {
    pending.set(rid, { resolve, reject });
    send({ t: "fs", rid, m, op, ...args });
  });
}
function fileOf(m, fh) {
  return {
    read: async (offset, length) => b64dec(await call(m, "read", { fh, offset, length })),
    write: (offset, data) => call(m, "write", { fh, offset, data: b64enc(data) }),
    getattr: () => call(m, "fgetattr", { fh }),
    setattr: (attr) => call(m, "fsetattr", { fh, attr }),
    fsync: () => call(m, "fsync", { fh }),
    close: () => call(m, "close", { fh }),
  };
}
function fsOf(m) {
  return {
    getattr: (path) => call(m, "getattr", { path }),
    readdir: (path) => call(m, "readdir", { path }),
    open: async (path, flags) => fileOf(m, (await call(m, "open", { path, ...flags })).fh),
    create: async (path, mode) => fileOf(m, (await call(m, "create", { path, mode })).fh),
    mkdir: (path, mode) => call(m, "mkdir", { path, mode }),
    symlink: (path, target) => call(m, "symlink", { path, target }),
    readlink: (path) => call(m, "readlink", { path }),
    remove: (path, dir) => call(m, "remove", { path, dir }),
    rename: (from, to) => call(m, "rename", { from, to }),
    link: (target, path) => call(m, "link", { target, path }),
    setattr: (path, attr) => call(m, "setattr", { path, attr }),
    statfs: () => call(m, "statfs", {}),
  };
}

async function pump(p, pty) {
  const reader = pty.output.getReader();
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      if (value?.length) ws.send(frame(1, p, value));
    }
  } catch (e) {
    say(`pty ${p}: ${e?.message ?? e}`);
  }
  let end;
  try {
    end = await pty.ended;
  } catch (e) {
    end = { type: "lost", error: String(e?.message ?? e) };
  }
  ptys.delete(p);
  send({ t: "end", p, end });
}

const handlers = {
  async boot(m) {
    const support = await checkSupport();
    if (!support.ok) throw new Error(`this web view cannot run the guest: ${support.problems.join("; ")}`);
    const t0 = performance.now();
    const disks = await dataDisk(m.disk);
    vm = await createKernel({
      disks,
      distro: { kind: "http", url: new URL("image.erofs", base).href, readOnly: true, prefetch: 0 },
      memoryMiB: m.memoryMiB,
      memoryFallbackMiB: [],
      jit: true,
      worker: true,
      // The SMP kernel's CPUs (docs/design.md §2.32): the SDK brings up as
      // many as the view can start threads for, and says why where it cannot.
      cpus: 4,
      net: m.net ? { kind: "net", backend: { kind: "wisp", servers: wsBase + "wisp" } } : undefined,
    });
    vm.onOutput?.((b) => {
      consoleTail = (consoleTail + dec.decode(b)).slice(-4000);
    });
    vm.exited.then((e) => send({ t: "exited", how: e, console: consoleTail }));
    // The first program: the guest's server answers.
    await vm.exec("true", []);
    const st = vm.stats?.();
    say(
      `cpus: ${st?.cpus ?? "?"}` +
        (st?.cpuLimit ? ` (asked for ${st.cpuLimit.requested}: ${st.cpuLimit.reason})` : ""),
    );
    return { ms: Math.round(performance.now() - t0), transport: vm.transport ?? null };
  },
  async mount(m) {
    await vm.mount(m.path, fsOf(m.m), { readOnly: !!m.readOnly });
    return null;
  },
  async spawn(m) {
    const pty = await vm.spawn(m.file, m.args, m.opts);
    ptys.set(m.p, pty);
    pump(m.p, pty);
    return { pid: pty.pid };
  },
  async exec(m) {
    const opts = { ...m.opts, encoding: "buffer" };
    if (m.input != null) opts.input = b64dec(m.input);
    const r = await vm.exec(m.file, m.args, opts);
    return { code: r.exitCode, signal: r.signal, stdout: b64enc(r.stdout), stderr: b64enc(r.stderr) };
  },
  resize(m) {
    ptys.get(m.p)?.resize(m.cols, m.rows);
  },
  kill(m) {
    ptys.get(m.p)?.kill(m.sig);
  },
  async close(m) {
    await ptys.get(m.p)?.close();
  },
  async stop() {
    try {
      await vm?.exec("poweroff", [], { user: "root", timeout: 2000 });
    } catch {}
    return null;
  },
};

ws.onopen = () => send({ t: "hello", agent: navigator.userAgent, isolated: globalThis.crossOriginIsolated === true });
ws.onclose = () => {
  // The node went away: nothing to relay for.
  for (const pty of ptys.values()) pty.close().catch(() => {});
};
ws.onmessage = async (e) => {
  if (typeof e.data !== "string") {
    const b = new Uint8Array(e.data);
    if (b[0] === 2) ptys.get(new DataView(e.data).getUint32(1, true))?.write(b.subarray(5));
    return;
  }
  const m = JSON.parse(e.data);
  if (m.t === "fsr") {
    const p = pending.get(m.rid);
    pending.delete(m.rid);
    if (!p) return;
    if (m.err) p.reject(Object.assign(new Error(m.err), { code: m.err }));
    else p.resolve(m.ok);
    return;
  }
  const h = handlers[m.t];
  if (!h) return say(`unknown request ${m.t}`);
  try {
    const ok = await h(m);
    if (m.rid != null) send({ t: "re", rid: m.rid, ok: ok ?? null });
  } catch (err) {
    const msg = err?.message ?? String(err);
    if (m.rid != null) send({ t: "re", rid: m.rid, err: m.t === "boot" && consoleTail ? `${msg}\n${consoleTail}` : msg });
    else say(`${m.t}: ${msg}`);
  }
};
