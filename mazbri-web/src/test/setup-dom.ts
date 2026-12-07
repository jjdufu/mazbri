import { Window } from "happy-dom";

// Ensure React 19 act() is enabled in node:test + happy-dom runs.
(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

// Replace Node's ref'd BroadcastChannel with an in-memory channel so importing
// stores (e.g. lockscreen.ts) never keeps node:test worker processes open.
const broadcastChannels = new Map<string, Set<InMemoryBroadcastChannel>>();

class InMemoryBroadcastChannel {
  readonly name: string;
  onmessage: ((event: MessageEvent) => void) | null = null;
  private closed = false;

  constructor(name: string) {
    this.name = name;
    let peers = broadcastChannels.get(name);
    if (!peers) {
      peers = new Set();
      broadcastChannels.set(name, peers);
    }
    peers.add(this);
  }

  postMessage(data: unknown): void {
    if (this.closed) return;
    const peers = broadcastChannels.get(this.name);
    if (!peers) return;
    for (const peer of peers) {
      if (peer !== this && !peer.closed && peer.onmessage) {
        peer.onmessage({ data } as MessageEvent);
      }
    }
  }

  close(): void {
    this.closed = true;
    broadcastChannels.get(this.name)?.delete(this);
  }
}

Object.defineProperty(globalThis, "BroadcastChannel", {
  configurable: true,
  writable: true,
  value: InMemoryBroadcastChannel,
});

if (typeof globalThis.window === "undefined") {
  const happyWindow = new Window({ url: "http://localhost:5173/" });

  const defineGlobal = (key: string, value: unknown): void => {
    if (value === undefined) return;
    Object.defineProperty(globalThis, key, {
      configurable: true,
      writable: true,
      value,
    });
  };

  defineGlobal("window", happyWindow);
  defineGlobal("self", happyWindow);
  defineGlobal("document", happyWindow.document);
  defineGlobal("navigator", happyWindow.navigator);
  defineGlobal("location", happyWindow.location);
  defineGlobal("history", happyWindow.history);
  defineGlobal("localStorage", happyWindow.localStorage);
  defineGlobal("sessionStorage", happyWindow.sessionStorage);
  defineGlobal("HTMLElement", happyWindow.HTMLElement);
  defineGlobal("SVGElement", happyWindow.SVGElement);
  defineGlobal("Element", happyWindow.Element);
  defineGlobal("Node", happyWindow.Node);
  defineGlobal("Event", happyWindow.Event);
  defineGlobal("CustomEvent", happyWindow.CustomEvent);
  defineGlobal("MouseEvent", happyWindow.MouseEvent);
  defineGlobal("KeyboardEvent", happyWindow.KeyboardEvent);
  defineGlobal("MutationObserver", happyWindow.MutationObserver);
  defineGlobal("getComputedStyle", happyWindow.getComputedStyle.bind(happyWindow));
  defineGlobal("requestAnimationFrame", (cb: FrameRequestCallback) =>
    setTimeout(() => cb(Date.now()), 0),
  );
  defineGlobal("cancelAnimationFrame", (id: ReturnType<typeof setTimeout>) =>
    clearTimeout(id),
  );

  if (typeof globalThis.ResizeObserver === "undefined") {
    class MockResizeObserver {
      observe(): void {}
      unobserve(): void {}
      disconnect(): void {}
    }
    defineGlobal("ResizeObserver", MockResizeObserver);
  }
}
