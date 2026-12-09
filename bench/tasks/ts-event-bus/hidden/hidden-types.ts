import { EventBus } from "./bus";
import { Cart } from "./cart";
import type { AppEvents } from "./events";

const bus = new EventBus<AppEvents>();
// @ts-expect-error unknown event
bus.emit("item:moved", { sku: "a" });
// @ts-expect-error payload is missing qty
bus.emit("item:added", { sku: "a" });
bus.emit("item:added", { sku: "a", qty: 1 });
const off: () => void = bus.on("item:added", (p) => {
  const n: number = p.qty;
  void n;
});
off();
// @ts-expect-error item:removed carries no qty
bus.on("item:removed", (p) => p.qty);
bus.once("cart:cleared", (p) => {
  const t: number = p.at;
  void t;
});
new Cart(bus);

type Custom = { ping: { n: number } };
const other = new EventBus<Custom>();
// @ts-expect-error n is a number
other.emit("ping", { n: "1" });
export {};
