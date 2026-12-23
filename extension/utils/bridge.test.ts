import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Bridge, explain, type AppEvent, type Port } from "./bridge";

/** A helper process that answers when told to. */
class FakePort implements Port {
  sent: any[] = [];
  dead = false;
  private hear: (m: any) => void = () => {};
  private closed: (p: any) => void = () => {};
  onMessage = { addListener: (f: (m: any) => void) => (this.hear = f) };
  onDisconnect = { addListener: (f: (p: any) => void) => (this.closed = f) };
  postMessage(m: any) {
    if (this.dead) throw new Error("Attempting to use a disconnected port object");
    this.sent.push(m);
  }
  say(m: any) {
    this.hear(m);
  }
  close() {
    this.dead = true;
    this.closed(this);
  }
  /** The messages after "subscribe". */
  get messages() {
    return this.sent.filter((m) => m.type !== "subscribe");
  }
}

let ports: FakePort[];
let events: AppEvent[];
let missing: boolean;
let bridge: Bridge;

beforeEach(() => {
  vi.useFakeTimers();
  ports = [];
  events = [];
  missing = false;
  const connect = () => {
    if (missing) throw new Error("no messaging here");
    ports.push(new FakePort());
    return ports.at(-1)!;
  };
  bridge = new Bridge(connect, () => "Specified native messaging host not found.", (e) => events.push(e));
});
afterEach(() => vi.useRealTimers());

describe("Bridge", () => {
  it("keeps one line open and gives each message its own answer", async () => {
    const [a, b] = [bridge.send({ type: "a" }), bridge.send({ type: "b" })];
    expect(ports.length).toBe(1);
    expect(ports[0]!.sent[0].type, "asks to be told things first").toBe("subscribe");
    const [first, second] = ports[0]!.messages;
    ports[0]!.say({ ok: true, id: second.id, n: 2 });
    ports[0]!.say({ ok: true, id: first.id, n: 1 });
    expect([(await a).n, (await b).n]).toEqual([1, 2]);
    expect(bridge.idle).toBe(true);
  });

  it("understands older helpers, which answer in order without an id", async () => {
    const [a, b] = [bridge.send({ type: "a" }), bridge.send({ type: "b" })];
    for (const n of [0, 1, 2]) ports[0]!.say({ ok: n > 0, n });
    expect([(await a).n, (await b).n]).toEqual([1, 2]);
  });

  it("passes on what Swoop says by itself", () => {
    bridge.listen();
    ports[0]!.say({ event: "app", running: false });
    expect(events).toEqual([{ event: "app", running: false }]);
  });

  it("answers what's open when the line breaks, and opens a new one", async () => {
    const a = bridge.send({ type: "a" });
    expect(bridge.idle).toBe(false);
    ports[0]!.close();
    expect((await a).ok).toBe(false);
    const b = bridge.send({ type: "b" });
    expect(ports.length, "at once for a message").toBe(2);
    ports[1]!.say({ ok: true, id: ports[1]!.messages[0].id });
    expect((await b).ok).toBe(true);
  });

  it("sends again on a new line when the old one turns out dead", async () => {
    bridge.listen();
    ports[0]!.dead = true;
    const a = bridge.send({ type: "a" });
    await vi.advanceTimersByTimeAsync(0);
    ports[1]!.say({ ok: true, id: ports[1]!.messages[0].id });
    expect((await a).ok).toBe(true);
  });

  it("tries less and less often while there's no Swoop", () => {
    bridge.listen();
    const tries = (ms: number) => {
      const before = ports.length;
      for (let t = 0; t < ms; t += 1000) {
        vi.advanceTimersByTime(1000);
        if (!ports.at(-1)!.dead) ports.at(-1)!.close();
      }
      return ports.length - before;
    };
    ports[0]!.close();
    const [first, later] = [tries(60_000), (tries(300_000), tries(60_000))];
    expect(first).toBeGreaterThan(2);
    expect(later).toBe(1);
  });

  it("doesn't wait forever", async () => {
    const a = bridge.send({ type: "a" }, 5_000);
    await vi.advanceTimersByTimeAsync(5_000);
    expect(await a).toEqual({ ok: false, error: "Swoop didn't answer." });
    missing = true;
    ports[0]!.close();
    expect((await bridge.send({ type: "b" })).error).toBe("no messaging here");
  });
});

describe("explain", () => {
  it("says what to do", () => {
    expect(explain({ ok: false, error: "Specified native messaging host not found." })).toMatch(/isn't installed/);
    expect(explain({ ok: false, running: false, error: "Swoop is not running (os error 2)" })).toMatch(/Start menu/);
    expect(explain({ ok: false, running: true, error: "This video is copy-protected." })).toBe("This video is copy-protected.");
  });
});
