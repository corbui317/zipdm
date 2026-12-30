// Which category a download is in, by its file name and the engine's sorting rules.

// In the order the engine keeps its rules.
export const kinds = ["music", "video", "program", "document", "compressed", "other"] as const;
export type Kind = (typeof kinds)[number];

export type Category = { folder: string; extensions: string };

export function kindOf(name: string, rules: Category[]): Kind {
  const dot = name.lastIndexOf(".");
  const extension = dot < 0 ? "" : name.slice(dot + 1).toLowerCase();
  // The last takes whatever the rest don't.
  const found = rules.slice(0, -1).findIndex((rule) => extension && rule.extensions.split(" ").includes(extension));
  return kinds[found] ?? "other";
}
