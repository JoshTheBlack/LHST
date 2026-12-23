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

// ---- Browse opens at whatever airs next ----

// Not when going back or following a link to part of the page, where the browser already knows the place.
const arrived = performance.getEntriesByType("navigation")[0];
const next = document.getElementById("next");
if (next && !location.hash && !(arrived && arrived.type === "back_forward")) {
  next.scrollIntoView({ block: "center" });
}

// A link to a folded group opens it, or there would be nothing to see on arrival.
for (const a of document.querySelectorAll(".jump a")) {
  const group = document.getElementById(a.hash.slice(1));
  if (group) a.addEventListener("click", () => (group.open = true));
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
