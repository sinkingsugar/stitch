import { describe, expect, test } from "bun:test";
import { parseDesktopHandoff } from "../src/screen/state";

describe("parseDesktopHandoff", () => {
  test("extracts node, handoff id and target with colons", () => {
    const text =
      "Your turn on desktop (`window:0x1234` — Launcher): log in. [desktop-handoff:desktop:dh-7:window:0x1234]";
    expect(parseDesktopHandoff(text)).toEqual({
      node: "desktop",
      handoff: "dh-7",
      target: "window:0x1234",
    });
  });

  test("returns null for ordinary approvals", () => {
    expect(parseDesktopHandoff("git push origin main")).toBeNull();
    expect(parseDesktopHandoff(null)).toBeNull();
  });
});
