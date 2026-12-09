/** Every event in the app and its payload. */
export type AppEvents = {
  "item:added": { sku: string; qty: number };
  "item:removed": { sku: string };
  "cart:cleared": { at: number };
};
