export interface Money {
  amount: number;
  currency: string;
}

// Changed: callers used to pass (amount, currency).
export function format(m: Money, locale: string = "en-US"): string {
  return new Intl.NumberFormat(locale, { style: "currency", currency: m.currency }).format(m.amount);
}
