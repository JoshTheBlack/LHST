// The only script this app has of its own. Pages are complete without it, apart from the layout editor.
"use strict";

// ---- Dates the way each visitor writes them ----

// A date without a time is the same day everywhere, so it is built from its parts and never shifts.
// One with a time is a moment, shown in the visitor's own time zone.
function local(el) {
  const v = el.getAttribute("datetime") || "";
  const day = { year: "numeric", month: "short", day: "numeric" };
  if (el.dataset.local === "short") delete day.year;
  const [y, m, d] = v.slice(0, 10).split("-").map(Number);
  if (!y || !m || !d) return;
  el.textContent = v.length > 10
    ? new Date(v).toLocaleString(undefined, { ...day, hour: "numeric", minute: "2-digit", timeZoneName: "short" })
    : new Date(y, m - 1, d).toLocaleDateString(undefined, day);
}
function localise(root) {
  for (const el of root.querySelectorAll("time[data-local]")) local(el);
}
localise(document);

// ---- Menus close the way people expect ----

const openMenu = () => document.querySelector(".menu[open]");
document.addEventListener("click", (e) => {
  const menu = openMenu();
  if (menu && !menu.contains(e.target)) menu.open = false;
});
document.addEventListener("keydown", (e) => {
  const menu = e.key === "Escape" && openMenu();
  if (!menu) return;
  // Otherwise the keyboard's place would be inside something that is no longer visible.
  if (menu.contains(document.activeElement)) menu.querySelector("summary").focus();
  menu.open = false;
});

// ---- Browse opens at whatever airs next ----

// Not when going back or following a link to part of the page, where the browser already knows the place.
const arrived = performance.getEntriesByType("navigation")[0];
const next = document.getElementById("next");
if (next && !location.hash && !new URLSearchParams(location.search).get("q") && !(arrived && arrived.type === "back_forward")) {
  next.scrollIntoView({ block: "center" });
}

// ---- The strip with the years and views ----

const strip = document.querySelector(".ways.on-page");
const tabs = document.querySelector(".browse .views");
if (strip && tabs) {
  strip.classList.add("waiting");
  // Out of sight means behind the menu as well, which is what the margin is for.
  new IntersectionObserver(([e]) => strip.classList.toggle("waiting", e.isIntersecting || e.boundingClientRect.top > 0), { rootMargin: "-60px 0px 0px" }).observe(tabs);
}
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && document.activeElement.closest(".way")) document.activeElement.blur();
});

const gently = matchMedia("(prefers-reduced-motion: reduce)").matches ? "auto" : "smooth";

// A list scrolls inside its own box, so going to the top means both.
for (const a of document.querySelectorAll('.jump a[href="#top"]')) {
  a.addEventListener("click", () => document.querySelectorAll(".sheet").forEach((s) => s.scrollTo({ top: 0, behavior: gently })));
}

// While filtering, the first title of a month may be hidden, so this goes to the first that isn't.
for (const a of document.querySelectorAll(".jump a[data-month]")) {
  a.addEventListener("click", (e) => {
    const row = document.querySelector(`tr[data-month="${a.dataset.month}"]:not(.unmatched) .first`);
    if (!row) return;
    e.preventDefault();
    const sheet = row.closest(".sheet");
    if (sheet.getBoundingClientRect().top < 60 || sheet.getBoundingClientRect().bottom > innerHeight) sheet.scrollIntoView({ behavior: gently });
    const head = sheet.querySelector("thead").offsetHeight;
    sheet.scrollTo({ top: sheet.scrollTop + row.getBoundingClientRect().top - sheet.getBoundingClientRect().top - head, behavior: gently });
    // The last months can't be brought to the top of the list, so the row is pointed out as well.
    for (const r of document.querySelectorAll("tr.fresh")) r.classList.remove("fresh");
    void row.offsetWidth;
    row.closest("tr").classList.add("fresh");
  });
}

// ---- Getting around the timeline ----

const timelines = [...document.querySelectorAll("#titles .timeline")].map((el) => {
  const svg = el.querySelector("svg");
  const of = (n, k) => Number(n.getAttribute(k));
  return {
    el,
    svg,
    width: of(svg, "width"),
    months: [...el.querySelectorAll(".months > span")].map((m) => ({ el: m, width: Number(m.className.slice(1)) * 5, from: m.dataset.from, name: m.textContent })),
    marks: [...svg.querySelectorAll("line")].map((l) => ({ el: l, x: of(l, "x1") })),
    bars: [...svg.querySelectorAll("a")].map((a) => {
      const bar = a.querySelector(".bar");
      const x = of(bar, "x");
      return { a, bar, x, width: of(bar, "width"), text: a.querySelector("text"), rest: [...a.querySelectorAll("image, text")].map((n) => ({ el: n, by: of(n, "x") - x })) };
    }),
  };
});
if (timelines.length) {
  const LANE = 38; // The height of a row, as drawn by the server.
  const buttons = document.querySelector(".jump .zoom");
  let zoom = 1;
  // Zoomed out all the way, the whole timeline fits.
  const least = () => Math.min(1, ...timelines.map((t) => t.el.clientWidth / t.width));
  const MOST = 6;

  // `at` is the place in the window that should stay put, and otherwise the middle does.
  const apply = (to, at) => {
    to = Math.min(MOST, Math.max(least(), to));
    for (const t of timelines) {
      const box = t.el.getBoundingClientRect();
      const beside = at === undefined ? box.width / 2 : at - box.left;
      const day = (t.el.scrollLeft + beside) / zoom;
      for (const m of t.months) {
        const w = m.width * to;
        m.el.style.width = `${w}px`;
        m.el.firstElementChild.textContent = w > 118 ? m.name : w > 42 ? m.name.slice(0, 3) : m.name[0];
      }
      for (const l of t.marks) for (const k of ["x1", "x2"]) l.el.setAttribute(k, l.x * to);
      let end = t.width * to;
      for (const b of t.bars) {
        b.bar.setAttribute("x", b.x * to);
        b.bar.setAttribute("width", b.width * to);
        // Pictures and words keep their size, and their distance from the start of the bar.
        for (const r of b.rest) {
          r.el.setAttribute("x", b.x * to + r.by);
          if (r.el === b.text) end = Math.max(end, b.x * to + r.by + b.text.getComputedTextLength() + 16);
        }
      }
      t.svg.setAttribute("width", end);
      // These only told the browser where to open.
      const spacers = t.el.querySelector(".spacers");
      if (spacers) spacers.remove();
      t.el.scrollLeft = day * to - beside;
    }
    zoom = to;
    buttons.querySelector("[data-zoom=out]").disabled = zoom <= least() + 0.001;
    buttons.querySelector("[data-zoom=in]").disabled = zoom >= MOST;
    try {
      localStorage.setItem("zoom", zoom);
    } catch {
      // Remembering it is only a convenience, and some browsers don't allow it.
    }
  };

  const go = (where, behavior) => {
    for (const t of timelines) {
      const now = t.marks.find((l) => l.el.classList.contains("now"));
      const month = t.months.findIndex((m) => m.from === where);
      if (where === "now" ? !now : month < 0) continue;
      const x = where === "now" ? now.x : t.months.slice(0, month).reduce((n, m) => n + m.width, 0);
      const rows = t.bars.filter((b) => !b.a.classList.contains("unmatched"));
      // Today shows what is still running, and a quarter what starts in it.
      const row = rows.findIndex((b) => (where === "now" ? b.x + b.width >= x : b.x >= x));
      t.el.scrollTo({ left: x * zoom - (where === "now" ? t.el.clientWidth / 3 : 8), top: (row < 0 ? rows.length : row) * LANE, behavior });
    }
  };

  buttons.hidden = false;
  buttons.addEventListener("click", (e) => e.target.dataset.zoom && apply(e.target.dataset.zoom === "in" ? zoom * 1.5 : zoom / 1.5));
  for (const a of document.querySelectorAll(".jump a[data-go]")) {
    a.addEventListener("click", (e) => {
      e.preventDefault();
      go(a.dataset.go, gently);
    });
  }
  for (const t of timelines) {
    // Pinching on a trackpad arrives as scrolling with Ctrl held too.
    t.el.addEventListener("wheel", (e) => {
      if (!e.ctrlKey) return;
      e.preventDefault();
      apply(zoom * Math.exp(-e.deltaY * (e.deltaMode ? 0.05 : 0.0025)), e.clientX);
    }, { passive: false });
  }
  let before = 1;
  try {
    before = Number(localStorage.getItem("zoom")) || 1;
  } catch {
    // Starts at the usual size.
  }
  if (Math.abs(before - 1) > 0.01) {
    apply(before);
    go("now", "auto");
  }
}

// A link to a folded group opens it, or there would be nothing to see on arrival.
for (const a of document.querySelectorAll(".jump a")) {
  const group = document.getElementById(a.hash.slice(1));
  if (group) a.addEventListener("click", () => (group.open = true));
}

// ---- A title's details, when it is pointed at ----

if (HTMLElement.prototype.showPopover) {
  const box = Object.assign(document.createElement("div"), { id: "details", popover: "manual" });
  box.setAttribute("role", "tooltip");
  document.body.append(box);
  const seen = new Map();
  let on = null;
  let timer = 0;

  const close = () => {
    clearTimeout(timer);
    if (on) on.removeAttribute("aria-describedby");
    on = null;
    if (box.matches(":popover-open")) box.hidePopover();
  };
  const open = async (a, x) => {
    close();
    on = a;
    const from = a.dataset.details;
    if (!seen.has(from)) {
      const r = await fetch(from).catch(() => null);
      // Someone signed out in the meantime gets the sign-in page instead, which doesn't belong here.
      if (!r || !r.ok || r.redirected) return;
      seen.set(from, await r.text());
    }
    // The pointer may have moved on while this was loading.
    if (on !== a || !a.isConnected) return;
    box.replaceChildren(...new DOMParser().parseFromString(seen.get(from), "text/html").body.childNodes);
    localise(box);
    box.showPopover();
    a.setAttribute("aria-describedby", "details");
    const at = a.getBoundingClientRect();
    const fit = (v, room) => Math.max(8, Math.min(v, room - 8)) + "px";
    const wide = box.offsetWidth;
    const below = at.bottom + 6 + box.offsetHeight <= innerHeight - 8;
    const above = at.top - 6 - box.offsetHeight >= 8;
    let left = x === undefined ? at.left : x;
    // With no room above or below, it goes to one side of the pointer, so that it doesn't end up under it.
    if (!below && !above) left = left + 24 + wide <= innerWidth - 8 ? left + 24 : left - 24 - wide;
    box.style.left = fit(left, innerWidth - wide);
    box.style.top = fit(below ? at.bottom + 6 : at.top - 6 - box.offsetHeight, innerHeight - box.offsetHeight);
  };
  const soon = (what, wait) => {
    clearTimeout(timer);
    timer = setTimeout(what, wait);
  };

  // Not for touch, where a tap opens the title itself.
  document.addEventListener("pointerover", (e) => {
    if (e.pointerType !== "mouse") return;
    const a = e.target.closest("[data-details]");
    // Moving onto the details keeps them open, so they can be read and scrolled.
    if ((a && a === on) || box.contains(e.target)) clearTimeout(timer);
    else if (a) soon(() => open(a, e.clientX), 350);
    else soon(close, 200);
  });
  document.documentElement.addEventListener("pointerleave", close);
  document.addEventListener("focusin", (e) => {
    const a = e.target.closest("[data-details]");
    if (a && a.matches(":focus-visible")) soon(() => open(a), 350);
  });
  document.addEventListener("focusout", (e) => e.target.closest("[data-details]") && close());
  document.addEventListener("keydown", (e) => e.key === "Escape" && close());
  document.addEventListener("scroll", (e) => e.target !== box && close(), true);
}

// ---- Arranging things ----

const picker = document.getElementById("picker");
let addAfter = null;

function changed(from) {
  const form = from.closest("form");
  if (form) form.dispatchEvent(new Event("change", { bubbles: true }));
}

for (const list of document.querySelectorAll("[data-drag]")) {
  if (window.Sortable) Sortable.create(list, { handle: ".grip", draggable: ".item", animation: 160, ghostClass: "ghost", onEnd: () => changed(list) });
  if (list.hasAttribute("data-adds")) {
    // Every row has a + below it. This one is for adding above the first.
    const top = document.createElement("li");
    top.className = "top-add";
    const b = document.createElement("button");
    b.type = "button";
    b.className = "between";
    b.dataset.add = "";
    b.title = "Add something here";
    b.setAttribute("aria-label", "Add something at the top");
    b.append(Object.assign(document.createElement("span"), { textContent: "+" }));
    top.append(b);
    list.prepend(top);
  }
}

function onPage() {
  return new Set([...document.querySelectorAll(".editor input[name=piece], .editor input[name=field]")].map((i) => i.value));
}

// A field can be in one place only, so those already used can't be chosen again.
function openPicker(after) {
  addAfter = after;
  const used = onPage();
  for (const b of picker.querySelectorAll("[data-pick]")) {
    const held = b.querySelector("template").content.querySelector("input[name=piece], input[name=field]").value;
    b.disabled = used.has(held) && held !== "@heading" && held !== "@line";
  }
  const find = picker.querySelector("[data-find]");
  find.value = "";
  filterPicker("");
  picker.showModal();
}

function filterPicker(words) {
  const want = words.trim().toLowerCase();
  for (const section of picker.querySelectorAll("section")) {
    let any = false;
    for (const b of section.querySelectorAll("[data-pick]")) {
      b.hidden = !b.dataset.pick.toLowerCase().includes(want);
      any = any || !b.hidden;
    }
    section.hidden = !any;
  }
}

function make(template) {
  return template.content.firstElementChild.cloneNode(true);
}

document.addEventListener("click", (e) => {
  const b = e.target.closest("button");
  if (!b) return;
  const item = b.closest(".item");
  if ("up" in b.dataset || "down" in b.dataset) {
    const other = "up" in b.dataset ? item.previousElementSibling : item.nextElementSibling;
    if (other && other.classList.contains("item")) {
      "up" in b.dataset ? other.before(item) : other.after(item);
      b.focus();
      changed(item);
    }
  } else if ("remove" in b.dataset) {
    const home = item.parentElement;
    item.remove();
    changed(home);
  } else if ("add" in b.dataset) {
    openPicker(b.closest("li"));
  } else if ("pick" in b.dataset) {
    const row = make(b.querySelector("template"));
    addAfter.after(row);
    picker.close();
    row.classList.add("fresh");
    (row.querySelector("input[name=text]") || row.querySelector("button")).focus();
    changed(row);
  } else if ("close" in b.dataset) {
    picker.close();
  } else if ("new" in b.dataset) {
    const kind = b.dataset.new;
    const form = b.closest("form");
    const choice = form.querySelector(`[data-choice="${kind}"]`);
    const from = [...form.querySelectorAll(`template[data-for="${kind}"]`)].find((t) => !choice || t.dataset.name === choice.value);
    const into = form.querySelector(`[data-into="${kind}"]`) || form.querySelector("[data-drag]");
    if (from) {
      const row = make(from);
      into.append(row);
      const first = row.querySelector("input:not([type=hidden]), select");
      if (first) first.focus();
      changed(row);
    }
  }
});

if (picker) {
  picker.querySelector("[data-find]").addEventListener("input", (e) => filterPicker(e.target.value));
  // Clicking outside the window closes it, as people expect.
  picker.addEventListener("click", (e) => e.target === picker && picker.close());
}

// ---- Showing what an arrangement will look like ----

const editor = document.querySelector("form[data-preview]");
if (editor) {
  const box = document.getElementById("preview");
  let waiting = 0;
  let latest = 0;
  const show = async () => {
    const mine = ++latest;
    const r = await fetch(editor.dataset.preview, { method: "POST", body: new URLSearchParams(new FormData(editor)) }).catch(() => null);
    // An earlier, slower answer must not replace a newer one.
    if (mine !== latest) return;
    if (!r) return (box.textContent = "The preview couldn't be loaded.");
    // Parsed as a separate document first, so anything unexpected in it stays inert.
    const page = new DOMParser().parseFromString(await r.text(), "text/html");
    box.replaceChildren(...page.body.childNodes);
    localise(box);
  };
  const kind = editor.querySelector("[data-kind]");
  const fit = () => kind && editor.classList.toggle("is-table", kind.value === "table");
  const soon = () => {
    fit();
    clearTimeout(waiting);
    waiting = setTimeout(show, 250);
  };
  editor.addEventListener("change", soon);
  editor.addEventListener("input", soon);
  // The preview is for looking at. Following a link in it would lose what hasn't been saved.
  box.addEventListener("click", (e) => e.target.closest("a") && e.preventDefault());
  fit();
  show();
}

// ---- Filtering Browse while typing ----

const find = document.querySelector(".find");
if (find) {
  const LANE = 38; // The height of a row on the timeline, as drawn by the server.
  const box = find.querySelector("input");
  const list = document.getElementById("titles");
  // Accents and punctuation don't count, so "margos" finds "Margo’s".
  const plain = (t) => t.normalize("NFD").replace(/[\u0300-\u036f'’‘]/g, "").toLowerCase().replace(/[^\p{L}\p{N}]+/gu, " ").trim();
  const items = [...list.querySelectorAll("[data-words]")].map((el) => ({ el, words: " " + plain(el.dataset.words), id: (el.closest("a") || el.querySelector("a")).getAttribute("href") }));
  const total = new Set(items.map((i) => i.id)).size;
  const groups = [...list.querySelectorAll(".group")].map((el, i) => ({ el, open: el.open, count: el.querySelector("summary small"), all: el.querySelector("summary small").textContent, jump: list.querySelector(`.jump a[href="#group-${i}"]`) }));
  const lines = [...list.querySelectorAll(".timeline")].map((el) => ({ el, svg: el.querySelector("svg"), height: el.querySelector("svg").getAttribute("height"), at: null }));
  const inside = (el) => el.querySelectorAll("[data-words]:not(.unmatched)").length;
  const links = document.querySelectorAll(".views a, .years a, .ways a, nav[aria-label=Years] a");
  let on = false;

  // Each word typed has to begin a word of the title. Matching anywhere would find "hbo" in "Neighborhood".
  const filter = () => {
    const wanted = plain(box.value).split(" ").filter(Boolean);
    const starting = wanted.length > 0 && !on;
    const ending = wanted.length === 0 && on;
    if (starting) {
      for (const g of groups) g.open = g.el.open;
      for (const l of lines) l.at = [l.el.scrollLeft, l.el.scrollTop];
    }
    on = wanted.length > 0;
    for (const i of items) i.el.classList.toggle("unmatched", !wanted.every((w) => i.words.includes(" " + w)));
    for (const g of groups) {
      const n = inside(g.el);
      g.el.classList.toggle("unmatched", on && !n);
      if (g.jump) g.jump.classList.toggle("unmatched", on && !n);
      g.count.textContent = on ? n : g.all;
      // A quarter that is over starts folded up, which would hide what was found in it.
      if (on) g.el.open = true;
      else if (ending) g.el.open = g.open;
    }
    for (const l of lines) {
      const bars = [...l.svg.querySelectorAll("a[data-words]")];
      const left = bars.filter((b) => !b.classList.contains("unmatched"));
      l.el.classList.toggle("unmatched", on && !left.length);
      // The rows that are left close up. These are attributes because the page's security policy refuses inline styles.
      for (const [row, b] of left.entries()) b.setAttribute("transform", `translate(0 ${(row - bars.indexOf(b)) * LANE})`);
      l.svg.setAttribute("height", on ? left.length * LANE + 8 : l.height);
      const spacers = l.el.querySelector(".spacers");
      if (spacers) spacers.classList.toggle("unmatched", on);
      if (on && left.length) l.el.scrollTo(Math.max(0, Math.min(...left.map((b) => +b.querySelector(".bar").getAttribute("x"))) - 40), 0);
      else if (ending && l.at) l.el.scrollTo(...l.at);
    }
    for (const a of list.querySelectorAll(".jump a[data-month]")) a.classList.toggle("unmatched", on && !list.querySelector(`tr[data-month="${a.dataset.month}"]:not(.unmatched)`));
    for (const p of list.querySelectorAll(".part")) p.classList.toggle("unmatched", on && !inside(p));
    const found = new Set(items.filter((i) => !i.el.classList.contains("unmatched")).map((i) => i.id)).size;
    find.querySelector("output").textContent = on ? `${found} of ${total}` : "";
    document.querySelector(".browse > .none").hidden = !on || found > 0;
    // In the address too, so it is still there after opening a title and coming back.
    const typed = on ? box.value.trim() : "";
    const keep = (address) => {
      const u = new URL(address, location.href);
      if (typed) u.searchParams.set("q", typed);
      else u.searchParams.delete("q");
      return u.href;
    };
    history.replaceState(history.state, "", keep(location.href));
    for (const a of links) a.href = keep(a.href);
    // The page gets shorter, and what is left has to be in sight rather than above it.
    if (on && list.getBoundingClientRect().top < 0) list.scrollIntoView({ block: "start", behavior: "instant" });
  };

  box.addEventListener("input", filter);
  box.addEventListener("keydown", (e) => {
    if (e.key !== "Escape" || !box.value) return;
    e.preventDefault();
    box.value = "";
    filter();
  });
  find.hidden = total === 0;
  box.value = new URLSearchParams(location.search).get("q") || "";
  if (box.value) filter();
}
