// A thin layer over the engine: send the link, show what comes back.

type Download = { id: number } & (
  | { type: "started"; name: string; total: number | null; resumable: boolean }
  | { type: "progress"; downloaded: number; total: number | null; speed: number }
  | { type: "finished"; path: string; marked: boolean }
  | { type: "paused" }
  | { type: "retrying" }
  | { type: "removed" }
  | { type: "changed" }
  | { type: "failed"; message: string; resumable: boolean }
);

declare const __TAURI__: {
  core: { invoke<T>(command: string, args: object): Promise<T> };
  event: { listen<T>(event: string, handler: (e: { payload: T }) => void): Promise<unknown> };
};

const form = document.querySelector("form")!;
const input = document.querySelector("input")!;
const streams = document.querySelector<HTMLInputElement>("#streams")!;
const error = document.querySelector("#error")!;
// Screen readers hear the outcome, not every progress tick.
const announce = document.querySelector("#announce")!;
const list = document.querySelector("ul")!;
type Row = {
  item: HTMLLIElement;
  name: HTMLElement;
  bar: HTMLProgressElement;
  status: HTMLElement;
  // Pause while running, Resume while stopped, Start over once the file has changed.
  toggle: HTMLButtonElement;
  remove: HTMLButtonElement;
  // Shown once the file has changed. Asks the server again and deletes nothing.
  retry: HTMLButtonElement;
  resumable: boolean;
  stopped: boolean;
  changed: boolean;
  progress: string;
};
const rows = new Map<number, Row>();

function button(label: string) {
  const made = document.createElement("button");
  made.type = "button";
  made.textContent = label;
  return made;
}

// Events can arrive before `add` returns, so either side may create the row.
function row(id: number) {
  let found = rows.get(id);
  if (!found) {
    const made: Row = {
      item: document.createElement("li"),
      name: document.createElement("div"),
      bar: document.createElement("progress"),
      status: document.createElement("div"),
      toggle: button("Pause"),
      remove: button("Remove"),
      retry: button("Try again"),
      resumable: false,
      stopped: false,
      changed: false,
      progress: "",
    };
    made.toggle.hidden = true;
    made.toggle.addEventListener("click", () => {
      void __TAURI__.core.invoke(made.changed ? "start_over" : made.stopped ? "resume" : "pause", { id });
      if (made.stopped) {
        made.status.className = "";
        made.status.textContent = made.changed ? "Starting over…" : "Resuming…";
        if (made.changed) {
          made.progress = "";
          made.bar.removeAttribute("value");
        }
        setStopped(made, false);
      }
    });
    made.remove.addEventListener("click", () => {
      if (confirm(`Remove ${made.name.textContent} and delete what has downloaded?`)) {
        void __TAURI__.core.invoke("remove", { id });
      }
    });
    made.retry.hidden = true;
    made.retry.addEventListener("click", () => {
      void __TAURI__.core.invoke("resume", { id });
      made.status.className = "";
      made.status.textContent = "Resuming…";
      setStopped(made, false);
    });
    made.status.textContent = "Starting…";
    made.item.append(made.name, made.bar, made.status, made.toggle, made.retry, made.remove);
    list.prepend(made.item);
    rows.set(id, made);
    found = made;
  }
  return found;
}

// A download that can't resume has no Pause button: pausing it would lose its progress without warning.
function setStopped(row: Row, stopped: boolean) {
  row.stopped = stopped;
  row.changed = false;
  row.retry.hidden = true;
  row.remove.textContent = "Remove";
  row.toggle.textContent = stopped ? "Resume" : "Pause";
  row.toggle.hidden = !stopped && !row.resumable;
  const label = `${row.toggle.textContent} ${row.name.textContent}`;
  row.toggle.setAttribute("aria-label", label);
  row.remove.setAttribute("aria-label", `Remove ${row.name.textContent}`);
}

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
    announce.textContent = `${file}: ${result.textContent}`;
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
    if (gone) announce.textContent = `${gone.name.textContent}: removed`;
    gone?.item.remove();
    rows.delete(payload.id);
    return;
  }
  const current = row(payload.id);
  const { name, bar, status } = current;
  if (payload.type === "started") {
    name.textContent = payload.name;
    bar.setAttribute("aria-label", payload.name);
    current.resumable = payload.resumable;
    setStopped(current, false);
  } else if (payload.type === "progress") {
    const { downloaded, total, speed } = payload;
    if (total) {
      bar.max = total;
      bar.value = downloaded;
      current.progress = `${Math.floor((downloaded / total) * 100)}% — ${size(downloaded)} of ${size(total)}`;
      status.textContent = current.progress;
      if (downloaded < total) {
        status.textContent += speed ? ` — ${size(speed)}/s — ${timeLeft((total - downloaded) / speed)} left` : " — stalled";
      }
    } else {
      current.progress = `${size(downloaded)} downloaded`;
      status.textContent = `${current.progress} — ${size(speed)}/s`;
    }
  } else if (payload.type === "paused") {
    setStopped(current, true);
    status.textContent = current.progress ? `Paused — ${current.progress}` : "Paused";
    announce.textContent = `${name.textContent}: paused`;
  } else if (payload.type === "retrying") {
    setStopped(current, false);
    // Stop shows even without resume: its progress is lost already.
    current.toggle.hidden = false;
    status.className = "";
    status.textContent = current.progress ? `Retrying — ${current.progress}` : "Retrying";
    announce.textContent = `${name.textContent}: retrying`;
  } else if (payload.type === "changed") {
    setStopped(current, true);
    current.changed = true;
    current.toggle.textContent = "Start over";
    current.remove.textContent = "Cancel";
    current.retry.hidden = false;
    current.retry.setAttribute("aria-label", `Try again ${name.textContent}`);
    current.toggle.setAttribute("aria-label", `Start over ${name.textContent}`);
    current.remove.setAttribute("aria-label", `Cancel ${name.textContent}`);
    status.className = "failed";
    status.textContent =
      "Stopped: the file on the server has changed. Start over to download the new file, or cancel; both delete what has downloaded. Try again checks the server once more.";
    announce.textContent = `${name.textContent}: ${status.textContent}`;
  } else if (payload.type === "finished") {
    bar.max = bar.value = 1;
    current.toggle.remove();
    current.retry.remove();
    current.remove.remove();
    status.textContent = `Saved to ${payload.path}`;
    if (!payload.marked) {
      status.textContent += ". Your computer won't warn before opening it: it couldn't be marked as from the internet.";
    }
    announce.textContent = status.textContent;
    status.after(checksumForm(name.textContent ?? "", payload.path));
  } else {
    if (payload.resumable) {
      setStopped(current, true);
    } else {
      bar.remove();
      current.toggle.remove();
      current.retry.remove();
      current.remove.remove();
    }
    status.className = "failed";
    status.textContent = `Failed: ${payload.message}`;
    announce.textContent = `${name.textContent}: ${status.textContent}`;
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
