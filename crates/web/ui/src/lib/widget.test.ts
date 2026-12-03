import { describe, expect, it } from "vitest";
import { isWidgetId, MAX_WIDGET_DATA_BYTES, parseWidget, widgetResult } from "./widget";

const id = "12345678-abcd-4321-9876-123456789abc";
const instance = "abcdef01-2345-6789-abcd-ef0123456789";
const input = { id, data: { count: 3 } };
const source = (fields: Record<string, unknown> = {}) => JSON.stringify({ ...input, ...fields });

describe("widget input", () => {
  it("accepts object input, optional fence title and kind, and preserves JSON values", () => {
    expect(parseWidget(source())).toEqual({ kind: "widget", ...input });
    const data = { text: "<script>not HTML</script>", values: [null, false, 0, { a: "b" }] };
    expect(parseWidget(source({ kind: "widget", title: "Totals", data }))).toEqual({ kind: "widget", id, title: "Totals", data });
  });

  it.each(["", "{", "{id: 'x'}", "null", "[]", "1", '"widget"'])("rejects malformed/non-object JSON %s", text => {
    expect(() => parseWidget(text)).toThrow();
  });

  it.each([null, 0, {}, [], "../frame", id.toUpperCase(), id.replaceAll("-", ""), `${id}/frame`, ` ${id}`, `${id}\n`])("rejects a noncanonical definition ID %j", value => {
    expect(isWidgetId(value)).toBe(false);
    expect(() => parseWidget(source({ id: value }))).toThrow("lowercase UUID");
  });

  it.each([undefined, null, [], "text", 4, false])("rejects non-object data %j", data => {
    expect(() => parseWidget(source({ data }))).toThrow("JSON object");
  });

  it("requires the widget kind when present, and a string title when present", () => {
    expect(() => parseWidget(source({ kind: "html" }))).toThrow("kind");
    expect(() => parseWidget(source({ title: 42 }))).toThrow("title");
  });

  it("bounds the encoded data object, not the fence whitespace or JSON character count", () => {
    const data = { text: "x".repeat(MAX_WIDGET_DATA_BYTES - 11) };
    expect(new TextEncoder().encode(JSON.stringify(data)).byteLength).toBe(MAX_WIDGET_DATA_BYTES);
    expect(parseWidget(` \n${source({ data })}\n `).data).toEqual(data);
    expect(() => parseWidget(source({ data: { text: data.text + "x" } }))).toThrow("256 KiB");
    expect(() => parseWidget(source({ data: { text: "😀".repeat(MAX_WIDGET_DATA_BYTES / 4) } }))).toThrow("256 KiB");
  });
});

describe("widget tool results", () => {
  it("accepts durable references and legacy complete tagged instances", () => {
    const reference = { kind: "widget", id, title: "Totals", instance };
    expect(widgetResult(JSON.stringify(reference))).toEqual(reference);
    expect(widgetResult(source({ kind: "widget", title: "Totals" }))).toEqual({ kind: "widget", ...input, title: "Totals" });
  });

  it.each([
    input,
    { ...input, title: "Totals" },
    { kind: "other", id, title: "Totals", instance },
    { kind: "widget", id, instance },
    { kind: "widget", id, title: "Totals", instance: instance.toUpperCase() },
    { kind: "widget", id: "../other", title: "Totals", instance },
    { kind: "widget", id, title: false, instance },
    { kind: "widget", id, title: "Totals", instance: "not an id", data: {} },
  ])("does not promote unrelated or invalid tool JSON %j", value => {
    expect(widgetResult(JSON.stringify(value))).toBeUndefined();
  });

  it("does not accept a tool reference as an inline-data fence", () => {
    expect(() => parseWidget(JSON.stringify({ kind: "widget", id, title: "Totals", instance }))).toThrow("data");
  });
});
