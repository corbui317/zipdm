// The HTTP and HTTPS links in pasted or copied text, each once. Everything else is ignored.
export function linksIn(text: string): string[] {
  const links = new Set<string>();
  for (const word of text.split(/\s+/)) {
    // Quotes, brackets and list commas that came along with the link.
    let link = word.replace(/^[<("']+|[>"',;]+$/g, "");
    // Some links end in a bracket of their own.
    if (!link.includes("(")) link = link.replace(/\)+$/, "");
    if (!/^https?:\/\//i.test(link)) continue;
    try {
      new URL(link);
      links.add(link);
    } catch {
      // Starts like a link but isn't one.
    }
  }
  return [...links];
}
