import { readFileSync } from "node:fs";

import { expect, test } from "vitest";

import { areas, parts, verified } from "./facts";

const readme = readFileSync("../README.md", "utf8");

test("the coverage field matches the README", () => {
  expect(readme).toContain(`${verified} of the ${parts} parts of VS Code`);
  const counts = [...readme.matchAll(/^- .* · (\d+) verified, (\d+) with gaps/gm)]
    .map(([, done, open]) => [Number(done), Number(open)])
    .filter(([done, open]) => done + open > 0);
  expect(areas.map(([, done, open]) => [done, open])).toEqual(counts);
});
