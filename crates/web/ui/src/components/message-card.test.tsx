// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { create, fromJson, type JsonValue } from "@bufbuild/protobuf";
import { AgentSender_Kind, EntrySchema, Message_Origin, Message_Role, ToolResultSchema } from "@/gen/bruh/web/v1/web_pb";
import { CommitSchema, MessageSentSchema, MessageSent_Kind } from "@/gen/bruh/web/v1/effects_pb";
import { blocksOf, effectsRegistry, packEffect, requestTargets } from "@/lib/chat";
import { TranscriptBlock } from "./transcript";
// A ToolResult in proto3 JSON, as the host writes it (crates/web's effects tests).
import scriptWire from "./message-script-result.json";

let root: Root;
let el: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  el = document.createElement("div");
  document.body.append(el);
  root = createRoot(el);
});
afterEach(async () => {
  await act(async () => root.unmount());
  el.remove();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

type Entries = Parameters<typeof blocksOf>[0];
/** The whole transcript, as the app renders it: each block with its reply's target. */
const render = (entries: Entries) => {
  const { blocks } = blocksOf(entries, 0);
  const targets = requestTargets(blocks);
  return act(async () => root.render(<>{blocks.map((block) => (
    <TranscriptBlock key={block.key} block={block} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => "red"} requestTarget={targets.get(block.key)} />
  ))}</>));
};
const summary = (card: Element) => [...card.querySelector(".message-card-summary")!.children].map((c) => c.textContent);
const call = (id: string, source = "await agents.ask('tests', 'Run the settings suite.')") =>
  create(EntrySchema, { kind: { case: "toolCall", value: { id, name: "script", args: JSON.stringify({ source }) } } });
const execution = (calls: object[] = []) => JSON.stringify({ kind: "code_execution", language: "typescript", source: "", calls, logs: [] });
const result = (id: string, effects: ReturnType<typeof packEffect>[], calls: object[] = []) =>
  create(EntrySchema, { kind: { case: "toolResult", value: { id, output: "", presentationJson: execution(calls), effects } } });
const sent = (agent: string, request: string, body = "Do it.") =>
  packEffect(create(MessageSentSchema, { to: { case: "agent", value: agent }, kind: MessageSent_Kind.REQUEST, request, body, size: body.length }));
const reply = (name: string, request: string, text: string) => {
  const header = `[reply from ${name} to #${request}]\n`;
  return create(EntrySchema, { kind: { case: "message", value: {
    role: Message_Role.USER, origin: Message_Origin.AGENT, text: header + text,
    sender: { name, kind: AgentSender_Kind.REPLY, request, header },
  } } });
};

it("shows a script's messages from the host's wire form, in order: to whom, as what, and what came back", async () => {
  const wire = fromJson(ToolResultSchema, scriptWire as unknown as JsonValue, { registry: effectsRegistry });
  await render([call("call"), create(EntrySchema, { kind: { case: "toolResult", value: wire } })]);
  const cards = [...el.querySelectorAll(".tool-messages .message-card")];
  expect(cards.map(summary)).toEqual([
    ["Request #1", "→", "reviewer", "Review the changelog."],
    ["Note", "→", "Docs sites9f2c41e", "We ship at 16:00."],
    ["Request #2", "→", "tests", "Run the settings suite."],
    ["Request", "→", "untitleds0123456", "ä"],
  ]);
  expect(cards.map((card) => card.getAttribute("data-status"))).toEqual(["queued", "queued", "answered", "failed"]);
  expect(cards.map((card) => card.getAttribute("data-kind"))).toEqual(["request", "note", "request", "request"]);
  expect(el.querySelector(".tool-messages .effect-card-more")?.textContent).toBe("2 more messages not shown");
  // Open: the message, the answer and how much of it there is.
  await act(async () => cards[2].querySelector<HTMLElement>(".message-card-header")!.click());
  const bodies = [...cards[2].querySelectorAll(".message-card-body")].map((b) => b.textContent);
  expect(bodies).toEqual(["Run the settings suite.", "48 passed"]);
  expect(cards[2].querySelector(".message-card-answer .message-card-more")?.textContent).toBe("8.8 KB more, not shown");
  await act(async () => cards[3].querySelector<HTMLElement>(".message-card-header")!.click());
  expect(cards[3].querySelector(".message-card-failure")?.textContent).toBe("session request m-7 stopped");
  expect(cards[3].querySelector(".message-card-more")).toBeNull();
});

it("counts the body past what was kept", async () => {
  const body = "x".repeat(100);
  const note = create(MessageSentSchema, { to: { case: "agent", value: "a" }, kind: MessageSent_Kind.NOTE, body, size: 3000 });
  await render([call("call"), result("call", [packEffect(note)])]);
  const card = el.querySelector(".message-card")!;
  await act(async () => card.querySelector<HTMLElement>(".message-card-header")!.click());
  expect(card.querySelector(".message-card-more")?.textContent).toBe("2.8 KB more, not shown");
});

it("a reply links to the card of the request it answers: same agent and number, the latest before it", async () => {
  const scrolled: Element[] = [];
  // jsdom has no layout: record what would scroll.
  Element.prototype.scrollIntoView = function (this: Element) { scrolled.push(this); };
  await render([
    // The same name and number twice (an agent deleted and made again), and
    // another request to the same agent.
    call("a"), result("a", [sent("helper", "1", "first life"), sent("helper", "2", "other request")]),
    call("b"), result("b", [sent("helper", "1", "second life")]),
    reply("helper", "1", "Done."),
    // The same number to another agent, and the same name with another number.
    call("c"), result("c", [sent("tests", "7", "Run them.")], [{ name: "agents.spawn", arguments: JSON.stringify({ name: "worker", task: "Check it." }),
      result: JSON.stringify({ created: "Created worker. Request #4 queued for worker. Its final reply will arrive in your inbox.", request: 4 }), is_error: false }]),
    reply("worker", "4", "Checked."),
    reply("worker", "7", "Wrong pair."),
    reply("ghost", "9", "No card for this one."),
    // A later card with the same key does not take an earlier reply's link.
    call("d"), result("d", [sent("helper", "1", "third life")]),
  ]);
  const cards = [...el.querySelectorAll(".message-card")];
  const byBody = (body: string) => cards.find((card) => card.querySelector(".message-card-preview")?.textContent === body)!;
  expect(new Set(cards.map((card) => card.id)).size).toBe(cards.length);
  const links = [...el.querySelectorAll(".agent-message-answers")];
  expect(links.map((l) => [l.tagName, l.textContent])).toEqual([["BUTTON", "to #1"], ["BUTTON", "to #4"], ["SPAN", "to #7"], ["SPAN", "to #9"]]);
  // The reply's text is shown without its header.
  expect([...el.querySelectorAll(".agent-message-body")].map((b) => b.textContent)).toEqual(["Done.", "Checked.", "Wrong pair.", "No card for this one."]);
  await act(async () => (links[0] as HTMLElement).click());
  await act(async () => (links[1] as HTMLElement).click());
  expect(scrolled[0]).toBe(byBody("second life"));
  expect(scrolled[1]).toBe(el.querySelector(".agent-card"));
  delete (Element.prototype as Partial<Element>).scrollIntoView;
});

it("a reply that comes before its background script is collected links to the first card the collection brings", async () => {
  const scrolled: Element[] = [];
  Element.prototype.scrollIntoView = function (this: Element) { scrolled.push(this); };
  const collect = (id: string, effects: ReturnType<typeof packEffect>[]) => [
    create(EntrySchema, { kind: { case: "toolCall", value: { id, name: "tasks", args: JSON.stringify({ action: "collect", id: "t1" }) } } }),
    result(id, effects),
  ];
  await render([
    call("bg"), create(EntrySchema, { kind: { case: "toolResult", value: { id: "bg", output: JSON.stringify({ future_id: "t1" }) } } }),
    reply("helper", "3", "Done early."),
    ...collect("c1", [sent("helper", "3", "Do it.")]),
    ...collect("c2", [sent("helper", "3", "Do it again.")]),
  ]);
  const link = el.querySelector<HTMLButtonElement>("button.agent-message-answers")!;
  await act(async () => link.click());
  const first = [...el.querySelectorAll(".message-card")].find((card) => card.textContent?.includes("Do it.") && !card.textContent.includes("again"))!;
  expect(scrolled).toEqual([first]);
  delete (Element.prototype as Partial<Element>).scrollIntoView;
});

it("a reply to the task an agents call started links to that agent's card", async () => {
  const scrolled: Element[] = [];
  Element.prototype.scrollIntoView = function (this: Element) { scrolled.push(this); };
  await render([
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "a", name: "agents", args: JSON.stringify({ action: "create", name: "scout", task: "Find it." }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "a", output: "Created scout (mock/default/mock-1). Request #5 queued for scout. Its final reply will arrive in your inbox." } } }),
    reply("scout", "5", "Found it."),
  ]);
  const link = el.querySelector<HTMLButtonElement>("button.agent-message-answers")!;
  expect(link.textContent).toBe("to #5");
  await act(async () => link.click());
  expect(scrolled).toEqual([el.querySelector(".agent-card")]);
  delete (Element.prototype as Partial<Element>).scrollIntoView;
});

it("shows a session request's id, which sessions.wait takes", async () => {
  const ask = create(MessageSentSchema, { to: { case: "session", value: { id: "s0123456789ab", title: "Docs" } }, kind: MessageSent_Kind.REQUEST,
    request: "0b6e7c1e-3f1d-4a52-9d1b-6f7a2b1c9e10", body: "Still there?", size: 12, awaited: true });
  await render([call("call"), result("call", [packEffect(ask)])]);
  const card = el.querySelector(".message-card")!;
  expect(summary(card)[0]).toBe("Request");
  expect(card.getAttribute("data-status")).toBe("queued");
  await act(async () => card.querySelector<HTMLElement>(".message-card-header")!.click());
  expect(card.querySelector(".message-card-receipt code")?.textContent).toBe("0b6e7c1e-3f1d-4a52-9d1b-6f7a2b1c9e10");
});

it("a message effect without a receiver or a known kind is no card", async () => {
  const bad = [
    create(MessageSentSchema, { kind: MessageSent_Kind.NOTE, body: "nowhere" }),
    create(MessageSentSchema, { to: { case: "agent", value: "b" }, kind: MessageSent_Kind.UNSPECIFIED, body: "no kind" }),
    create(MessageSentSchema, { to: { case: "agent", value: "c" }, kind: 7 as MessageSent_Kind, body: "newer kind" }),
  ].map(packEffect);
  await render([call("call"), result("call", [sent("a", "1", "first"), ...bad, sent("d", "2", "last")])]);
  expect([...el.querySelectorAll(".message-card-preview")].map((p) => p.textContent)).toEqual(["first", "last"]);
});

it("a message from another session shows where it came from, unlike an agent of the same name", async () => {
  const header = "[session note #m-1 from root@6f1c (s9f2c41e0a7b5)]\n";
  await render([
    create(EntrySchema, { kind: { case: "message", value: {
      role: Message_Role.USER, origin: Message_Origin.AGENT, text: header + "    indented stays",
      sender: { name: "root", kind: AgentSender_Kind.NOTE, session: "s9f2c41e0a7b5", header, remote: true },
    } } }),
    create(EntrySchema, { kind: { case: "message", value: {
      role: Message_Role.USER, origin: Message_Origin.AGENT, text: "[note from root]\nlocal",
    } } }),
  ]);
  const [remote, local] = [...el.querySelectorAll(".agent-message")];
  expect(remote.getAttribute("data-remote")).toBe("true");
  expect(remote.querySelector("[aria-label=Session]")).not.toBeNull();
  expect(remote.querySelector(".agent-message-session")?.textContent).toBe("s9f2c41e");
  expect(remote.querySelector(".agent-message-session")?.getAttribute("title")).toBe("session s9f2c41e0a7b5");
  expect(remote.querySelector(".agent-message-body code, .agent-message-body pre")?.textContent?.trim()).toBe("indented stays");
  expect(local.getAttribute("data-remote")).toBeNull();
  expect(local.querySelector(".agent-dot")).not.toBeNull();
  expect(local.querySelector(".agent-message-session")).toBeNull();
});

it("a result repeated with only images keeps its message cards and count; one with other effects replaces them", async () => {
  const counted = fromJson(ToolResultSchema, scriptWire as unknown as JsonValue, { registry: effectsRegistry });
  const first = create(EntrySchema, { kind: { case: "toolResult", value: counted } });
  const images = create(EntrySchema, { kind: { case: "toolResult", value: { id: "call", output: "", images: [{ mediaType: "image/png", data: "aGVsbG8=" }] } } });
  const [kept] = blocksOf([call("call"), first, images], 0).blocks;
  expect(kept.messages?.map((m) => m.body)).toHaveLength(4);
  expect(kept.messagesOmitted).toBe(2);
  const commit = result("call", [packEffect(create(CommitSchema, { hash: "abc", subject: "x", author: "a" }))]);
  const [replaced] = blocksOf([call("call"), first, commit], 0).blocks;
  expect(replaced.messages).toBeUndefined();
  expect(replaced.messagesOmitted).toBeUndefined();
});

it("a presentation with a malformed message count is not believed", () => {
  for (const messages_omitted of [-1, 1.5, "2"]) {
    const bad = create(EntrySchema, { kind: { case: "toolResult", value: { id: "call", output: "plain output",
      presentationJson: JSON.stringify({ kind: "code_execution", language: "typescript", source: "", calls: [], logs: [], messages_omitted }),
      effects: [sent("a", "1")] } } });
    const [block] = blocksOf([call("call"), bad], 0).blocks;
    expect(block.presentation).toBeUndefined();
    expect(block.messagesOmitted).toBeUndefined();
    // The output itself is still shown, and the message as sent.
    expect(block.output).toBe("plain output");
    expect(block.messages?.map((m) => m.request)).toEqual(["1"]);
  }
});

it("a schedule's or external client's message shows as from elsewhere, by its owner, with no session id", async () => {
  const header = "[session request #0b6e7c1e from schedule@scheduler]\n";
  await render([create(EntrySchema, { kind: { case: "message", value: {
    role: Message_Role.USER, origin: Message_Origin.AGENT, text: header + "Check the deploy.",
    sender: { name: "schedule@scheduler", kind: AgentSender_Kind.REQUEST, request: "0b6e7c1e", header, remote: true },
  } } })]);
  const message = el.querySelector(".agent-message")!;
  expect(message.getAttribute("data-remote")).toBe("true");
  expect(message.querySelector("strong")?.textContent).toBe("schedule@scheduler");
  expect(message.querySelector("[aria-label=Session]")).not.toBeNull();
  expect(message.querySelector(".agent-dot")).toBeNull();
  expect(message.querySelector(".agent-message-session")).toBeNull();
  expect(message.querySelector(".agent-message-request")?.textContent).toBe("0b6e7c1e");
  // Only its sender can wait on it: the recipient is not told to.
  expect(message.querySelector(".agent-message-request")?.getAttribute("title")).toBe("The sender's request id");
  expect(message.querySelector(".agent-message-body")?.textContent).toBe("Check the deploy.");
});

it("a remote request's id is shown as its sender wrote it, digits or not", async () => {
  const header = "[session request #00042 from root@6f1c (s0123456789ab)]\n";
  await render([create(EntrySchema, { kind: { case: "message", value: {
    role: Message_Role.USER, origin: Message_Origin.AGENT, text: header + "Look.",
    sender: { name: "root", kind: AgentSender_Kind.REQUEST, request: "00042", session: "s0123456789ab", header, remote: true },
  } } })]);
  expect(el.querySelector(".agent-badge")?.textContent).toBe("REQUEST");
  expect(el.querySelector(".agent-message-request")?.textContent).toBe("00042");
});
