import { format } from "./money";

export const tip = (cents: number) => format(cents / 100, "EUR");
