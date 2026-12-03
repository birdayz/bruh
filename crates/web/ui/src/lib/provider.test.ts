import { expect, it } from "vitest";
import { providerKey, providerLabel, sameProvider } from "./provider";

it("compares provider identities by their exact type and name", () => {
  const provider = { type: "fixture", name: "first" };
  expect(sameProvider(provider, { ...provider })).toBe(true);
  expect(sameProvider(provider, { type: "fixture", name: "second" })).toBe(false);
  expect(sameProvider(provider, { type: "other", name: "first" })).toBe(false);
  expect(sameProvider(provider, { type: "fixture", name: "First" })).toBe(false);
  expect(sameProvider(provider, undefined)).toBe(false);
  expect(sameProvider(undefined, undefined)).toBe(true);
});

it("uses an unambiguous HTML key while displaying both provider identity fields", () => {
  const provider = { type: 'fixture/["a",', name: '"b"]' };
  expect(JSON.parse(providerKey(provider))).toEqual([provider.type, provider.name]);
  expect(providerKey({ type: "one/two", name: "three" })).not.toBe(providerKey({ type: "one", name: "two/three" }));
  expect(providerLabel({ type: "fixture", name: "first" })).toBe("fixture/first");
  expect(providerLabel({ type: "fixture", name: "default" })).toBe("fixture");
});
