// A thin layer over the engine: send the link, show what comes back, pass on what the user picks.

type Download = { id: number } & (
  | { type: "started"; name: string; total: number | null; resumable: boolean | null; added: number; link: string; folder: string; error: string | null }
  | { type: "progress"; downloaded: number; total: number | null; speed: number; streams: Stream[] }
  | { type: "finished"; path: string; marked: boolean; earlier: boolean }
  | { type: "paused" }
  | { type: "queued"; held: boolean }
  | { type: "retrying"; message: string }
  | { type: "removed" }
  | { type: "changed" }
  | { type: "expired" }
  | { type: "failed"; message: string; resumable: boolean }
);

// The bytes a stream has, and how many it is to fetch, if that is known.
type Stream = [done: number, length: number | null];

declare const __TAURI__: {
  core: { invoke<T>(command: string, args: object): Promise<T> };
  event: { listen<T>(event: string, handler: (e: { payload: T }) => void): Promise<unknown> };
  menu: { Menu: { "new"(options: { items: object[] }): Promise<NativeMenu> } };
  dpi: { LogicalPosition: new (x: number, y: number) => object };
};

type NativeMenu = {
  items(): Promise<{ setEnabled(enabled: boolean): Promise<void> }[]>;
  popup(at: object): Promise<void>;
};

import { move, pick as picked, refill, step } from "./select.js";
import { kinds, kindOf, type Category, type Kind } from "./filetype.js";
import { linksIn } from "./links.js";

// One 16x16 path per file type, mostly a page with a mark on it.
const page = "M3 1h7l3 3v11H3zM4.5 2.5v11h7V5H9V2.5z";
const icons: Record<Kind, string> = {
  music: `${page}M9 6v4.6a1.7 1.7 0 1 1-1-1.5V6z`,
  video: `${page}M6 7l4.5 2.5L6 12z`,
  program: "M1 2h14v12H1zM2.5 5.5v7h11v-7zM4 7l3 2-3 2v-1.3L5.2 9 4 8.3zM7.5 10H11v1H7.5z",
  document: `${page}M6 7h4v1H6zM6 9h4v1H6zM6 11h3v1H6z`,
  compressed: `${page}M6 3h1.5v1.5H6zM7.5 4.5H9V6H7.5zM6 6h1.5v1.5H6zM7.5 7.5H9V9H7.5zM6 9h3v3H6z`,
  other: page,
};

const streams = document.querySelector<HTMLInputElement>("#streams")!;
const limit = document.querySelector<HTMLInputElement>("#limit")!;
const error = document.querySelector("#error")!;
const table = document.querySelector("tbody")!;
const announcements = document.querySelector("#announce")!;

// Screen readers hear outcomes, not every progress tick. Lines are added, so none is lost when
// several downloads change at once.
function announce(message: string) {
  const line = document.createElement("div");
  line.textContent = message;
  announcements.append(line);
  while (announcements.childElementCount > 20) announcements.firstElementChild!.remove();
}

type Status = "Queued" | "Downloading" | "Retrying" | "Stopped" | "Needs attention" | "Finished" | "Failed";

type Row = {
  tr: HTMLTableRowElement;
  icon: SVGPathElement;
  name: HTMLElement;
  cantResume: HTMLElement;
  // Under the name: where a finished file went.
  extra: HTMLElement;
  size: HTMLElement;
  bar: HTMLProgressElement;
  percent: HTMLElement;
  statusText: HTMLElement;
  speed: HTMLElement;
  left: HTMLElement;
  added: HTMLElement;
  status: Status;
  // Needs attention because the link is dead, so starting over would only lose what it has.
  expired: boolean;
  // Not finished yet, so it can be resumed or has a partial file to delete.
  unfinished: boolean;
  // Null until the server has answered.
  resumable: boolean | null;
  downloaded: number;
  // For the details panel.
  total: number | null;
  link: string;
  location: string;
  lastError: string;
  streams: Stream[];
  checksum?: HTMLElement;
};
const rows = new Map<number, Row>();

function date(seconds: number) {
  return seconds ? new Date(seconds * 1000).toLocaleString(undefined, { dateStyle: "short", timeStyle: "short" }) : "";
}

// The ids in the order the user put them. The top of the table downloads first.
let queueOrder: number[] = [];

// Downloads that haven't been moved come after those that have, oldest first.
function place(id: number) {
  const at = queueOrder.indexOf(id);
  return at < 0 ? queueOrder.length + id : at;
}

// Events can arrive before `add` returns, so either side may create the row.
function row(id: number) {
  let found = rows.get(id);
  if (!found) {
    const tr = document.createElement("tr");
    const cells = Array.from({ length: 7 }, () => tr.insertCell());
    cells[0].innerHTML = '<svg viewBox="0 0 16 16" aria-hidden="true"><path /></svg>';
    const made: Row = {
      tr,
      icon: cells[0].querySelector("path")!,
      name: document.createElement("div"),
      cantResume: document.createElement("div"),
      extra: document.createElement("div"),
      size: cells[1],
      bar: document.createElement("progress"),
      percent: document.createElement("div"),
      statusText: cells[3],
      speed: cells[4],
      left: cells[5],
      added: cells[6],
      status: "Downloading",
      expired: false,
      unfinished: true,
      resumable: null,
      downloaded: 0,
      total: null,
      link: "",
      location: "",
      lastError: "",
      streams: [],
    };
    made.extra.className = "extra";
    made.cantResume.textContent = "Can't resume";
    cells[0].append(made.name, made.cantResume, made.extra);
    made.bar.value = 0;
    cells[2].append(made.bar, made.percent);
    made.added.textContent = date(Date.now() / 1000);
    tr.tabIndex = -1;
    tr.setAttribute("aria-selected", "false");
    // In queue order, though saved downloads report back in any order.
    tr.dataset.id = String(id);
    table.insertBefore(tr, Array.from(table.rows).find((other) => place(Number(other.dataset.id)) > place(id)) ?? null);
    rows.set(id, made);
    setName(made, "");
    setStatus(made, "Downloading");
    found = made;
  }
  return found;
}

// The engine's sorting rules, and the category the sidebar shows; "" for all.
let rules: Category[] = [];
let category: Kind | "" = "";

function setName(row: Row, name: string) {
  row.name.textContent = name;
  file(row);
}

// Its icon, and whether the chosen category shows it. A hidden row is never left selected.
function file(row: Row) {
  const kind = kindOf(row.name.textContent ?? "", rules);
  row.icon.setAttribute("d", icons[kind]);
  row.tr.hidden = category !== "" && kind !== category;
  if (row.tr.hidden) row.tr.setAttribute("aria-selected", "false");
}

function setStatus(row: Row, status: Status, detail = "") {
  row.status = status;
  row.statusText.textContent = detail ? `${status}: ${detail}` : status;
  row.statusText.className = status === "Failed" || status === "Needs attention" ? "failed" : "";
  row.cantResume.hidden = !(row.unfinished && row.resumable === false);
  if (status !== "Downloading") {
    row.speed.textContent = row.left.textContent = "";
    // A bar with no value keeps animating.
    if (!row.bar.hasAttribute("value")) row.bar.value = 0;
  }
  refresh();
}

// Forgets what a download that can't resume had, so the row doesn't claim it is kept.
function lose(row: Row) {
  row.downloaded = 0;
  row.streams = [];
  row.bar.value = 0;
  row.percent.textContent = row.size.textContent = "";
}

// The row Shift extends from.
let anchor: HTMLTableRowElement | null = null;

// The rows the chosen category shows.
const allRows = () => Array.from(table.rows).filter((tr) => !tr.hidden);
const isSelected = (tr: Element) => tr.getAttribute("aria-selected") === "true";
const selected = () => [...rows].filter(([, row]) => isSelected(row.tr));

// Shift extends, Ctrl or Cmd toggles, otherwise just this one.
function pick(tr: HTMLTableRowElement, shift: boolean, toggle: boolean) {
  const order = allRows();
  const result = picked(order, new Set(order.filter(isSelected)), anchor, tr, shift, toggle);
  anchor = result.anchor;
  for (const other of order) other.setAttribute("aria-selected", String(result.selected.has(other)));
  refresh();
}

// The text box, checksum field and buttons keep their own clicks and keys.
const rowOf = (event: Event) => {
  const target = event.target as Element;
  return target.closest("input, button") ? null : target.closest<HTMLTableRowElement>("tbody tr");
};

table.addEventListener("click", (event) => {
  const tr = rowOf(event);
  if (!tr) return;
  tr.focus();
  pick(tr, event.shiftKey, event.ctrlKey || event.metaKey);
});

table.addEventListener("focusin", refresh);

table.addEventListener("dblclick", (event) => {
  const tr = rowOf(event);
  // A double-click on a path or an error message selects a word to copy.
  if (tr && !(event.target as Element).closest(".extra, td:nth-child(4)")) openDetails(tr);
});

table.addEventListener("keydown", (event) => {
  const tr = rowOf(event);
  if (!tr) return;
  const order = allRows();
  const at = order.indexOf(tr);
  const moves: Record<string, number> = { ArrowUp: at - 1, ArrowDown: at + 1, Home: 0, End: order.length - 1 };
  if (event.key in moves) {
    const next = order[moves[event.key]];
    if (next) {
      // Ctrl or Cmd with an arrow moves without selecting, so Space can pick rows that are apart.
      if (!anchor?.isConnected) anchor = tr;
      next.focus();
      if (!event.ctrlKey && !event.metaKey) pick(next, event.shiftKey, false);
    }
  } else if (event.key === "Enter") {
    openDetails(tr);
  } else if (event.key === " ") {
    pick(tr, false, true);
  } else if (event.key.toLowerCase() === "a" && (event.ctrlKey || event.metaKey)) {
    for (const other of order) other.setAttribute("aria-selected", "true");
    refresh();
  } else if (event.key === "Delete" || (event.key === "Backspace" && event.metaKey)) {
    void actions.delete.run();
  } else {
    return;
  }
  event.preventDefault();
});

// `next` is the shown rows in their new order. Ones the sidebar hides keep their places.
function arrange(next: HTMLTableRowElement[]) {
  if (!differs(next)) return;
  // Moving a row takes focus from it.
  const focused = document.activeElement as HTMLElement;
  const all = refill(Array.from(table.rows), next);
  table.append(...all);
  focused.focus();
  queueOrder = all.map((tr) => Number(tr.dataset.id));
  error.textContent = "";
  __TAURI__.core.invoke("reorder", { ids: queueOrder }).catch((refused) => (error.textContent = String(refused)));
  refresh();
}

const stepped = (by: -1 | 1) => step(allRows(), new Set(allRows().filter(isSelected)), by);
const canMove = (by: -1 | 1) => differs(stepped(by));
// Read once: each `allRows()` copies the whole table.
function differs(next: HTMLTableRowElement[]) {
  const now = allRows();
  return next.some((tr, i) => tr !== now[i]);
}

function moveSelected(by: -1 | 1) {
  const chosen = selected();
  arrange(stepped(by));
  allRows().find(isSelected)?.scrollIntoView({ block: "nearest" });
  announce(`${names(chosen)} moved ${by < 0 ? "up" : "down"}`);
}

// The rows being dragged.
let dragged: Set<HTMLTableRowElement> | undefined;
let marked: Element | undefined;

function mark(tr?: Element, after = false) {
  marked?.classList.remove("drop-before", "drop-after");
  marked = tr;
  tr?.classList.add(after ? "drop-after" : "drop-before");
}

// Paths and error messages are dragged over to select them, so a row isn't picked up by them.
table.addEventListener("mousedown", (event) => {
  const tr = rowOf(event);
  if (tr) tr.draggable = !(event.target as Element).closest(".extra, td:nth-child(4)");
});

table.addEventListener("dragstart", (event) => {
  // Not dragged text, whose target is inside a row.
  if (!(event.target instanceof HTMLTableRowElement)) return;
  if (!isSelected(event.target)) pick(event.target, false, false);
  dragged = new Set(allRows().filter(isSelected));
  event.dataTransfer!.effectAllowed = "move";
  event.dataTransfer!.setData("text/plain", "");
});

const below = (tr: Element, y: number) => y > tr.getBoundingClientRect().top + tr.getBoundingClientRect().height / 2;

table.addEventListener("dragover", (event) => {
  const tr = rowOf(event);
  if (!dragged || !tr) return;
  event.preventDefault();
  mark(tr, below(tr, event.clientY));
});

table.addEventListener("drop", (event) => {
  const tr = rowOf(event);
  if (!dragged || !tr) return;
  event.preventDefault();
  arrange(move(allRows(), dragged, tr, below(tr, event.clientY)));
});

// Nothing happens if dropped out there, so no line says it would.
table.addEventListener("dragleave", (event) => {
  if (!table.contains(event.relatedTarget as Node | null)) mark();
});

table.addEventListener("dragend", () => {
  dragged = undefined;
  mark();
});

// Without this, a file or link dropped on the window would replace zipdm with it.
for (const type of ["dragover", "drop"] as const) {
  document.addEventListener(type, (event) => {
    if (event.defaultPrevented) return;
    // Only boxes that take text: a link dropped on a checkbox would still be opened.
    const box = (event.target as Element).closest?.("textarea:read-write, input:read-write:not([type=checkbox])");
    if (box && !event.dataTransfer!.types.includes("Files")) return;
    event.preventDefault();
    event.dataTransfer!.dropEffect = "none";
  });
}

const dialog = document.querySelector<HTMLDialogElement>("#ask")!;

const trashOption = dialog.querySelector("label")!;
const trashBox = trashOption.querySelector("input")!;
const bin = navigator.userAgent.includes("Mac") ? "Trash" : "Recycle Bin";

// Not `confirm()`: the Mac webview never shows it and answers no. `option` words an unticked box.
function ask(question: string, action: string, option = "", refuse = "Cancel") {
  if (dialog.open) return Promise.resolve(false);
  trashBox.checked = false;
  trashOption.hidden = !option;
  trashOption.querySelector("span")!.textContent = option;
  dialog.querySelector("p")!.textContent = question;
  dialog.querySelector("#confirm")!.textContent = action;
  dialog.querySelector("#refuse")!.textContent = refuse;
  dialog.returnValue = "";
  dialog.showModal();
  return new Promise<boolean>((answer) =>
    dialog.addEventListener("close", () => answer(dialog.returnValue === "ok"), { once: true }),
  );
}

const names = (list: [number, Row][]) =>
  list.length === 1 ? list[0][1].name.textContent : `${list.length} downloads`;

const isRunning = ([, row]: [number, Row]) => row.status === "Downloading" || row.status === "Retrying";
const canStop = (entry: [number, Row]) => isRunning(entry) || entry[1].status === "Queued";
const canResume = (entry: [number, Row]) => entry[1].unfinished && !isRunning(entry);
const needsAttention = ([, row]: [number, Row]) => row.status === "Needs attention";
const canStartOver = (entry: [number, Row]) => needsAttention(entry) && !entry[1].expired;
// Any stopped one, so that a bad link can be replaced without losing what has downloaded.
const takesLink = (entry: [number, Row]) =>
  entry[1].unfinished && (needsAttention(entry) || entry[1].status === "Stopped" || entry[1].status === "Failed");
const canRelink = () => selected().length === 1 && selected().some(takesLink);

const losesProgress = ([, row]: [number, Row]) => !row.resumable && row.downloaded > 0;

// Asks before throwing away what can't be resumed, and again if more gains something to lose while
// the question is up. False if refused.
async function mayLose(chosen: () => [number, Row][]) {
  const asked = new Set<number>();
  for (;;) {
    const losing = chosen().filter(([id, row]) => !asked.has(id) && canStop([id, row]) && losesProgress([id, row]));
    if (!losing.length) return true;
    const question = `The server can't resume ${names(losing)}, so stopping loses what has downloaded.`;
    if (!(await ask(question, "Stop"))) return false;
    for (const [id] of losing) asked.add(id);
  }
}

// As last asked of the engine.
let queueStopped = false;

async function setQueue(stopped: boolean) {
  error.textContent = "";
  // Stopped or started even if it couldn't be saved.
  queueStopped = stopped;
  refresh();
  try {
    await __TAURI__.core.invoke(stopped ? "stop_queue" : "start_queue", {});
  } catch (refused) {
    error.textContent = String(refused);
  }
}

// Also what Stop all does, so that starting the queue brings back what it stopped.
async function stopQueue() {
  if (await mayLose(() => [...rows].filter(isRunning))) await setQueue(true);
}

async function stop() {
  if (!(await mayLose(selected))) return;
  // Chosen again, as a download may have ended meanwhile.
  for (const [id] of selected().filter(canStop)) void __TAURI__.core.invoke("pause", { id });
}

function resume() {
  for (const [id, row] of selected().filter(canResume)) {
    void __TAURI__.core.invoke("resume", { id });
    if (!row.resumable) lose(row);
    setStatus(row, "Downloading");
  }
}

// For a file that changed on the server: drops what has downloaded, as the row's message says.
function startOver() {
  for (const [id, row] of selected().filter(canStartOver)) {
    void __TAURI__.core.invoke("start_over", { id });
    lose(row);
    row.bar.removeAttribute("value");
    setStatus(row, "Downloading");
  }
}

const relink = document.querySelector<HTMLDialogElement>("#relink")!;
const freshLink = relink.querySelector("input")!;
// The download the new link is for.
let relinking: number | undefined;

function openNewLink() {
  if (!canRelink() || relink.open) return;
  const [id, row] = selected()[0];
  relinking = id;
  relink.querySelector("p")!.textContent = `For ${row.name.textContent}`;
  freshLink.value = "";
  relink.returnValue = "";
  relink.showModal();
}

// Not a submit button, so that Enter means Continue.
relink.querySelector('button[type="button"]')!.addEventListener("click", () => relink.close());

relink.addEventListener("close", async () => {
  if (relink.returnValue !== "ok") return;
  error.textContent = "";
  try {
    await __TAURI__.core.invoke("set_link", { id: relinking, link: freshLink.value });
  } catch (refused) {
    error.textContent = String(refused);
  }
});

const panel = document.querySelector<HTMLDialogElement>("#panel")!;
const facts = Array.from(panel.querySelectorAll("dd"));
const streamList = panel.querySelector("ol")!;
// The download the panel is showing.
let shown: number | undefined;

function openDetails(tr: HTMLTableRowElement) {
  const found = [...rows].find(([, row]) => row.tr === tr);
  if (!found || panel.open || dialog.open) return;
  pick(tr, false, false);
  shown = found[0];
  panel.querySelector("#checksum")!.replaceChildren(found[1].checksum ?? "");
  showDetails();
  panel.showModal();
}

// Only what changed is written, so text being selected to copy stays selected.
function write(element: Element, text: string) {
  if (element.textContent !== text) element.textContent = text;
}

function showDetails() {
  const row = rows.get(shown!);
  if (!row) return;
  write(panel.querySelector("h2")!, row.name.textContent ?? "");
  const resumable = row.resumable === null ? "Not known yet" : row.resumable ? "Yes" : "No";
  // The list blanks its size when progress is lost, and without a total shows only what has arrived.
  let bytes = row.size.textContent || (row.total === null ? "" : size(row.total));
  if (bytes && row.total === null && row.unfinished) bytes += " so far, total not known";
  const values = [row.link, row.location, bytes, row.added.textContent, resumable, row.lastError || "None"];
  values.forEach((value, i) => write(facts[i], value || "Not known yet"));
  panel.querySelector("h3")!.hidden = !row.streams.length;
  while (streamList.childElementCount > row.streams.length) streamList.lastElementChild!.remove();
  row.streams.forEach(([done, length], i) => {
    let item = streamList.children[i];
    if (!item) {
      item = streamList.appendChild(document.createElement("li"));
      const bar = document.createElement("progress");
      bar.setAttribute("aria-label", `Stream ${i + 1}`);
      item.append(bar, " ", document.createElement("span"));
    }
    const bar = item.querySelector("progress")!;
    // A finished file of unknown size has all of it.
    const whole = length ?? (row.unfinished ? null : done);
    if (whole === null) bar.removeAttribute("value");
    else {
      bar.max = whole || 1;
      bar.value = done;
    }
    write(item.querySelector("span")!, whole === null ? size(done) : `${size(done)} of ${size(whole)}`);
  });
}

panel.addEventListener("close", () => (shown = undefined));

function drop(id: number) {
  const row = rows.get(id);
  if (!row) return;
  // Keyboard users stay in the table, on the neighbouring row.
  const order = allRows();
  const at = order.indexOf(row.tr);
  const next = order[at + 1] ?? order[at - 1];
  // First, so focus is back on the row before it is checked.
  if (id === shown) panel.close();
  const focused = row.tr.contains(document.activeElement);
  // A removed row never says its drag ended.
  if (dragged?.has(row.tr)) {
    dragged = undefined;
    mark();
  }
  row.tr.remove();
  rows.delete(id);
  if (focused) next?.focus();
  refresh();
}

const isFinished = ([, row]: [number, Row]) => row.status === "Finished";
// Open and Show in folder act on one finished download.
const canOpen = () => selected().length === 1 && selected().some(isFinished);

async function open(command: "open_file" | "show_in_folder") {
  if (!canOpen()) return;
  const [id, row] = selected()[0];
  error.textContent = "";
  try {
    await __TAURI__.core.invoke(command, { id });
  } catch (refused) {
    error.textContent = `${row.name.textContent}: ${refused}`;
  }
}

async function remove() {
  const chosen = selected();
  const partial = chosen.filter(([, row]) => row.unfinished);
  const finished = chosen.filter(isFinished);
  let trashed = new Set<number>();
  if (partial.length || finished.length) {
    let question = `Delete ${names(partial)} and what has downloaded?`;
    if (finished.length) {
      question = `Delete ${names(chosen)} from the list?`;
      if (partial.length) question += " What the unfinished ones have downloaded is removed too.";
    }
    const files = finished.length === 1 ? "file" : `${finished.length} finished files`;
    const option = finished.length ? `Also move the ${files} to the ${bin}` : "";
    if (!(await ask(question, "Delete", option))) return;
    if (trashBox.checked) trashed = new Set(finished.map(([id]) => id));
  }
  error.textContent = "";
  for (const [id, row] of chosen) {
    if (!row.unfinished && !isFinished([id, row])) {
      // A failed download with nothing kept: the engine has already forgotten it.
      announce(`${row.name.textContent}: removed`);
      drop(id);
      continue;
    }
    // Clear finished or a second Delete may have taken it while an earlier file was moving.
    if (!rows.has(id)) continue;
    if (trashed.has(id)) {
      try {
        const found = await __TAURI__.core.invoke<boolean>("trash", { id });
        if (!found) announce(`${row.name.textContent}: the file was already gone`);
      } catch (refused) {
        // Left listed, so it can be tried again or removed without the file.
        error.textContent += `${row.name.textContent}: ${refused} `;
        continue;
      }
    }
    void __TAURI__.core.invoke("remove", { id });
  }
}

function clearFinished() {
  for (const [id] of [...rows].filter(isFinished)) void __TAURI__.core.invoke("remove", { id });
}

const adder = document.querySelector<HTMLDialogElement>("#add")!;
const linkBox = adder.querySelector("textarea")!;
const found = adder.querySelector("#found")!;
const one = adder.querySelector<HTMLElement>("#one")!;
const [fileName, fileSize] = Array.from(one.querySelectorAll("dd"));
const folderText = adder.querySelector("#folder")!;
const addError = adder.querySelector("#add-error")!;
const addQueue = adder.querySelector<HTMLButtonElement>("#add-queue")!;
const addNow = adder.querySelector<HTMLButtonElement>("#add-now")!;
const status = document.querySelector("#status")!;

let folder = "";
// Picked for these links, so they aren't sorted by type.
let chosenFolder = false;
// The link the window has asked the server about.
let probed = "";
let probeSoon: number | undefined;
let adding = false;

// Brings the window up to date with what is in the box.
function readLinks() {
  const links = linksIn(linkBox.value);
  const many = links.length > 1;
  found.textContent = many ? `${links.length} links` : !links.length && linkBox.value.trim() ? "No links found." : "";
  one.hidden = links.length !== 1;
  addNow.hidden = many;
  addQueue.textContent = many ? "Add all to queue" : "Add to queue";
  for (const button of [addQueue, addNow]) button.setAttribute("aria-disabled", String(!links.length));
  const link = links.length === 1 ? links[0] : "";
  // Why the check failed stays while the link is the same.
  if (link && link === probed) return;
  addError.textContent = "";
  probed = link;
  clearTimeout(probeSoon);
  if (!link) return;
  fileName.textContent = fileSize.textContent = "Checking…";
  // Not for every letter of a link being typed.
  probeSoon = setTimeout(async () => {
    let answer: [string, number | null] | string;
    try {
      answer = await __TAURI__.core.invoke<[string, number | null]>("probe", { link });
    } catch (refused) {
      answer = String(refused);
    }
    // The box has moved on.
    if (link !== probed) return;
    if (typeof answer === "string") {
      fileName.textContent = fileSize.textContent = "Not known";
      addError.textContent = answer;
    } else {
      fileName.textContent = answer[0];
      fileSize.textContent = answer[1] === null ? "Not known" : size(answer[1]);
    }
  }, 400);
}
linkBox.addEventListener("input", readLinks);

function offerLinks(links: string[]) {
  if (!links.length || linkBox.value) return;
  linkBox.value = links.join("\n");
  // So that typing or pasting replaces the offer.
  linkBox.select();
  readLinks();
}

// Links copied while the window is open join what is in it.
function appendLinks(links: string[]) {
  linkBox.value = [linkBox.value.trimEnd(), ...links].filter(Boolean).join("\n");
  readLinks();
}

async function openAdd(copied?: string[]) {
  if (adder.open || dialog.open || panel.open || speed.open || relink.open) return;
  linkBox.value = status.textContent = "";
  readLinks();
  folderText.textContent = folder = "";
  chosenFolder = false;
  adder.showModal();
  try {
    folder = await __TAURI__.core.invoke<string>("downloads_folder", {});
    folderText.textContent = `${folder}, sorted by type`;
    offerLinks(copied ?? linksIn(await __TAURI__.core.invoke<string>("clipboard", {})));
  } catch (refused) {
    addError.textContent = String(refused);
  }
}

async function addLinks(now: boolean) {
  let links = linksIn(linkBox.value);
  if (!links.length || adding) return;
  if (!folder || !streams.validity.valid) {
    addError.textContent = folder ? "Streams must be a whole number from 1 to 32." : "Choose a folder first.";
    return;
  }
  // As they are now, whatever changes while the links are being added.
  const into = folder;
  const sort = !chosenFolder;
  const count = streams.valueAsNumber;
  adding = true;
  try {
    const known = await __TAURI__.core.invoke<string[]>("listed", { links });
    let skipped = 0;
    if (known.length) {
      const single = links.length === 1;
      const question = single
        ? "That link is already in the list. Add it again?"
        : `${known.length} of these ${links.length} links ${known.length === 1 ? "is" : "are"} already in the list.`;
      if (!(await ask(question, single ? "Add again" : "Add them again", "", single ? "Cancel" : "Skip them"))) {
        // Escape backs out of the whole thing; only the button skips.
        if (single || dialog.returnValue !== "cancel") return;
        links = links.filter((link) => !known.includes(link));
        skipped = known.length;
      }
    }
    let added = 0;
    let newest: Element | undefined;
    const refusals: string[] = [];
    for (const link of links) {
      try {
        const args = { link, folder: into, sort, now, streams: count };
        const id = await __TAURI__.core.invoke<number>("add", args);
        const made = row(id);
        if (!made.name.textContent) setName(made, link);
        // One that fails before the server answers is never "started".
        made.link ||= link;
        made.location ||= into;
        newest = made.tr;
        added++;
      } catch (refused) {
        refusals.push(String(refused));
      }
    }
    if (!added && refusals.length) {
      addError.textContent = refusals[0];
      return;
    }
    adder.close();
    error.textContent = refusals.join(" ");
    status.textContent = `${added} ${added === 1 ? "link" : "links"} added${skipped ? `, ${skipped} already listed` : ""}`;
    // It joins the end of the queue, which may be out of sight. After the message, so that doesn't cover it.
    newest?.scrollIntoView({ block: "nearest" });
  } catch (refused) {
    addError.textContent = String(refused);
  } finally {
    adding = false;
  }
}

addQueue.addEventListener("click", () => void addLinks(false));
addNow.addEventListener("click", () => void addLinks(true));
// Part way through adding, there is nothing left to cancel.
adder.addEventListener("cancel", (event) => adding && event.preventDefault());
adder.querySelector("#cancel-add")!.addEventListener("click", () => adding || adder.close());
adder.querySelector("#change-folder")!.addEventListener("click", async () => {
  const chosen = await __TAURI__.core.invoke<string | null>("pick_folder", { current: folder });
  if (!chosen) return;
  folderText.textContent = folder = chosen;
  chosenFolder = true;
});

const speed = document.querySelector<HTMLDialogElement>("#speed")!;
const speedOn = document.querySelector<HTMLInputElement>("#speed-on")!;
const speedKb = document.querySelector<HTMLInputElement>("#speed-kb")!;
// As the engine last had it.
let limitOn = false;
let limitKb = 0;

// The button says what the limit is, so it can be seen without opening the dialog.
function showSpeedLimit() {
  document.querySelector("#speed-limit span")!.textContent = limitOn ? `Speed limit: ${limitKb} KB/s` : "Speed limit";
}

function openSpeedLimit() {
  if (speed.open) return;
  speedOn.checked = limitOn;
  speedKb.valueAsNumber = limitKb;
  speed.returnValue = "";
  speed.showModal();
}

// Not a submit button, so that Enter means OK.
speed.querySelector('button[type="button"]')!.addEventListener("click", () => speed.close());

speed.addEventListener("close", async () => {
  if (speed.returnValue !== "ok") return;
  error.textContent = "";
  // On or off even if it couldn't be saved.
  // An emptied box keeps the number it had.
  [limitOn, limitKb] = [speedOn.checked, speedKb.valueAsNumber || limitKb];
  showSpeedLimit();
  try {
    await __TAURI__.core.invoke("set_speed_limit", { on: limitOn, kb: limitKb });
  } catch (refused) {
    error.textContent = String(refused);
  }
});

const categories = Array.from(document.querySelectorAll<HTMLButtonElement>("#list nav button"));

function showCategory(kind: Kind | "") {
  category = kind;
  for (const button of categories) button.setAttribute("aria-pressed", String(button.dataset.kind === kind));
  for (const row of rows.values()) file(row);
  anchor = null;
  refresh();
}

for (const button of categories) {
  button.addEventListener("click", () => showCategory(button.dataset.kind as Kind | ""));
}

const sorting = document.querySelector<HTMLDialogElement>("#sorting")!;
const sortingError = sorting.querySelector("#sorting-error")!;
// A folder and its types for each category, in the engine's order.
const ruleFields = kinds.map((kind) => {
  const set = sorting.querySelector("#rules")!.appendChild(document.createElement("fieldset"));
  const name = categories.find((button) => button.dataset.kind === kind)!.textContent!;
  set.appendChild(document.createElement("legend")).textContent = name;
  const field = (text: string) => {
    const label = set.appendChild(document.createElement("label"));
    label.append(`${text} `);
    return label.appendChild(document.createElement("input"));
  };
  const folderField = field("Folder");
  const choose = document.createElement("button");
  choose.type = "button";
  choose.textContent = "Choose…";
  choose.setAttribute("aria-label", `Choose the ${name} folder`);
  folderField.after(choose);
  choose.addEventListener("click", async () => {
    const current = folderField.value;
    const chosen = await __TAURI__.core.invoke<string | null>("pick_folder", { current });
    if (chosen) folderField.value = chosen;
  });
  const extensions = field("Types");
  // Takes whatever the others don't.
  if (kind === "other") extensions.parentElement!.hidden = true;
  return { folder: folderField, extensions };
});

document.querySelector("#edit-sorting")!.addEventListener("click", () => {
  ruleFields.forEach((fields, i) => {
    fields.folder.value = rules[i].folder;
    fields.extensions.value = rules[i].extensions;
  });
  sortingError.textContent = "";
  sorting.showModal();
});

sorting.querySelector('button[value="cancel"]')!.addEventListener("click", () => sorting.close());

sorting.querySelector("form")!.addEventListener("submit", async (event) => {
  event.preventDefault();
  sortingError.textContent = "";
  const edited = ruleFields.map((fields) => ({ folder: fields.folder.value, extensions: fields.extensions.value }));
  try {
    await __TAURI__.core.invoke("set_sorting", { rules: edited });
    sorting.close();
  } catch (refused) {
    sortingError.textContent = String(refused);
  }
  // As the engine tidied them, which also applies when they couldn't be saved.
  rules = await __TAURI__.core.invoke<Category[]>("sorting", {});
  for (const row of rows.values()) file(row);
  refresh();
});

// One entry for each button and menu item.
const actions = {
  "add-url": { label: "Add URL", can: () => true, run: () => openAdd() },
  open: { label: "Open", can: canOpen, run: () => open("open_file") },
  "show-in-folder": { label: "Show in folder", can: canOpen, run: () => open("show_in_folder") },
  resume: { label: "Resume", can: () => selected().some(canResume), run: resume },
  stop: { label: "Stop", can: () => selected().some(canStop), run: stop },
  "stop-all": { label: "Stop all", can: () => [...rows].some(queueStopped ? isRunning : canStop), run: stopQueue },
  "start-queue": { label: "Start queue", can: () => queueStopped, run: () => setQueue(false) },
  "stop-queue": { label: "Stop queue", can: () => !queueStopped, run: stopQueue },
  "speed-limit": { label: "Speed limit", can: () => true, run: openSpeedLimit },
  "start-over": { label: "Start over", can: () => selected().some(canStartOver), run: startOver },
  "move-up": { label: "Move up", can: () => canMove(-1), run: () => moveSelected(-1) },
  "move-down": { label: "Move down", can: () => canMove(1), run: () => moveSelected(1) },
  "new-link": { label: "New link", can: canRelink, run: openNewLink },
  delete: { label: "Delete", can: () => selected().length > 0, run: remove },
  details: { label: "Details", can: () => selected().length === 1, run: () => selected().slice(0, 1).forEach(([, row]) => openDetails(row.tr)) },
  "clear-finished": { label: "Clear finished", can: () => [...rows].some(isFinished), run: clearFinished },
};

const toolbar = document.querySelector<HTMLElement>('[role="toolbar"]')!;
const buttons = Array.from(toolbar.querySelectorAll("button"));
for (const button of buttons) {
  const action = actions[button.id as keyof typeof actions];
  // aria-disabled, not disabled: a button that loses its use mustn't also lose keyboard focus.
  button.addEventListener("click", () => {
    if (action.can()) void action.run();
  });
}

toolbar.addEventListener("keydown", (event) => {
  const step = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
  if (!step) return;
  buttons[(buttons.indexOf(event.target as HTMLButtonElement) + step + buttons.length) % buttons.length]?.focus();
  event.preventDefault();
});

// Brings the buttons, and the one row Tab lands on, up to date.
function refresh() {
  for (const button of buttons) {
    button.setAttribute("aria-disabled", String(!actions[button.id as keyof typeof actions].can()));
  }
  const order = allRows();
  const tabStop = order.find((tr) => tr === document.activeElement) ?? order.find((tr) => tr.tabIndex === 0) ?? order[0];
  for (const tr of order) tr.tabIndex = tr === tabStop ? 0 : -1;
}

// The system's own menu, so it works with the keyboard and screen readers as other menus do.
async function buildMenu() {
  const menu = await __TAURI__.menu.Menu.new({
    items: Object.values(actions).map((action) => ({ text: action.label, action: () => void action.run() })),
  });
  // Fetched once: each fetch makes new handles that are never freed.
  return { menu, items: await menu.items() };
}
let built: ReturnType<typeof buildMenu> | undefined;

table.addEventListener("contextmenu", async (event) => {
  const tr = rowOf(event);
  if (!tr) return;
  event.preventDefault();
  tr.focus();
  if (!isSelected(tr)) pick(tr, false, false);
  // Without a position it opens at the mouse, even when a key asked for it.
  const at = new __TAURI__.dpi.LogicalPosition(event.clientX, event.clientY);
  const { menu, items } = await (built ??= buildMenu());
  await Promise.all(Object.values(actions).map((action, i) => items[i].setEnabled(action.can())));
  await menu.popup(at);
});

function size(bytes: number) {
  const units = ["bytes", "KB", "MB", "GB", "TB"];
  let unit = 0;
  while (bytes >= 1024 && unit < units.length - 1) {
    bytes /= 1024;
    unit++;
  }
  return `${unit ? bytes.toFixed(1) : bytes} ${units[unit]}`;
}

function checksumForm(file: string, path: string) {
  const check = document.createElement("form");
  const pasted = document.createElement("input");
  const button = document.createElement("button");
  const result = document.createElement("div");
  result.setAttribute("role", "status");
  pasted.placeholder = "Paste a checksum to verify";
  pasted.setAttribute("aria-label", `Checksum for ${file}`);
  pasted.autocomplete = "off";
  button.textContent = "Verify";
  check.append(pasted, button);
  const wrapper = document.createElement("div");
  wrapper.append(check, result);
  // An old verdict mustn't sit next to newly pasted text.
  pasted.addEventListener("input", () => (result.textContent = ""));
  check.addEventListener("submit", async (event) => {
    event.preventDefault();
    // Read-only, not disabled: disabling the focused control would drop keyboard focus.
    if (pasted.readOnly) return;
    const checksum = pasted.value;
    result.className = "";
    result.textContent = "Checking…";
    pasted.readOnly = true;
    try {
      const match = await __TAURI__.core.invoke<boolean>("verify", { path, checksum });
      result.className = match ? "matched" : "failed";
      result.textContent = match
        ? "✓ Checksum matches."
        : "✗ Checksum does not match. The file is damaged or not the one expected. It has not been deleted.";
    } catch (refused) {
      result.className = "failed";
      result.textContent = String(refused);
    }
    pasted.readOnly = false;
    // With the panel open the result is read from there; the page behind it is silent.
    if (!wrapper.closest("dialog[open]")) announce(`${file}: ${result.textContent}`);
  });
  return wrapper;
}

function timeLeft(seconds: number) {
  if (seconds < 60) return `${Math.ceil(seconds)} sec`;
  const minutes = Math.ceil(seconds / 60);
  return minutes < 60 ? `${minutes} min` : `${Math.floor(minutes / 60)} h ${minutes % 60} min`;
}

// Before listening, so no row is placed without it.
queueOrder = await __TAURI__.core.invoke<number[]>("order", {});
await __TAURI__.event.listen<Download>("download", ({ payload }) => {
  if (payload.type === "removed") {
    const gone = rows.get(payload.id);
    if (gone) announce(`${gone.name.textContent}: removed`);
    drop(payload.id);
    return;
  }
  const current = row(payload.id);
  const { name, bar } = current;
  if (payload.type === "started") {
    setName(current, payload.name);
    bar.setAttribute("aria-label", payload.name);
    current.added.textContent = date(payload.added);
    current.link = payload.link;
    current.location = payload.folder;
    current.total = payload.total;
    current.lastError = payload.error ?? current.lastError;
    // A progress event follows if there is anything to show.
    current.streams = [];
    current.resumable = payload.resumable;
    current.size.textContent = payload.total === null ? "" : size(payload.total);
    setStatus(current, "Downloading");
  } else if (payload.type === "progress") {
    const { downloaded, total, speed } = payload;
    current.downloaded = downloaded;
    current.streams = payload.streams;
    current.total = total;
    // Data is arriving again.
    if (current.status === "Retrying") setStatus(current, "Downloading");
    if (total) {
      bar.max = total;
      bar.value = downloaded;
      current.percent.textContent = `${Math.floor((downloaded / total) * 100)}%`;
      current.size.textContent = downloaded < total ? `${size(downloaded)} of ${size(total)}` : size(total);
    } else {
      // No value: the bar shows that the end is unknown.
      bar.removeAttribute("value");
      current.size.textContent = size(downloaded);
    }
    const unfinished = !total || downloaded < total;
    current.speed.textContent = !unfinished ? "" : speed ? `${size(speed)}/s` : "Stalled";
    current.left.textContent = unfinished && total && speed ? timeLeft((total - downloaded) / speed) : "";
  } else if (payload.type === "paused") {
    if (!current.resumable) lose(current);
    setStatus(current, "Stopped");
    announce(`${name.textContent}: stopped`);
  } else if (payload.type === "queued") {
    if (!current.resumable) lose(current);
    setStatus(current, "Queued");
    // Still "Queued" underneath, so it can be stopped for good or resumed.
    if (payload.held) {
      current.statusText.textContent = "Stopped: with the queue";
      announce(`${name.textContent}: stopped with the queue`);
    }
  } else if (payload.type === "retrying") {
    // It starts over, so there is nothing for Stop to warn about losing.
    if (!current.resumable) lose(current);
    // Sent again after every try; said once.
    if (current.status !== "Retrying") announce(`${name.textContent}: retrying`);
    current.lastError = payload.message;
    setStatus(current, "Retrying");
  } else if (payload.type === "changed") {
    const why = "the link now gives a different file";
    current.expired = false;
    current.lastError = why;
    setStatus(current, "Needs attention", `${why}. Start over or Delete, which both remove what has downloaded. Resume checks again, or give a New link.`);
    announce(`${name.textContent}: needs attention, ${why}`);
  } else if (payload.type === "expired") {
    if (!current.resumable) lose(current);
    const why = "the link has expired or was refused";
    current.expired = true;
    current.lastError = why;
    setStatus(current, "Needs attention", `${why}. Give it a New link to carry on. Resume tries this one again.`);
    announce(`${name.textContent}: needs attention, ${why}`);
  } else if (payload.type === "finished") {
    current.unfinished = false;
    current.location = payload.path;
    bar.max = bar.value = 1;
    current.percent.textContent = "100%";
    // A file of unknown size never said how big it was.
    current.size.textContent = size(current.downloaded);
    setStatus(current, "Finished");
    const saved = document.createElement("div");
    saved.textContent = `Saved to ${payload.path}`;
    if (!payload.marked) {
      saved.textContent += ". Your computer won't warn before opening it: it couldn't be marked as from the internet.";
    }
    if (!payload.earlier) announce(`${name.textContent}: finished. ${saved.textContent}`);
    current.extra.replaceChildren(saved);
    current.checksum = checksumForm(name.textContent ?? "", payload.path);
    if (payload.id === shown) panel.querySelector("#checksum")!.replaceChildren(current.checksum);
  } else {
    current.unfinished = payload.resumable;
    // Unless it is all there and only the renaming failed.
    if (!payload.resumable && !(bar.hasAttribute("value") && bar.value === bar.max)) lose(current);
    current.lastError = payload.message;
    setStatus(current, "Failed", payload.message);
    announce(`${name.textContent}: failed: ${payload.message}`);
  }
  if (payload.id === shown) showDetails();
});

// A click on a notification: the window is already coming forward.
await __TAURI__.event.listen<number[]>("reveal", ({ payload }) => {
  const found = payload.flatMap((id) => rows.get(id)?.tr ?? []);
  // A question on screen is about the rows already selected.
  if (!found.length || dialog.open || adder.open || speed.open || relink.open) return;
  if (panel.open) panel.close();
  if (found.some((tr) => tr.hidden)) showCategory("");
  anchor = found[0];
  for (const tr of allRows()) tr.setAttribute("aria-selected", String(found.includes(tr)));
  found[0].scrollIntoView({ block: "nearest" });
  found[0].focus();
  refresh();
});

const notify = document.querySelector<HTMLInputElement>("#notify")!;
__TAURI__.core.invoke<boolean>("notifications", {}).then((on) => (notify.checked = on)).catch(console.warn);
notify.addEventListener("change", async () => {
  error.textContent = "";
  try {
    await __TAURI__.core.invoke("set_notifications", { on: notify.checked });
  } catch (refused) {
    notify.checked = !notify.checked;
    error.textContent = String(refused);
  }
});

[queueStopped, limit.valueAsNumber] = await __TAURI__.core.invoke<[boolean, number]>("queue", {});
[limitOn, limitKb] = await __TAURI__.core.invoke<[boolean, number]>("speed_limit", {});
rules = await __TAURI__.core.invoke<Category[]>("sorting", {});
showSpeedLimit();
refresh();
await __TAURI__.core.invoke("restore", {});

limit.addEventListener("change", async () => {
  if (!limit.validity.valid || !limit.value) return;
  error.textContent = "";
  try {
    await __TAURI__.core.invoke("set_limit", { limit: limit.valueAsNumber });
  } catch (refused) {
    error.textContent = String(refused);
  }
});

// Off until ticked: nothing reads the clipboard in the background before that.
const watching = document.querySelector<HTMLInputElement>("#watch")!;
await __TAURI__.event.listen<string>("copied", async ({ payload }) => {
  const links = linksIn(payload);
  // Copying from the details panel, or while a question is up, isn't asking to add.
  if (dialog.open || panel.open || speed.open || relink.open || sorting.open || adding) return;
  const there = adder.open ? linksIn(linkBox.value) : [];
  const fresh = links.filter((link) => !there.includes(link));
  // Only come forward for something to show.
  if (!fresh.length) return;
  await __TAURI__.core.invoke("bring_forward", {});
  if (adder.open) appendLinks(fresh);
  else await openAdd(fresh);
});
watching.checked = localStorage.getItem("watch-clipboard") === "on";
if (watching.checked) void __TAURI__.core.invoke("watch_clipboard", { on: true });
watching.addEventListener("change", () => {
  localStorage.setItem("watch-clipboard", watching.checked ? "on" : "off");
  void __TAURI__.core.invoke("watch_clipboard", { on: watching.checked });
});

// Nothing installs until the user presses the button.
const update = document.querySelector<HTMLElement>("#update")!;
const offer = update.querySelector("p")!;
const install = document.querySelector<HTMLButtonElement>("#install")!;
const later = document.querySelector<HTMLButtonElement>("#later")!;

install.addEventListener("click", async () => {
  install.disabled = later.hidden = true;
  offer.textContent = "Downloading the update…";
  try {
    await __TAURI__.core.invoke("install_update", {});
  } catch (refused) {
    offer.textContent = String(refused);
    install.disabled = later.hidden = false;
  }
});
later.addEventListener("click", () => (update.hidden = true));

function offerUpdate(): void {
  __TAURI__.core
    .invoke<string | null>("check_update", {})
    .then((version) => {
      // An offer already showing may be part way through installing.
      if (!version || !update.hidden) return;
      update.hidden = false;
      offer.textContent = `zipdm ${version} is available.`;
    })
    // Offline, or no release yet: nothing to offer.
    .catch(console.warn);
}

// zipdm can stay in the tray for weeks, so look again daily.
offerUpdate();
setInterval(offerUpdate, 24 * 60 * 60 * 1000);
