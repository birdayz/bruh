import { IDBDatabase, IDBFactory, IDBObjectStore } from "fake-indexeddb";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { TranscriptStorage } from "./transcript-storage";

const DATABASE = "bruh-transcripts";
const MiB = 1024 * 1024;
let factory: IDBFactory;

beforeEach(() => {
  factory = new IDBFactory();
  vi.stubGlobal("indexedDB", factory);
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

async function database(): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const request = factory.open(DATABASE);
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
}

async function inspect(): Promise<{ id: string; data: Uint8Array; used: number }[]> {
  const db = await database();
  try {
    return await new Promise((resolve, reject) => {
      const transaction = db.transaction("transcripts");
      const request = transaction.objectStore("transcripts").getAll();
      transaction.oncomplete = () => resolve(request.result);
      transaction.onerror = () => reject(transaction.error);
    });
  } finally { db.close(); }
}

async function corrupt(store: string, value: unknown, key?: string): Promise<void> {
  const db = await database();
  try {
    await new Promise<void>((resolve, reject) => {
      const transaction = db.transaction(store, "readwrite");
      transaction.objectStore(store).put(value, key);
      transaction.oncomplete = () => resolve();
      transaction.onerror = () => reject(transaction.error);
    });
  } finally { db.close(); }
}

/** Open a real database but hold its success event, like a slow browser open. */
function holdOpen(): { ready: Promise<void>; release: () => void } {
  const open = factory.open.bind(factory);
  let release = () => {};
  let opened!: () => void;
  const ready = new Promise<void>((resolve) => { opened = resolve; });
  vi.spyOn(factory, "open").mockImplementationOnce((name, version) => {
    const request = open(name, version);
    return new Proxy(request, {
      get: (target, key) => Reflect.get(target, key, target),
      set(target, key, handler) {
        if (key === "onsuccess") {
          target.onsuccess = (event) => {
            release = () => handler.call(request, event);
            opened();
          };
          return true;
        }
        return Reflect.set(target, key, handler, target);
      },
    });
  });
  return { ready, release: () => release() };
}

it("persists independent byte copies, including subarray inputs and returned bytes", async () => {
  const storage = new TranscriptStorage();
  const bytes = new Uint8Array([0, 1, 2, 3]);
  const pending = storage.put("one", bytes.subarray(1, 3));
  bytes.fill(9);
  await pending;
  const first = await storage.get("one");
  expect(first).toEqual(new Uint8Array([1, 2]));
  first!.fill(8);
  expect(await storage.get("one")).toEqual(new Uint8Array([1, 2]));
  expect(await new TranscriptStorage().get("one")).toEqual(new Uint8Array([1, 2]));
  expect(await storage.get("missing")).toBeUndefined();
});

it("keeps at most 20 conversations and get refreshes the least-recently-used order", async () => {
  const storage = new TranscriptStorage();
  for (let i = 0; i < 20; i++) await storage.put(String(i), new Uint8Array([i]));
  await storage.get("0");
  await storage.put("20", new Uint8Array([20]));
  expect(await storage.get("1")).toBeUndefined();
  expect(await storage.get("0")).toEqual(new Uint8Array([0]));
  expect((await inspect()).length).toBe(20);
});

it("evicts by actual byte size at 20 MiB, not just the conversation count", async () => {
  const storage = new TranscriptStorage();
  const bytes = new Uint8Array(2 * MiB);
  for (let i = 0; i < 11; i++) await storage.put(String(i), bytes);
  const retained = await inspect();
  expect(retained.length).toBe(10);
  expect(retained.reduce((total, cached) => total + cached.data.byteLength, 0)).toBe(20 * MiB);
  expect(await storage.get("0")).toBeUndefined();
  expect((await storage.get("10"))?.byteLength).toBe(2 * MiB);
});

it("counts replacements only once and makes their freed bytes available", async () => {
  const storage = new TranscriptStorage();
  const bytes = new Uint8Array(2 * MiB);
  for (let i = 0; i < 10; i++) await storage.put(String(i), bytes);
  await storage.put("0", bytes);
  expect((await inspect()).length).toBe(10);
  await storage.put("0", new Uint8Array());
  await storage.put("10", bytes);
  expect((await inspect()).length).toBe(11);
  expect(await storage.get("0")).toEqual(new Uint8Array());
});

it("rejects payloads over 2 MiB without replacing existing bytes", async () => {
  const storage = new TranscriptStorage();
  await storage.put("one", new Uint8Array([1]));
  await storage.put("one", new Uint8Array(2 * MiB + 1));
  await storage.put("two", new Uint8Array(2 * MiB + 1));
  expect(await storage.get("one")).toEqual(new Uint8Array([1]));
  expect(await storage.get("two")).toBeUndefined();
});

it("clears all bytes, fences earlier tab generations, and permits new writes after clear", async () => {
  const storage = new TranscriptStorage();
  const staleTab = new TranscriptStorage();
  await storage.put("one", new Uint8Array([1]));
  await staleTab.get("one");
  await storage.clear();
  await staleTab.put("one", new Uint8Array([2]));
  expect(await storage.get("one")).toBeUndefined();
  await storage.put("new", new Uint8Array([3]));
  expect(await storage.get("new")).toEqual(new Uint8Array([3]));
  expect(await staleTab.get("new")).toBeUndefined();
  expect(await new TranscriptStorage().get("new")).toEqual(new Uint8Array([3]));
});

it("fences puts already waiting for open when clear is called", async () => {
  const storage = new TranscriptStorage();
  const held = holdOpen();
  const pending = storage.put("old", new Uint8Array([1]));
  await held.ready;
  const clearing = storage.clear();
  held.release();
  await Promise.all([pending, clearing]);
  expect(await storage.get("old")).toBeUndefined();
  expect(await inspect()).toEqual([]);
});

it("allows calls made after clear to wait for its new generation", async () => {
  const storage = new TranscriptStorage();
  await storage.put("old", new Uint8Array([1]));
  const clearing = storage.clear();
  const writing = storage.put("new", new Uint8Array([2]));
  const reading = storage.get("old");
  await Promise.all([clearing, writing]);
  expect(await reading).toBeUndefined();
  expect(await storage.get("new")).toEqual(new Uint8Array([2]));
  expect(await storage.get("old")).toBeUndefined();
});

it("does not resurrect a write whose open timed out, even if success arrives later", async () => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  const storage = new TranscriptStorage();
  const held = holdOpen();
  const pending = storage.put("late", new Uint8Array([1]));
  await held.ready;
  await vi.advanceTimersByTimeAsync(500);
  await expect(pending).resolves.toBeUndefined();
  held.release();
  expect(await storage.get("late")).toBeUndefined();
});

it("bounds stalled transactions and aborts them rather than leaving a late write", async () => {
  const storage = new TranscriptStorage();
  await storage.put("one", new Uint8Array([1]));
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  const abort = vi.fn();
  vi.spyOn(IDBDatabase.prototype, "transaction").mockReturnValueOnce({
    objectStore: () => ({ get: () => ({}) }),
    abort,
  } as unknown as IDBTransaction);
  const pending = storage.put("late", new Uint8Array([2]));
  await vi.advanceTimersByTimeAsync(500);
  await expect(pending).resolves.toBeUndefined();
  expect(abort).toHaveBeenCalledOnce();
  expect(await storage.get("late")).toBeUndefined();
  expect(await storage.get("one")).toEqual(new Uint8Array([1]));
});

it("swallows quota errors and rolls back eviction in the failed transaction", async () => {
  const storage = new TranscriptStorage();
  for (let i = 0; i < 20; i++) await storage.put(String(i), new Uint8Array([i]));
  vi.spyOn(IDBObjectStore.prototype, "put").mockImplementationOnce(() => {
    throw new DOMException("No space", "QuotaExceededError");
  });
  await expect(storage.put("failed", new Uint8Array([42]))).resolves.toBeUndefined();
  expect(await storage.get("failed")).toBeUndefined();
  expect(await storage.get("0")).toEqual(new Uint8Array([0]));
  expect((await inspect()).length).toBe(20);
});

it("treats corrupt records as misses and removes them during reads or eviction", async () => {
  const storage = new TranscriptStorage();
  await storage.put("good", new Uint8Array([1]));
  await corrupt("transcripts", { id: "bad", data: "not bytes", used: 2 });
  await corrupt("transcripts", { id: "bad-order", data: new Uint8Array([2]), used: NaN });
  await corrupt("transcripts", { id: "oversize", data: new Uint8Array(2 * MiB + 1), used: 3 });
  expect(await storage.get("bad")).toBeUndefined();
  expect(await storage.get("oversize")).toBeUndefined();
  await storage.put("new", new Uint8Array([3]));
  expect((await inspect()).map((cached) => cached.id).sort()).toEqual(["good", "new"]);
});

it("fails safely on corrupt metadata and clear repairs it without reviving stale tabs", async () => {
  const storage = new TranscriptStorage();
  const staleTab = new TranscriptStorage();
  await storage.put("one", new Uint8Array([1]));
  await staleTab.get("one");
  await corrupt("metadata", { generation: 42, sequence: "bad" }, "state");
  expect(await storage.get("one")).toBeUndefined();
  await expect(storage.put("two", new Uint8Array([2]))).resolves.toBeUndefined();
  await storage.clear();
  await staleTab.put("one", new Uint8Array([3]));
  await storage.put("new", new Uint8Array([4]));
  expect((await inspect()).map((cached) => cached.id)).toEqual(["new"]);
});

it.each(["open", "transaction"])("does not adopt a later generation after its first %s fails", async (failure) => {
  const storage = new TranscriptStorage();
  const staleTab = new TranscriptStorage();
  await storage.put("old", new Uint8Array([1]));
  const fail = () => { throw new DOMException("Transient failure", "InvalidStateError"); };
  if (failure === "open") vi.spyOn(factory, "open").mockImplementationOnce(fail);
  else vi.spyOn(IDBDatabase.prototype, "transaction").mockImplementationOnce(fail);
  expect(await staleTab.get("old")).toBeUndefined();
  await storage.clear();
  await storage.put("new", new Uint8Array([2]));
  await staleTab.put("old", new Uint8Array([3]));
  expect(await staleTab.get("new")).toBeUndefined();
  expect((await inspect()).map((cached) => cached.id)).toEqual(["new"]);
  await staleTab.clear();
  await staleTab.put("recovered", new Uint8Array([4]));
  expect(await staleTab.get("recovered")).toEqual(new Uint8Array([4]));
});

it("does not adopt a later generation after its first access sees invalid metadata", async () => {
  const storage = new TranscriptStorage();
  const staleTab = new TranscriptStorage();
  await storage.put("old", new Uint8Array([1]));
  await corrupt("metadata", { generation: 42, sequence: "bad" }, "state");
  expect(await staleTab.get("old")).toBeUndefined();
  await storage.clear();
  await staleTab.put("old", new Uint8Array([2]));
  expect(await inspect()).toEqual([]);
});

it("resolves safely when IndexedDB is absent or access is denied", async () => {
  for (const indexedDB of [undefined, { open: () => { throw new DOMException("Denied", "SecurityError"); } }]) {
    vi.stubGlobal("indexedDB", indexedDB);
    const storage = new TranscriptStorage();
    await expect(storage.get("one")).resolves.toBeUndefined();
    await expect(storage.put("one", new Uint8Array([1]))).resolves.toBeUndefined();
    await expect(storage.clear()).resolves.toBeUndefined();
  }
});

it("bounds an open that never produces an event", async () => {
  vi.useFakeTimers();
  vi.stubGlobal("indexedDB", { open: () => ({}) });
  const storage = new TranscriptStorage();
  const pending = storage.get("one");
  await vi.advanceTimersByTimeAsync(500);
  await expect(pending).resolves.toBeUndefined();
  const clearing = storage.clear();
  await vi.advanceTimersByTimeAsync(500);
  await expect(clearing).resolves.toBeUndefined();
});

it("disables the instance after failed clear instead of reading stale content", async () => {
  const storage = new TranscriptStorage();
  await storage.put("one", new Uint8Array([1]));
  vi.spyOn(IDBDatabase.prototype, "transaction").mockImplementationOnce(() => {
    throw new DOMException("Unavailable", "InvalidStateError");
  });
  await storage.clear();
  expect(await storage.get("one")).toBeUndefined();
  await storage.put("two", new Uint8Array([2]));
  expect((await inspect()).map((cached) => cached.id)).toEqual(["one"]);
  await storage.clear();
  await storage.put("new", new Uint8Array([3]));
  expect(await storage.get("new")).toEqual(new Uint8Array([3]));
});
