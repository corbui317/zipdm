// A thin layer over the engine: send the link, show what comes back.

type Download = { id: number } & (
  | { type: "started"; name: string; total: number | null }
  | { type: "progress"; downloaded: number; total: number | null; speed: number }
  | { type: "finished"; path: string }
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
    const { name } = row(await __TAURI__.core.invoke<number>("add", { link, streams: streams.valueAsNumber }));
    name.textContent ||= link;
    input.value = "";
  } catch (refused) {
    error.textContent = String(refused);
  }
});
