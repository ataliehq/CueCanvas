import { describe, expect, it } from "vitest";
import {
  buildImportPreview,
  inferColumnMappings,
  importProblem,
  parseDelimited,
  sampleContent,
} from "./importMapping";

describe("import mapping helpers", () => {
  it("infers people mappings from common CSV headers", () => {
    expect(
      inferColumnMappings(["name", "role", "org", "photo"], "people"),
    ).toEqual([
      { source: "name", target: "displayName" },
      { source: "role", target: "role" },
      { source: "org", target: "organization" },
      { source: "photo", target: "photo" },
    ]);
  });

  it("parses quoted CSV rows for mapping preview", () => {
    expect(
      parseDelimited('name,role\n"Ada, Lovelace",Keynote\n', "csv"),
    ).toEqual([
      ["name", "role"],
      ["Ada, Lovelace", "Keynote"],
    ]);
  });

  it("reports whether the required target can be mapped", () => {
    const preview = buildImportPreview("role\nHost\n", "csv", "people");

    expect(preview.requiredTarget).toBe("displayName");
    expect(preview.hasRequiredMapping).toBe(false);
  });

  it("flags ambiguous headers and manual target collisions until resolved", () => {
    const duplicate = buildImportPreview(
      "name, name \nAda,Grace",
      "csv",
      "people",
    );
    expect(importProblem(duplicate, duplicate.mappings, "append")).toContain(
      "duplicate column",
    );
    const preview = buildImportPreview(
      "name,alias\nAda,Grace",
      "csv",
      "people",
    );
    const mappings = [
      ...preview.mappings,
      { source: "alias", target: "displayName" },
    ];
    expect(importProblem(preview, mappings, "merge")).toContain("only one");
    expect(importProblem(preview, preview.mappings, "merge")).toBeNull();
  });

  it("checks the selected required field beyond the three sample rows", () => {
    const data = "title\ttrack\n\tA\n\tB\n\tC";
    const empty = buildImportPreview(data, "tsv", "sessions");
    expect(importProblem(empty, empty.mappings, "replace")).toContain(
      "at least one",
    );
    const valid = buildImportPreview(data + "\nTalk\tD", "tsv", "sessions");
    expect(valid.rows).toHaveLength(3);
    expect(importProblem(valid, valid.mappings, "replace")).toBeNull();
  });

  it("generates TSV samples when TSV mode is selected", () => {
    expect(sampleContent("sponsors", "tsv")).toContain("name\ttier\tlogo");
  });
});
