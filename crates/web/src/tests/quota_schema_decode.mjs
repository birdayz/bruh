// Schema-only half of the Rust -> TypeScript protobuf contract test.
// TypeScript is transpiled in memory; no dist assets or generated files change.
import { readFileSync } from "node:fs";
import { Buffer } from "node:buffer";
import assert from "node:assert/strict";
import { transformSync } from "../../ui/node_modules/rolldown/dist/utils-index.mjs";
import { fromBinary, fromJson, toBinary, toJson } from "../../ui/node_modules/@bufbuild/protobuf/dist/esm/index.js";
const generated = readFileSync(new URL("../../ui/src/gen/bruh/web/v1/web_pb.ts", import.meta.url), "utf8");
const transformed = transformSync("web_pb.ts", generated, { target: "es2022" });
assert.deepEqual(transformed.errors, []);
const js = transformed.code;
// Relative bare module imports in the generated module are resolved explicitly.
const moduleText = js.replace(/from "@bufbuild\/protobuf\/codegenv2"/g, `from ${JSON.stringify(new URL("../../ui/node_modules/@bufbuild/protobuf/dist/esm/codegenv2/index.js", import.meta.url).href)}`);
const { GetProviderQuotaResponseSchema, QuotaStatus } = await import(`data:text/javascript;base64,${Buffer.from(moduleText).toString("base64")}`);
let input = "";
for await (const chunk of process.stdin) input += chunk;
const wire = JSON.parse(input);
const decoded = fromBinary(GetProviderQuotaResponseSchema, Buffer.from(wire.binary, "hex"));
const report = decoded.report;
assert.equal(report.status, QuotaStatus.READY);
assert.equal(report.snapshot.observedAt, "2023-11-14T22:13:20.123456789Z");
assert.equal(report.snapshot.meters[0].measure.kind.case, "remainingAmount");
assert.equal(report.snapshot.meters[0].measure.kind.value.value, 9007199254740993n);
assert.equal(report.snapshot.meters[0].measure.kind.value.unit, undefined);
assert.equal(report.snapshot.meters[0].sourceGroupLabel, "");
assert.equal(report.snapshot.meters[0].id, undefined);
assert.equal(report.snapshot.meters[0].allowed, false);
assert.equal(report.snapshot.meters[0].sourcePrimary, false);
assert.equal(report.snapshot.meters[0].sourceSeverity.kind.case, "other");
assert.equal(report.snapshot.meters[0].sourceSeverity.kind.value, "source-only");
assert.deepEqual(report.snapshot.meters[0].sourceScopeLabels, ["Shared", "Shared"]);
assert.equal(report.age.seconds, 2n);
assert.equal(report.age.nanos, 4);
assert.deepEqual(toJson(GetProviderQuotaResponseSchema, decoded), wire.json);
assert.deepEqual(Array.from(toBinary(GetProviderQuotaResponseSchema, fromJson(GetProviderQuotaResponseSchema, wire.json))), Array.from(Buffer.from(wire.binary, "hex")));
console.log("Rust -> generated TypeScript quota schema passed");
