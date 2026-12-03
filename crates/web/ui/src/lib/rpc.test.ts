import { afterEach, expect, it, vi } from "vitest";
import { create, fromBinary, toBinary } from "@bufbuild/protobuf";
import { BrowserInputRequestSchema, BrowserInputResponseSchema, BrowserPointer_Type } from "@/gen/bruh/web/v1/web_pb";
import { binaryClient, client } from "./rpc";

afterEach(() => vi.unstubAllGlobals());

it("sends browser input as protobuf binary, which the server can decode, and other calls as JSON", async () => {
  const fetch = vi.fn<typeof globalThis.fetch>(async (_url, init) => {
    const binary = new Headers(init?.headers).get("content-type") === "application/proto";
    return binary
      ? new Response(new Uint8Array(0), { headers: { "content-type": "application/proto" } })
      : new Response("{}", { headers: { "content-type": "application/json" } });
  });
  vi.stubGlobal("fetch", fetch);

  await binaryClient.browserInput({
    conversationId: "c1",
    agent: "root",
    tab: "t1",
    events: [{ kind: { case: "pointer", value: { type: BrowserPointer_Type.DOWN, x: 640.5, y: 400, button: 2 } } }],
  });
  const [url, init] = fetch.mock.calls[0];
  expect(url).toBe("/rpc/bruh.web.v1.BruhService/BrowserInput");
  expect(new Headers(init?.headers).get("content-type")).toBe("application/proto");
  expect(init?.credentials).toBe("same-origin");
  // The bytes are the request, numbers and all.
  const sent = fromBinary(BrowserInputRequestSchema, init?.body as Uint8Array);
  expect(sent).toMatchObject({
    conversationId: "c1",
    agent: "root",
    tab: "t1",
    events: [{ kind: { case: "pointer", value: { type: BrowserPointer_Type.DOWN, x: 640.5, y: 400, button: 2 } } }],
  });

  await client.controlBrowser({ conversationId: "c1", agent: "root" });
  expect(new Headers(fetch.mock.calls[1][1]?.headers).get("content-type")).toBe("application/json");
});

it("reads whether a tap left focus in something to type into from the binary reply", async () => {
  const reply = (body: Uint8Array) =>
    vi.fn<typeof globalThis.fetch>(async () => new Response(new Blob([body as BlobPart]), { headers: { "content-type": "application/proto" } }));
  vi.stubGlobal("fetch", reply(toBinary(BrowserInputResponseSchema, create(BrowserInputResponseSchema, { editable: true }))));
  expect((await binaryClient.browserInput({ conversationId: "c1" })).editable).toBe(true);
  // Field 1, varint 0: said, and false.
  vi.stubGlobal("fetch", reply(new Uint8Array([0x08, 0x00])));
  expect((await binaryClient.browserInput({ conversationId: "c1" })).editable).toBe(false);
  // Nothing clicked: not said.
  vi.stubGlobal("fetch", reply(new Uint8Array(0)));
  expect((await binaryClient.browserInput({ conversationId: "c1" })).editable).toBeUndefined();
});
