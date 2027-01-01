import { ConnectError } from "@connectrpc/connect";
import { ProviderNotReadySchema, type ProviderNotReady } from "@/gen/bruh/web/v1/web_pb";

export type ProviderId = { type: string; name: string };

/** Whether a conversation could not start because its provider is not ready. */
export function providerNotReady(error: unknown): ProviderNotReady | undefined {
  return ConnectError.from(error).findDetails(ProviderNotReadySchema)[0];
}

export function sameProvider(left: ProviderId | undefined, right: ProviderId | undefined): boolean {
  return left?.type === right?.type && left?.name === right?.name;
}

/** For HTML option values and React keys only; selections and RPCs retain the pair. */
export function providerKey(provider: ProviderId): string {
  return JSON.stringify([provider.type, provider.name]);
}

/** Display only: the default instance shows as its type alone. */
export function providerLabel(provider: ProviderId): string {
  return provider.name === "default" ? provider.type : `${provider.type}/${provider.name}`;
}
