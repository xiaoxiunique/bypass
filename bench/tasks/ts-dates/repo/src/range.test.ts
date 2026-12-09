import { expect, test } from "bun:test";
import { days, weeks } from "./range";

test("inclusive range", () => {
  expect(days("2026-02-27", "2026-03-02")).toEqual(["2026-02-27", "2026-02-28", "2026-03-01", "2026-03-02"]);
  expect(days("2026-05-01", "2026-05-01")).toEqual(["2026-05-01"]);
  expect(days("2026-05-02", "2026-05-01")).toEqual([]);
});

test("weeks round down", () => {
  expect(weeks("2026-01-01", "2026-01-13")).toBe(1);
  expect(weeks("2026-01-01", "2026-01-14")).toBe(2);
});
