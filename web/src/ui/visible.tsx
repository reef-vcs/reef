// Text with what a reader could not see drawn as markers (R3.38, S-361):
// direction controls and other invisible characters in code.
import type { ReactNode } from "react";

/** Every control character but tab, every format character, and the line and paragraph separators. */
const HIDDEN = /[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]/gu;

/** One run of `text`: plain, or one hidden character with its code point as `U+XXXX`. */
export type Part = string | { hidden: string };

/** A code point as the marker names it: upper-case hex, at least four digits. */
export function codePoint(character: string): string {
  return `U+${(character.codePointAt(0) ?? 0).toString(16).toUpperCase().padStart(4, "0")}`;
}

/** `text` split into plain runs and hidden characters, tab kept as text. */
export function parts(text: string): Part[] {
  const found: Part[] = [];
  let at = 0;
  for (const match of text.matchAll(HIDDEN)) {
    const character = match[0];
    if (character === "\t") continue;
    if (match.index > at) found.push(text.slice(at, match.index));
    found.push({ hidden: codePoint(character) });
    at = match.index + character.length;
  }
  if (at < text.length) found.push(text.slice(at));
  return found;
}

/** Whether `text` holds a hidden character other than tab. */
export function hasHidden(text: string): boolean {
  return parts(text).some((part) => typeof part !== "string");
}

/** A hidden character's marker, `⟨U+XXXX⟩`. */
function marker(hidden: string): string {
  return `⟨${hidden}⟩`;
}

/** `text` as one string: each hidden character a `⟨U+XXXX⟩` marker, no markup. */
export function visibleText(text: string): string {
  return parts(text)
    .map((part) => (typeof part === "string" ? part : marker(part.hidden)))
    .join("");
}

/** `text` as nodes: each hidden character a bordered `⟨U+XXXX⟩` titled with its code point. */
export function Visible({ text }: { text: string }): ReactNode {
  return parts(text).map((part, index) =>
    typeof part === "string" ? (
      part
    ) : (
      <span key={index} className="hidden-char" title={part.hidden}>
        {marker(part.hidden)}
      </span>
    ),
  );
}
