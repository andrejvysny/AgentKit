/**
 * AK-C.1: the wire fixture corpus (`rust/crates/contracts/tests/fixtures/wire/`)
 * records wire values as released. This suite checks that the TypeBox mirror
 * still defines every recorded value it owns: run frame types and shapes, the
 * shared shapes, tool error phases and the `AiRunWarningCode` union. Released
 * objects keep their fields and accept additions that remain optional. Tool
 * names, task kinds and Rust-only error codes are checked by the Rust corpus.
 */
import { describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import * as schemas from "../src/schemas.js";

const root = resolve(import.meta.dir, "../../..");
const wireDir = resolve(root, "rust/crates/contracts/tests/fixtures/wire");

const POLICY =
  "A released wire value may not be removed or renamed (NG-15 policy, AK-C.1 corpus). " +
  "Restore it, or take the change through its own work package with an ADR and a " +
  "CONTRACT_VERSION decision. Do not edit rust/crates/contracts/tests/fixtures/wire/ " +
  "to make this pass; see its README.md.";

type Json = null | boolean | number | string | Json[] | { [key: string]: Json };
type JsonObject = { [key: string]: Json };

interface Vocabulary {
  name: string;
  values: string[];
  schema?: string;
  docs?: string;
  tsUnion?: { file: string; type: string; knownMissing: string[] };
}

const wire = (name: string): JsonObject =>
  JSON.parse(readFileSync(resolve(wireDir, name), "utf8")) as JsonObject;

const asObject = (value: Json | undefined): JsonObject => {
  if (value === null || typeof value !== "object" || Array.isArray(value)) {
    throw new Error(`expected an object, got ${JSON.stringify(value)}`);
  }
  return value;
};

/** A schema from the TypeBox barrel, as plain JSON. */
const schema = (name: string): JsonObject => {
  const value = (schemas as Record<string, unknown>)[name];
  if (value === undefined) throw new Error(`schema ${name} is not exported`);
  return JSON.parse(JSON.stringify(value)) as JsonObject;
};

const assertNone = (violations: string[]): void => {
  if (violations.length > 0) {
    throw new Error(
      `released wire values are missing or changed:\n  - ${violations.join("\n  - ")}\n\n${POLICY}`,
    );
  }
};

// --- shapes ---------------------------------------------------------------

const describeSchema = (node: JsonObject, required: boolean): string => {
  let base: string;
  if ("const" in node) {
    base = `const:${JSON.stringify(node.const)}`;
  } else if (Array.isArray(node.anyOf)) {
    const arms = node.anyOf.map(asObject);
    base =
      arms.length > 0 && arms.every((arm) => "const" in arm)
        ? `enum:${arms
            .map((arm) =>
              typeof arm.const === "string"
                ? arm.const
                : JSON.stringify(arm.const),
            )
            .sort()
            .join("|")}`
        : `union:${JSON.stringify([...new Set(arms.map((arm) => describeSchema(arm, true)))].sort())}`;
  } else if (node.type === undefined) {
    base = "any";
  } else {
    base = Array.isArray(node.type) ? node.type.join(",") : String(node.type);
  }
  return required ? base : `${base}?`;
};

const flattenInto = (
  node: JsonObject,
  prefix: string,
  out: Record<string, string>,
): void => {
  if (node.properties === undefined) return;
  const required = Array.isArray(node.required) ? node.required : [];
  for (const [name, property] of Object.entries(asObject(node.properties))) {
    walk(asObject(property), `${prefix}${name}`, required.includes(name), out);
  }
};

const walk = (
  node: JsonObject,
  path: string,
  required: boolean,
  out: Record<string, string>,
): void => {
  out[path] = describeSchema(node, required);
  if (node.type === "object") flattenInto(node, `${path}.`, out);
  if (
    node.type === "array" &&
    node.items !== null &&
    typeof node.items === "object" &&
    !Array.isArray(node.items)
  ) {
    walk(node.items, `${path}[]`, true, out);
  }
};

const flatten = (node: JsonObject): Record<string, string> => {
  const out: Record<string, string> = {};
  flattenInto(node, "", out);
  return out;
};

const splitOptional = (descriptor: string): [string, boolean] =>
  descriptor.endsWith("?")
    ? [descriptor.slice(0, -1), true]
    : [descriptor, false];

/** Same rule as the Rust test: identical, or an enum that only gained members. */
const shapeViolation = (
  path: string,
  released: string,
  current: string | undefined,
): string | undefined => {
  if (current === undefined) return `${path}: removed (was \`${released}\`)`;
  if (released === current) return undefined;
  const [oldBase, oldOptional] = splitOptional(released);
  const [newBase, newOptional] = splitOptional(current);
  if (
    oldOptional === newOptional &&
    oldBase.startsWith("enum:") &&
    newBase.startsWith("enum:")
  ) {
    const now = newBase.slice(5).split("|");
    const missing = oldBase
      .slice(5)
      .split("|")
      .filter((member) => !now.includes(member));
    return missing.length === 0
      ? undefined
      : `${path}: enum members removed: ${missing.join(", ")}`;
  }
  return `${path}: was \`${released}\`, now \`${current}\``;
};

const shapeViolations = (
  label: string,
  released: JsonObject,
  current: Record<string, string>,
): string[] => {
  const violations = Object.entries(released).flatMap(([path, descriptor]) => {
    const violation = shapeViolation(path, String(descriptor), current[path]);
    return violation === undefined ? [] : [`${label} ${violation}`];
  });
  for (const [path, descriptor] of Object.entries(current)) {
    if (Object.hasOwn(released, path) || splitOptional(descriptor)[1]) continue;
    const dot = path.lastIndexOf(".");
    const parent = path.endsWith("[]")
      ? path.slice(0, -2)
      : dot < 0
        ? ""
        : path.slice(0, dot);
    if (parent === "" || Object.hasOwn(released, parent)) {
      violations.push(`${label} ${path}: newly required`);
    }
  }
  return violations;
};

const frameViolations = (released: JsonObject, union: JsonObject): string[] => {
  const current = new Map<string, Record<string, string>>();
  for (const arm of (union.anyOf as Json[]).map(asObject)) {
    const kind = asObject(asObject(arm.properties).type).const;
    if (typeof kind === "string") current.set(kind, flatten(arm));
  }
  return Object.entries(released).flatMap(([kind, shape]) => {
    const now = current.get(kind);
    return now === undefined
      ? [`frame \`${kind}\`: removed`]
      : shapeViolations(kind, asObject(shape), now);
  });
};

// --- vocabularies -----------------------------------------------------------

const enumMembers = (name: string): string[] =>
  (schema(name).anyOf as Json[])
    .map(asObject)
    .map((arm) => arm.const)
    .filter((value): value is string => typeof value === "string");

const docsSection = (heading: string): string | undefined => {
  const doc = readFileSync(resolve(root, "docs/contracts.md"), "utf8");
  const lines = doc.split("\n");
  const start = lines.indexOf(heading);
  if (start < 0) return undefined;
  const level = heading.match(/^#+/)?.[0].length ?? 0;
  const rest = lines.slice(start + 1);
  const end = rest.findIndex((line) => {
    const hashes = line.match(/^(#+) /)?.[1]?.length ?? 0;
    return hashes > 0 && hashes <= level;
  });
  return (end < 0 ? rest : rest.slice(0, end)).join("\n");
};

/** Members of a `export type X = | "a" | "b";` string-literal union. */
const unionMembers = (file: string, type: string): string[] => {
  const source = readFileSync(resolve(root, file), "utf8");
  const match = source.match(new RegExp(`export type ${type} =([\\s\\S]*?);`));
  if (match?.[1] === undefined) throw new Error(`${file}: no type ${type}`);
  return [...match[1].matchAll(/"([^"]+)"/g)].map((m) => m[1] ?? "");
};

const vocabularyViolations = (vocabulary: Vocabulary): string[] => {
  const violations: string[] = [];
  const { name, values } = vocabulary;
  if (vocabulary.schema !== undefined) {
    const members = enumMembers(vocabulary.schema);
    for (const value of values.filter((v) => !members.includes(v))) {
      violations.push(
        `${name}: \`${value}\` is not defined by ${vocabulary.schema}`,
      );
    }
  }
  if (vocabulary.docs !== undefined) {
    const section = docsSection(vocabulary.docs);
    if (section === undefined) {
      violations.push(
        `${name}: docs/contracts.md has no \`${vocabulary.docs}\``,
      );
    } else {
      const rows = section.split("\n");
      for (const value of values) {
        if (!rows.some((line) => line.startsWith(`| \`${value}\` |`))) {
          violations.push(
            `${name}: \`${value}\` has no row in docs/contracts.md \`${vocabulary.docs}\``,
          );
        }
      }
    }
  }
  if (vocabulary.tsUnion !== undefined) {
    const { file, type, knownMissing } = vocabulary.tsUnion;
    const members = unionMembers(file, type);
    for (const value of values) {
      const listed = knownMissing.includes(value);
      const present = members.includes(value);
      if (!present && !listed) {
        violations.push(`${name}: \`${value}\` is not in ${type}`);
      }
      if (present && listed) {
        violations.push(
          `${name}: \`${value}\` is in ${type} now; remove it from tsUnion.knownMissing`,
        );
      }
    }
  }
  return violations;
};

const vocabularies = (file: string): Vocabulary[] =>
  (wire(file).vocabularies as unknown as Vocabulary[]) ?? [];

// --- the corpus ---------------------------------------------------------------

describe("wire fixture corpus (AK-C.1)", () => {
  const frames = wire("run-frames.json");

  it("still defines every released run frame type", () => {
    assertNone(
      vocabularyViolations(frames.frameTypes as unknown as Vocabulary),
    );
  });

  it("still defines every released run frame shape", () => {
    const released = asObject(frames.frames);
    expect(Object.keys(released).sort()).toEqual(
      [...(asObject(frames.frameTypes).values as string[])].sort(),
    );
    assertNone(frameViolations(released, schema("AiRunEventSchema")));
  });

  it("still defines every released shared shape", () => {
    const released = asObject(wire("shapes.json").schemas);
    assertNone(
      Object.entries(released).flatMap(([name, shape]) =>
        shapeViolations(name, asObject(shape), flatten(schema(name))),
      ),
    );
  });

  it("preserves union arm types and rejects required additions to released objects", () => {
    const name = "TaskEventEnvelopeSchema";
    const released = asObject(asObject(wire("shapes.json").schemas)[name]);
    const current = schema(name);
    const properties = asObject(current.properties);
    const usage = asObject(asObject(properties.usage).properties);
    const tokens = asObject(usage.promptTokens);
    const arms = (tokens.anyOf as Json[]).map(asObject);
    arms.reverse();
    properties.optional = {
      type: "object",
      properties: { inner: { type: "string" } },
      required: ["inner"],
    };
    assertNone(shapeViolations(name, released, flatten(current)));

    const numeric = arms.find((arm) => arm.type === "number");
    if (numeric === undefined) throw new Error("no numeric token-count arm");
    numeric.type = "string";
    properties.added = { type: "string" };
    (current.required as string[]).push("added");
    const violations = shapeViolations(name, released, flatten(current));
    expect(violations).toContain(`${name} added: newly required`);
    expect(
      violations.some((v) => v.startsWith(`${name} usage.promptTokens: was`)),
    ).toBe(true);
  });

  it("still carries every released warning code", () => {
    assertNone(
      vocabularies("warning-codes.json").flatMap(vocabularyViolations),
    );
  });

  it("still defines every released tool error phase and documented code", () => {
    assertNone(vocabularies("error-codes.json").flatMap(vocabularyViolations));
  });

  it("reports a removed frame, a renamed field and a narrowed enum", () => {
    const union = schema("AiRunEventSchema");
    const arms = (union.anyOf as Json[]).map(asObject);
    const kept = arms.filter(
      (arm) => asObject(asObject(arm.properties).type).const !== "run.waiting",
    );
    const delta = kept.find(
      (arm) =>
        asObject(asObject(arm.properties).type).const === "run.message.delta",
    );
    if (delta === undefined) throw new Error("no run.message.delta arm");
    const data = asObject(asObject(asObject(delta.properties).data).properties);
    data.text = data.delta ?? null;
    delete data.delta;
    const violations = frameViolations(asObject(frames.frames), {
      anyOf: kept,
    });
    expect(violations).toContain("frame `run.waiting`: removed");
    expect(
      violations.some((v) =>
        v.startsWith("run.message.delta data.delta: removed"),
      ),
    ).toBe(true);
    expect(shapeViolation("a", "enum:x|y", "enum:x")).toBeDefined();
    expect(shapeViolation("a", "string", "string?")).toBeDefined();
    expect(shapeViolation("a", "enum:x|y", "enum:x|y|z")).toBeUndefined();
  });
});
