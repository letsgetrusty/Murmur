import { describe, expect, it } from "vitest";
import { addEntry, matchesQuery, parseHeardAs, removeEntry, updateEntry } from "./dictionary.js";

const base = [
  { word: "rustc", heard_as: ["rust c"] },
  { word: "tokio", heard_as: [] },
];

describe("parseHeardAs", () => {
  it("splits, trims, and drops blanks and case-insensitive duplicates", () => {
    expect(parseHeardAs(" rust c, , Rust C,rust-c ")).toEqual(["rust c", "rust-c"]);
  });
  it("drops a form identical to the word but keeps a casing fix", () => {
    expect(parseHeardAs("GitHub, github", "GitHub")).toEqual(["github"]);
  });
});

describe("addEntry", () => {
  it("prepends a new word", () => {
    const r = addEntry(base, " Murmur ", "mur mur");
    expect(r.index).toBe(0);
    expect(r.list[0]).toEqual({ word: "Murmur", heard_as: ["mur mur"] });
    expect(r.list).toHaveLength(3);
  });
  it("merges heard-as into an existing word in place", () => {
    const r = addEntry(base, "RUSTC", "rust-c, rust c");
    expect(r.index).toBe(0);
    expect(r.list[0]).toEqual({ word: "rustc", heard_as: ["rust c", "rust-c"] });
    expect(r.list).toHaveLength(2);
  });
  it("rejects a blank word and never mutates input", () => {
    expect(addEntry(base, "  ")).toBeNull();
    addEntry(base, "new");
    expect(base).toHaveLength(2);
  });
});

describe("updateEntry / removeEntry", () => {
  it("edits in place", () => {
    expect(updateEntry(base, 1, "Tokio", "tokyo")[1]).toEqual({ word: "Tokio", heard_as: ["tokyo"] });
  });
  it("refuses a rename onto another entry", () => {
    expect(updateEntry(base, 1, "RustC", "")).toBeNull();
  });
  it("removes by index", () => {
    expect(removeEntry(base, 0)).toEqual([base[1]]);
  });
});

describe("matchesQuery", () => {
  it("matches the word or a heard-as form, case-insensitively", () => {
    expect(matchesQuery(base[0], "RUST C")).toBe(true);
    expect(matchesQuery(base[1], "kio")).toBe(true);
    expect(matchesQuery(base[1], "rust")).toBe(false);
    expect(matchesQuery(base[1], "  ")).toBe(true);
  });
});
