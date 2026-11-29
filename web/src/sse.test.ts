import { describe, expect, it, vi } from "vitest";
import { EventStream, SseParser } from "./sse";
import type { ServerEvent, StreamState } from "./sse";

describe("SseParser", () => {
  it("parses events split across chunks, with ids and comments", () => {
    const p = new SseParser();
    expect(p.push("event: job\nid: 0a-1\nda")).toEqual([]);
    const out = p.push('ta: {"x":1}\n\n: keep-alive\n\nevent: resync\ndata: reload\n\n');
    expect(out).toEqual([
      { event: "job", id: "0a-1", data: '{"x":1}' },
      { event: "resync", id: "0a-1", data: "reload" },
    ]);
  });

  it("handles CRLF line endings", () => {
    const p = new SseParser();
    expect(p.push("event: a\r\ndata: b\r\n\r\n")).toEqual([{ event: "a", id: null, data: "b" }]);
  });
});

/** A fetch stub serving one scripted SSE body per call, then ending it. */
function scripted(bodies: string[]) {
  const calls: Record<string, string>[] = [];
  const impl = vi.fn(async (_url: string | URL | Request, init?: RequestInit) => {
    calls.push({ ...(init?.headers as Record<string, string>) });
    const body = bodies.shift();
    if (body === undefined) return new Promise<Response>(() => {});
    return new Response(
      new ReadableStream({
        start(c) {
          c.enqueue(new TextEncoder().encode(body));
          c.close();
        },
      }),
      { status: 200, headers: { "content-type": "text/event-stream" } },
    );
  });
  return { impl: impl as unknown as typeof fetch, calls };
}

const ev = (id: string, state: string) =>
  `event: action\nid: ${id}\ndata: ${JSON.stringify({ seq: 1, kind: "action", id: "x", state })}\n\n`;

describe("EventStream", () => {
  it("resumes with Last-Event-ID after a disconnect and asks for a reload when the server restarted", async () => {
    const { impl, calls } = scripted([
      `event: hello\ndata: {"epoch":"aaaa0001"}\n\n${ev("aaaa0001-1", "queued")}${ev("aaaa0001-2", "delivered")}`,
      `event: hello\ndata: {"epoch":"aaaa0001"}\n\n${ev("aaaa0001-3", "succeeded")}`,
      `event: hello\ndata: {"epoch":"bbbb0002"}\n\nevent: resync\ndata: reload\n\n`,
    ]);
    const events: ServerEvent[] = [];
    const states: StreamState[] = [];
    const onResync = vi.fn();
    const stream = new EventStream({
      url: "/api/v1/events",
      token: () => "tok",
      onEvent: (e) => events.push(e),
      onResync,
      onState: (s) => states.push(s),
      fetchImpl: impl,
      backoff: [1],
    });
    stream.start();
    await vi.waitFor(() => expect(calls.length).toBe(4));
    stream.stop();

    expect(calls[0]?.Authorization).toBe("Bearer tok");
    expect(calls[0]?.["Last-Event-ID"]).toBeUndefined();
    // Second connection resumes after the last event seen.
    expect(calls[1]?.["Last-Event-ID"]).toBe("aaaa0001-2");
    expect(calls[2]?.["Last-Event-ID"]).toBe("aaaa0001-3");
    // After a restart the old position is dropped.
    expect(calls[3]?.["Last-Event-ID"]).toBeUndefined();
    expect(events.map((e) => e.state)).toEqual(["queued", "delivered", "succeeded"]);
    expect(onResync).toHaveBeenCalled();
    expect(states).toContain("reconnecting");
    expect(states).toContain("live");
  });

  it("retries after an HTTP error with backoff", async () => {
    let n = 0;
    const impl = vi.fn(async () => {
      n += 1;
      if (n === 1) return new Response("nope", { status: 503 });
      return new Promise<Response>(() => {});
    }) as unknown as typeof fetch;
    const states: StreamState[] = [];
    const stream = new EventStream({
      url: "/e",
      token: () => null,
      onEvent: () => {},
      onResync: () => {},
      onState: (s) => states.push(s),
      fetchImpl: impl,
      backoff: [1],
    });
    stream.start();
    await vi.waitFor(() => expect(n).toBe(2));
    stream.stop();
    expect(states[0]).toBe("connecting");
    expect(states).toContain("reconnecting");
  });
});
