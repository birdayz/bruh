// Modified for bruh; see ../../../UPSTREAM.md for upstream provenance and changes.
// Upstream: https://elements.ai-sdk.dev/components/model-selector. Changes: the
// content passes props through to its Command (to keep cmdk's highlight on the
// current model) and takes focus hooks; the logo is bundled (no models.dev
// fetch) and drawn in the current text colour; no ModelSelectorDialog.

import {
  Command,
  CommandEmpty,
  CommandGroup,
  CommandInput,
  CommandItem,
  CommandList,
  CommandSeparator,
  CommandShortcut,
} from "@/components/ui/command";
import { Dialog, DialogContent, DialogTitle, DialogTrigger } from "@/components/ui/dialog";
import { cn } from "@/lib/utils";
import { Boxes } from "lucide-react";
import type { ComponentProps, CSSProperties, ReactNode } from "react";

import anthropic from "@/assets/provider-logos/anthropic.svg";
import deepseek from "@/assets/provider-logos/deepseek.svg";
import google from "@/assets/provider-logos/google.svg";
import moonshotai from "@/assets/provider-logos/moonshotai.svg";
import openai from "@/assets/provider-logos/openai.svg";
import xai from "@/assets/provider-logos/xai.svg";

export type ModelSelectorProps = ComponentProps<typeof Dialog>;

export const ModelSelector = (props: ModelSelectorProps) => <Dialog {...props} />;

export type ModelSelectorTriggerProps = ComponentProps<typeof DialogTrigger>;

export const ModelSelectorTrigger = (props: ModelSelectorTriggerProps) => <DialogTrigger {...props} />;

export type ModelSelectorContentProps = ComponentProps<typeof DialogContent> & {
  title?: ReactNode;
  command?: ComponentProps<typeof Command>;
};

export const ModelSelectorContent = ({
  className,
  children,
  title = "Model Selector",
  command,
  ...props
}: ModelSelectorContentProps) => (
  <DialogContent
    aria-describedby={undefined}
    className={cn("outline! border-none! p-0 outline-border! outline-solid!", className)}
    {...props}
  >
    <DialogTitle className="sr-only">{title}</DialogTitle>
    <Command className="**:data-[slot=command-input-wrapper]:h-auto" {...command}>
      {children}
    </Command>
  </DialogContent>
);

export type ModelSelectorInputProps = ComponentProps<typeof CommandInput>;

export const ModelSelectorInput = ({ className, ...props }: ModelSelectorInputProps) => (
  <CommandInput className={cn("h-auto py-3.5", className)} {...props} />
);

export type ModelSelectorListProps = ComponentProps<typeof CommandList>;

export const ModelSelectorList = (props: ModelSelectorListProps) => <CommandList {...props} />;

export type ModelSelectorEmptyProps = ComponentProps<typeof CommandEmpty>;

export const ModelSelectorEmpty = (props: ModelSelectorEmptyProps) => <CommandEmpty {...props} />;

export type ModelSelectorGroupProps = ComponentProps<typeof CommandGroup>;

export const ModelSelectorGroup = (props: ModelSelectorGroupProps) => <CommandGroup {...props} />;

export type ModelSelectorItemProps = ComponentProps<typeof CommandItem>;

export const ModelSelectorItem = (props: ModelSelectorItemProps) => <CommandItem {...props} />;

export type ModelSelectorShortcutProps = ComponentProps<typeof CommandShortcut>;

export const ModelSelectorShortcut = (props: ModelSelectorShortcutProps) => <CommandShortcut {...props} />;

export type ModelSelectorSeparatorProps = ComponentProps<typeof CommandSeparator>;

export const ModelSelectorSeparator = (props: ModelSelectorSeparatorProps) => <CommandSeparator {...props} />;

/** The logos bundled with the client, by models.dev provider id. */
const LOGOS: Record<string, string> = { anthropic, deepseek, google, moonshotai, openai, xai };

export type ModelSelectorLogoProps = Omit<ComponentProps<"span">, "children"> & {
  /** A models.dev provider id; one without a bundled logo gets a generic mark. */
  provider: string;
};

export const ModelSelectorLogo = ({ provider, className, style, ...props }: ModelSelectorLogoProps) => {
  const src = LOGOS[provider];
  if (!src)
    return <Boxes aria-hidden className={cn("size-3 shrink-0", className)} />;
  // A mask, not an <img>: the mark is only the shape. index.css paints it in
  // each vendor's colour, and in the text colour for xAI and unknown vendors.
  const mask: CSSProperties = {
    maskImage: `url(${src})`,
    WebkitMaskImage: `url(${src})`,
    ...style,
  };
  return (
    <span
      {...props}
      role="img"
      aria-label={`${provider} logo`}
      data-provider={provider}
      className={cn("model-selector-logo size-3 shrink-0", className)}
      style={mask}
    />
  );
};

export type ModelSelectorLogoGroupProps = ComponentProps<"div">;

export const ModelSelectorLogoGroup = ({ className, ...props }: ModelSelectorLogoGroupProps) => (
  <div className={cn("flex shrink-0 items-center -space-x-1", className)} {...props} />
);

export type ModelSelectorNameProps = ComponentProps<"span">;

export const ModelSelectorName = ({ className, ...props }: ModelSelectorNameProps) => (
  <span className={cn("flex-1 truncate text-left", className)} {...props} />
);
