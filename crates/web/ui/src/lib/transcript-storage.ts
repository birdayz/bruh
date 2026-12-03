const DATABASE = "bruh-transcripts";
const VERSION = 1;
const RECORDS = "transcripts";
const METADATA = "metadata";
const STATE = "state";
const TIMEOUT_MS = 500;
const MAX_CONVERSATIONS = 20;
const MAX_CONVERSATION_BYTES = 2 * 1024 * 1024;
const MAX_BYTES = 20 * 1024 * 1024;

type State = { generation: string; sequence: number };
type Record = { id: string; data: Uint8Array; used: number };

function generation(): string {
  return globalThis.crypto?.randomUUID?.() ?? `${Date.now()}-${Math.random()}`;
}

function counter(value: unknown): value is number {
  return Number.isSafeInteger(value) && (value as number) >= 0 &&
    (value as number) < Number.MAX_SAFE_INTEGER;
}

function state(value: unknown): State | undefined {
  if (!value || typeof value !== "object") return;
  const candidate = value as State;
  if (typeof candidate.generation === "string" && candidate.generation &&
      counter(candidate.sequence)) return candidate;
}

function record(value: unknown): Record | undefined {
  if (!value || typeof value !== "object") return;
  const candidate = value as Record;
  if (typeof candidate.id === "string" && candidate.data instanceof Uint8Array &&
      candidate.data.byteLength <= MAX_CONVERSATION_BYTES && counter(candidate.used))
    return candidate;
}

function abort(transaction: IDBTransaction): void {
  try { transaction.abort(); } catch { /* Already complete or unavailable. */ }
}

/** IDB event callbacks must not throw into the page if a cache is corrupt. */
function success<T>(
  request: IDBRequest<T>,
  transaction: IDBTransaction,
  callback: (value: T) => void,
): void {
  request.onsuccess = () => {
    try { callback(request.result); } catch { abort(transaction); }
  };
}

/**
 * Disposable, origin-local transcript bytes. All operations are bounded and
 * best effort: storage failure must never prevent opening a conversation.
 */
export class TranscriptStorage {
  private database?: IDBDatabase;
  private opening?: Promise<IDBDatabase | undefined>;
  private expectedGeneration?: string;
  private epoch = 0;
  private clearing?: Promise<void>;
  private blocked = false;

  async get(id: string): Promise<Uint8Array | undefined> {
    return this.access<Uint8Array | undefined>(this.epoch, undefined, (transaction, set) => {
      if (this.blocked) return;
      this.withState(transaction, (current) => {
        const records = transaction.objectStore(RECORDS);
        success(records.get(id), transaction, (value: unknown) => {
          const cached = record(value);
          if (!cached || cached.id !== id) {
            if (value !== undefined) records.delete(id);
            return;
          }
          const sequence = Math.max(current.sequence, cached.used) + 1;
          if (!counter(sequence)) return;
          records.put({ ...cached, used: sequence });
          transaction.objectStore(METADATA).put({ ...current, sequence }, STATE);
          set(new Uint8Array(cached.data));
        });
      });
    }, this.clearing);
  }

  async put(id: string, data: Uint8Array): Promise<void> {
    // Copy before the first await, including for Buffer and subarray callers.
    let copy: Uint8Array;
    try {
      if (data.byteLength > MAX_CONVERSATION_BYTES) return;
      copy = new Uint8Array(data);
    } catch { return; }
    return this.access(this.epoch, undefined, (transaction) => {
      if (this.blocked) return;
      this.withState(transaction, (current) => {
        const records = transaction.objectStore(RECORDS);
        const entries: { id: string; bytes: number; used: number }[] = [];
        let bytes = copy.byteLength;
        let sequence = current.sequence;
        success(records.openCursor(), transaction, (cursor) => {
          if (cursor) {
            const cached = record(cursor.value);
            if (!cached) cursor.delete();
            else {
              sequence = Math.max(sequence, cached.used);
              if (cached.id !== id) {
                entries.push({ id: cached.id, bytes: cached.data.byteLength, used: cached.used });
                bytes += cached.data.byteLength;
              }
            }
            cursor.continue();
            return;
          }
          if (!counter(++sequence)) return;
          entries.sort((a, b) => a.used - b.used);
          while (entries.length >= MAX_CONVERSATIONS || bytes > MAX_BYTES) {
            const oldest = entries.shift();
            if (!oldest) return;
            records.delete(oldest.id);
            bytes -= oldest.bytes;
          }
          records.put({ id, data: copy, used: sequence } satisfies Record);
          transaction.objectStore(METADATA).put({ ...current, sequence }, STATE);
        });
      });
    }, this.clearing);
  }

  async clear(): Promise<void> {
    // Fence calls already waiting on open, before they can join a transaction.
    const epoch = ++this.epoch;
    this.blocked = true;
    const clearing = this.access<string | undefined>(epoch, undefined, (transaction, set) => {
      const next = generation();
      transaction.objectStore(RECORDS).clear();
      transaction.objectStore(METADATA).put({ generation: next, sequence: 0 } satisfies State, STATE);
      set(next);
    }).then((next) => {
      if (this.epoch === epoch && next !== undefined) {
        this.expectedGeneration = next;
        this.blocked = false;
      }
    });
    this.clearing = clearing;
    await clearing;
    if (this.clearing === clearing) this.clearing = undefined;
  }

  private withState(transaction: IDBTransaction, callback: (current: State) => void): void {
    success(transaction.objectStore(METADATA).get(STATE), transaction, (value: unknown) => {
      if (this.blocked) return;
      const current = state(value);
      if (!current) return;
      // Compare in the same readwrite transaction as the eventual write. A tab
      // that saw an earlier generation cannot repopulate a cleared cache.
      this.expectedGeneration ??= current.generation;
      if (this.expectedGeneration === current.generation) callback(current);
    });
  }

  private access<T>(
    epoch: number,
    fallback: T,
    work: (transaction: IDBTransaction, set: (value: T) => void) => void,
    ready?: Promise<void>,
  ): Promise<T> {
    return new Promise((resolve) => {
      let transaction: IDBTransaction | undefined;
      let result = fallback;
      let finished = false;
      const finish = (value: T) => {
        if (finished) return;
        finished = true;
        clearTimeout(timer);
        const current = this.epoch === epoch;
        // A failed first access cannot distinguish a later clear from its
        // original generation. Only an explicit successful clear may re-enable
        // this instance; otherwise a retry could resurrect an old transcript.
        if (current && this.expectedGeneration === undefined) this.blocked = true;
        resolve(current ? value : fallback);
      };
      const timer = setTimeout(() => {
        if (transaction) abort(transaction);
        finish(fallback);
      }, TIMEOUT_MS);
      void (async () => {
        await ready;
        if (finished || this.epoch !== epoch) return finish(fallback);
        const database = await this.open();
        if (finished || !database || this.epoch !== epoch) return finish(fallback);
        transaction = database.transaction([RECORDS, METADATA], "readwrite");
        transaction.oncomplete = () => finish(result);
        transaction.onabort = transaction.onerror = () => finish(fallback);
        work(transaction, (value) => { result = value; });
      })().catch(() => {
        if (transaction) abort(transaction);
        finish(fallback);
      });
    });
  }

  private open(): Promise<IDBDatabase | undefined> {
    if (this.database) return Promise.resolve(this.database);
    if (this.opening) return this.opening;
    const opening = new Promise<IDBDatabase | undefined>((resolve) => {
      let finished = false;
      const finish = (database?: IDBDatabase) => {
        if (finished) {
          database?.close();
          return;
        }
        finished = true;
        clearTimeout(timer);
        this.database = database;
        resolve(database);
      };
      const timer = setTimeout(() => finish(), TIMEOUT_MS);
      try {
        const request = globalThis.indexedDB.open(DATABASE, VERSION);
        request.onupgradeneeded = () => {
          try {
            const database = request.result;
            database.createObjectStore(RECORDS, { keyPath: "id" });
            database.createObjectStore(METADATA).put({ generation: generation(), sequence: 0 } satisfies State, STATE);
          } catch {
            if (request.transaction) abort(request.transaction);
          }
        };
        request.onerror = () => finish();
        request.onblocked = () => finish();
        request.onsuccess = () => {
          const database = request.result;
          database.onversionchange = () => {
            database.close();
            if (this.database === database) this.database = undefined;
          };
          finish(database);
        };
      } catch { finish(); }
    });
    this.opening = opening;
    void opening.then(() => { if (this.opening === opening) this.opening = undefined; });
    return opening;
  }
}

export const transcriptStorage = new TranscriptStorage();
