// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { create } from "@bufbuild/protobuf";
import {
  SecretDecision,
  SecretItemKind,
  SecretOriginMatch,
  SecretStateSchema,
  VaultState,
} from "@/gen/bruh/web/v1/web_pb";

vi.mock("@/lib/rpc", async (original) => {
  const actual = await original<typeof import("@/lib/rpc")>();
  return {
    ...actual,
    client: {
      resolveSecretRequest: vi.fn(async () => ({})),
      unlockVault: vi.fn(async () => ({})),
      lockVault: vi.fn(async () => ({})),
      syncVault: vi.fn(async () => ({})),
      revokeSecretLease: vi.fn(async () => ({})),
    },
  };
});

import { client } from "@/lib/rpc";
import { SecretPrompts, SecretsDialog, SecretsPill } from "./secrets";

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.mocked(client.resolveSecretRequest).mockClear();
  vi.mocked(client.unlockVault).mockClear();
  vi.mocked(client.lockVault).mockClear();
  vi.mocked(client.syncVault).mockClear();
  vi.mocked(client.revokeSecretLease).mockClear();
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

const btn = (text: string, scope: ParentNode = document) =>
  [...scope.querySelectorAll("button")].find((b) => b.textContent?.includes(text))!;

describe("SecretPrompts & SecretsDialog", () => {
  it("renders approval metadata, origin warnings, and triggers Approve once / 5m / Deny", async () => {
    const secrets = create(SecretStateSchema, {
      pendingRequests: [{
        id: "req-1",
        createdAtMs: 10n,
        kind: {
          case: "approval",
          value: {
            agent: "scout",
            target: { kind: { case: "browser", value: { origin: "https://evil.example", tlsVerified: true } } },
            items: [{
              vault: "bitwarden",
              itemId: "id-1",
              itemName: "Bank Login",
              itemKind: SecretItemKind.LOGIN,
              folder: "Finance",
              username: "bob@example.com",
              hosts: ["bank.example"],
              fields: ["username", "password", "totp"],
              originMatch: SecretOriginMatch.MISMATCH,
              warnings: ["Requested origin `https://evil.example` does not match saved hosts (bank.example)."],
            }],
          },
        },
      }],
    });

    await act(async () =>
      root.render(<SecretPrompts conversationId="conv-1" secrets={secrets} connected />),
    );

    const card = container.querySelector(".secret-prompt-card")!;
    expect(card.textContent).toContain("scout");
    expect(card.textContent).toContain("Browser · https://evil.example");
    expect(card.textContent).toContain("Bank Login");
    expect(card.textContent).toContain("Finance");
    expect(card.textContent).toContain("bob@example.com");
    expect(card.textContent).toContain("username, password, totp");
    expect(card.textContent).toContain("⚠ Origin mismatch");
    expect(card.textContent).toContain("does not match saved hosts");

    await act(async () => btn("Approve once", container).click());
    expect(client.resolveSecretRequest).toHaveBeenCalledWith({
      conversationId: "conv-1",
      requestId: "req-1",
      decision: SecretDecision.APPROVE_ONCE,
      denyReason: "",
    });

    await act(async () => btn("Approve 5m", container).click());
    expect(client.resolveSecretRequest).toHaveBeenCalledWith({
      conversationId: "conv-1",
      requestId: "req-1",
      decision: SecretDecision.APPROVE_LEASE,
      ttlSecs: 300n,
      denyReason: "",
    });

    await act(async () => btn("Deny", container).click());
    expect(client.resolveSecretRequest).toHaveBeenCalledWith({
      conversationId: "conv-1",
      requestId: "req-1",
      decision: SecretDecision.DENY,
      denyReason: "",
    });
  });

  it("renders masked unlock card, never persists password, and supports Cancel", async () => {
    const secrets = create(SecretStateSchema, {
      pendingRequests: [{
        id: "req-unlock",
        createdAtMs: 20n,
        kind: {
          case: "unlock",
          value: { agent: "root", vault: "bitwarden", reason: "Need credentials for GitHub" },
        },
      }],
    });

    await act(async () =>
      root.render(<SecretPrompts conversationId="conv-1" secrets={secrets} connected />),
    );

    const input = container.querySelector<HTMLInputElement>('input[type="password"]')!;
    expect(input.autocomplete).toBe("off");
    expect(container.textContent).toContain("Unlock vault bitwarden");
    expect(container.textContent).toContain("Need credentials for GitHub");

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, "hunter2");
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => input.form!.requestSubmit());
    expect(client.unlockVault).toHaveBeenCalledWith({
      conversationId: "conv-1",
      vault: "bitwarden",
      password: "hunter2",
    });
    expect(input.value).toBe("");
    expect(localStorage.length).toBe(0);
    expect(sessionStorage.length).toBe(0);

    await act(async () => btn("Cancel", container).click());
    expect(client.resolveSecretRequest).toHaveBeenCalledWith({
      conversationId: "conv-1",
      requestId: "req-unlock",
      decision: SecretDecision.DENY,
      denyReason: "cancelled",
    });
  });

  it("renders SecretsPill and SecretsDialog with Lock, Sync, and Revoke actions", async () => {
    const secrets = create(SecretStateSchema, {
      vaults: [
        { id: "bw", kind: "bitwarden", state: VaultState.UNLOCKED, reason: "", canUnlockInteractive: false },
        { id: "rbw", kind: "rbw", state: VaultState.LOCKED, reason: "locked", canUnlockInteractive: true },
      ],
      activeLeases: [{
        id: "lease-1",
        agent: "root",
        vault: "bw",
        itemId: "i1",
        itemName: "GitHub",
        targetLabel: "Browser · https://github.com",
        expiresInSecs: 240n,
        fields: ["password"],
      }],
    });

    await act(async () =>
      root.render(
        <>
          <SecretsPill secrets={secrets} onClick={() => {}} />
          <SecretsDialog open onOpenChange={() => {}} conversationId="conv-1" secrets={secrets} connected />
        </>,
      ),
    );

    expect(container.querySelector(".secrets-pill")?.textContent).toContain("Secrets · 1");
    await act(async () => btn("Sync", document).click());
    expect(client.syncVault).toHaveBeenCalledWith({ conversationId: "conv-1", vault: "bw" });

    await act(async () => btn("Lock", document).click());
    expect(client.lockVault).toHaveBeenCalledWith({ conversationId: "conv-1", vault: "bw" });

    await act(async () => {
      const revokeBtn = [...document.querySelectorAll<HTMLButtonElement>(".secrets-dialog button")].find(
        (b) => b.textContent?.trim() === "Revoke",
      )!;
      revokeBtn.click();
    });
    expect(client.revokeSecretLease).toHaveBeenCalledWith({ conversationId: "conv-1", leaseId: "lease-1" });

    await act(async () => btn("Revoke all", document).click());
    expect(client.revokeSecretLease).toHaveBeenCalledWith({ conversationId: "conv-1", leaseId: "" });
  });
});
