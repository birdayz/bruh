import { authenticationExpired } from "./auth";

export async function api<T>(path: string, init?: RequestInit): Promise<T> {
  const signal =
    init?.signal !== undefined ? init.signal : AbortSignal.timeout(60000);
  const response = await fetch(`/api/${path}`, {
    credentials: "same-origin",
    ...init,
    signal,
  });
  if (response.status === 401)
    authenticationExpired.dispatchEvent(new Event("expired"));
  if (!response.ok)
    throw new Error(
      (await response.text()) || `Request failed (${response.status})`,
    );
  return response.status === 204 ? (undefined as T) : response.json();
}
export const json = (body: unknown): RequestInit => ({
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify(body),
});
