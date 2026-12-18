/** File references only: keep paths on their own lines, including those with spaces. */
export function attachmentReference(path: string): string {
  return "@" + (/\p{Cc}/u.test(path) ? JSON.stringify(path) : path);
}

function hasReference(text: string, reference: string): boolean {
  for (let at = text.indexOf(reference); at !== -1; at = text.indexOf(reference, at + reference.length)) {
    const before = at === 0 || /\s/.test(text.charAt(at - 1));
    const end = at + reference.length;
    if (before && (end === text.length || /\s/.test(text.charAt(end)))) return true;
  }
  return false;
}

/** Some backends receive file mentions as plain user text, not as structured blocks. */
export function includeAttachmentReferences(text: string, paths: Iterable<string>): string {
  const missing = [...new Set(paths)]
    .filter((path) => path.length > 0)
    .map(attachmentReference)
    .filter((reference) => !hasReference(text, reference));
  if (!missing.length) return text;
  return (text.trim() ? text.trimEnd() + "\n\n" : "") + missing.join("\n");
}
