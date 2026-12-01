// The notification cards: "Notifications" (the PC's) and "Phone" (the phone's, through Phone Link).
// Laid out like the Claude sessions card (Arthur, 30/11: "do it the way you do the sessions one"):
// the notification on show takes the left — who, the app, the age and the whole text (a long one
// scrolls) — and the list of all of them sits on the right, newest first, with the same rows as the
// sessions list (.ss-list / .ss-row). A full dot marks the ones not clicked yet, a hollow dot the rest.
// A click on a row brings it up; a click on the text reads it: the list steps aside.
// The card is wide (538 px) like every main card; while the rail is hovered it is half (views.ts).
// What it shows comes from src-tauri/src/toast_wa.rs through island/notifications.ts.

import { h, dot } from "./dom";
import { timeAgo } from "./integrations";
import { Notifs, markNotifRead, recentNotifs, type NotifItem } from "../core/notifications";
import { pillDefinition } from "../core/pills";
import { State } from "../core/state";
import { language, t, N_ } from "../i18n/i18n";
import type { AgentTask } from "../core/state";

const WHATSAPP_GREEN = "#25D366";

export interface NotifCardHost {
  el: HTMLElement;
  sync(task: AgentTask): void;
}

export function buildNotifCard(pillId: string): NotifCardHost {
  const def = pillDefinition(pillId);
  const headDot = dot(def?.color ?? "#FFFF77", 7);
  const headName = h("b", { text: def?.name ?? "Notifications" });
  const headKind = h("span", { text: t(def?.subtitle ?? N_("Windows notifications")) });
  const head = h("div", { class: "nt-head" }, headDot, headName, headKind);

  // The one on show.
  const heroDot = h("span", { class: "nt-hero-dot" });
  const heroApp = h("span", { class: "nt-hero-app" });
  const heroAgo = h("span", { class: "nt-hero-ago" });
  const heroTitle = h("div", { class: "nt-hero-title" });
  const heroBody = h("div", { class: "nt-hero-body" });
  // Who, the app and the age on one line, so the text gets the room.
  const hero = h("div", { class: "nt-hero" },
    h("div", { class: "nt-hero-top" }, heroDot, heroTitle, heroApp, heroAgo),
    heroBody,
  );
  hero.addEventListener("mousedown", (e) => e.stopPropagation());
  hero.addEventListener("click", (e) => {
    e.stopPropagation();
    el.classList.toggle("reading");
    read(shownIndex);
  });
  // The wheel scrolls a long text instead of reaching the island.
  heroBody.addEventListener("wheel", (e) => e.stopPropagation(), { passive: true });
  const empty = h("div", { class: "nt-empty", text: t("Listening to Windows notifications") });
  const main = h("div", { class: "nt-main" }, head, hero, empty);
  const list = h("div", { class: "ss-list nt-rows" });
  list.addEventListener("wheel", (e) => e.stopPropagation(), { passive: true });
  const el = h("div", { class: "nt" }, main, list);
  let key = "";
  let heroKey = "";
  let shownIndex = 0;

  function read(index: number) {
    const item = recentNotifs(pillId)[index];
    if (!item || item.read) return;
    markNotifRead(pillId, index);
    State.notify();
  }

  function show(index: number) {
    Notifs.shown[pillId] = index;
    markNotifRead(pillId, index);
    State.notify();
  }

  function row(n: NotifItem, i: number, color: string): HTMLElement {
    const d = dot(n.read ? "transparent" : color, 8);
    d.classList.toggle("ring", !!n.read);
    const r = h("div", { class: `ss-row nt-row${i === shownIndex ? " sel" : ""}${n.read ? " read" : ""}` },
      d,
      h("span", { class: "n", text: n.title || n.app }),
      h("span", { class: "m", text: timeAgo(n.at) }),
    );
    r.title = n.title ? `${n.app} · ${n.title}` : n.app;
    r.addEventListener("mousedown", (e) => e.stopPropagation());
    r.addEventListener("click", (e) => {
      e.stopPropagation();
      show(i);
    });
    return r;
  }

  return {
    el,
    sync(task) {
      const items = recentNotifs(pillId);
      shownIndex = Math.min(Notifs.shown[pillId] ?? 0, Math.max(0, items.length - 1));
      // The ages move a minute at a time.
      const next = [
        language(), task.color, Math.floor(Date.now() / 60_000), shownIndex,
        ...items.map((n) => `${n.at}|${n.app}|${n.title}|${n.body ?? ""}|${n.read ? 1 : 0}`),
      ].join("~");
      if (next === key) return;
      key = next;
      headDot.style.background = task.color;
      const none = items.length === 0;
      el.classList.toggle("none", none);
      empty.style.display = none ? "" : "none";
      head.style.display = none ? "" : "none";
      hero.style.display = none ? "none" : "";
      const big: NotifItem | undefined = items[shownIndex];
      if (big) {
        const color = big.whatsapp ? WHATSAPP_GREEN : task.color;
        heroDot.style.background = color;
        hero.style.setProperty("--nt-accent", color);
        heroApp.textContent = big.app;
        heroAgo.textContent = timeAgo(big.at);
        heroTitle.textContent = big.title || big.app;
        heroBody.textContent = big.body ?? "";
        heroBody.style.display = big.body ? "" : "none";
        const k = `${big.at}|${big.title}`;
        if (k !== heroKey) {
          heroKey = k;
          heroBody.scrollTop = 0;
          el.classList.remove("reading");
          // The one brought up comes in with a soft rise.
          hero.classList.remove("in");
          void hero.offsetWidth;
          hero.classList.add("in");
        }
      }
      const top = list.scrollTop;
      list.replaceChildren(...items.map((n, i) => row(n, i, n.whatsapp ? WHATSAPP_GREEN : task.color)));
      list.scrollTop = top;
    },
  };
}
