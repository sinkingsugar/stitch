import { coalesced } from "../coalesce";

/** Separate queues: a slow encoder never stalls the next words request.
 * Generations matter even for A → B → A and for clearing the field. */
export function progressive<T>(fetch: (q: string, words: boolean) => Promise<T[]>,
  show: (hits: T[], pending: boolean, failed: boolean) => void, delay = 250) {
  let generation = 0, ready = -1, done = -1;
  let query = "";
  let timer: ReturnType<typeof setTimeout> | undefined;
  let current: T[] = [];
  const pass = (words: boolean) => coalesced(async () => {
    const id = generation;
    if (!query || done === id || (!words && ready !== id)) return;
    try {
      const hits = await fetch(query, words);
      if (id !== generation || done === id) return;
      if (!words) done = id;
      current = hits;
      show(hits, words, false);
    } catch {
      if (!words && id === generation) show(current, false, true);
    }
  });
  const words = pass(true), full = pass(false);
  function submit() {
    clearTimeout(timer);
    if (ready === generation) return;
    ready = generation;
    void full();
  }
  function input(value: string) {
    clearTimeout(timer);
    generation++;
    query = value.trim();
    current = [];
    show([], !!query, false);
    if (!query) return;
    void words();
    timer = setTimeout(submit, delay);
  }
  return { input, submit };
}
