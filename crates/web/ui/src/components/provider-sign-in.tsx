import { useEffect, useRef, useState, type FormEvent } from "react";
import { Code, ConnectError } from "@connectrpc/connect";
import { client } from "@/lib/rpc";
import { providerLabel, type ProviderId } from "@/lib/provider";
import "./provider-sign-in.css";

function safeAuthorizationLink(input: string): string | undefined {
  try {
    const url = new URL(input);
    if (url.username || url.password) return;
    if (url.protocol === "https:" || (url.protocol === "http:" &&
      (url.hostname === "localhost" || url.hostname === "[::1]" || /^127\.(\d{1,3}\.){2}\d{1,3}$/.test(url.hostname))))
      return url.href;
  } catch {
    // Never include a bad authorization URL in an error message.
  }
}

function signInError(error: unknown): string {
  switch (ConnectError.from(error).code) {
    case Code.ResourceExhausted: return "Another provider sign-in is in progress.";
    case Code.DeadlineExceeded: return "Provider sign-in timed out. Start again to retry.";
    default: return "Provider sign-in failed. Start again to retry.";
  }
}

export function ProviderSignIn({ id, notice, autoFocus, onComplete }: {
  id: ProviderId;
  notice?: string;
  autoFocus?: boolean;
  onComplete: () => void;
}) {
  const active = useRef<AbortController | null>(null);
  const [pending, setPending] = useState(false);
  const [authorization, setAuthorization] = useState<{ url: string; inputHandle: string }>();
  const [value, setValue] = useState("");
  const [submitted, setSubmitted] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => () => active.current?.abort(), []);

  function stop() {
    active.current?.abort();
    active.current = null;
    setPending(false);
    setAuthorization(undefined);
    setValue("");
    setSubmitted(false);
  }

  async function start() {
    if (active.current) return;
    const attempt = new AbortController();
    active.current = attempt;
    setPending(true);
    setError("");
    try {
      for await (const response of client.startProviderLogin({ provider: id }, {
        signal: attempt.signal, timeoutMs: 310000,
      })) {
        if (attempt.signal.aborted) return;
        if (response.update.case === "authorization") {
          const { inputHandle } = response.update.value;
          const url = safeAuthorizationLink(response.update.value.url);
          if (!url || !inputHandle) throw new Error("Invalid sign-in offer");
          setAuthorization({ url, inputHandle });
        } else if (response.update.case === "completed") {
          stop();
          onComplete();
          return;
        }
      }
      throw new Error("Sign-in stream ended without a result");
    } catch (e) {
      if (!attempt.signal.aborted) {
        stop();
        setError(signInError(e));
      }
    }
  }

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const attempt = active.current;
    if (!attempt || !authorization || submitted || !value.trim()) return;
    setSubmitted(true);
    setValue("");
    try {
      await client.submitProviderLogin({ inputHandle: authorization.inputHandle, value }, {
        signal: attempt.signal, timeoutMs: 15000,
      });
    } catch (e) {
      // A browser callback can win the race; let the stream report its result.
      if (attempt.signal.aborted || ConnectError.from(e).code === Code.NotFound) return;
      stop();
      setError("Could not submit the redirect URL or code. Start again to retry.");
    }
  }

  return (
    <div className="provider-sign-in">
      {error && <p role="alert">{error}</p>}
      {pending ? (
        <>
          {notice && <p>{notice}</p>}
          {authorization ? (
            <>
              <a href={authorization.url} target="_blank" rel="noopener noreferrer">
                Open provider authorization
              </a>
              <p>If the browser cannot reach the callback, paste the final redirect URL or authorization code here.</p>
              {submitted ? <p role="status">Waiting for the provider…</p> : (
                <form onSubmit={submit}>
                  <input aria-label="Redirect URL or authorization code" type="password"
                    autoComplete="off" maxLength={8192} value={value}
                    onChange={(event) => setValue(event.target.value)} />
                  <button type="submit" disabled={!value.trim()}>Submit</button>
                </form>
              )}
            </>
          ) : <p role="status">Starting sign-in…</p>}
          <button type="button" onClick={stop}>Cancel sign-in</button>
        </>
      ) : <button autoFocus={autoFocus} type="button" onClick={start} aria-label={"Sign in to " + providerLabel(id)}>Sign in</button>}
    </div>
  );
}
