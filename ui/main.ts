// A thin layer over the engine: send the link, show what comes back.

type Download = { id: number } & (
  | { type: "started"; name: string; total: number | null }
  | { type: "progress"; downloaded: number; total: number | null; speed: number }
  | { type: "finished"; path: string; marked: boolean }
  | { type: "failed"; message: string }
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
const rows = new Map<number, { name: HTMLElement; bar: HTMLProgressElement; status: HTMLElement }>();

// Events can arrive before `add` returns, so either side may create the row.
function row(id: number) {
  let found = rows.get(id);
  if (!found) {
    const item = document.createElement("li");
    found = { name: document.createElement("div"), bar: document.createElement("progress"), status: document.createElement("div") };
    item.append(found.name, found.bar, found.status);
    list.prepend(item);
    rows.set(id, found);
    found.status.textContent = "Starting…";
  }
  return found;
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
  const { name, bar, status } = row(payload.id);
  if (payload.type === "started") {
    name.textContent = payload.name;
    bar.setAttribute("aria-label", payload.name);
  } else if (payload.type === "progress") {
    const { downloaded, total, speed } = payload;
    if (total) {
      bar.max = total;
      bar.value = downloaded;
      status.textContent = `${Math.floor((downloaded / total) * 100)}% — ${size(downloaded)} of ${size(total)}`;
      if (downloaded < total) {
        status.textContent += speed ? ` — ${size(speed)}/s — ${timeLeft((total - downloaded) / speed)} left` : " — stalled";
      }
    } else {
      status.textContent = `${size(downloaded)} downloaded — ${size(speed)}/s`;
    }
  } else if (payload.type === "finished") {
    bar.max = bar.value = 1;
    status.textContent = `Saved to ${payload.path}`;
    if (!payload.marked) {
      status.textContent += ". Your computer won't warn before opening it: it couldn't be marked as from the internet.";
    }
    announce.textContent = status.textContent;
    status.after(checksumForm(name.textContent ?? "", payload.path));
  } else {
    bar.remove();
    status.className = "failed";
    status.textContent = `Failed: ${payload.message}`;
    announce.textContent = `${name.textContent}: ${status.textContent}`;
  }
});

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
