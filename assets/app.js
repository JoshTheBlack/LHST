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

// ---- Lists and timelines, which move about like a canvas ----

const jump = document.querySelector("#titles .jump");

// `anchor` is the part that stays in place when the size changes: 0 for the top left corner, 0.5 for the middle.
function canvas(el, anchor) {
  el.classList.add("canvas");

  // Dragging works from a title or a field too, because they fill most of the canvas. Touch already scrolls this way.
  let held = null;
  let dragged = false;
  el.addEventListener("pointerdown", (e) => {
    dragged = false;
    const box = el.getBoundingClientRect();
    const onScrollbar = e.clientX > box.left + el.clientLeft + el.clientWidth || e.clientY > box.top + el.clientTop + el.clientHeight;
    if (e.pointerType === "touch" || e.button !== 0 || onScrollbar || e.target.closest(".jump, .corner")) return;
    held = { x: e.clientX, y: e.clientY, left: el.scrollLeft, top: el.scrollTop };
  });
  el.addEventListener("pointermove", (e) => {
    if (!held) return;
    // The button was let go outside the window.
    if (!(e.buttons & 1)) return drop();
    const [x, y] = [e.clientX - held.x, e.clientY - held.y];
    if (!dragged && Math.hypot(x, y) < 5) return;
    if (!dragged) {
      dragged = true;
      el.setPointerCapture(e.pointerId);
      el.classList.add("held");
    }
    el.scrollTo({ left: held.left - x, top: held.top - y, behavior: "instant" });
  });
  const drop = () => {
    held = null;
    el.classList.remove("held");
  };
  el.addEventListener("pointerup", drop);
  el.addEventListener("pointercancel", drop);
  el.addEventListener("dragstart", (e) => e.preventDefault());
  // Letting go over a title would open it. The keyboard's clicks have no detail and always count.
  el.addEventListener("click", (e) => {
    if (dragged && e.detail) {
      e.preventDefault();
      e.stopPropagation();
    }
    dragged = false;
  }, true);

  // Twice on the background fills the screen, and twice again goes back. Escape does as well, which the browser sees to.
  if (!el.requestFullscreen) return;
  const place = () => [el.scrollLeft + size[0] * anchor, el.scrollTop + size[1] * anchor];
  let size = [el.clientWidth, el.clientHeight];
  let kept = null;
  const button = el.querySelector(".corner button");
  button.hidden = false;
  const toggle = () => {
    size = [el.clientWidth, el.clientHeight];
    // Kept from before, because near an edge the browser moves the canvas when its size changes.
    kept = place();
    const done = document.fullscreenElement === el ? document.exitFullscreen() : el.requestFullscreen();
    done.catch(() => (kept = null));
  };
  button.addEventListener("click", toggle);
  el.addEventListener("dblclick", (e) => e.target.closest("a, summary, .jump, .corner") || toggle());
  el.addEventListener("fullscreenchange", () => {
    const [x, y] = kept || place();
    // Only what is inside the canvas is shown on a full screen.
    const full = document.fullscreenElement === el;
    button.title = `${full ? "Leave full screen" : "Full screen"} (or double-click the background)`;
    button.setAttribute("aria-label", full ? "Leave full screen" : "Full screen");
    if (jump) (full ? el : document.getElementById("titles")).prepend(jump);
    kept = null;
    size = [el.clientWidth, el.clientHeight];
    el.scrollTo({ left: x - size[0] * anchor, top: y - size[1] * anchor, behavior: "instant" });
  });
}

const canvases = [...document.querySelectorAll("#titles .sheet, #titles .timeline")];
for (const el of canvases) canvas(el, el.matches(".timeline") ? 0.5 : 0);

// They end where the window does, so that the bar for scrolling sideways is always in sight. What is above them
// differs with the width, the views and the messages, so it is measured. A phone has too little room left for that.
if (canvases.length) {
  const fit = () => {
    const room = innerHeight - canvases[0].getBoundingClientRect().top - scrollY - 16;
    for (const el of canvases) if (document.fullscreenElement !== el) el.style.maxHeight = innerWidth > 900 ? `${Math.max(320, room)}px` : "";
  };
  fit();
  for (const e of ["resize", "load"]) addEventListener(e, fit);
  document.fonts.ready.then(fit);
}

// ---- Browse opens at whatever airs next ----

// Not when going back or following a link to part of the page, where the browser already knows the place.
const arrived = performance.getEntriesByType("navigation")[0];
const next = document.getElementById("next");
if (next && !location.hash && !new URLSearchParams(location.search).get("q") && !(arrived && arrived.type === "back_forward")) {
  const sheet = next.closest(".sheet");
  // Only the list moves, because the page would otherwise move as well.
  if (sheet) sheet.scrollTop += next.getBoundingClientRect().top - sheet.getBoundingClientRect().top - (sheet.clientHeight - next.offsetHeight) / 2;
  else next.scrollIntoView({ block: "center" });
}

// ---- The strip with the years and views ----

const strip = document.querySelector(".ways.on-page");
const tabs = document.querySelector(".browse .views");
const finder = document.querySelector(".find");
let away = false; // Whether the page's own list of views has gone behind the menu.
let finding = false; // Whether the filter is in use, which keeps it open.
const fold = () => {
  if (!finder) return;
  const folded = finder.classList.toggle("folded", away && !finding);
  if (folded && finder.querySelector("input") === document.activeElement) document.activeElement.blur();
};
if (tabs) {
  // Measured on every scroll. An observer only speaks up when an edge is crossed, and a slow scroll and a fast
  // one cross it at different places, which left the strip hidden for good after some of them.
  const look = () => {
    const at = tabs.getBoundingClientRect();
    const bar = parseFloat(getComputedStyle(document.documentElement).getPropertyValue("--bar")) || 0;
    away = (at.top + at.bottom) / 2 < bar;
    if (strip) strip.classList.toggle("waiting", !away);
    fold();
  };
  look();
  addEventListener("scroll", look, { passive: true });
  for (const e of ["resize", "load", "pageshow"]) addEventListener(e, look);
}
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && document.activeElement.closest(".way")) document.activeElement.blur();
});

// The link back to Browse goes to the place it was left at, where a new visit would start from the top.
const crumb = document.querySelector('.crumb a[href^="/?"]');
if (crumb && document.referrer && history.length > 1) {
  const from = new URL(document.referrer);
  const year = from.searchParams.get("t");
  const same = from.origin === location.origin && from.pathname === "/" && (!year || year === new URL(crumb.href).searchParams.get("t"));
  crumb.addEventListener("click", (e) => {
    if (!same || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    history.back();
  });
}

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
    const box = sheet.getBoundingClientRect();
    if (!document.fullscreenElement && (box.top < 60 || box.bottom > innerHeight)) sheet.scrollIntoView({ behavior: gently });
    const head = sheet.querySelector("thead").offsetHeight;
    sheet.scrollTo({ top: sheet.scrollTop + row.getBoundingClientRect().top - sheet.getBoundingClientRect().top - head, behavior: gently });
    // The last months can't be brought to the top of the list, so the row is pointed out as well.
    for (const r of document.querySelectorAll("tr.fresh")) r.classList.remove("fresh");
    void row.offsetWidth;
    row.closest("tr").classList.add("fresh");
  });
}

// ---- Getting around the timeline ----

const LANE = 38; // The height of a row, as drawn by the server.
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
  let zoom = 1;
  // Zoomed out all the way, the whole timeline fits.
  const least = () => Math.min(1, ...timelines.map((t) => t.el.clientWidth / t.width));
  const MOST = 6;

  // Measuring words makes the browser lay the page out again, so it is done once and not at every step.
  const long = (b) => (b.long ??= b.text.getComputedTextLength());
  document.fonts.ready.then(() => timelines.forEach((t) => t.bars.forEach((b) => (b.long = undefined))));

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
      // Weeks this close together would only be a haze.
      t.el.classList.toggle("far", to < 0.4);
      let end = t.width * to;
      for (const b of t.bars) {
        b.bar.setAttribute("x", b.x * to);
        b.bar.setAttribute("width", b.width * to);
        // Pictures and words keep their size, and their distance from the start of the bar.
        for (const r of b.rest) {
          r.el.setAttribute("x", b.x * to + r.by);
          if (r.el === b.text) end = Math.max(end, b.x * to + r.by + long(b) + 16);
        }
      }
      t.svg.setAttribute("width", end);
      // These only told the browser where to open.
      const spacers = t.el.querySelector(".spacers");
      if (spacers) spacers.remove();
      t.el.scrollLeft = day * to - beside;
    }
    zoom = to;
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
      // On a full screen the links lie over the canvas, and a quarter shouldn't start underneath them.
      const over = t.el.contains(jump) ? jump.getBoundingClientRect().right : 0;
      const room = over && over < t.el.clientWidth / 3 ? over + 12 : 8;
      t.el.scrollTo({ left: x * zoom - (where === "now" ? t.el.clientWidth / 3 : room), top: (row < 0 ? rows.length : row) * LANE, behavior });
    }
  };

  for (const a of document.querySelectorAll(".jump a[data-go]")) {
    a.addEventListener("click", (e) => {
      e.preventDefault();
      go(a.dataset.go, gently);
    });
  }
  // A wheel can send several steps before the next one is drawn, so they are added up and drawn together.
  let turned = 0;
  let place = 0;
  for (const { el } of timelines) {
    el.addEventListener("wheel", (e) => {
      // Sideways is still scrolling: Shift with a wheel, or two fingers on a trackpad.
      if (e.shiftKey || Math.abs(e.deltaX) > Math.abs(e.deltaY)) return;
      e.preventDefault();
      if (!turned) requestAnimationFrame(() => {
        apply(zoom * Math.exp(-turned), place);
        turned = 0;
      });
      turned += e.deltaY * (e.deltaMode ? 0.05 : 0.0025);
      place = e.clientX;
    }, { passive: false });

    el.addEventListener("keydown", (e) => {
      const by = { "+": 1.5, "=": 1.5, "-": 1 / 1.5 }[e.key];
      if (!by || e.ctrlKey || e.metaKey || e.altKey) return;
      e.preventDefault();
      apply(zoom * by);
    });

    // Two fingers zoom the canvas and not the page. One finger scrolls it, which the browser does.
    let apart = 0;
    const gap = ([a, b]) => Math.hypot(a.clientX - b.clientX, a.clientY - b.clientY);
    el.addEventListener("touchstart", (e) => (apart = e.touches.length === 2 ? gap(e.touches) : 0), { passive: true });
    el.addEventListener("touchmove", (e) => {
      if (e.touches.length !== 2 || !apart) return;
      e.preventDefault();
      const now = gap(e.touches);
      apply(zoom * (now / apart), (e.touches[0].clientX + e.touches[1].clientX) / 2);
      apart = now;
    }, { passive: false });

    // How far out it can go depends on the width.
    el.addEventListener("fullscreenchange", () => apply(zoom));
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
  if (!group) continue;
  a.addEventListener("click", (e) => {
    group.open = true;
    const sheet = group.closest(".sheet");
    if (!sheet) return;
    // Only the list moves here too.
    e.preventDefault();
    sheet.scrollTo({ top: sheet.scrollTop + group.getBoundingClientRect().top - sheet.getBoundingClientRect().top, behavior: gently });
  });
}

// ---- A title's details, and the whole of a text that was cut off, when pointed at ----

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
  // What there is to show for a place on the page: a title's details from anywhere in its cell, or a cell whose
  // text doesn't fit. One that fits is already saying everything it has.
  const about = (at) => {
    const a = at.closest("[data-details]");
    if (a) return a;
    const cell = at.closest(".sheet tbody th, .sheet td");
    if (!cell) return null;
    if (cell.tagName === "TH") return cell.querySelector("[data-details]");
    const text = cell.firstElementChild;
    return text && (text.scrollWidth > text.clientWidth || text.scrollHeight > text.clientHeight + 1) ? text : null;
  };
  const open = async (a, x) => {
    close();
    on = a;
    const from = a.dataset.details;
    if (from && !seen.has(from)) {
      const r = await fetch(from).catch(() => null);
      // Someone signed out in the meantime gets the sign-in page instead, which doesn't belong here.
      if (!r || !r.ok || r.redirected) return;
      seen.set(from, await r.text());
    }
    // The pointer may have moved on while this was loading.
    if (on !== a || !a.isConnected) return;
    box.replaceChildren(...(from ? new DOMParser().parseFromString(seen.get(from), "text/html").body : a.cloneNode(true)).childNodes);
    box.classList.toggle("whole", !from);
    localise(box);
    box.showPopover();
    // Screen readers have the whole text already, because it is only cut off to the eye.
    if (from) a.setAttribute("aria-describedby", "details");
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
    const a = about(e.target);
    // Moving onto the details keeps them open, so they can be read and scrolled.
    if ((a && a === on) || box.contains(e.target)) clearTimeout(timer);
    else if (a) soon(() => open(a, e.clientX), 350);
    else soon(close, 200);
  });
  // A click or a tap shows a cut-off text at once, and the next one elsewhere puts it away.
  document.addEventListener("click", (e) => {
    if (box.contains(e.target)) return;
    const a = !e.target.closest("a, button") && about(e.target);
    if (a && !a.dataset.details) {
      if (a !== on || !box.matches(":popover-open")) open(a, e.clientX);
    } else if (on && !on.dataset.details) close();
  });
  document.documentElement.addEventListener("pointerleave", close);
  document.addEventListener("fullscreenchange", close);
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
    // Someone signed out in the meantime gets the sign-in page instead.
    if (!r || r.redirected) return (box.textContent = "The preview couldn't be loaded.");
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

// ---- Large pictures ----

// Opening a large picture takes far more memory than the server has, and none is kept at more than
// this many pixels across, so the browser makes it smaller first. The server still checks what arrives.
// Artwork is shown larger than logos, and says so with data-across. A JPEG keeps photos within the server's limit.
const ACROSS = 1000;
const HEAVY = 2.5e6;
const shrinking = new Set();
async function shrink(input) {
  const file = input.files[0];
  const picture = await createImageBitmap(file);
  const artwork = input.dataset.across;
  const scale = Math.min(1, (artwork || ACROSS) / Math.max(picture.width, picture.height));
  if (scale === 1 && !(artwork && file.size > HEAVY)) return;
  const canvas = document.createElement("canvas");
  canvas.width = Math.max(1, Math.round(picture.width * scale));
  canvas.height = Math.max(1, Math.round(picture.height * scale));
  const pen = canvas.getContext("2d");
  pen.imageSmoothingQuality = "high";
  pen.drawImage(picture, 0, 0, canvas.width, canvas.height);
  picture.close();
  const made = await new Promise((done) => canvas.toBlob(done, artwork ? "image/jpeg" : "image/png", 0.9));
  // Another may have been chosen in the meantime.
  if (!made || input.files[0] !== file) return;
  const list = new DataTransfer();
  list.items.add(new File([made], "picture", { type: made.type }));
  input.files = list.files;
}
document.addEventListener("change", (e) => {
  if (e.target.type !== "file" || !e.target.files[0]) return;
  // One the browser can't open is sent as it is, and the server says what is wrong with it.
  const work = shrink(e.target).catch(() => {}).finally(() => shrinking.delete(work));
  shrinking.add(work);
});
document.addEventListener("submit", async (e) => {
  if (!shrinking.size) return;
  e.preventDefault();
  await Promise.all(shrinking);
  e.target.requestSubmit(e.submitter);
});

// ---- Uploading artwork ----

// The chosen file is shown in its own tile, and is let go again when another tile is picked.
for (const tile of document.querySelectorAll(".art.upload")) {
  const input = tile.querySelector("input");
  const form = input.form;
  const link = form.elements.cover_url;
  const clear = () => { tile.querySelector("img")?.remove(); };
  let before = null;
  input.addEventListener("change", () => {
    clear();
    const file = input.files[0];
    if (!file) {
      if (before) before.checked = true;
      return;
    }
    before = form.querySelector("[name=cover]:checked") || before;
    if (before) before.checked = false;
    link.value = "";
    const reader = new FileReader();
    reader.addEventListener("load", () => {
      if (!input.files[0]) return;
      clear();
      const img = new Image();
      img.alt = "";
      img.src = reader.result;
      tile.prepend(img);
    });
    reader.readAsDataURL(file);
  });
  const drop = () => { input.value = ""; clear(); };
  form.addEventListener("change", (e) => e.target.name === "cover" && drop());
  link.addEventListener("input", () => {
    if (!input.files[0] || !link.value) return;
    drop();
    if (before) before.checked = true;
  });
}

// ---- Copying ----

for (const b of document.querySelectorAll("button[data-copy]")) {
  // Browsers only allow it on secure pages. The text can be selected by hand either way.
  if (!navigator.clipboard) continue;
  b.hidden = false;
  b.addEventListener("click", () => navigator.clipboard.writeText(document.getElementById(b.dataset.copy).textContent).then(() => {
    const label = b.dataset.label ??= b.textContent;
    b.textContent = "Copied";
    setTimeout(() => { b.textContent = label; }, 2000);
  }, () => { b.hidden = true; }));
}

// ---- Trying out branding ----

const branding = document.getElementById("branding");
if (branding) {
  const problem = branding.querySelector("[data-problem]");
  let waiting = 0;
  let latest = 0;
  // The server decides what goes with the colors, so the page only swaps its stylesheet for another.
  const paint = async () => {
    const mine = ++latest;
    const at = "/admin/branding/theme.css?" + new URLSearchParams(["background", "accent", "highlight"].map((n) => [n, branding.elements[n].value]));
    const r = await fetch(at).catch(() => null);
    const said = r && !r.redirected && r.status === 400 ? await r.text() : r && r.ok && !r.redirected ? "" : "The preview couldn't be loaded.";
    if (mine !== latest) return;
    problem.textContent = said;
    problem.hidden = !said;
    if (said) return;
    // The present one stays until the new one is ready, or the page would flash.
    const [old] = document.querySelectorAll("link[data-theme]");
    const next = old.cloneNode();
    next.addEventListener("load", () => old.remove());
    next.href = at;
    old.after(next);
  };
  branding.addEventListener("input", (e) => {
    if (e.target.type === "color") {
      clearTimeout(waiting);
      waiting = setTimeout(paint, 300);
    }
    const name = document.querySelector(".brand .name");
    if (e.target.name === "name" && name) name.textContent = e.target.value;
    if (e.target.type !== "file" || !e.target.files[0]) return;
    const reader = new FileReader();
    reader.addEventListener("load", () => {
      const img = document.createElement("img");
      img.src = reader.result;
      img.alt = "";
      branding.querySelector(`[data-shows=${e.target.name}]`).replaceChildren(img);
    });
    reader.readAsDataURL(e.target.files[0]);
  });
}

// ---- Filtering Browse while typing ----

if (finder) {
  const box = finder.querySelector("input");
  const icon = finder.querySelector("button");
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
    finder.querySelector("output").textContent = on ? `${found} of ${total}` : "";
    // Folded up, the icon is all that says titles are being left out.
    icon.classList.toggle("on", on);
    icon.title = on ? `Showing ${found} of ${total} titles` : "Filter titles";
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

  icon.addEventListener("click", () => {
    finding = true;
    fold();
    box.focus({ preventScroll: true });
  });
  box.addEventListener("focus", () => {
    finding = true;
    fold();
  });
  box.addEventListener("blur", () => {
    finding = false;
    fold();
  });
  // Moving on through the page is a sign of being done with it. Typing scrolls the page as well, but without these.
  for (const e of ["wheel", "touchmove"]) {
    addEventListener(e, () => {
      finding = false;
      fold();
    }, { passive: true });
  }
  box.addEventListener("input", () => {
    finding = true;
    filter();
  });
  box.addEventListener("keydown", (e) => {
    if (e.key !== "Escape" || !box.value) return;
    e.preventDefault();
    box.value = "";
    filter();
  });
  finder.hidden = total === 0;
  box.value = new URLSearchParams(location.search).get("q") || "";
  if (box.value) filter();
}
