import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";

interface Video {
  id: string;
  title: string;
  channel: string;
  channelId: string | null;
  duration: number | null;
  viewCount: number | null;
  published: number | null;
  thumbnail: string;
}
interface Subscription { channelId: string; title: string }
interface Settings { ytdlpPath: string; mpvPath: string; maxRes: string; extraMpvFlags: string[] }
interface Data {
  subscriptions: Subscription[];
  history: { video: Video; watchedAt: number }[];
  bookmarks: Video[];
  settings: Settings;
}
interface Feed { videos: Video[]; errors: string[]; fallbackCount: number }
interface ToolStatus { ok: boolean; detail: string }
interface Health { ytdlp: ToolStatus; mpv: ToolStatus; deno: ToolStatus }

type View = "home" | "search" | "history" | "bookmarks" | "subscriptions" | "settings";

const PAGE = 48; // cards added per step, keeps the DOM (and RAM) small

const $ = <T extends HTMLElement = HTMLElement>(id: string) => document.getElementById(id) as T;

let data: Data;
let view: View = "home";
let shown = PAGE;
let feed: Feed | null = null;
let feedLoading = false;
let feedGeneration = 0;
let results: Video[] = [];
let query = "";
let searching = false;
let searchError = "";
let searchSeq = 0;

function el<K extends keyof HTMLElementTagNameMap>(tag: K, className = "", text = ""): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text) node.textContent = text; // never innerHTML: titles are untrusted
  return node;
}

let toastTimer = 0;
function toast(message: string, ms = 4000) {
  const box = $("toast");
  box.textContent = message;
  box.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => (box.hidden = true), ms);
}

/** Run an action and show any backend error. */
async function attempt(action: () => Promise<unknown>) {
  try {
    await action();
  } catch (e) {
    toast(String(e), 8000);
  }
}

async function reload() {
  data = await invoke<Data>("get_state");
}

// ---------- formatting ----------

function duration(total: number) {
  const s = Math.floor(total);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const pad = (n: number) => String(n).padStart(2, "0");
  return h ? `${h}:${pad(m)}:${pad(s % 60)}` : `${m}:${pad(s % 60)}`;
}

const compact = new Intl.NumberFormat("en", { notation: "compact" });
const relative = new Intl.RelativeTimeFormat("en", { numeric: "auto" });

function ago(unix: number) {
  const seconds = unix - Date.now() / 1000;
  const units: [Intl.RelativeTimeFormatUnit, number][] = [
    ["year", 31536000], ["month", 2592000], ["week", 604800],
    ["day", 86400], ["hour", 3600], ["minute", 60],
  ];
  for (const [unit, size] of units) {
    if (Math.abs(seconds) >= size) return relative.format(Math.round(seconds / size), unit);
  }
  return "just now";
}

// ---------- video actions ----------

const recentlyLaunched = new Set<string>();

function play(video: Video, audioOnly = false) {
  const key = `${video.id}:${audioOnly}`;
  if (recentlyLaunched.has(key)) return; // a double-click must not open two players
  recentlyLaunched.add(key);
  setTimeout(() => recentlyLaunched.delete(key), 1500);
  toast(audioOnly ? "Starting audio…" : "Opening mpv…");
  void attempt(async () => {
    await invoke("play", { video, audioOnly });
    await reload();
    if (view === "history") render();
  });
}

function openMenu(video: Video, x: number, y: number) {
  const menu = $("menu");
  const items: [string, () => unknown][] = [
    ["Play", () => play(video)],
    ["Audio only", () => play(video, true)],
    ["Copy URL", () => attempt(async () => {
      await writeText(`https://www.youtube.com/watch?v=${video.id}`);
      toast("URL copied");
    })],
    [data.bookmarks.some((b) => b.id === video.id) ? "Remove bookmark" : "Bookmark", () => attempt(async () => {
      const added = await invoke<boolean>("toggle_bookmark", { video });
      await reload();
      toast(added ? "Bookmarked" : "Bookmark removed");
      if (view === "bookmarks") render();
    })],
  ];
  const channelId = video.channelId;
  if (channelId && !data.subscriptions.some((s) => s.channelId === channelId)) {
    items.push(["Subscribe to channel", () => subscribe(channelId)]);
  }
  if (view === "history") {
    items.push(["Remove from history", () => attempt(async () => {
      await invoke("remove_history", { id: video.id });
      await reload();
      render();
    })]);
  }

  menu.replaceChildren(...items.map(([label, run]) => {
    const button = el("button", "", label);
    button.setAttribute("role", "menuitem");
    button.onclick = () => { menu.hidden = true; void run(); };
    return button;
  }));
  menu.hidden = false;
  menu.style.left = `${Math.max(8, Math.min(x, innerWidth - menu.offsetWidth - 8))}px`;
  menu.style.top = `${Math.max(8, Math.min(y, innerHeight - menu.offsetHeight - 8))}px`;
  menu.querySelector("button")?.focus();
}

function card(video: Video) {
  const root = el("article", "card");

  const playButton = el("button", "thumb");
  playButton.title = `Play: ${video.title}`;
  const img = el("img");
  img.loading = "lazy";
  img.decoding = "async";
  img.alt = "";
  img.width = 320;
  img.height = 180;
  img.onerror = () => img.remove(); // no broken-image icon when offline
  img.src = video.thumbnail;
  playButton.append(img);
  if (video.duration) playButton.append(el("span", "badge", duration(video.duration)));

  const info = el("div", "info");
  const text = el("div");
  const meta = [
    video.viewCount != null ? `${compact.format(video.viewCount)} views` : "",
    video.published ? ago(video.published) : "",
  ].filter(Boolean).join(" · ");
  text.append(el("h3", "", video.title), el("p", "", video.channel), el("p", "", meta));
  const more = el("button", "dots", "⋮");
  more.setAttribute("aria-label", "More actions");
  more.onclick = (e) => {
    e.stopPropagation();
    const r = more.getBoundingClientRect();
    openMenu(video, r.left, r.bottom);
  };
  info.append(text, more);
  root.append(playButton, info);

  playButton.onclick = () => play(video);
  text.onclick = () => play(video);
  root.oncontextmenu = (e) => {
    e.preventDefault();
    openMenu(video, e.clientX, e.clientY);
  };
  return root;
}

// ---------- views ----------

function current(): { title: string; videos: Video[]; status: string } {
  switch (view) {
    case "search":
      return {
        title: `Results for “${query}”`,
        videos: results,
        status: searching ? "Searching…" : searchError || (results.length ? "" : "No results."),
      };
    case "history":
      return {
        title: "Watch history",
        videos: data.history.map((h) => h.video),
        status: data.history.length ? "" : "Videos you play show up here.",
      };
    case "bookmarks":
      return {
        title: "Bookmarks",
        videos: data.bookmarks,
        status: data.bookmarks.length ? "" : "Right-click a video to bookmark it.",
      };
    default: {
      let status = "";
      if (!data.subscriptions.length) status = "Add channels under Subscriptions to fill your feed.";
      else if (feedLoading) status = "Loading feed…";
      else if (feed) {
        const notes = [];
        if (feed.fallbackCount) notes.push(`RSS unavailable for ${feed.fallbackCount} channel(s); used yt-dlp (dates are approximate).`);
        if (feed.errors.length) notes.push(`Failed: ${feed.errors.join("; ")}`);
        status = notes.join(" ");
      }
      return { title: "Latest from subscriptions", videos: feed?.videos ?? [], status };
    }
  }
}

function render() {
  const listing = view !== "subscriptions" && view !== "settings";
  $("videos").hidden = !listing;
  $("subscriptions").hidden = view !== "subscriptions";
  $("settings").hidden = view !== "settings";
  $("refresh").hidden = view !== "home";
  $<HTMLButtonElement>("refresh").disabled = feedLoading;
  $("clear-history").hidden = view !== "history" || !data.history.length;
  document.querySelectorAll<HTMLButtonElement>("nav button").forEach((b) =>
    b.classList.toggle("active", b.dataset.view === view));

  if (listing) {
    const { title, videos, status } = current();
    $("title").textContent = title;
    $("status").textContent = status;
    $("grid").replaceChildren(...videos.slice(0, shown).map(card));
    $("more").hidden = videos.length <= shown;
  } else {
    $("title").textContent = view === "settings" ? "Settings" : "Subscriptions";
    $("status").textContent = "";
    $("grid").replaceChildren(); // release thumbnails while off-screen
    if (view === "subscriptions") renderSubscriptions();
  }
}

function show(next: View) {
  view = next;
  shown = PAGE;
  $("menu").hidden = true;
  render();
  scrollTo(0, 0);
  if (next === "home" && !feed && !feedLoading) void loadFeed();
}

async function loadFeed() {
  const generation = ++feedGeneration;
  if (!data.subscriptions.length) {
    feed = null;
    feedLoading = false;
    render();
    return;
  }
  feedLoading = true;
  render();
  try {
    const next = await invoke<Feed>("fetch_feed");
    if (generation === feedGeneration) feed = next;
  } catch (e) {
    toast(String(e), 8000);
  }
  if (generation !== feedGeneration) return; // a newer refresh replaced this one
  feedLoading = false;
  if (view === "home") render();
  else $<HTMLButtonElement>("refresh").disabled = false;
}

async function search(text: string) {
  const seq = ++searchSeq;
  query = text;
  results = [];
  searchError = "";
  searching = true;
  show("search");
  try {
    const found = await invoke<Video[]>("search", { query: text });
    if (seq !== searchSeq) return;
    results = found;
  } catch (e) {
    if (seq !== searchSeq) return;
    searchError = String(e);
  }
  searching = false;
  if (view === "search") render();
}

// ---------- subscriptions ----------

async function subscribe(input: string) {
  await attempt(async () => {
    const sub = await invoke<Subscription>("add_subscription", { input });
    await reload();
    feed = null;
    feedGeneration++;
    feedLoading = false;
    toast(`Subscribed to ${sub.title}`);
    $<HTMLInputElement>("sub-input").value = "";
    if (view === "subscriptions") renderSubscriptions();
    if (view === "home") void loadFeed();
  });
}

function renderSubscriptions() {
  $("sub-list").replaceChildren(...data.subscriptions.map((sub) => {
    const item = el("li");
    const names = el("div");
    names.append(el("strong", "", sub.title), el("small", "", sub.channelId));
    const remove = el("button", "", "Remove");
    remove.onclick = () => attempt(async () => {
      await invoke("remove_subscription", { channelId: sub.channelId });
      await reload();
      feed = null;
      feedGeneration++;
      feedLoading = false;
      renderSubscriptions();
    });
    item.append(names, remove);
    return item;
  }));
}

// ---------- health & settings ----------

const HELP = {
  ytdlp: "Install yt-dlp (needed for search and playback). Windows: winget install yt-dlp.yt-dlp · macOS: brew install yt-dlp · Linux: pipx install \"yt-dlp[default]\"",
  mpv: "Install mpv (needed for playback). Windows: see mpv.io/installation · macOS: brew install mpv · Linux: sudo apt install mpv",
  deno: "Install Deno (yt-dlp needs a JavaScript runtime for YouTube). Windows: winget install DenoLand.Deno · macOS: brew install deno · Linux: see docs.deno.com",
};

async function checkHealth() {
  $("health").replaceChildren(el("li", "", "Checking…"));
  await attempt(async () => {
    const health = await invoke<Health>("health");
    const entries = [["yt-dlp", "ytdlp"], ["mpv", "mpv"], ["deno", "deno"]] as const;
    $("health").replaceChildren(...entries.map(([name, key]) => {
      const status = health[key];
      const item = el("li", status.ok ? "ok" : "bad");
      item.append(el("strong", "", `${status.ok ? "✓" : "✗"} ${name}`), el("small", "", status.detail));
      return item;
    }));
    const missing = entries.filter(([, key]) => !health[key].ok);
    const banner = $("setup");
    banner.hidden = !missing.length;
    banner.replaceChildren(
      el("strong", "", "Setup needed"),
      ...missing.map(([, key]) => el("p", "", HELP[key])),
      el("p", "", "Then restart the app, or set custom paths under Settings."),
    );
  });
}

function fillSettings(s: Settings) {
  $<HTMLSelectElement>("max-res").value = s.maxRes;
  $<HTMLTextAreaElement>("mpv-flags").value = s.extraMpvFlags.join("\n");
  $<HTMLInputElement>("ytdlp-path").value = s.ytdlpPath;
  $<HTMLInputElement>("mpv-path").value = s.mpvPath;
}

// ---------- wiring ----------

$("search-form").onsubmit = (e) => {
  e.preventDefault();
  const text = $<HTMLInputElement>("search-input").value.trim();
  if (text) void search(text);
};
document.querySelectorAll<HTMLButtonElement>("nav button").forEach((b) =>
  (b.onclick = () => show(b.dataset.view as View)));
$("refresh").onclick = () => void loadFeed();
$("more").onclick = () => {
  const from = shown;
  shown += PAGE;
  $("grid").append(...current().videos.slice(from, shown).map(card));
  $("more").hidden = current().videos.length <= shown;
};
$("clear-history").onclick = () => attempt(async () => {
  await invoke("remove_history", { id: null });
  await reload();
  render();
});
$("sub-form").onsubmit = async (e) => {
  e.preventDefault();
  const button = $("sub-form").querySelector("button")!;
  button.disabled = true;
  await subscribe($<HTMLInputElement>("sub-input").value);
  button.disabled = false;
};
$("settings-form").onsubmit = (e) => {
  e.preventDefault();
  void attempt(async () => {
    const settings: Settings = {
      maxRes: $<HTMLSelectElement>("max-res").value,
      extraMpvFlags: $<HTMLTextAreaElement>("mpv-flags").value.split("\n"),
      ytdlpPath: $<HTMLInputElement>("ytdlp-path").value,
      mpvPath: $<HTMLInputElement>("mpv-path").value,
    };
    data.settings = await invoke<Settings>("save_settings", { settings });
    fillSettings(data.settings);
    toast("Settings saved");
    await checkHealth();
  });
};
$("recheck").onclick = () => void checkHealth();
$("update").onclick = async () => {
  const button = $<HTMLButtonElement>("update");
  const output = $("update-output");
  button.disabled = true;
  output.hidden = false;
  output.textContent = "Running yt-dlp -U …";
  try {
    const result = await invoke<{ success: boolean; output: string }>("update_ytdlp");
    output.textContent = result.output || (result.success ? "Done." : "Update failed.");
    if (!result.success) output.textContent += "\n\nIf yt-dlp came from pip, pipx, brew or apt, update it with that tool instead.";
    await checkHealth();
  } catch (e) {
    output.textContent = String(e);
  }
  button.disabled = false;
};

addEventListener("click", (e) => {
  if (!$("menu").contains(e.target as Node)) $("menu").hidden = true;
});
// Suppress the webview's own Back/Reload menu, but keep cut/copy/paste in text fields.
addEventListener("contextmenu", (e) => {
  if (!(e.target as HTMLElement).matches("input, textarea")) e.preventDefault();
});
addEventListener("scroll", () => ($("menu").hidden = true), { passive: true });
addEventListener("keydown", (e) => {
  if (e.key === "Escape") $("menu").hidden = true;
  const typing = (e.target as HTMLElement).matches("input, textarea, select");
  if (e.key === "/" && !typing && !e.ctrlKey && !e.metaKey && !e.altKey) {
    e.preventDefault();
    $("search-input").focus();
  }
});

async function start() {
  await listen<{ title: string; message: string }>("playback-failed", ({ payload }) => {
    const reason = payload.message.split("\n").slice(-3).join(" ");
    toast(`Could not play “${payload.title}”. Try updating yt-dlp. ${reason}`, 12000);
  });
  await reload();
  fillSettings(data.settings);
  show("home");
  void checkHealth();
}

void attempt(start);
