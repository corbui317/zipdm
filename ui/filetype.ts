// Which icon a download gets, by its file name.
const extensions = {
  music: "mp3 m4a aac flac wav ogg oga opus wma aif aiff",
  video: "mp4 m4v mkv webm mov avi wmv flv mpg mpeg ts",
  program: "exe msi msix appx appimage dmg pkg app apk deb rpm bat cmd sh jar",
  document: "pdf doc docx xls xlsx ppt pptx odt ods odp rtf txt md csv epub pages numbers key",
  compressed: "zip rar 7z tar gz tgz bz2 xz zst cab iso",
};

export type Kind = keyof typeof extensions | "other";

export function kindOf(name: string): Kind {
  const dot = name.lastIndexOf(".");
  const extension = dot < 0 ? "" : name.slice(dot + 1).toLowerCase();
  const found = Object.entries(extensions).find(([, list]) => list.split(" ").includes(extension));
  return found ? (found[0] as Kind) : "other";
}
