// Which category a download is in, by its file name and the engine's sorting rules.

// In the order the engine keeps its rules.
export const kinds = ["music", "video", "program", "document", "compressed", "other"] as const;
export type Kind = (typeof kinds)[number];

export type Category = { folder: string; extensions: string };

export function kindOf(name: string, rules: Category[]): Kind {
  const lower = name.toLowerCase();
  // The last takes whatever the rest don't.
  const found = rules.slice(0, -1).findIndex((rule) => rule.extensions.split(" ").some((e) => e && lower.endsWith(`.${e}`)));
  return kinds[found] ?? "other";
}
