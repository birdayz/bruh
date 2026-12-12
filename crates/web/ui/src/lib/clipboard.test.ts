// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { copyText } from "./clipboard";

const exec = vi.fn((_command: string) => true);
beforeEach(() => {
  Object.defineProperty(document, "execCommand", { configurable: true, value: exec });
  exec.mockReset();
  exec.mockReturnValue(true);
});
afterEach(() => {
  Reflect.deleteProperty(navigator, "clipboard");
  Reflect.deleteProperty(document, "execCommand");
});

it("uses the clipboard API when the page may", async () => {
  const writeText = vi.fn(async (_text: string) => {});
  Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
  await expect(copyText("from the API")).resolves.toBe(true);
  expect(writeText).toHaveBeenCalledWith("from the API");
  expect(exec).not.toHaveBeenCalled();
});

it("selects the text in a hidden field where the API is withheld, and gives the keyboard back", async () => {
  Object.defineProperty(navigator, "clipboard", { configurable: true, value: undefined });
  const button = document.createElement("button");
  document.body.append(button);
  button.focus();
  let selected = "";
  exec.mockImplementation(() => {
    const field = document.querySelector("textarea")!;
    selected = field.value.slice(field.selectionStart, field.selectionEnd);
    return true;
  });
  await expect(copyText("over plain HTTP")).resolves.toBe(true);
  expect(selected).toBe("over plain HTTP");
  expect(exec).toHaveBeenCalledWith("copy");
  expect(document.querySelector("textarea")).toBeNull();
  expect(document.activeElement).toBe(button);
  button.remove();
});

it("tries the selection when the API refuses", async () => {
  const writeText = vi.fn(async (_text: string) => {
    throw new DOMException("denied", "NotAllowedError");
  });
  Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
  await expect(copyText("refused")).resolves.toBe(true);
  expect(exec).toHaveBeenCalledWith("copy");
});

it("reports failure instead of throwing, and leaves the global clipboard alone", async () => {
  Object.defineProperty(navigator, "clipboard", { configurable: true, value: undefined });
  exec.mockReturnValueOnce(false);
  await expect(copyText("nope")).resolves.toBe(false);
  exec.mockImplementationOnce(() => {
    throw new Error("blocked");
  });
  await expect(copyText("nope")).resolves.toBe(false);
  expect(navigator.clipboard).toBeUndefined();
  expect(document.querySelector("textarea")).toBeNull();
});
