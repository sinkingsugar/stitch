import { describe, expect, test } from "bun:test";
import { PACKS, languageChoices, resolveLanguage } from "../src/asr/catalog";
import { SpokenSplitter, guessSpeechLang, stripMarkdown, turnWaitMs } from "../src/asr/spoken";

describe("TinyASR catalog", () => {
  test("resolves BCP-47 locales and variants", () => {
    expect(resolveLanguage("en-US")).toEqual({ pack: PACKS[0]!, code: "en" });
    expect(resolveLanguage("it-IT")?.pack.file).toBe("en-es-it-pt.tzf");
    expect(resolveLanguage("it-IT")?.code).toBe("it");
    expect(resolveLanguage("ja-JP")?.pack.file).toBe("ja.tzf");
    expect(resolveLanguage("zh-TW")?.code).toBe("zh-Hant");
    expect(resolveLanguage("zh-CN")?.code).toBe("zh-Hans");
    expect(resolveLanguage("nb-NO")?.code).toBe("no-Bokmål");
    expect(resolveLanguage("xx-ZZ")).toBeNull();
  });

  test("languageChoices starts with Auto and includes core languages", () => {
    const choices = languageChoices();
    expect(choices[0]?.code).toBe("auto");
    const codes = new Set(choices.map((c) => c.code));
    expect(codes.has("en")).toBe(true);
    expect(codes.has("it")).toBe(true);
    expect(codes.has("ja")).toBe(true);
    expect(choices.length).toBeGreaterThan(50);
  });
});

describe("SpokenSplitter and turn-taking", () => {
  test("strips markdown and splits sentences incrementally", () => {
    expect(stripMarkdown("**Hello** `world` [link](https://example.com)!")).toBe("Hello world link!");
    const sp = new SpokenSplitter();
    const a = sp.feed("First sentence. Second ");
    expect(a).toEqual([{ kind: "sentence", text: "First sentence." }]);
    const b = sp.feed("sentence!\n```rust\nfn main() {}\n```\nDone.");
    expect(b).toEqual([
      { kind: "sentence", text: "Second sentence!" },
      { kind: "code" },
    ]);
    const c = sp.flush();
    expect(c).toEqual([{ kind: "sentence", text: "Done." }]);
  });

  test("guesses script language", () => {
    expect(guessSpeechLang("こんにちは世界", "en")).toBe("ja-JP");
    expect(guessSpeechLang("Ciao mondo", "it")).toBe("it");
    expect(guessSpeechLang("Привет", "ru")).toBe("ru-RU");
  });

  test("EOU probability shortens wait when finished and extends when mid-thought", () => {
    const finished = turnWaitMs({
      text: "Run the tests now.",
      unfinished: false,
      eouProb: 0.92,
      patience: "normal",
    });
    const midThought = turnWaitMs({
      text: "Run the tests",
      unfinished: true,
      eouProb: 0.18,
      patience: "normal",
    });
    expect(finished).toBeLessThan(1500);
    expect(midThought).toBeGreaterThan(3000);
  });
});
