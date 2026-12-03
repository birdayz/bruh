// @vitest-environment jsdom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, it, vi } from "vitest";
import { TranscriptBlock } from "./transcript";

vi.mock("./ai-elements/message", () => ({
  Message: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
  MessageContent: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
  MessageResponse: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
}));

it("labels a reply and shows its body once after acceptance", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  const el = document.createElement("div");
  const root = createRoot(el);
  try {
    await act(() => root.render(
      <TranscriptBlock block={{ key: 1, kind: "user", text: "unique reply body", origin: "agent", sender: { name: "helper", kind: "reply" } }} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => "red"} />,
    ));
    expect(el.querySelector(".agent-badge")?.textContent).toBe("REPLY");
    expect(el.querySelector(".agent-message-heading strong")?.textContent).toBe("helper");
    expect(el.textContent?.match(/unique reply body/g)).toHaveLength(1);
    expect(el.textContent).not.toContain("NOTE");
    expect(el.textContent).not.toContain("REQUEST");
  } finally {
    await act(() => root.unmount());
    vi.unstubAllGlobals();
  }
});

it("shows a geoloc indicator on a user bubble when geoloc was included", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  const el = document.createElement("div");
  const root = createRoot(el);
  try {
    await act(() =>
      root.render(
        <TranscriptBlock
          block={{
            key: 2,
            kind: "user",
            text: "Hello from Kyoto",
            geoloc: '{"lat":35.013,"lon":135.607,"tz":"Asia/Tokyo"}',
          }}
          onPreview={() => {}}
          showIdentity={false}
          speaker={null}
          colorOf={() => "red"}
        />,
      ),
    );
    const badge = el.querySelector(".user-geoloc");
    expect(badge).not.toBeNull();
    expect(badge?.getAttribute("title")).toBe(
      "Location included: 35.013, 135.607 · Asia/Tokyo",
    );
  } finally {
    await act(() => root.unmount());
    vi.unstubAllGlobals();
  }
});

it("shows browser steps handed over with a message as a collapsed card", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  const el = document.createElement("div");
  const root = createRoot(el);
  try {
    await act(() =>
      root.render(
        <TranscriptBlock
          block={{
            key: 3,
            kind: "user",
            text: "",
            browserActivity: { agent: "root", steps: ["Navigated to https://example.com", "Clicked button \"Pay\""], total: 52 },
          }}
          onPreview={() => {}}
          showIdentity={false}
          speaker={null}
          colorOf={() => "red"}
        />,
      ),
    );
    const card = el.querySelector<HTMLDetailsElement>("details.browser-activity")!;
    expect(card.open).toBe(false);
    expect(card.querySelector("summary")?.textContent).toBe("Browser activity · 52 stepsroot");
    expect([...card.querySelectorAll("li")].map((li) => li.textContent)).toEqual(["Navigated to https://example.com", "Clicked button \"Pay\""]);
    expect(card.querySelector("p")?.textContent).toBe("…and 50 more steps");
    // No empty bubble for a message that is only steps.
    expect(el.querySelector(".message-actions")).toBeNull();
  } finally {
    await act(() => root.unmount());
    vi.unstubAllGlobals();
  }
});
