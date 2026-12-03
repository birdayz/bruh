# Chat Completions wire helpers

Shared OpenAI Chat Completions wire-format helpers used by Chat Completions
provider crates (`bruh-openai-compat` and `bruh-kimi-code`):

- `ToolResultImages`: buffers images from consecutive `ToolResult` items and
  emits them together as a single following `user` turn (`type: "image_url"`),
  because `tool` messages on Chat Completions servers are text-only.
- `ToolCallAccumulator`: accumulates streamed `choices[0].delta.tool_calls`
  deltas into completed `ToolCall` entries with indexed and unkeyed slot
  allocation.
