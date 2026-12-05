// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const rpc = vi.hoisted(() => ({
  startProviderLogin: vi.fn(),
  submitProviderLogin: vi.fn(),
}));
vi.mock("@/lib/rpc", () => ({ client: rpc }));
import { ProviderSignIn } from "./provider-sign-in";

const id = { type: "fixture", name: "work" };
const url = "https://identity.example/authorize?state=private";
const authorization = (link = url) => ({
  update: { case: "authorization", value: { url: link, inputHandle: "caller-only" } },
});
const completed = { update: { case: "completed", value: {} } };
let root: Root;
let container: HTMLDivElement;
const onComplete = vi.fn();
const button = (label: string) => [...container.querySelectorAll("button")].find((item) => item.textContent === label)!;

beforeEach(async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  rpc.startProviderLogin.mockReset();
  rpc.submitProviderLogin.mockReset();
  onComplete.mockReset();
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root.render(<ProviderSignIn id={id} notice="Review provider guidance." onComplete={onComplete} />));
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

it("shows the notice and opens the authorization link without a referrer, then submits once", async () => {
  let done!: () => void;
  const submitted = new Promise<void>((resolve) => { done = resolve; });
  rpc.startProviderLogin.mockImplementation(async function* () {
    yield authorization();
    await submitted;
    yield completed;
  });
  rpc.submitProviderLogin.mockImplementation(async () => done());
  await act(async () => button("Sign in").click());
  expect(rpc.startProviderLogin.mock.calls[0][0]).toEqual({ provider: id });
  expect(container.textContent).toContain("Review provider guidance.");
  const link = container.querySelector("a")!;
  expect(link.href).toBe(url);
  expect(link.target).toBe("_blank");
  expect(link.rel).toContain("noreferrer");

  const field = container.querySelector("input")!;
  expect(field.type).toBe("password");
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(field, "callback-code");
    field.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => button("Submit").click());
  expect(rpc.submitProviderLogin).toHaveBeenCalledTimes(1);
  expect(rpc.submitProviderLogin.mock.calls[0][0]).toEqual({ inputHandle: "caller-only", value: "callback-code" });
  expect(onComplete).toHaveBeenCalledTimes(1);
  expect(container.querySelector("input, a")).toBeNull();
});

it("cancels the owned stream when the user cancels or closes the panel", async () => {
  const signals: AbortSignal[] = [];
  rpc.startProviderLogin.mockImplementation(async function* (_request, { signal }) {
    signals.push(signal);
    yield authorization();
    if (!signal.aborted) await new Promise((resolve) => signal.addEventListener("abort", resolve, { once: true }));
    yield completed; // A late frame cannot complete a canceled flow.
  });
  await act(async () => button("Sign in").click());
  await act(async () => button("Cancel sign-in").click());
  expect(signals[0].aborted).toBe(true);
  expect(container.querySelector("input, a")).toBeNull();
  expect(onComplete).not.toHaveBeenCalled();
  await act(async () => button("Sign in").click());
  await act(async () => root.render(null));
  expect(signals[1].aborted).toBe(true);
  expect(onComplete).not.toHaveBeenCalled();
});

it("does not render a dangerous URL or echo raw provider errors", async () => {
  rpc.startProviderLogin.mockImplementation(async function* () {
    yield authorization("javascript:example-private-query");
  });
  await act(async () => button("Sign in").click());
  expect(container.querySelector("a")).toBeNull();
  expect(container.querySelector('[role="alert"]')!.textContent).toContain("failed");
  expect(container.textContent).not.toContain("example-private-query");
});
