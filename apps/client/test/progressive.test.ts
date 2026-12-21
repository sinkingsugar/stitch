import { expect, test } from "bun:test";
import { progressive } from "../src/actions/progressive";

const tick = () => new Promise(resolve => setTimeout(resolve, 0));

test("search coalesces separately, ignores stale replies and never downgrades full hits", async () => {
  const requests: string[] = [];
  const finish: Array<(hits: string[]) => void> = [];
  let visible: string[] = [];
  const search = progressive<string>((q, words) => new Promise(resolve => {
    requests.push(`${q}:${words}`);
    finish.push(resolve);
  }), hits => { visible = hits; }, 5000);
  search.input("one"); search.submit();
  search.input("two"); search.input("three"); search.submit();
  finish[0](["old"]);
  await tick();
  expect(visible).toEqual([]);
  expect(requests).toEqual(["one:true", "one:false", "three:true"]);
  finish[1](["wrong"]);
  await tick();
  expect(visible).toEqual([]);
  finish[3](["full"]);
  await tick();
  finish[2](["late words"]);
  await tick();
  expect(visible).toEqual(["full"]);
  search.input("next"); search.input("");
  finish[4](["cleared"]);
  await tick();
  expect(visible).toEqual([]);
});
