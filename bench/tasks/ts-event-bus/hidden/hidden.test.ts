import { expect, test } from "bun:test";
import { EventBus } from "./bus";

type E = { ping: { n: number }; pong: { s: string } };

test("on returns an unsubscribe function", () => {
  const bus = new EventBus<E>();
  const seen: number[] = [];
  const off = bus.on("ping", (p) => seen.push(p.n));
  bus.emit("ping", { n: 1 });
  off();
  bus.emit("ping", { n: 2 });
  off();
  expect(seen).toEqual([1]);
});

test("once fires a single time", () => {
  const bus = new EventBus<E>();
  const seen: number[] = [];
  bus.once("ping", (p) => seen.push(p.n));
  bus.emit("ping", { n: 1 });
  bus.emit("ping", { n: 2 });
  expect(seen).toEqual([1]);
});

test("once can be cancelled before it fires", () => {
  const bus = new EventBus<E>();
  const seen: number[] = [];
  const off = bus.once("ping", (p) => seen.push(p.n));
  off();
  bus.emit("ping", { n: 1 });
  expect(seen).toEqual([]);
});

test("once does not fire twice when its handler emits the same event", () => {
  const bus = new EventBus<E>();
  let calls = 0;
  bus.once("ping", () => {
    calls++;
    bus.emit("ping", { n: 2 });
  });
  bus.emit("ping", { n: 1 });
  expect(calls).toBe(1);
});

test("a handler removing itself does not skip the next one", () => {
  const bus = new EventBus<E>();
  const seen: string[] = [];
  const off = bus.on("ping", () => {
    seen.push("a");
    off();
  });
  bus.on("ping", () => seen.push("b"));
  bus.emit("ping", { n: 1 });
  bus.emit("ping", { n: 1 });
  expect(seen).toEqual(["a", "b", "b"]);
});

test("a handler added during emit waits for the next emit", () => {
  const bus = new EventBus<E>();
  const seen: string[] = [];
  bus.on("ping", () => {
    seen.push("first");
    bus.on("ping", () => seen.push("late"));
  });
  bus.emit("ping", { n: 1 });
  expect(seen).toEqual(["first"]);
});

test("events are independent and emitting with no handlers is fine", () => {
  const bus = new EventBus<E>();
  const seen: string[] = [];
  bus.on("pong", (p) => seen.push(p.s));
  bus.emit("ping", { n: 1 });
  bus.emit("pong", { s: "x" });
  expect(seen).toEqual(["x"]);
});
