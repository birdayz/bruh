import { expect, it, vi } from "vitest";
import { forkKey } from "./fork";

it("creates a v4 key without secure-context-only randomUUID", () => {
  vi.stubGlobal("crypto", {
    getRandomValues(bytes: Uint8Array) { bytes.fill(255); return bytes; },
  });
  try {
    expect(forkKey()).toBe("ffffffff-ffff-4fff-bfff-ffffffffffff");
  } finally { vi.unstubAllGlobals(); }
});
