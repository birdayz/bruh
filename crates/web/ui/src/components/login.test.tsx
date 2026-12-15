// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { connectionNote, Login, loginError } from "./login";

const clipboard = vi.hoisted(() => ({ copyText: vi.fn<(text: string) => Promise<boolean>>() }));
vi.mock("@/lib/clipboard", () => clipboard);

let root: Root;
let container: HTMLDivElement;
let onLogin: ReturnType<typeof vi.fn<() => Promise<void>>>;
let fetcher: ReturnType<typeof vi.fn<typeof globalThis.fetch>>;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  onLogin = vi.fn(async () => {});
  fetcher = vi.fn(async () => new Response(null, { status: 204 }));
  vi.stubGlobal("fetch", fetcher);
  clipboard.copyText.mockReset();
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

const render = (loading = false) => act(async () => root.render(<Login loading={loading} onLogin={onLogin} />));
const field = () => container.querySelector<HTMLInputElement>("#access-key")!;
const submit = () => container.querySelector<HTMLButtonElement>(".primary-button")!;
const buttonLabelled = (label: string) => container.querySelector<HTMLButtonElement>(`button[aria-label="${label}"]`)!;
async function type(value: string) {
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(field(), value);
    field().dispatchEvent(new Event("input", { bubbles: true }));
  });
}
const send = () => act(async () => container.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true })));

it("asks for the access key and offers Sign in only once there is one", async () => {
  await render();
  expect(container.querySelector("h1")?.textContent).toBe("Sign in");
  expect(container.querySelector("label[for='access-key']")?.textContent).toBe("Access key");
  expect(field().type).toBe("password");
  expect(field().autocomplete).toBe("current-password");
  expect(submit().textContent).toBe("Sign in");
  expect(submit().disabled).toBe(true);
  await type("   ");
  expect(submit().disabled).toBe(true);
  await type("fixture-key");
  expect(submit().disabled).toBe(false);
});

it("signs in with the trimmed key as a bearer token, then clears it and reports the sign-in", async () => {
  await render();
  await type("  fixture-key  ");
  await send();
  expect(fetcher).toHaveBeenCalledExactlyOnceWith("/api/login", expect.objectContaining({
    method: "POST",
    headers: { authorization: "Bearer fixture-key" },
    credentials: "same-origin",
  }));
  expect(onLogin).toHaveBeenCalledOnce();
  expect(field().value).toBe("");
});

it("says it is signing in while the server answers, and opens nothing before it does", async () => {
  let answer!: (response: Response) => void;
  fetcher.mockImplementationOnce(() => new Promise((resolve) => { answer = resolve; }));
  await render();
  await type("fixture-key");
  await send();
  expect(submit().textContent).toBe("Signing in…");
  expect(submit().disabled).toBe(true);
  expect(container.querySelector("form")?.getAttribute("aria-busy")).toBe("true");
  expect(onLogin).not.toHaveBeenCalled();
  await act(async () => answer(new Response(null, { status: 204 })));
  expect(onLogin).toHaveBeenCalledOnce();
});

it("shows the server's reason, keeps the key to correct, and puts the cursor back in the field", async () => {
  fetcher.mockResolvedValueOnce(new Response("That access key is not correct", { status: 401 }));
  await render();
  await type("wrong-key");
  await send();
  const alert = container.querySelector('[role="alert"]')!;
  expect(alert.textContent).toBe("That access key is not correct");
  expect(alert.classList.contains("login-error")).toBe(true);
  expect(field().value).toBe("wrong-key");
  expect(field().getAttribute("aria-invalid")).toBe("true");
  expect(field().getAttribute("aria-describedby")).toContain(alert.id);
  expect(document.activeElement).toBe(field());
  expect(onLogin).not.toHaveBeenCalled();
  expect(submit().textContent).toBe("Sign in");
  // Typing again starts over: the next attempt clears the message.
  fetcher.mockResolvedValueOnce(new Response(null, { status: 204 }));
  await send();
  expect(container.querySelector('[role="alert"]')).toBeNull();
  expect(field().getAttribute("aria-invalid")).toBeNull();
});

it("reports a failure of onLogin like a refused key", async () => {
  onLogin.mockRejectedValueOnce(new Error("[unavailable] Server closed"));
  await render();
  await type("fixture-key");
  await send();
  expect(container.querySelector(".login-error")?.textContent).toBe("[unavailable] Server closed");
});

it.each([
  [new TypeError("Failed to fetch"), "Cannot reach the server."],
  [new DOMException("signal timed out", "TimeoutError"), "The server did not respond."],
  [new DOMException("aborted", "AbortError"), "The server did not respond."],
  [new Error("Request failed (500)"), "Request failed (500)"],
  [new Error(""), "Sign-in failed."],
  ["odd", "Sign-in failed."],
])("words %s as %s", (error, message) => {
  expect(loginError(error)).toBe(message);
});

it("shows and hides the key on request", async () => {
  await render();
  const toggle = () => container.querySelector<HTMLButtonElement>("button[aria-pressed]")!;
  expect(toggle().getAttribute("aria-label")).toBe("Show key");
  expect(toggle().type).toBe("button");
  await act(async () => toggle().click());
  expect(field().type).toBe("text");
  expect(toggle().getAttribute("aria-label")).toBe("Hide key");
  expect(toggle().getAttribute("aria-pressed")).toBe("true");
  await act(async () => toggle().click());
  expect(field().type).toBe("password");
});

it("keeps Enter in the key field submitting the form, as the page's own tests rely on", async () => {
  await render();
  await type("fixture-key");
  expect(field().form).toBe(container.querySelector("form"));
  const buttons = [...container.querySelectorAll<HTMLButtonElement>("form button")];
  // The first button that submits is Sign in: the toggle never does.
  expect(buttons.find((button) => button.type === "submit")).toBe(submit());
});

it("tells where the key lives and copies the command that prints it", async () => {
  clipboard.copyText.mockResolvedValue(true);
  await render();
  const notes = container.querySelector(".login-notes")!;
  expect(notes.querySelector("h2")?.textContent).toBe("Key location");
  expect(notes.querySelector(".login-command code")?.textContent).toBe("cat ~/.bruh/web-token");
  expect(notes.textContent).toContain("BRUH_WEB_TOKEN");
  await act(async () => buttonLabelled("Copy command").click());
  expect(clipboard.copyText).toHaveBeenCalledExactlyOnceWith("cat ~/.bruh/web-token");
  expect(container.querySelector(".login-command [role='status']")?.textContent).toBe("Copied");
});

it("leaves the command selected where nothing can copy it", async () => {
  clipboard.copyText.mockResolvedValue(false);
  await render();
  await act(async () => buttonLabelled("Copy command").click());
  expect(container.querySelector(".login-command [role='status']")?.textContent).toBe("Could not copy. The command is selected.");
  expect(window.getSelection()?.toString()).toBe("cat ~/.bruh/web-token");
});

it("reports the address the page was served from, with HTTPS or HTTP as the page knows it", async () => {
  await render();
  const facts = Object.fromEntries([...container.querySelectorAll(".login-facts > div")].map((row) => [row.querySelector("dt")!.textContent, row.querySelector("dd")!]));
  expect(facts.Server.textContent).toBe(window.location.host);
  // The test page is served from localhost.
  expect(facts.Connection.textContent).toBe("HTTP");
  expect(facts.Connection.getAttribute("data-tone")).toBe("plain");
  expect(facts.Storage.textContent).toContain("HttpOnly cookie");
});

it.each([
  ["https:", "bruh.example.com", "HTTPS", "secure"],
  ["http:", "localhost", "HTTP", "plain"],
  ["http:", "127.0.0.1", "HTTP", "plain"],
  ["http:", "127.8.0.9", "HTTP", "plain"],
  ["http:", "[::1]", "HTTP", "plain"],
  ["http:", "192.168.1.20", "HTTP does not encrypt this connection.", "warn"],
  ["http:", "100.64.0.1", "HTTP does not encrypt this connection.", "warn"],
  ["http:", "workstation", "HTTP does not encrypt this connection.", "warn"],
  ["http:", "bruh.example.com", "HTTP does not encrypt this connection.", "warn"],
])("describes %s//%s as %s", (protocol, hostname, summary, tone) => {
  expect(connectionNote({ protocol, hostname })).toEqual({ summary, tone });
});

it("waits for the session without offering the form", async () => {
  await render(true);
  expect(container.querySelector(".login-loading")?.textContent).toBe("Checking session…");
  expect(container.querySelector(".login-loading")?.getAttribute("role")).toBe("status");
  expect(container.querySelector("form")).toBeNull();
  expect(container.querySelector("#access-key")).toBeNull();
  expect(container.querySelector(".login-wordmark .brand-wordmark")?.getAttribute("aria-label")).toBe("bruh");
});

it("keeps the landscape decorative", async () => {
  await render();
  const art = container.querySelector(".login-art")!;
  expect(art.getAttribute("aria-hidden")).toBe("true");
  expect(art.querySelector("svg")).not.toBeNull();
});
