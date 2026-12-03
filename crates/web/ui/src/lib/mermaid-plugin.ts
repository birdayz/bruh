// Streamdown's Mermaid plugin, loading Mermaid only when a diagram is drawn.
// @streamdown/mermaid imports it up front, which put Mermaid's core in the
// bundle every page loads, diagram or not.
import type { DiagramPlugin } from "streamdown";

type Mermaid = ReturnType<DiagramPlugin["getMermaid"]>;
type Config = Parameters<Mermaid["initialize"]>[0];

const DEFAULTS: Config = {
  startOnLoad: false,
  theme: "default",
  securityLevel: "strict",
  fontFamily: "monospace",
  suppressErrorRendering: true,
};

let config: Config = DEFAULTS;
/** Whether Mermaid has been given `config` since it last changed. */
let initialized = false;
let loading: Promise<typeof import("mermaid").default> | undefined;

const instance: Mermaid = {
  initialize(next) {
    config = { ...DEFAULTS, ...next };
    initialized = false;
  },
  async render(id, source) {
    loading ??= import("mermaid").then((module) => module.default);
    const mermaid = await loading;
    if (!initialized) {
      mermaid.initialize(config as Parameters<typeof mermaid.initialize>[0]);
      initialized = true;
    }
    return mermaid.render(id, source);
  },
};

export const mermaid: DiagramPlugin = {
  name: "mermaid",
  type: "diagram",
  language: "mermaid",
  getMermaid(next) {
    if (next) instance.initialize(next);
    return instance;
  },
};
