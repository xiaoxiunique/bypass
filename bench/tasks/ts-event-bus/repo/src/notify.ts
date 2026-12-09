import { EventBus } from "./bus";

/** Human-readable log lines for cart activity. */
export function notifications(bus: EventBus): string[] {
  const log: string[] = [];
  bus.on("item:added", (p) => log.push(`added ${p.qty} x ${p.sku}`));
  bus.on("item:removed", (p) => log.push(`removed ${p.sku}`));
  bus.on("cart:cleared", () => log.push("cleared"));
  return log;
}
