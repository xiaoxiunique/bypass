import { expect, test } from "bun:test";
import { EventBus } from "./bus";
import { Cart } from "./cart";
import { notifications } from "./notify";

test("cart events reach notifications", () => {
  const bus = new EventBus();
  const log = notifications(bus);
  const cart = new Cart(bus);
  cart.add("apple", 2);
  cart.remove("apple");
  cart.clear();
  expect(log).toEqual(["added 2 x apple", "removed apple", "cleared"]);
  expect(cart.count()).toBe(0);
});
