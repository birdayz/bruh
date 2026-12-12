import { useEffect, useId, useRef, useState } from "react";
import {
  ArrowRight,
  Check,
  CircleAlert,
  Copy,
  Eye,
  EyeOff,
  KeyRound,
  LoaderCircle,
} from "lucide-react";
import { api } from "@/lib/api";
import { copyText } from "@/lib/clipboard";
import { Wordmark } from "./brand";
import { Landscape } from "./landscape";

/** Prints the key where the server keeps it. */
const KEY_COMMAND = "cat ~/.bruh/web-token";

/**
 * What the page can say about its own connection, and no more: whether HTTPS
 * protects it. Plain HTTP to this device (loopback) is just HTTP; to anywhere
 * else it is a warning.
 */
export function connectionNote({ protocol, hostname }: Pick<Location, "protocol" | "hostname">): {
  summary: string;
  tone: "secure" | "plain" | "warn";
} {
  if (protocol === "https:") return { summary: "HTTPS", tone: "secure" };
  if (/^(localhost|127(\.\d{1,3}){3}|\[::1\])$/i.test(hostname)) return { summary: "HTTP", tone: "plain" };
  return { summary: "HTTP does not encrypt this connection.", tone: "warn" };
}

/** Says why a sign-in failed: the server's reason, or what the browser could not do. */
export function loginError(error: unknown): string {
  if (error instanceof DOMException && (error.name === "TimeoutError" || error.name === "AbortError"))
    return "The server did not respond.";
  if (error instanceof TypeError) return "Cannot reach the server.";
  return (error instanceof Error && error.message) || "Sign-in failed.";
}

/** A shell command to run on the host, with a button to copy it. */
function CommandLine({ command }: { command: string }) {
  const [copied, setCopied] = useState<"copied" | "failed" | null>(null);
  const code = useRef<HTMLElement>(null);
  const timer = useRef(0);
  useEffect(() => () => window.clearTimeout(timer.current), []);
  const copy = async () => {
    const done = await copyText(command);
    // Where nothing can copy, leave the command selected for the person to.
    if (!done && code.current) window.getSelection()?.selectAllChildren(code.current);
    setCopied(done ? "copied" : "failed");
    window.clearTimeout(timer.current);
    timer.current = window.setTimeout(() => setCopied(null), 2500);
  };
  return (
    <div className="login-command">
      <span aria-hidden="true">$</span>
      <code ref={code}>{command}</code>
      <button type="button" className="icon-button" aria-label="Copy command" onClick={() => void copy()}>
        {copied === "copied" ? <Check size={16} aria-hidden="true" /> : <Copy size={16} aria-hidden="true" />}
      </button>
      <span className="sr-only" role="status">
        {copied === "copied" ? "Copied" : copied === "failed" ? "Could not copy. The command is selected." : ""}
      </span>
    </div>
  );
}

/**
 * The sign-in screen: the host's access key for a session cookie. Shown to
 * whoever is not signed in, a widget preview's visitor included. `loading` is
 * the wait for the first answer about the session.
 */
export function Login({
  loading,
  onLogin,
}: {
  loading: boolean;
  onLogin: () => Promise<void>;
}) {
  const [key, setKey] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [reveal, setReveal] = useState(false);
  const field = useRef<HTMLInputElement>(null);
  const id = useId();
  const connection = connectionNote(window.location);
  const submit = async (e: React.FormEvent) => {
    e.preventDefault();
    setBusy(true);
    setError("");
    try {
      await api("login", {
        method: "POST",
        headers: { authorization: `Bearer ${key.trim()}` },
      });
      setKey("");
      await onLogin();
    } catch (e) {
      setError(loginError(e));
      field.current?.focus();
    } finally {
      setBusy(false);
    }
  };
  return (
    <main className="login-screen">
      <div className="login-header">
        <div className="login-wordmark">
          <Wordmark />
        </div>
      </div>
      {loading ? (
        <div className="login-body">
          <div className="login-loading" role="status">
            <LoaderCircle className="animate-spin" size={18} aria-hidden="true" />
            Checking session…
          </div>
        </div>
      ) : (
        <div className="login-body">
          <section className="login-card" aria-labelledby={`${id}-title`}>
            <h1 id={`${id}-title`}>Sign in</h1>
            <form onSubmit={(e) => void submit(e)} aria-busy={busy}>
              <label htmlFor="access-key">Access key</label>
              <div className="login-input" data-invalid={error ? "" : undefined}>
                <KeyRound size={18} aria-hidden="true" />
                <input
                  id="access-key"
                  ref={field}
                  type={reveal ? "text" : "password"}
                  value={key}
                  onChange={(e) => setKey(e.target.value)}
                  autoComplete="current-password"
                  autoCapitalize="off"
                  autoCorrect="off"
                  spellCheck={false}
                  aria-invalid={error ? true : undefined}
                  aria-describedby={`${id}-hint${error ? ` ${id}-error` : ""}`}
                  autoFocus
                  required
                />
                <button
                  type="button"
                  className="icon-button"
                  aria-label={reveal ? "Hide key" : "Show key"}
                  aria-pressed={reveal}
                  onClick={() => setReveal((shown) => !shown)}
                >
                  {reveal ? <EyeOff size={17} aria-hidden="true" /> : <Eye size={17} aria-hidden="true" />}
                </button>
              </div>
              {error && (
                <p role="alert" id={`${id}-error`} className="login-error">
                  <CircleAlert size={15} aria-hidden="true" />
                  {error}
                </p>
              )}
              <p id={`${id}-hint`} className="login-hint">
                Keep it private. It gives access to this host’s tools and conversations.
              </p>
              <button className="primary-button" disabled={busy || !key.trim()}>
                {busy ? "Signing in…" : "Sign in"}
                {busy ? (
                  <LoaderCircle size={17} className="animate-spin" aria-hidden="true" />
                ) : (
                  <ArrowRight size={17} aria-hidden="true" />
                )}
              </button>
            </form>
          </section>
          <aside className="login-notes" aria-label="Key location and connection">
            <section>
              <h2>Key location</h2>
              <p>On the machine that runs bruh:</p>
              <CommandLine command={KEY_COMMAND} />
              <p className="login-note">
                A server started with <code>BRUH_WEB_TOKEN</code> uses that value instead.
              </p>
            </section>
            <dl className="login-facts">
              <div>
                <dt>Server</dt>
                <dd className="login-host">{window.location.host}</dd>
              </div>
              <div>
                <dt>Connection</dt>
                <dd data-tone={connection.tone}>
                  <i aria-hidden="true" />
                  {connection.summary}
                </dd>
              </div>
              <div>
                <dt>Storage</dt>
                <dd>HttpOnly cookie in this browser, never in a URL or page storage.</dd>
              </div>
            </dl>
          </aside>
        </div>
      )}
      <div className="login-art" aria-hidden="true">
        <Landscape className="login-landscape" />
      </div>
    </main>
  );
}
