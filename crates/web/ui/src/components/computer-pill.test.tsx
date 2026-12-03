import { describe, expect, it } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import { create } from "@bufbuild/protobuf";
import { ExecutionTarget_Connection, ExecutionTargetSchema } from "@/gen/bruh/web/v1/web_pb";
import { ComputerPill, computerTitle } from "./computer-pill";

const devbox = (connection: ExecutionTarget_Connection) =>
  create(ExecutionTargetSchema, {
    computer: "devbox",
    endpoint: "sandbox_host devbox",
    cwd: "/workspace",
    connection,
  });

describe("ComputerPill", () => {
  it("says nothing for an agent on the host itself", () => {
    expect(renderToStaticMarkup(<ComputerPill agent="root" target={undefined} />)).toBe("");
  });

  it("names the computer, and its directory on hover", () => {
    const html = renderToStaticMarkup(<ComputerPill agent="root" target={devbox(ExecutionTarget_Connection.CONNECTED)} />);
    expect(html).toContain('<span class="computer-pill-name">devbox</span>');
    expect(html).not.toContain("<em>");
    expect(computerTitle("root", devbox(ExecutionTarget_Connection.CONNECTED))).toBe(
      "root's shell and file tools run on devbox\nsandbox_host devbox\nin /workspace",
    );
  });

  it("marks a computer without a connection, whose calls are refused", () => {
    const target = devbox(ExecutionTarget_Connection.DISCONNECTED);
    const html = renderToStaticMarkup(<ComputerPill agent="tests" target={target} />);
    expect(html).toContain("computer-pill disconnected");
    expect(html).toContain("<em>disconnected</em>");
    expect(html).toContain('aria-label="tests is attached to computer devbox, disconnected"');
    expect(computerTitle("tests", target)).toContain("its calls are refused");
    expect(renderToStaticMarkup(<ComputerPill agent="tests" target={devbox(ExecutionTarget_Connection.CONNECTING)} />)).toContain(
      "<em>connecting</em>",
    );
  });
});
