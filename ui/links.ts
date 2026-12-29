// The HTTP and HTTPS links in pasted or copied text, each once. Everything else is ignored.
export function linksIn(text: string): string[] {
  const links = new Map<string, string>();
  // Also apart at a comma between two links, and at Markdown's "](".
  for (const word of text.split(/\s+|,(?=https?:\/\/)|\]\(/i)) {
    const link = trim(word);
    if (!/^https?:\/\//i.test(link)) continue;
    try {
      // Keyed as the browser reads it, so one link written two ways counts once.
      links.set(new URL(link).href, link);
    } catch {
      // Starts like a link but isn't one.
    }
  }
  return [...links.values()];
}

// Drops the quotes, brackets and punctuation that came along. A bracket the link itself opened stays.
function trim(word: string) {
  let link = word.replace(/^[<([{"']+/, "");
  const count = (character: string) => link.split(character).length;
  while (/[>"',;.]$/.test(link) || (link.endsWith(")") && count(")") > count("(")) || (link.endsWith("]") && count("]") > count("["))) {
    link = link.slice(0, -1);
  }
  return link;
}
