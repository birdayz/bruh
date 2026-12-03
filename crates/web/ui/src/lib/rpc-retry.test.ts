import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { Code, ConnectError } from "@connectrpc/connect";
import { client } from "./rpc";

const truncation = "Content-Length header of network response exceeds response Body.";
const json = (value: object = {}) => new Response(JSON.stringify(value), {
  headers: { "content-type": "application/json" },
});
const outcome = (promise: Promise<unknown>) => promise.then(
  value => ({ value }),
  error => ({ error }),
);

/** Headers and a partial JSON body arrive before Firefox discovers truncation. */
function truncatedBody(status = 200) {
  let fail!: () => void;
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(new TextEncoder().encode('{"conversations":'));
      fail = () => controller.error(new TypeError(truncation));
    },
  });
  return { response: new Response(body, { status, headers: { "content-type": "application/json" } }), fail: () => fail() };
}

beforeEach(() => vi.useFakeTimers());
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

it("retries a read whose response body truncates after headers, then returns the complete JSON", async () => {
  const broken = truncatedBody();
  const fetch = vi.fn().mockResolvedValueOnce(broken.response)
    .mockImplementationOnce(async () => json({ conversations: [{ id: "saved", title: "Recovered" }] }));
  vi.stubGlobal("fetch", fetch);
  const result = outcome(client.listConversations({}));
  await vi.advanceTimersByTimeAsync(0);
  expect(fetch).toHaveBeenCalledOnce();
  broken.fail();
  await vi.advanceTimersByTimeAsync(199);
  expect(fetch).toHaveBeenCalledOnce();
  await vi.advanceTimersByTimeAsync(1);
  expect(fetch).toHaveBeenCalledTimes(2);
  await expect(result).resolves.toMatchObject({ value: { conversations: [{ id: "saved", title: "Recovered" }] } });
  expect(fetch.mock.calls.map(([url]) => url)).toEqual([
    "/rpc/bruh.web.v1.BruhService/ListConversations",
    "/rpc/bruh.web.v1.BruhService/ListConversations",
  ]);
  expect(fetch.mock.calls.every(([, init]) => init.credentials === "same-origin")).toBe(true);
});

it("keeps unary JSON consumption on the native Response so Firefox preserves network errors", async () => {
  // Gecko changes a JS-wrapped stream's network failure into AbortError in
  // Response.json(). A native body's json() preserves its transport TypeError.
  const broken = json();
  const consume = vi.spyOn(broken, "json").mockRejectedValueOnce(new TypeError(truncation));
  const fetch = vi.fn().mockResolvedValueOnce(broken)
    .mockImplementationOnce(async () => json({ conversations: [{ id: "saved" }] }));
  vi.stubGlobal("fetch", fetch);
  const result = outcome(client.listConversations({}));
  await vi.advanceTimersByTimeAsync(200);
  await expect(result).resolves.toMatchObject({ value: { conversations: [{ id: "saved" }] } });
  expect(consume).toHaveBeenCalledOnce();
  expect(fetch).toHaveBeenCalledTimes(2);
});

it("bounds read retries to two with 200 ms then 800 ms backoff", async () => {
  const fetch = vi.fn().mockRejectedValue(new TypeError(truncation));
  vi.stubGlobal("fetch", fetch);
  const result = outcome(client.listConversations({}));
  await vi.advanceTimersByTimeAsync(199);
  expect(fetch).toHaveBeenCalledOnce();
  await vi.advanceTimersByTimeAsync(1);
  expect(fetch).toHaveBeenCalledTimes(2);
  await vi.advanceTimersByTimeAsync(799);
  expect(fetch).toHaveBeenCalledTimes(2);
  await vi.advanceTimersByTimeAsync(1);
  await expect(result).resolves.toMatchObject({ error: { message: expect.stringContaining(truncation) } });
  expect(fetch).toHaveBeenCalledTimes(3);
  await vi.advanceTimersByTimeAsync(10_000);
  expect(fetch).toHaveBeenCalledTimes(3);
});

it.each([
  ["GetAccount", () => client.getAccount({})],
  ["ListProviders", () => client.listProviders({})],
  ["GetModelInfo", () => client.getModelInfo({ provider: { type: "mock", name: "default" } })],
  ["ListConversations", () => client.listConversations({})],
  ["GetTranscript", () => client.getTranscript({ conversationId: "saved", agent: "root" })],
] as const)("retries the safe unary read %s", async (_name, read) => {
  const fetch = vi.fn().mockRejectedValueOnce(new TypeError("Failed to fetch"))
    .mockImplementationOnce(async () => json());
  vi.stubGlobal("fetch", fetch);
  const result = outcome(read());
  await vi.advanceTimersByTimeAsync(200);
  expect(fetch).toHaveBeenCalledTimes(2);
  await expect(result).resolves.toHaveProperty("value");
});

it.each([
  ["NetworkError", () => new DOMException("Network connection was lost", "NetworkError")],
  ["Unavailable", () => new ConnectError("restarting", Code.Unavailable)],
] as const)("retries a transient %s from the transport", async (_name, error) => {
  const fetch = vi.fn().mockRejectedValueOnce(error())
    .mockImplementationOnce(async () => json());
  vi.stubGlobal("fetch", fetch);
  const result = outcome(client.listConversations({}));
  await vi.advanceTimersByTimeAsync(200);
  expect(fetch).toHaveBeenCalledTimes(2);
  await expect(result).resolves.toHaveProperty("value");
});

it("retries a wire Unavailable response for a safe read", async () => {
  const fetch = vi.fn().mockResolvedValueOnce(new Response(JSON.stringify({ code: "unavailable", message: "restarting" }), {
    status: 503, headers: { "content-type": "application/json" },
  })).mockImplementationOnce(async () => json());
  vi.stubGlobal("fetch", fetch);
  const result = outcome(client.listConversations({}));
  await vi.advanceTimersByTimeAsync(200);
  expect(fetch).toHaveBeenCalledTimes(2);
  await expect(result).resolves.toHaveProperty("value");
});

it("retries a safe read when a known HTTP 503 response body truncates", async () => {
  const broken = truncatedBody(503);
  const fetch = vi.fn().mockResolvedValueOnce(broken.response)
    .mockImplementationOnce(async () => json());
  vi.stubGlobal("fetch", fetch);
  const result = outcome(client.listConversations({}));
  await vi.advanceTimersByTimeAsync(0);
  broken.fail();
  await vi.advanceTimersByTimeAsync(200);
  expect(fetch).toHaveBeenCalledTimes(2);
  await expect(result).resolves.toHaveProperty("value");
});

it.each([400, 401, 403, 500])("does not retry a truncated body after known HTTP %s headers", async status => {
  const broken = truncatedBody(status);
  const fetch = vi.fn().mockResolvedValueOnce(broken.response)
    .mockImplementation(async () => json());
  vi.stubGlobal("fetch", fetch);
  const result = outcome(client.listConversations({}));
  await vi.advanceTimersByTimeAsync(0);
  expect(fetch).toHaveBeenCalledOnce();
  broken.fail();
  await vi.runAllTimersAsync();
  expect(fetch).toHaveBeenCalledOnce();
  await expect(result).resolves.toMatchObject({ error: { message: expect.stringContaining(truncation) } });
});

it.each([
  ["authentication", () => new Response(JSON.stringify({ code: "unauthenticated", message: "Sign in" }), { status: 401, headers: { "content-type": "application/json" } })],
  ["validation", () => new Response(JSON.stringify({ code: "invalid_argument", message: "Bad input" }), { status: 400, headers: { "content-type": "application/json" } })],
  ["malformed JSON", () => new Response('{"conversations":', { headers: { "content-type": "application/json" } })],
  ["invalid protobuf JSON", () => json({ conversations: "not an array" })],
] as const)("does not retry %s errors", async (_name, response) => {
  const fetch = vi.fn().mockImplementation(async () => response());
  vi.stubGlobal("fetch", fetch);
  const result = outcome(client.listConversations({}));
  await vi.runAllTimersAsync();
  await expect(result).resolves.toHaveProperty("error");
  expect(fetch).toHaveBeenCalledOnce();
});

it.each([
  ["Unknown ConnectError", () => new ConnectError("not transient", Code.Unknown)],
  ["Internal ConnectError", () => new ConnectError("not transient", Code.Internal)],
  ["cancellation", () => new DOMException("Aborted", "AbortError")],
  ["ordinary Error", () => new Error("not transient")],
] as const)("does not retry %s", async (_name, error) => {
  const fetch = vi.fn().mockRejectedValue(error());
  vi.stubGlobal("fetch", fetch);
  const result = outcome(client.listConversations({}));
  await vi.runAllTimersAsync();
  await expect(result).resolves.toHaveProperty("error");
  expect(fetch).toHaveBeenCalledOnce();
});

it("aborts a read during backoff without waiting or issuing another request", async () => {
  const abort = new AbortController();
  const fetch = vi.fn().mockRejectedValue(new TypeError(truncation));
  vi.stubGlobal("fetch", fetch);
  const result = outcome(client.listConversations({}, { signal: abort.signal }));
  await vi.advanceTimersByTimeAsync(100);
  abort.abort();
  await vi.advanceTimersByTimeAsync(0);
  await expect(result).resolves.toMatchObject({ error: { code: Code.Canceled } });
  await vi.advanceTimersByTimeAsync(10_000);
  expect(fetch).toHaveBeenCalledOnce();
});

it("does not retry an aborted response body even if the body reports a network TypeError", async () => {
  const abort = new AbortController();
  const broken = truncatedBody();
  const fetch = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
    init?.signal?.addEventListener("abort", broken.fail, { once: true });
    return broken.response;
  });
  vi.stubGlobal("fetch", fetch);
  const result = outcome(client.listConversations({}, { signal: abort.signal }));
  await vi.advanceTimersByTimeAsync(0);
  expect(fetch).toHaveBeenCalledOnce();
  abort.abort();
  await vi.runAllTimersAsync();
  await expect(result).resolves.toMatchObject({ error: { code: Code.Canceled } });
  expect(fetch).toHaveBeenCalledOnce();
});

it.each([
  ["CreateConversation", () => client.createConversation({ cwd: "/fixture" })],
  ["ForkConversation", () => client.forkConversation({ sourceConversationId: "saved", idempotencyKey: "fork-request" })],
  ["RenameConversation", () => client.renameConversation({ id: "saved", title: "Renamed", revision: 1n })],
  ["Send", () => client.send({ conversationId: "saved", text: "hello" })],
  ["Stop", () => client.stop({ conversationId: "saved" })],
  ["Configure", () => client.configure({ conversationId: "saved" })],
  ["Compact", () => client.compact({ conversationId: "saved" })],
  ["DeleteAgent", () => client.deleteAgent({ conversationId: "saved", agent: "child" })],
  ["GetProviderQuota", () => client.getProviderQuota({ provider: { type: "mock", name: "default" } })],
  ["ResolveSecretRequest", () => client.resolveSecretRequest({ conversationId: "saved", requestId: "r1" })],
  ["UnlockVault", () => client.unlockVault({ conversationId: "saved", vault: "bw", password: "pw" })],
  ["LockVault", () => client.lockVault({ conversationId: "saved", vault: "bw" })],
  ["SyncVault", () => client.syncVault({ conversationId: "saved", vault: "bw" })],
  ["RevokeSecretLease", () => client.revokeSecretLease({ conversationId: "saved", leaseId: "" })],
] as const)("never replays %s after a truncated body or an Unavailable response", async (_name, command) => {
  const broken = truncatedBody();
  const fetch = vi.fn().mockResolvedValue(broken.response);
  vi.stubGlobal("fetch", fetch);
  const result = outcome(command());
  await vi.advanceTimersByTimeAsync(0);
  expect(fetch).toHaveBeenCalledOnce();
  broken.fail();
  await vi.runAllTimersAsync();
  await expect(result).resolves.toHaveProperty("error");
  expect(fetch).toHaveBeenCalledOnce();

  const unavailableFetch = vi.fn().mockImplementation(async () => new Response(JSON.stringify({ code: "unavailable", message: "restarting" }), {
    status: 503, headers: { "content-type": "application/json" },
  }));
  vi.stubGlobal("fetch", unavailableFetch);
  const unavailableResult = outcome(command());
  await vi.runAllTimersAsync();
  await expect(unavailableResult).resolves.toMatchObject({ error: { code: Code.Unavailable } });
  expect(unavailableFetch).toHaveBeenCalledOnce();
});

it("never replays a Watch response after yielding a snapshot and then losing its body", async () => {
  let fail!: () => void;
  const snapshot = new TextEncoder().encode(JSON.stringify({ snapshot: { conversationId: "saved" } }));
  const envelope = new Uint8Array(5 + snapshot.length);
  new DataView(envelope.buffer).setUint32(1, snapshot.length);
  envelope.set(snapshot, 5);
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(envelope);
      fail = () => controller.error(new TypeError(truncation));
    },
  });
  const fetch = vi.fn().mockResolvedValue(new Response(body, {
    headers: { "content-type": "application/connect+json" },
  }));
  vi.stubGlobal("fetch", fetch);
  const stream = client.watch({ conversationId: "saved" })[Symbol.asyncIterator]();
  await expect(stream.next()).resolves.toMatchObject({ done: false, value: { update: { case: "snapshot" } } });
  const result = outcome(stream.next());
  fail();
  await vi.runAllTimersAsync();
  await expect(result).resolves.toHaveProperty("error");
  expect(fetch).toHaveBeenCalledOnce();
});

it("never replays Watch inside the transport when starting its stream fails", async () => {
  const fetch = vi.fn().mockRejectedValue(new TypeError(truncation));
  vi.stubGlobal("fetch", fetch);
  const result = outcome(client.watch({ conversationId: "saved" })[Symbol.asyncIterator]().next());
  await vi.runAllTimersAsync();
  await expect(result).resolves.toHaveProperty("error");
  expect(fetch).toHaveBeenCalledOnce();
});
