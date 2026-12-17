import {
  Code,
  ConnectError,
  createClient,
  createContextKey,
  createContextValues,
  type Interceptor,
} from "@connectrpc/connect";
import { createConnectTransport } from "@connectrpc/connect-web";
import { BruhService } from "@/gen/bruh/web/v1/web_pb";
import { authenticationExpired } from "./auth";
import { effectsRegistry } from "./chat";

/**
 * Called when a call's response arrives and then for every chunk of its body.
 * A Watch stream's first message is the whole conversation, which on a slow
 * link takes longer than any fixed timeout; bytes arriving are what tell a
 * slow stream from a dead one.
 */
const progressKey = createContextKey<(() => void) | undefined>(undefined, {
  description: "response progress",
});

/** Call options that report `onProgress` as the response arrives. */
export function withProgress(onProgress: () => void) {
  return { contextValues: createContextValues().set(progressKey, onProgress) };
}

// The fetch below sees only the call's signal, so it is the key.
const progress = new WeakMap<AbortSignal, () => void>();
const reportProgress: Interceptor = (next) => async (req) => {
  const onProgress = req.contextValues.get(progressKey);
  if (onProgress) progress.set(req.signal, onProgress);
  try {
    return await next(req);
  } catch (error) {
    if (ConnectError.from(error).code === Code.Unauthenticated)
      authenticationExpired.dispatchEvent(new Event("expired"));
    throw error;
  }
};

// Only native fetch/body-consumption failures qualify, not TypeErrors from
// protobuf/JSON decoding. Firefox also uses its Content-Length error wording
// for an interrupted chunked response during a server restart.
const transportFailures = new WeakSet<object>();
function recordTransportFailure(error: unknown) {
  if (error instanceof TypeError || (error instanceof DOMException && error.name === "NetworkError"))
    transportFailures.add(error);
}

function withTransportErrors<T>(consume: () => Promise<T>): () => Promise<T> {
  return async () => {
    try {
      return await consume();
    } catch (error) {
      recordTransportFailure(error);
      throw error;
    }
  };
}

const READ_METHODS = new Set([
  "GetAccount", "ListProviders", "GetModelInfo", "ListConversations", "GetTranscript",
]);
const READ_RETRY_DELAYS = [200, 800];
function waitForRetry(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    const aborted = () => {
      clearTimeout(timer);
      signal.removeEventListener("abort", aborted);
      reject(signal.reason);
    };
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", aborted);
      resolve();
    }, ms);
    signal.addEventListener("abort", aborted, { once: true });
    if (signal.aborted) aborted();
  });
}

const retryReads: Interceptor = (next) => async (req) => {
  const delays = !req.stream && req.service.typeName === BruhService.typeName && READ_METHODS.has(req.method.name)
    ? READ_RETRY_DELAYS : [];
  for (let attempt = 0; ; attempt++) {
    req.signal.throwIfAborted();
    try {
      return await next(req);
    } catch (error) {
      const transient = (typeof error === "object" && error !== null && transportFailures.has(error)) ||
        (error instanceof ConnectError && error.code === Code.Unavailable);
      if (req.signal.aborted || !transient || attempt >= delays.length) throw error;
      await waitForRetry(delays[attempt], req.signal);
    }
  }
};

const options = {
  baseUrl: "/rpc",
  // A result's effects are `Any`s; an unknown field (a newer host's) is skipped.
  jsonOptions: { registry: effectsRegistry, ignoreUnknownFields: true },
  interceptors: [reportProgress, retryReads],
  fetch: async (input: RequestInfo | URL, init?: RequestInit) => {
    // The session cookie from `POST /api/login` authenticates every call.
    let response: Response;
    try {
      response = await globalThis.fetch(input, {
        ...init,
        credentials: "same-origin",
      });
    } catch (error) {
      recordTransportFailure(error);
      throw error;
    }
    // Keep unary consumption on the native Response. Firefox translates a
    // network error from a JS-wrapped body into AbortError in Response.json(),
    // losing the distinction between truncation and caller cancellation.
    // A known permanent HTTP failure must not become retryable merely because
    // its error body was interrupted too. 503 is the protocol's Unavailable.
    if (response.ok || response.status === 503) {
      response.json = withTransportErrors(response.json.bind(response));
      response.arrayBuffer = withTransportErrors(response.arrayBuffer.bind(response));
    }
    const onProgress = init?.signal && progress.get(init.signal);
    if (!onProgress || !response.body) return response;
    onProgress();
    const body = response.body.pipeThrough(
      new TransformStream<Uint8Array, Uint8Array>({
        transform(chunk, controller) {
          onProgress();
          controller.enqueue(chunk);
        },
      }),
    );
    return new Response(body, {
      status: response.status,
      statusText: response.statusText,
      headers: response.headers,
    });
  },
};

export const transport = createConnectTransport(options);

export const client = createClient(BruhService, transport);

/**
 * The same calls in protobuf binary. Browser input is the one request that
 * carries JSON numbers, and the server cannot decode JSON numbers: its build
 * enables serde_json's arbitrary_precision, which its JSON codec does not
 * support. Binary needs no JSON at all.
 */
export const binaryClient = createClient(
  BruhService,
  createConnectTransport({ ...options, useBinaryFormat: true }),
);

/** A command's failure, as the human should read it. */
export function errorMessage(error: unknown): string {
  if (error instanceof ConnectError)
    return error.rawMessage || `Request failed (${Code[error.code]})`;
  return error instanceof Error ? error.message : String(error);
}

export function isCode(error: unknown, code: Code): boolean {
  return ConnectError.from(error).code === code;
}

export { Code };
