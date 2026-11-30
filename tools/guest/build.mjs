// Builds the Linux guest's plugin files (docs/design.md §2.32): the
// unkernel SDK of the pinned version, from the npm registry's tarball, and
// the tool image: unkernel's own Alpine image with the tools agents use
// added, packed as an erofs image with unkernel's distro header.
//
//   node tools/guest/build.mjs [--out DIR]       (`just guest-assets`)
//
// The guest that builds the image is booted here, in Node (24 or newer:
// JSPI), with the host's network for `apk`. What it writes:
//
//   DIR/sdk/...            the SDK's browser files (dist/, as the tarball has them)
//   DIR/<image>.erofs      the tool image, and <image>.erofs.gz, as published
//   DIR/manifest.json      versions, sizes and hashes (what the plugin
//                          manifest, crates/stitch-node/src/guest/plugin.toml,
//                          pins once the image is published)
//
// The tarball and Alpine's base image are checked against their hashes;
// the packages are Alpine's current ones for the release the base image is,
// so two builds a month apart differ (the manifest says which one was
// published).

import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import zlib from "node:zlib";
import { pathToFileURL } from "node:url";

const SDK_VERSION = "0.3.0-261129-61519ce";
const SDK_SHA256 = "bc59260593b515412e072c9184256b758416d46c17f18609c5090019e2349f5c";
// The tool image's own revision: bumped when the package set changes.
const TOOLS_REVISION = 2;
const PACKAGES = [
  "bash", "coreutils", "findutils", "grep", "sed", "gawk", "diffutils",
  "git", "jq", "python3", "ripgrep", "sqlite", "curl", "ca-certificates",
  "patch", "tar", "unzip", "zip", "xz", "file", "less", "tree", "make",
  "setpriv",
  "openssh-client", "rsync", "wget", "openssl", "bind-tools", "netcat-openbsd",
  "iproute2", "procps-ng", "htop", "bc", "vim", "nano", "fd", "yq-go",
  "py3-pip", "nodejs", "npm",
];

const args = process.argv.slice(2);
const flag = (n, d) => {
  const i = args.indexOf(n);
  return i >= 0 ? args[i + 1] : d;
};
const out = path.resolve(flag("--out", path.join(os.homedir(), ".cache/stitch/guest")));
fs.mkdirSync(out, { recursive: true });

const sha256 = (b) => createHash("sha256").update(b).digest("hex");
const log = (...a) => console.log("[guest-assets]", ...a);

// 1. The SDK, from the registry's tarball, checked.
const tgzUrl = `https://registry.npmjs.org/unkernel/-/unkernel-${SDK_VERSION}.tgz`;
const tgzPath = path.join(out, `unkernel-${SDK_VERSION}.tgz`);
if (!fs.existsSync(tgzPath) || sha256(fs.readFileSync(tgzPath)) !== SDK_SHA256) {
  log("fetching", tgzUrl);
  const r = await fetch(tgzUrl);
  if (!r.ok) throw new Error(`${tgzUrl}: HTTP ${r.status}`);
  const b = Buffer.from(await r.arrayBuffer());
  if (sha256(b) !== SDK_SHA256) throw new Error(`${tgzUrl}: sha256 ${sha256(b)}, pinned ${SDK_SHA256}`);
  fs.writeFileSync(tgzPath, b);
}
const pkg = path.join(out, "package");
fs.rmSync(pkg, { recursive: true, force: true });
execFileSync("tar", ["xzf", tgzPath, "-C", out]);
fs.rmSync(path.join(out, "sdk"), { recursive: true, force: true });
fs.cpSync(path.join(pkg, "dist"), path.join(out, "sdk"), { recursive: true });

// 2. The tool image, built in a guest booted from the stock Alpine image.
const sdk = await import(pathToFileURL(path.join(pkg, "dist/node.mjs")).href);
const distro = await sdk.fetchDistro("alpine");
const stage = fs.mkdtempSync(path.join(out, "stage-"));
log("booting a builder guest on", distro);
const vm = await sdk.createKernel({
  distro,
  memoryMiB: 2048,
  net: sdk.directBackend(),
});
const run = async (script, what) => {
  const t0 = Date.now();
  const r = await vm.exec("sh", ["-c", `set -e\n${script}`], { user: "root" });
  if (r.exitCode !== 0) {
    throw new Error(`${what}: exit ${r.exitCode}\n${r.stdout}\n${r.stderr}`);
  }
  log(what, `(${((Date.now() - t0) / 1000).toFixed(1)} s)`);
  return r.stdout;
};
try {
  await vm.mount("/out", sdk.nodeFs(stage));
  const release = (await run("cat /etc/alpine-release", "release")).trim();
  const [major, minor] = release.split(".");
  const imageId = `alpine-${release}-stitch-tools${TOOLS_REVISION}`;
  await run(
    `grep -q community /etc/apk/repositories || echo https://dl-cdn.alpinelinux.org/alpine/v${major}.${minor}/community >> /etc/apk/repositories
apk add --no-cache -q ${PACKAGES.join(" ")}
printf '%s\\n' ${imageId} > /usr/lib/kw-image
rm -rf /var/cache/apk/* /root/.cache /tmp/*`,
    "packages",
  );
  // mkfs.erofs in a root of its own, so the image does not carry it.
  await run(
    `apk add -q --no-cache --root /run/mk --initdb --keys-dir /etc/apk/keys --repositories-file /etc/apk/repositories erofs-utils
mkdir -p /run/root
mount -t overlay overlay -o ro,lowerdir=/run/kw-lower/kw/tmp/upper:/run/kw-lower/kw/distro /run/root
/run/mk/lib/ld-musl-aarch64.so.1 --library-path /run/mk/usr/lib:/run/mk/lib /run/mk/usr/bin/mkfs.erofs \\
  -L kwroot -T 0 -U 6b77726f-6f74-4000-8000-737469746368 /out/image.erofs /run/root
umount /run/root`,
    "mkfs.erofs",
  );
  await vm.exec("poweroff", [], { user: "root" }).catch(() => {});

  // 3. unkernel's distro header in the image's first bytes (erofs leaves
  // its first 1024 unused): magic, version 1, its length, the image's
  // size, the prefetch (none: read lazily), the distro's name, the image id.
  const img = fs.readFileSync(path.join(stage, "image.erofs"));
  if (img.subarray(0, 136).some((b) => b !== 0)) throw new Error("the image's first bytes are not free");
  const h = Buffer.alloc(136);
  h.write("KWDISTRO", 0, "latin1");
  h.writeUInt32LE(1, 8);
  h.writeUInt32LE(128, 12);
  h.writeBigUInt64LE(BigInt(img.length), 16);
  h.writeBigUInt64LE(0n, 24);
  h.write("alpine", 32, "latin1");
  h.write(imageId, 64, "latin1");
  h.copy(img, 0, 0, 128);
  const name = `${imageId}.erofs`;
  fs.writeFileSync(path.join(out, name), img);
  for (const f of fs.readdirSync(out)) {
    if ((f.endsWith(".erofs") || f.endsWith(".erofs.gz")) && f !== name && f !== `${name}.gz`) fs.rmSync(path.join(out, f));
  }
  // Published gzipped (an uncompressed erofs: Alpine's mkfs.erofs has no
  // zstd, and lz4 does not mount on unkernel's kernel); the node unpacks it.
  const gz = zlib.gzipSync(img, { level: 9 });
  fs.writeFileSync(path.join(out, `${name}.gz`), gz);
  const manifest = {
    sdk: { version: SDK_VERSION, url: tgzUrl, size: fs.statSync(tgzPath).size, sha256: SDK_SHA256 },
    image: {
      id: imageId,
      file: name,
      size: img.length,
      sha256: sha256(img),
      gz: { file: `${name}.gz`, size: gz.length, sha256: sha256(gz) },
      packages: PACKAGES,
    },
  };
  fs.writeFileSync(path.join(out, "manifest.json"), JSON.stringify(manifest, null, 2) + "\n");
  log("wrote", path.join(out, name), `${(img.length / 1048576).toFixed(1)} MiB`, manifest.image.sha256);
} finally {
  fs.rmSync(stage, { recursive: true, force: true });
  fs.rmSync(pkg, { recursive: true, force: true });
}
process.exit(0);
