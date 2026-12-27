// A thin layer over the engine: send the link, show what comes back.

type Download = { id: number } & (
  | { type: "started"; name: string; total: number | null }
  | { type: "progress"; downloaded: number; total: number | null }
  | { type: "finished"; path: string }
  | { type: "failed"; message: string }
);

declare const __TAURI__: {
  core: { invoke<T>(command: string, args: object): Promise<T> };
  event: { listen<T>(event: string, handler: (e: { payload: T }) => void): Promise<unknown> };
};

const form = document.querySelector("form")!;
const input = document.querySelector("input")!;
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

await __TAURI__.event.listen<Download>("download", ({ payload }) => {
  const { name, bar, status } = row(payload.id);
  if (payload.type === "started") {
    name.textContent = payload.name;
    bar.setAttribute("aria-label", payload.name);
  } else if (payload.type === "progress") {
    const { downloaded, total } = payload;
    if (total) {
      bar.max = total;
      bar.value = downloaded;
      status.textContent = `${Math.floor((downloaded / total) * 100)}% — ${size(downloaded)} of ${size(total)}`;
    } else {
      status.textContent = `${size(downloaded)} downloaded`;
    }
  } else if (payload.type === "finished") {
    bar.max = bar.value = 1;
    status.textContent = `Saved to ${payload.path}`;
    announce.textContent = status.textContent;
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
    const { name } = row(await __TAURI__.core.invoke<number>("add", { link }));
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
