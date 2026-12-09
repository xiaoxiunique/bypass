type Handler = (payload: any) => void;

/** Publish/subscribe between parts of the app. */
export class EventBus {
  private handlers: Record<string, Handler[]> = {};

  on(event: string, handler: Handler) {
    (this.handlers[event] ??= []).push(handler);
  }

  off(event: string, handler: Handler) {
    this.handlers[event] = (this.handlers[event] ?? []).filter((h) => h !== handler);
  }

  emit(event: string, payload?: any) {
    for (const h of this.handlers[event] ?? []) h(payload);
  }
}
