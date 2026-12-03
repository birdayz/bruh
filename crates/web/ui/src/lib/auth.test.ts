import { afterEach, expect, it, vi } from "vitest";
import { authenticationExpired } from "./auth";
import { api } from "./api";
import { client } from "./rpc";

afterEach(() => vi.unstubAllGlobals());

it("reports authentication expiry from unary RPC commands", async () => {
  const expired = vi.fn();
  authenticationExpired.addEventListener("expired", expired);
  vi.stubGlobal("fetch", vi.fn(async () => new Response(JSON.stringify({ code: "unauthenticated", message: "Sign in" }), {
    status: 401, headers: { "content-type": "application/json" },
  })));
  try {
    await expect(client.stop({ conversationId: "saved" })).rejects.toThrow("Sign in");
    expect(expired).toHaveBeenCalledOnce();
  } finally { authenticationExpired.removeEventListener("expired", expired); }
});

it("reports expiry from HTTP uploads but not ordinary errors", async () => {
  const expired = vi.fn();
  authenticationExpired.addEventListener("expired", expired);
  const fetch = vi.fn(async () => new Response("Sign in", { status: 401 }));
  vi.stubGlobal("fetch", fetch);
  try {
    await expect(api("uploads", { method: "POST", body: "data" })).rejects.toThrow("Sign in");
    expect(expired).toHaveBeenCalledOnce();
    fetch.mockImplementationOnce(async () => new Response("Too large", { status: 413 }));
    await expect(api("uploads")).rejects.toThrow("Too large");
    expect(expired).toHaveBeenCalledOnce();
  } finally { authenticationExpired.removeEventListener("expired", expired); }
});

it("applies a 60 s timeout by default unless an explicit signal opts out", async () => {
  const fetch = vi.fn(async (_url: unknown, _init?: RequestInit) => new Response(null, { status: 204 }));
  vi.stubGlobal("fetch", fetch);

  await api("logout", { method: "POST" });
  expect(fetch.mock.calls[0]?.[1]).toEqual(expect.objectContaining({
    signal: expect.any(AbortSignal),
  }));

  await api("uploads?name=slow.bin", { method: "POST", body: "data", signal: null });
  expect(fetch.mock.calls[1]?.[1]).toEqual(expect.objectContaining({
    signal: null,
  }));

  const custom = new AbortController();
  await api("uploads?name=custom.bin", { method: "POST", body: "data", signal: custom.signal });
  expect(fetch.mock.calls[2]?.[1]).toEqual(expect.objectContaining({
    signal: custom.signal,
  }));
});
