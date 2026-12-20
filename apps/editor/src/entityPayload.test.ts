import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { entityPayload } from "./App";

const fixtures = JSON.parse(
  readFileSync(
    new URL("../../../fixtures/entity-upsert.json", import.meta.url),
    "utf8",
  ),
);

describe("entity.upsert wire format", () => {
  it("sends the selected show with all three entity variants", () => {
    const id = "fixture-id";
    const payloads = [
      entityPayload("second-show", "people", {
        id,
        displayName: "Ada",
        role: "Host",
      }),
      entityPayload("second-show", "sessions", {
        id,
        title: "Opening",
        speakerRefs: "p1, p2",
      }),
      entityPayload("second-show", "sponsors", {
        id,
        name: "Example",
        tier: "Gold",
      }),
    ];
    expect(JSON.parse(JSON.stringify(payloads))).toEqual(fixtures);
  });
});
