// The files of one `bun test` run share the client's modules, in an order
// that differs between machines: a test that drives the store through
// `S.init` puts back what it changed.
import type { Signal } from "@preact/signals";
import * as Home from "../src/home/source";
import * as Live from "../src/home/state";
import * as Nav from "../src/nav";
import * as S from "../src/store";

/** Call before `S.init` (which reads the live sections at once); await what
 * it returns in `finally`. */
export function keepStore(): () => Promise<void> {
  const signals = [
    // `attention` first: its node says whose thread each row is.
    Live.attention, Live.jobs, Live.schedules, Live.loose, Live.checking,
    S.selected, S.lastOpen, S.entries, S.transcriptWindow, S.forkedFrom, S.latest, S.room, S.speaking,
    S.turn, S.turnStatus, S.connState, S.threads, S.extra, S.placeCounts, S.apps, S.error, S.nav,
    Home.homeView, Nav.route, Nav.depth,
  ] as Signal<unknown>[];
  const were = signals.map((s) => s.peek());
  const liveError = Live.liveError.peek();
  const source = Home.src;
  return async () => {
    // What the test left pending (a reload after 300 ms, a list read) first.
    await Bun.sleep(600);
    // Showing the home view again reads the live sections: from nowhere.
    Home.setSource({ live: async () => null as never, looseEnds: async () => {} });
    signals.forEach((s, i) => (s.value = were[i]));
    await Bun.sleep(0);
    Live.liveError.value = liveError;
    Home.setSource(source);
  };
}
