import { format } from "./money";

export function line(label: string, cents: number): string {
  return `${label}: ${format(cents / 100, "USD")}`;
}

export function total(lines: number[]): string {
  const sum = lines.reduce((a, b) => a + b, 0);
  return "Total " + format(sum / 100, "USD", "en-US");
}
