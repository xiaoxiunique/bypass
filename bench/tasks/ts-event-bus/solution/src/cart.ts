import { EventBus } from "./bus";
import type { AppEvents } from "./events";

export class Cart {
  private items = new Map<string, number>();

  constructor(private bus: EventBus<AppEvents>) {}

  add(sku: string, qty = 1) {
    this.items.set(sku, (this.items.get(sku) ?? 0) + qty);
    this.bus.emit("item:added", { sku, qty });
  }

  remove(sku: string) {
    if (this.items.delete(sku)) this.bus.emit("item:removed", { sku });
  }

  clear() {
    this.items.clear();
    this.bus.emit("cart:cleared", { at: Date.now() });
  }

  count() {
    let n = 0;
    for (const q of this.items.values()) n += q;
    return n;
  }
}
