import { expect, test } from "bun:test";
import { chunk, groupBy, countBy } from "./collections";

test("chunk", () => expect(chunk([1, 2, 3], 2)).toEqual([[1, 2], [3]]));

test("groupBy keeps order within groups and first-seen key order", () => {
  const g = groupBy(["apple", "avocado", "banana", "blueberry", "cherry"], (s) => s[0]);
  expect(Object.keys(g)).toEqual(["a", "b", "c"]);
  expect(g.b).toEqual(["banana", "blueberry"]);
});

test("countBy", () => {
  expect(countBy([1, 2, 3, 4, 5], (n) => (n % 2 ? "odd" : "even"))).toEqual({ odd: 3, even: 2 });
});
