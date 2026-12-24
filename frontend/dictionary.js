// Pure helpers for the Settings → Dictation dictionary list. The dictionary is
// an ordered array of { word, heard_as: [] } (mirrors config.rs
// `DictionaryEntry`); earlier entries win Whisper's prompt budget, so new
// words go first. Every helper returns a new array and never mutates input.

const same = (a, b) => a.trim().toLowerCase() === b.trim().toLowerCase();

// "rust c, rust-c" → ["rust c", "rust-c"]: trimmed, blanks and
// case-insensitive duplicates dropped. A form identical to the word itself is a
// no-op rule, so it's dropped too (a casing fix like "github" → "GitHub" stays).
export function parseHeardAs(text, word = "") {
  const out = [];
  for (const raw of String(text ?? "").split(",")) {
    const form = raw.trim();
    if (!form || form === word.trim()) continue;
    if (!out.some((f) => same(f, form))) out.push(form);
  }
  return out;
}

export const findEntry = (list, word) => list.findIndex((e) => same(e.word, word));

// Add a word (prepended). If it already exists, its heard-as forms are merged
// into the existing entry instead, which stays where it is. Returns
// { list, index } (index of the added/merged entry), or null for a blank word.
export function addEntry(list, word, heardAsText = "") {
  const w = String(word ?? "").trim();
  if (!w) return null;
  const heard = parseHeardAs(heardAsText, w);
  const at = findEntry(list, w);
  if (at === -1) {
    return { list: [{ word: w, heard_as: heard }, ...list], index: 0 };
  }
  const merged = parseHeardAs([...list[at].heard_as, ...heard].join(","), list[at].word);
  const next = list.slice();
  next[at] = { ...list[at], heard_as: merged };
  return { list: next, index: at };
}

// Replace the entry at `index`. Returns the new list, or null when the word is
// blank or would duplicate another entry.
export function updateEntry(list, index, word, heardAsText) {
  const w = String(word ?? "").trim();
  if (!w) return null;
  const clash = findEntry(list, w);
  if (clash !== -1 && clash !== index) return null;
  const next = list.slice();
  next[index] = { word: w, heard_as: parseHeardAs(heardAsText, w) };
  return next;
}

export const removeEntry = (list, index) => list.filter((_, i) => i !== index);

// Case-insensitive substring match on the word or any heard-as form.
export function matchesQuery(entry, query) {
  const q = String(query ?? "").trim().toLowerCase();
  if (!q) return true;
  return [entry.word, ...entry.heard_as].some((s) => s.toLowerCase().includes(q));
}
