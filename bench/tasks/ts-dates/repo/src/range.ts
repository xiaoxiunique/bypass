/** Every calendar day from `from` to `to`, inclusive, as YYYY-MM-DD (UTC). */
export function days(from: string, to: string): string[] {
  const out: string[] = [];
  const d = new Date(from + "T00:00:00Z");
  const end = new Date(to + "T00:00:00Z");
  while (d < end) {
    out.push(d.toISOString().slice(0, 10));
    d.setUTCDate(d.getUTCDate() + 1);
  }
  return out;
}

/** Whole weeks between two dates, rounded down. */
export function weeks(from: string, to: string): number {
  return Math.round(days(from, to).length / 7);
}
