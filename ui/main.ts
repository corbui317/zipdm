// A thin layer over the engine: send the link, show what comes back, pass on what the user picks.

type Download = { id: number } & (
  | { type: "started"; name: string; total: number | null; resumable: boolean; added: number }
  | { type: "progress"; downloaded: number; total: number | null; speed: number }
  | { type: "finished"; path: string; marked: boolean }
  | { type: "paused" }
  | { type: "removed" }
  | { type: "failed"; message: string; resumable: boolean }
);

declare const __TAURI__: {
  core: { invoke<T>(command: string, args: object): Promise<T> };
  event: { listen<T>(event: string, handler: (e: { payload: T }) => void): Promise<unknown> };
  menu: { Menu: { "new"(options: { items: object[] }): Promise<NativeMenu> } };
};

type NativeMenu = {
  items(): Promise<{ setEnabled(enabled: boolean): Promise<void> }[]>;
  popup(): Promise<void>;
};

const form = document.querySelector("form")!;
const input = document.querySelector("input")!;
const streams = document.querySelector<HTMLInputElement>("#streams")!;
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

// Later tickets add Queued, Retrying and Needs attention.
type Status = "Downloading" | "Stopped" | "Finished" | "Failed";

type Row = {
  tr: HTMLTableRowElement;
  name: HTMLElement;
  // Under the name: where a finished file went, and its checksum.
  extra: HTMLElement;
  size: HTMLElement;
  bar: HTMLProgressElement;
  percent: HTMLElement;
  statusText: HTMLElement;
  speed: HTMLElement;
  left: HTMLElement;
  added: HTMLElement;
  status: Status;
  // The engine still holds it, so it can be resumed or has a partial file to delete.
  unfinished: boolean;
  resumable: boolean;
  downloaded: number;
};
const rows = new Map<number, Row>();

function date(seconds: number) {
  return seconds ? new Date(seconds * 1000).toLocaleString(undefined, { dateStyle: "short", timeStyle: "short" }) : "";
}

// Events can arrive before `add` returns, so either side may create the row.
function row(id: number) {
  let found = rows.get(id);
  if (!found) {
    const tr = document.createElement("tr");
    const cells = Array.from({ length: 7 }, () => tr.insertCell());
    const made: Row = {
      tr,
      name: document.createElement("div"),
      extra: document.createElement("div"),
      size: cells[1],
      bar: document.createElement("progress"),
      percent: document.createElement("div"),
      statusText: cells[3],
      speed: cells[4],
      left: cells[5],
      added: cells[6],
      status: "Downloading",
      unfinished: true,
      resumable: false,
      downloaded: 0,
    };
    cells[0].append(made.name, made.extra);
    made.bar.value = 0;
    cells[2].append(made.bar, made.percent);
    made.added.textContent = date(Date.now() / 1000);
    tr.tabIndex = -1;
    tr.setAttribute("aria-selected", "false");
    table.prepend(tr);
    rows.set(id, made);
    setStatus(made, "Downloading");
    found = made;
  }
  return found;
}

function setStatus(row: Row, status: Status, detail = "") {
  row.status = status;
  row.statusText.textContent = detail ? `${status}: ${detail}` : status;
  row.statusText.className = status === "Failed" ? "failed" : "";
  if (status !== "Downloading") row.speed.textContent = row.left.textContent = "";
  refresh();
}

// ----- Selection -----

// The row Shift extends from.
let anchor: HTMLTableRowElement | null = null;

const allRows = () => Array.from(table.rows);
const isSelected = (tr: Element) => tr.getAttribute("aria-selected") === "true";
const selected = () => [...rows].filter(([, row]) => isSelected(row.tr));

function select(wanted: (tr: HTMLTableRowElement) => boolean) {
  for (const tr of allRows()) tr.setAttribute("aria-selected", String(wanted(tr)));
  refresh();
}

function range(from: HTMLTableRowElement, to: HTMLTableRowElement) {
  const order = allRows();
  const [a, b] = [order.indexOf(from), order.indexOf(to)].sort((x, y) => x - y);
  select((tr) => order.indexOf(tr) >= a && order.indexOf(tr) <= b);
}

/// Click and keyboard selection share one rule: Shift extends, Ctrl or Cmd toggles, otherwise just this one.
function pick(tr: HTMLTableRowElement, event: MouseEvent | KeyboardEvent) {
  if (event.shiftKey && anchor?.isConnected) return range(anchor, tr);
  anchor = tr;
  if (event.ctrlKey || event.metaKey) select((other) => (other === tr ? !isSelected(tr) : isSelected(other)));
  else select((other) => other === tr);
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
  pick(tr, event);
});

table.addEventListener("focusin", refresh);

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
      anchor ??= tr;
      next.focus();
      if (!event.ctrlKey && !event.metaKey) pick(next, event);
    }
  } else if (event.key === " ") {
    anchor = tr;
    select((other) => (other === tr ? !isSelected(tr) : isSelected(other)));
  } else if (event.key.toLowerCase() === "a" && (event.ctrlKey || event.metaKey)) {
    select(() => true);
  } else if (event.key === "Delete" || (event.key === "Backspace" && event.metaKey)) {
    void actions.delete.run();
  } else {
    return;
  }
  event.preventDefault();
});

// ----- Actions -----

const dialog = document.querySelector("dialog")!;

// Not `confirm()`: the Mac webview never shows it and answers no.
function ask(question: string, action: string) {
  if (dialog.open) return Promise.resolve(false);
  dialog.querySelector("p")!.textContent = question;
  dialog.querySelector("#confirm")!.textContent = action;
  dialog.returnValue = "";
  dialog.showModal();
  return new Promise<boolean>((answer) =>
    dialog.addEventListener("close", () => answer(dialog.returnValue === "ok"), { once: true }),
  );
}

const names = (list: [number, Row][]) =>
  list.length === 1 ? list[0][1].name.textContent : `${list.length} downloads`;

const canResume = ([, row]: [number, Row]) => row.unfinished && row.status !== "Downloading";
const canStop = ([, row]: [number, Row]) => row.status === "Downloading";

async function stop(chosen: () => [number, Row][]) {
  const losing = chosen().filter(([, row]) => canStop([0, row]) && !row.resumable && row.downloaded > 0);
  if (losing.length) {
    const question = `The server can't resume ${names(losing)}, so stopping loses what has downloaded.`;
    if (!(await ask(question, "Stop"))) return;
  }
  // Chosen again: a download may have ended while the question was up.
  for (const [id] of chosen().filter(canStop)) void __TAURI__.core.invoke("pause", { id });
}

function resume() {
  for (const [id, row] of selected().filter(canResume)) {
    void __TAURI__.core.invoke("resume", { id });
    if (!row.resumable) row.downloaded = 0;
    setStatus(row, "Downloading");
  }
}

function drop(id: number) {
  const row = rows.get(id);
  if (!row) return;
  // Keyboard users stay in the table, on the neighbouring row.
  const next = row.tr.nextElementSibling ?? row.tr.previousElementSibling;
  const focused = row.tr.contains(document.activeElement);
  row.tr.remove();
  rows.delete(id);
  if (focused) (next as HTMLElement | null)?.focus();
  refresh();
}

async function remove() {
  const chosen = selected();
  const partial = chosen.filter(([, row]) => row.unfinished);
  if (partial.length && !(await ask(`Delete ${names(partial)} and what has downloaded?`, "Delete"))) return;
  for (const [id, row] of chosen) {
    // Finished files are kept: this only takes them off the list.
    if (row.unfinished) void __TAURI__.core.invoke("remove", { id });
    else {
      announce(`${row.name.textContent}: removed from the list`);
      drop(id);
    }
  }
}

// One entry for each button and menu item. Later tickets add theirs here.
const actions = {
  resume: { label: "Resume", can: () => selected().some(canResume), run: resume },
  stop: { label: "Stop", can: () => selected().some(canStop), run: () => stop(selected) },
  "stop-all": { label: "Stop all", can: () => [...rows].some(canStop), run: () => stop(() => [...rows]) },
  delete: { label: "Delete", can: () => selected().length > 0, run: remove },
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

/// Brings the buttons, and the one row Tab lands on, up to date.
function refresh() {
  for (const button of buttons ?? []) {
    button.setAttribute("aria-disabled", String(!actions[button.id as keyof typeof actions].can()));
  }
  const order = allRows();
  const stop = order.find((tr) => tr === document.activeElement) ?? order.find((tr) => tr.tabIndex === 0) ?? order[0];
  for (const tr of order) tr.tabIndex = tr === stop ? 0 : -1;
}

// The system's own menu, so it works with the keyboard and screen readers as other menus do.
let menu: Promise<NativeMenu> | undefined;
table.addEventListener("contextmenu", async (event) => {
  const tr = rowOf(event);
  if (!tr) return;
  event.preventDefault();
  tr.focus();
  if (!isSelected(tr)) {
    anchor = tr;
    select((other) => other === tr);
  }
  menu ??= __TAURI__.menu.Menu.new({
    items: Object.values(actions).map((action) => ({ text: action.label, action: () => void action.run() })),
  });
  const shown = await menu;
  const items = await shown.items();
  await Promise.all(Object.values(actions).map((action, i) => items[i].setEnabled(action.can())));
  await shown.popup();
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
    announce(`${file}: ${result.textContent}`);
  });
  return wrapper;
}

function timeLeft(seconds: number) {
  if (seconds < 60) return `${Math.ceil(seconds)} sec`;
  const minutes = Math.ceil(seconds / 60);
  return minutes < 60 ? `${minutes} min` : `${Math.floor(minutes / 60)} h ${minutes % 60} min`;
}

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
    name.textContent = payload.name;
    bar.setAttribute("aria-label", payload.name);
    current.added.textContent = date(payload.added);
    current.resumable = payload.resumable;
    current.size.textContent = payload.total === null ? "" : size(payload.total);
    setStatus(current, "Downloading");
  } else if (payload.type === "progress") {
    const { downloaded, total, speed } = payload;
    current.downloaded = downloaded;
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
    // A report can trail a Stop.
    if (current.status !== "Downloading") return;
    const unfinished = !total || downloaded < total;
    current.speed.textContent = !unfinished ? "" : speed ? `${size(speed)}/s` : "Stalled";
    current.left.textContent = unfinished && total && speed ? timeLeft((total - downloaded) / speed) : "";
  } else if (payload.type === "paused") {
    setStatus(current, "Stopped");
    announce(`${name.textContent}: stopped`);
  } else if (payload.type === "finished") {
    current.unfinished = false;
    bar.max = bar.value = 1;
    current.percent.textContent = "100%";
    // A file of unknown size never said how big it was.
    current.size.textContent = size(current.downloaded);
    setStatus(current, "Finished");
    const saved = document.createElement("div");
    saved.textContent = `Saved to ${payload.path}`;
    if (!payload.marked) {
      saved.textContent += ". Windows won't warn before opening it: it couldn't be marked as from the internet.";
    }
    announce(`${name.textContent}: finished. ${saved.textContent}`);
    current.extra.replaceChildren(saved, checksumForm(name.textContent ?? "", payload.path));
  } else {
    current.unfinished = payload.resumable;
    if (!payload.resumable) bar.value = 0;
    setStatus(current, "Failed", payload.message);
    announce(`${name.textContent}: failed: ${payload.message}`);
  }
});

await __TAURI__.core.invoke("restore", {});

form.addEventListener("submit", async (event) => {
  event.preventDefault();
  const link = input.value.trim();
  if (!link) return;
  error.textContent = "";
  try {
    const { name } = row(await __TAURI__.core.invoke<number>("add", { link, streams: streams.valueAsNumber }));
    name.textContent ||= link;
    input.value = "";
  } catch (refused) {
    error.textContent = String(refused);
  }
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

// shortcut: checked at startup only; check on a timer once zipdm stays running in the tray.
__TAURI__.core
  .invoke<string | null>("check_update", {})
  .then((version) => {
    if (!version) return;
    update.hidden = false;
    offer.textContent = `zipdm ${version} is available.`;
  })
  // Offline, or no release yet: nothing to offer.
  .catch(console.warn);
