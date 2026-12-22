// What waits in the Add dialog: magnet/address lines and .torrent files.

/** Adds lines that aren't there yet below what is already typed. */
export function mergeLines(text: string, add: string): string {
  const have = new Set(text.split(/\r?\n/).map((l) => l.trim()));
  const fresh = add.split(/\r?\n/).map((l) => l.trim()).filter((l) => l && !have.has(l));
  return fresh.length ? [text.replace(/\s+$/, ""), ...fresh].filter(Boolean).join("\n") : text;
}

/** The lines that stay after a submit: all but the ones that were added. */
export function linesLeft(text: string, added: string[]): string {
  const gone = new Set(added);
  return text.split(/\r?\n/).map((l) => l.trim()).filter((l) => l && !gone.has(l)).join("\n");
}
