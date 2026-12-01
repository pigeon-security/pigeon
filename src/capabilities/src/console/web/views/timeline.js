/* The timeline (docs/plans/console-timeline.md, phase 2): the console's home at /app (All
 * spaces) and /app/<instance> (one space), drawn through the shell's page("timeline") hook.
 * - Needs you (T4): timeline_list's `pinned` rows. A pending approval shows its change (the
 *   lines pigeonShell.lib.inboxItems draws from app_inbox) with Deny and Approve with passkey;
 *   live work is a card that opens in place with its actions. A landing that waits for the
 *   person (app_inbox's landings) also offers Approve landing, the land-approve write: the
 *   Inbox that did so was retired in phase 8.
 * - Summary (T5, T9): the range switch (1 day, 7 days, 31 days, All time; 7 days at first,
 *   remembered in this browser), the cost chart (total, a legend per group, stacked daily bars)
 *   and the activity chart (a row per group from timeline_summary's spans and events, a now
 *   line; a mark opens its card).
 * - The group pills (T6): Sites, Data, Platform, Approvals, each on or off; Only shows one
 *   alone and becomes All. Remembered in this browser. Search beside them is timeline_list's q.
 * - The spine (T3, T7): day markers with the day's summary, then each thread as a one-line card
 *   that opens in place (its rows, facts and actions); several may be open. "Show older" pages
 *   with the cursor.
 * Every action goes through the shell's one confirm dialog and write path. Times are UTC, as
 * everywhere in the console. Charts are SVG drawn by class: no inline style, no HTML. */
(() => {
  "use strict";
  const shell = window.pigeonShell;
  if (!shell) return;
  const { el, svg, pill, code, button, segmented, diffBlock, confirm, strip, toast } = shell;

  // ---- Words and numbers.
  const GROUPS = [
    { id: "sites", label: "Sites" },
    { id: "data", label: "Data" },
    { id: "platform", label: "Platform" },
    { id: "appr", label: "Approvals" },
  ];
  const COST_GROUPS = GROUPS.slice(0, 3);
  const RANGES = [
    { id: "1d", title: "1 day", ms: 864e5 },
    { id: "7d", title: "7 days", ms: 7 * 864e5 },
    { id: "31d", title: "31 days", ms: 31 * 864e5 },
    { id: "all", title: "All time", ms: null },
  ];
  const KIND = { release: "Release", ingest: "Ingest", landing: "Landing", ci_job: "CI", agent_run: "Agent run", approval: "Approval" };
  const COUNTED = { release: ["release", "releases"], ingest: ["ingest run", "ingest runs"], landing: ["landing", "landings"],
    ci_job: ["CI job", "CI jobs"], agent_run: ["agent run", "agent runs"], approval: ["approval", "approvals"] };
  const PILL_TONE = { ok: "ok", bad: "bad", warn: "warn", run: "accent" };
  const STATE = { live: "Live", landed: "Landed", deploy_failed: "Deploy failed", test_failed: "Test failed", rebase_refused: "Rebase refused",
    succeeded: "Succeeded", passed: "Passed", failed: "Failed", running: "Running", testing: "Testing", done: "Done", finished: "Finished",
    pending: "Waits for you", approved: "Approved", used: "Ran", denied: "Denied", expired: "Expired", superseded: "Superseded", cancelled: "Cancelled" };
  const stateWord = (s) => STATE[s] || String(s || "—").replace(/_/g, " ").replace(/^./, (c) => c.toUpperCase());
  const two = (n) => String(n).padStart(2, "0");
  const hm = (ms) => { const d = new Date(ms); return `${two(d.getUTCHours())}:${two(d.getUTCMinutes())}`; };
  const dayKey = (ms) => new Date(ms).toISOString().slice(0, 10);
  const dayName = (ms) => new Date(ms).toLocaleDateString("en-GB", { weekday: "long", day: "numeric", month: "long", timeZone: "UTC" });
  const short = (ms) => new Date(ms).toLocaleDateString("en-GB", { day: "numeric", month: "short", timeZone: "UTC" });
  function dur(ms) {
    if (ms == null || !(ms >= 0)) return "";
    const m = Math.round(ms / 60000);
    if (m < 1) return "<1 min";
    if (m < 60) return `${m} min`;
    if (m < 2880) return `${Math.floor(m / 60)} h ${two(m % 60)} min`;
    return `${Math.round(m / 1440)} d`;
  }
  const usd = (v) => (v == null || !Number.isFinite(Number(v)) ? "" : Number(v) > 0 && Number(v) < 0.01 ? "<$0.01" : `$${Number(v).toFixed(2)}`);
  const plural = (n, [one, many]) => `${n} ${n === 1 ? one : many}`;
  const reduced = () => window.matchMedia?.("(prefers-reduced-motion: reduce)").matches;

  // ---- What this browser remembers: the range and the groups switched off (T5, T6).
  const KEY = "pigeon.timeline";
  function remembered() {
    try {
      const v = JSON.parse(localStorage.getItem(KEY) || "{}") || {};
      return {
        range: RANGES.some((r) => r.id === v.range) ? v.range : "7d",
        off: Object.fromEntries(GROUPS.filter((g) => v.off?.[g.id] === true).map((g) => [g.id, true])),
      };
    } catch { return { range: "7d", off: {} }; }
  }
  function remember(st) {
    try { localStorage.setItem(KEY, JSON.stringify({ range: st.range, off: st.off })); } catch { /* For this page only. */ }
  }
  // Cards open across redraws of the same page.
  const open = new Set();

  function timeline(ctx) {
    const st = { ...remembered(), q: "", rows: [], pinned: [], cursor: null, summary: null, list: null, inbox: new Map(), loading: false, err: null };
    const scope = ctx.instance;
    const spaceTitle = (id) => ctx.spaces.find((r) => r.id === id)?.title || id;
    const on = () => GROUPS.filter((g) => !st.off[g.id]).map((g) => g.id);
    const window_ = () => {
      const now = Date.now();
      const r = RANGES.find((x) => x.id === st.range);
      return { from_ms: r.ms ? now - r.ms : 0, to_ms: now };
    };

    // The server filters; fixture mode answers one recording, so the same filters apply here.
    function keep(r) {
      if (!r || typeof r !== "object") return false;
      if (scope && r.instance !== scope) return false;
      if (st.off[r.group]) return false;
      if (shell.fixtures && st.q && !JSON.stringify([r.title, r.subtitle, r.state, r.instance, r.by, r.facts, r.children?.map((c) => c.title)])
        .toLowerCase().includes(st.q.toLowerCase())) return false;
      return true;
    }

    // ---- The page's parts.
    const needsCount = el("small");
    const asks = el("div", { class: "needs" });
    const live = el("div", { class: "needs" });
    const needs = el("section", { class: "section", "aria-labelledby": "h-needs" },
      el("h2", { id: "h-needs" }, "Needs you ", needsCount), asks, live);
    const sumSub = el("small");
    const range = segmented({ label: "Date range", options: RANGES, value: st.range, onChange: (id) => {
      st.range = id;
      remember(st);
      loadSummary();
      loadList();
    } });
    const ctot = el("span", { class: "ctot", text: "…" });
    const clg = el("span", { class: "clg" });
    const cnote = el("p", { class: "cnote" });
    const costChart = chart("cost", drawCost);
    const actChart = chart("act", drawActivity);
    actChart.addEventListener("click", (e) => {
      const id = e.target.closest?.("rect.m")?.dataset.id;
      if (id) reveal(id);
    });
    const summary = el("section", { class: "section", "aria-labelledby": "h-sum" },
      el("div", { class: "sumhd" }, el("h2", { id: "h-sum" }, "Summary ", sumSub), range),
      el("div", { class: "sumgrid" },
        el("div", { class: "sumbox" }, el("div", { class: "costhd" }, el("span", { class: "label", text: "Cost" }), ctot, clg), costChart, cnote),
        el("div", { class: "sumbox" }, actChart)));
    const keys = el("div", { class: "keys", role: "group", "aria-label": "Groups" });
    const search = el("input", { class: "input", type: "search", placeholder: "Search runs, branches, buckets", "aria-label": "Search the timeline", "data-filter": "" });
    let typing;
    search.addEventListener("input", () => {
      clearTimeout(typing);
      typing = setTimeout(() => {
        const q = search.value.trim();
        if (q === st.q) return;
        st.q = q;
        loadList();
      }, 250);
    });
    const keyrow = el("div", { class: "keyrow" }, keys, search);
    const spine = el("div", { "aria-live": "polite" });
    const more = el("div", { class: "tl-more" });
    const unavail = el("p", { class: "unavail", hidden: true });
    const page = el("div", { class: "view home" }, needs, summary,
      el("section", { class: "section", "aria-label": "Timeline" }, keyrow, spine, more, unavail));

    // ---- Reads.
    let listLoad = 0;
    async function loadList(append = false) {
      const ticket = ++listLoad;
      const groups = on();
      st.err = null;
      if (!append) {
        st.cursor = null;
        if (!groups.length) {
          st.rows = [];
          drawSpine();
          drawActivity(actChart);
          drawKeys();
          return;
        }
        spine.replaceChildren(el("p", { class: "muted", role: "status", text: "Loading the timeline…" }));
      }
      st.loading = true;
      drawMore();
      const args = { ...window_(), ...(scope ? { instance: scope } : {}), ...(groups.length < GROUPS.length ? { groups } : {}),
        ...(st.q ? { q: st.q } : {}), ...(append && st.cursor ? { cursor: st.cursor } : {}), limit: 50 };
      try {
        const data = await ctx.op("timeline_list", args);
        if (ticket !== listLoad || ctx.signal.aborted) return;
        st.list = data || {};
        const rows = (Array.isArray(data?.rows) ? data.rows : []).filter(keep);
        if (append) {
          const seen = new Set(st.rows.map((r) => r.id));
          st.rows.push(...rows.filter((r) => !seen.has(r.id)));
        } else {
          st.rows = rows;
          // Pinned rows come with the first page only; they ignore the groups and the search.
          if (Array.isArray(data?.pinned)) {
            st.pinned = data.pinned.filter((r) => r && (!scope || r.instance === scope));
            ctx.waiting(st.pinned);
            drawNeeds();
          }
        }
        st.cursor = typeof data?.cursor === "string" && data.cursor ? data.cursor : null;
      } catch (err) {
        if (ticket !== listLoad || ctx.signal.aborted) return;
        st.err = err;
        if (!append) st.rows = [];
      } finally {
        if (ticket === listLoad) st.loading = false;
      }
      drawSpine();
      drawMore();
      drawKeys();
      drawActivity(actChart);
      drawUnavailable();
    }
    let sumLoad = 0;
    async function loadSummary() {
      const ticket = ++sumLoad;
      st.summary = null;
      ctot.textContent = "…";
      drawRange();
      try {
        const data = await ctx.op("timeline_summary", { ...(scope ? { instance: scope } : {}), range: st.range });
        if (ticket !== sumLoad || ctx.signal.aborted) return;
        st.summary = data && typeof data === "object" ? data : null;
      } catch (err) {
        if (ticket !== sumLoad || ctx.signal.aborted) return;
        st.summary = { failed: err.message || String(err) };
      }
      drawRange();
      drawCost(costChart);
      drawActivity(actChart);
      drawKeys();
      drawUnavailable();
    }
    // A pending approval's change, and whether a pinned landing waits for the person.
    async function loadInbox() {
      const items = shell.lib.inboxItems;
      if (!items || !st.pinned.some((r) => r.kind === "approval" || r.kind === "landing")) return;
      try {
        const data = await ctx.op("app_inbox", scope ? { instance: scope } : {});
        if (ctx.signal.aborted) return;
        st.inbox = new Map(items(data || {}, scope || ctx.home).map((i) => [i.id, i]));
        drawNeeds();
      } catch { /* The approval shows its own facts instead. */ }
    }

    // ---- Needs you.
    const approvalId = (r) => r.links?.approval || r.actions?.find((a) => a.action === "approval-approve")?.target || String(r.id).replace(/^approval:/, "");
    // What app_inbox says waits on the row: an approval's change, or a landing's approval.
    const itemOf = (r) => (r.kind === "landing" ? st.inbox.get(r.links?.landing || String(r.id).replace(/^landing:/, "")) : st.inbox.get(approvalId(r)));
    function actionsOf(r) {
      const item = r.kind === "landing" ? itemOf(r) : null;
      const own = Array.isArray(r.actions) ? r.actions : [];
      return item?.action === "land-approve"
        ? [{ action: "land-approve", target: item.id, change: null, label: "Approve landing" }, ...own] : own;
    }
    const fallbackLines = (r) => [
      r.subtitle && { op: "add", text: r.subtitle },
      ...(r.facts || []).map(([k, v]) => ({ op: "note", text: `${k}: ${v}` })),
    ].filter(Boolean);
    function drawNeeds() {
      const waiting = st.pinned.filter((r) => r.kind === "approval");
      const running = st.pinned.filter((r) => r.kind !== "approval");
      needsCount.textContent = [waiting.length ? `${waiting.length} waiting for your passkey` : "nothing waits for your passkey",
        running.length ? `${running.length} running` : null].filter(Boolean).join(" · ");
      asks.replaceChildren(...waiting.map(ask));
      live.replaceChildren(...running.map((r) => card(r, { live: true })));
      asks.hidden = !waiting.length;
      live.hidden = !running.length;
    }
    function ask(r) {
      const item = st.inbox.get(approvalId(r));
      const approve = r.actions?.find((a) => a.action === "approval-approve");
      const deny = r.actions?.find((a) => a.action === "approval-deny");
      const lines = item?.diff?.length ? item.diff : fallbackLines(r);
      const sub = [r.subtitle, scope ? null : `space ${spaceTitle(r.instance)}`, r.by && `asked by ${r.by}`,
        r.started_ms && `asked ${hm(r.started_ms)} UTC`].filter(Boolean).join(" · ");
      return el("div", { class: "ask", "data-id": r.id },
        el("div", {}, el("div", { class: "ask-t", text: r.title }), el("div", { class: "ask-s", text: sub })),
        el("div", { class: "ask-acts" },
          deny ? button(deny.label || "Deny", () => act(r, deny, item)) : null,
          approve ? button(approve.label || "Approve with passkey", () => act(r, approve, item), { variant: "primary", icon: "key" }) : null),
        lines.length ? el("details", {}, el("summary", { text: "What changes" }), diffBlock(lines)) : null);
    }

    // ---- Actions: the one confirm dialog, then the one write path.
    const DANGER = new Set(["approval-deny", "run-stop", "land-cancel", "site-rollback"]);
    const EFFECT = {
      "approval-approve": "Approving runs exactly this once, now, as the caller that asked, if it still holds.",
      "approval-deny": "The caller is told it was denied. Nothing runs.",
      "land-approve": "The landing goes on: it lands on main if its checks pass.",
      "run-stop": "The run stops at its next turn. What it already did stays.",
      "land-cancel": "The landing stops here. Nothing from it lands on main.",
      "site-rollback": "The site serves this release again, now. The newer release is kept.",
      "data-ingest-plan": "Plans the next run. It waits for your approval before anything runs.",
    };
    function act(r, a, item) {
      const target = typeof a.target === "string" ? a.target : JSON.stringify(a.target ?? null);
      const approving = a.action === "approval-approve" || a.action === "land-approve";
      const label = a.label || stateWord(a.action);
      confirm({
        title: approving ? `Approve: ${r.title}` : `${label}: ${r.title}`,
        target: [[KIND[r.kind] || "What", r.title], ["Space", code(r.instance)], ["Id", code(target)]],
        // The change the row's action carries, line by line (a rollback's release, an ingest
        // plan's continue, connection and sizes).
        diff: approving ? (item?.diff?.length ? item.diff : fallbackLines(r))
          : a.change && typeof a.change === "object" && Object.keys(a.change).length
            ? Object.entries(a.change).map(([k, v]) => ({ op: "add", text: `${k}: ${typeof v === "string" ? v : JSON.stringify(v)}` })) : null,
        effect: (approving && item?.effect) || EFFECT[a.action] || null,
        action: a.action, id: a.target, change: a.change ?? null,
        danger: DANGER.has(a.action),
        confirmLabel: /passkey/i.test(label) ? label : `${label} with passkey`,
        onDone: () => {
          setTimeout(ctx.refresh, 0);
          if (approving) setTimeout(() => { if (!ctx.signal.aborted) ctx.refresh(); }, 4000);
        },
      });
    }

    // ---- Cards.
    const statePill = (r) => pill(stateWord(r.state), PILL_TONE[r.tone]);
    const took = (r) => (r.ended_ms ? dur(r.ended_ms - r.started_ms) : r.tone === "run" ? `running ${dur(Date.now() - r.started_ms)}` : "");
    function card(r, { live: isLive = false } = {}) {
      const isOpen = open.has(r.id);
      const detId = `det-${String(r.id).replace(/[^\w-]/g, "_")}`;
      const kids = Array.isArray(r.children) ? r.children : [];
      const meta = [
        !scope && r.instance ? el("span", { text: spaceTitle(r.instance) }) : null,
        r.subtitle ? el("span", { text: r.subtitle }) : null,
        r.by ? el("span", { text: `by ${r.by}` }) : null,
        kids.length ? el("span", { text: plural(kids.length, COUNTED[kids[0].kind] || ["step", "steps"]) }) : null,
        took(r) ? el("span", { text: took(r) }) : null,
        usd(r.usd) ? el("span", { text: usd(r.usd) }) : null,
      ];
      const hd = el("button", { type: "button", class: "card-hd", "aria-expanded": String(isOpen), "aria-controls": detId },
        el("span", { class: "card-t" }, el("span", { class: "k", text: KIND[r.kind] || r.kind }), r.title),
        statePill(r), el("span", { class: "card-meta" }, meta));
      const node = el("div", { class: `card g-${GROUPS.some((g) => g.id === r.group) ? r.group : "appr"}${isLive ? " live" : ""}`, "data-id": r.id }, hd);
      const set = (o) => {
        if (o) open.add(r.id); else open.delete(r.id);
        node.classList.toggle("open", o);
        hd.setAttribute("aria-expanded", String(o));
        node.querySelector(":scope > .det")?.remove();
        if (o) node.append(detail(r, detId));
      };
      node.openCard = () => set(true);
      hd.addEventListener("click", () => set(!open.has(r.id)));
      if (isOpen) set(true);
      return node;
    }
    function srow(k) {
      const right = [took(k), usd(k.usd)].filter(Boolean).join(" · ");
      return el("div", { class: `srow tone-${k.tone}` },
        el("span", { class: "tm", text: k.started_ms ? hm(k.started_ms) : "" }), el("span", { class: "ic", "aria-hidden": "true" }),
        el("span", { class: "w" }, el("b", { text: k.title }), ` · ${stateWord(k.state)}`, k.subtitle ? ` · ${k.subtitle}` : ""),
        el("span", { class: "r", text: right }));
    }
    function detail(r, id) {
      const kids = Array.isArray(r.children) ? r.children : [];
      const LINKS = { release: "Release", run: "Run", landing: "Landing", approval: "Approval", commit: "Commit" };
      const facts = [
        ...(r.facts || []).filter((f) => Array.isArray(f) && f.length >= 2),
        ["Space", spaceTitle(r.instance)],
        r.started_ms && ["Started", `${hm(r.started_ms)} UTC, ${short(r.started_ms)}`],
        r.ended_ms ? ["Took", dur(r.ended_ms - r.started_ms)] : r.tone === "run" ? ["Took", "running"] : null,
        r.usd != null && ["Cost", usd(r.usd)],
        r.by && ["By", r.by],
      ].filter(Boolean);
      // A link the facts do not already name, such as the landing's id.
      const named = new Set(facts.map(([k]) => String(k).toLowerCase()));
      for (const [k, v] of Object.entries(r.links || {})) if (LINKS[k] && v && !named.has(LINKS[k].toLowerCase())) facts.push([LINKS[k], v]);
      const label = kids.length ? (COUNTED[kids[0].kind]?.[1] || "steps").replace(/^./, (c) => c.toUpperCase()) : null;
      const by = r.approved_by;
      return el("div", { class: "det", id },
        kids.length ? el("div", { class: "section" }, el("div", { class: "label", text: label }), el("div", { class: "thread" }, kids.map(srow))) : null,
        by ? el("p", { class: "note" }, `Started on your approval${by.at_ms ? ` at ${hm(by.at_ms)} UTC` : ""}: `, el("span", { text: by.title || "" })) : null,
        el("dl", { class: "tl-facts" }, facts.map(([k, v]) =>
          el("div", { class: String(v).length > 40 ? "wide" : null }, el("dt", { text: k }), el("dd", { text: String(v ?? "—") })))),
        actionsOf(r).length ? el("div", { class: "det-acts" }, actionsOf(r).map((a) => button(a.label || stateWord(a.action), () => act(r, a, itemOf(r)),
          { variant: DANGER.has(a.action) ? "danger" : ["approval-approve", "land-approve", "data-ingest-plan"].includes(a.action) ? "primary" : null, size: "sm" }))) : null);
    }

    // ---- The spine.
    function daySummary(rows) {
      const by = {};
      for (const r of rows) by[r.kind] = (by[r.kind] || 0) + 1;
      const failed = rows.filter((r) => r.tone === "bad").length;
      const cost = rows.reduce((s, r) => s + (Number(r.usd) || 0), 0);
      return [...Object.keys(COUNTED).filter((k) => by[k]).map((k) => plural(by[k], COUNTED[k])),
        failed ? `${failed} failed` : null, cost ? usd(cost) : null].filter(Boolean).join(" · ");
    }
    function drawSpine() {
      if (st.err) {
        return spine.replaceChildren(strip("bad", el("span", { class: "grow", text: `Couldn’t load the timeline: ${st.err.message || st.err}` }),
          button("Retry", () => loadList(), { size: "sm" })));
      }
      if (!on().length) return spine.replaceChildren(el("p", { class: "tl-empty", text: "Every group is off. Switch one back on above." }));
      if (!st.rows.length) {
        return spine.replaceChildren(el("p", { class: "tl-empty", text: st.q ? "Nothing matches. Clear the search or switch a group back on." : "Nothing happened in this range." }));
      }
      const rows = [...st.rows].sort((a, b) => (b.at_ms || 0) - (a.at_ms || 0));
      const days = [];
      for (const r of rows) {
        const k = dayKey(r.at_ms || r.started_ms || 0);
        if (!days.length || days[days.length - 1].k !== k) days.push({ k, at: r.at_ms, rows: [] });
        days[days.length - 1].rows.push(r);
      }
      const tl = el("div", { class: "tl" });
      for (const d of days) {
        tl.append(el("div", { class: "day" }, el("span", { class: "d", "aria-hidden": "true" }),
          el("h3", { text: dayName(d.at) }), el("span", { class: "sum", text: daySummary(d.rows) })));
        for (const r of d.rows) {
          const long = r.started_ms && r.at_ms - r.started_ms > 5 * 60000;
          tl.append(el("div", { class: `when tone-${r.tone}` }, el("span", { class: "d", "aria-hidden": "true" }),
            el("time", { datetime: new Date(r.at_ms).toISOString(), text: hm(r.at_ms) }), long ? el("small", { text: `from ${hm(r.started_ms)}` }) : null),
          el("div", {}, card(r)));
        }
      }
      spine.replaceChildren(tl);
    }
    function drawMore() {
      more.replaceChildren(st.cursor ? button(st.loading ? "Loading…" : "Show older", () => loadList(true), { disabled: st.loading }) : "");
      more.hidden = !st.cursor;
    }
    function drawUnavailable() {
      const all = [...(st.list?.unavailable || []), ...(st.summary?.unavailable || [])].filter((u) => u?.source);
      if (st.summary?.failed) all.push({ source: "timeline_summary", why: st.summary.failed });
      unavail.textContent = all.length ? `Not shown: ${all.map((u) => `${u.source} (${u.why || "no answer"})`).join("; ")}.` : "";
      unavail.hidden = !all.length;
    }

    // ---- The pills.
    function drawKeys() {
      const counts = st.summary?.groups;
      keys.replaceChildren(...GROUPS.map((g) => {
        const n = counts?.[g.id]?.count ?? st.rows.filter((r) => r.group === g.id).length;
        const alone = GROUPS.every((x) => Boolean(st.off[x.id]) === (x.id !== g.id));
        const key = el("button", { type: "button", class: `key g-${g.id}`, "aria-pressed": String(!st.off[g.id]) }, g.label, " ", el("small", { text: String(n) }));
        key.addEventListener("click", () => {
          st.off[g.id] = !st.off[g.id];
          remember(st);
          loadList();
          keys.querySelector(`.g-${g.id}`)?.focus();
        });
        const only = el("button", { type: "button", class: "only", "aria-label": alone ? "Show every group" : `Show only ${g.label}`, text: alone ? "All" : "Only" });
        only.addEventListener("click", () => {
          st.off = alone ? {} : Object.fromEntries(GROUPS.filter((x) => x.id !== g.id).map((x) => [x.id, true]));
          remember(st);
          loadList();
          keys.querySelector(`.g-${g.id} + .only`)?.focus();
        });
        return el("span", { class: alone ? "keyg alone" : "keyg" }, key, only);
      }));
    }

    // ---- The charts: drawn when their box has a size, again when it changes.
    function chart(kind, draw) {
      const box = el("div", { class: `chart ${kind}` });
      if (typeof ResizeObserver === "function") {
        let w = 0;
        const ro = new ResizeObserver(() => { if (box.clientWidth !== w) { w = box.clientWidth; draw(box); } });
        ro.observe(box);
        ctx.signal.addEventListener("abort", () => ro.disconnect());
      }
      return box;
    }
    function drawRange() {
      const s = st.summary;
      const r = RANGES.find((x) => x.id === st.range);
      const { from_ms, to_ms } = s?.from_ms != null ? s : window_();
      sumSub.textContent = `${r.ms ? `${r.id === "1d" ? `${hm(from_ms)} ` : ""}${short(from_ms)}` : "All time"} – ${short(to_ms)}, UTC · click a mark to open it`;
    }
    function drawCost(box) {
      const cost = st.summary?.cost;
      if (!cost) {
        ctot.textContent = st.summary ? "—" : "…";
        clg.replaceChildren();
        cnote.textContent = st.summary?.failed ? "Cost isn’t available right now." : "";
        return box.replaceChildren();
      }
      ctot.textContent = usd(cost.total) || "$0.00";
      clg.replaceChildren(...COST_GROUPS.map((g) => el("span", { class: `g-${g.id}` }, el("span", { class: "dot", "aria-hidden": "true" }), `${g.label} ${usd(cost.by_group?.[g.id]?.total ?? 0) || "$0.00"}`)));
      cnote.textContent = [cost.model_cost === "excluded" ? "Model cost is not included yet." : null,
        cost.stored_from ? `Kept from ${short(Date.parse(cost.stored_from))}.` : null,
        scope && cost.per_space === false ? "Costs are the platform’s, not split by space." : null].filter(Boolean).join(" ");
      const W = box.clientWidth, H = box.clientHeight;
      if (!W || !H) return;
      const days = Array.isArray(st.summary.days) ? st.summary.days : [];
      const val = (g, d) => Number(cost.by_group?.[g]?.by_day?.[d]) || 0;
      const totals = days.map((d) => COST_GROUPS.reduce((s, g) => s + val(g.id, d), 0));
      const max = Math.max(0, ...totals);
      const step = max <= 1 ? 0.5 : max <= 4 ? 1 : max <= 10 ? 2 : Math.pow(10, Math.floor(Math.log10(max))) * (max / Math.pow(10, Math.floor(Math.log10(max))) > 5 ? 2 : 1);
      const topV = Math.max(step * 2, Math.ceil(max / step) * step);
      const ML = 34, MB = 16;
      const y = (v) => (H - MB) - (v / topV) * (H - MB - 6);
      const g = svg("g");
      for (const v of [0, topV / 2, topV]) {
        g.append(svg("line", { class: "grid", x1: ML, x2: W, y1: y(v), y2: y(v) }),
          svg("text", { x: ML - 4, y: y(v) + 4, "text-anchor": "end", text: `$${Number.isInteger(v) ? v : v.toFixed(2)}` }));
      }
      const bw = (W - ML) / Math.max(days.length, 1);
      const every = Math.ceil(days.length / Math.max(1, Math.floor((W - ML) / 34)));
      days.forEach((d, i) => {
        let acc = 0;
        const bx = ML + i * bw + Math.min(2, bw * 0.15), w = Math.max(bw - Math.min(4, bw * 0.3), 1);
        for (const grp of COST_GROUPS) {
          const v = val(grp.id, d);
          if (!v) continue;
          g.append(svg("rect", { class: `c-${grp.id}`, x: bx, y: y(acc + v), width: w, height: Math.max(y(acc) - y(acc + v), 0.5) },
            svg("title", { text: `${short(Date.parse(d))}: ${grp.label} ${usd(v)}` })));
          acc += v;
        }
        if (i % every === 0) g.append(svg("text", { x: bx + w / 2, y: H - 3, "text-anchor": "middle", text: String(Number(d.slice(8, 10))) }));
      });
      box.replaceChildren(svg("svg", { role: "img", viewBox: `0 0 ${W} ${H}`, preserveAspectRatio: "none", "aria-label": `Daily cost, ${usd(cost.total) || "$0.00"} over the range` }, g));
    }
    // Spans and events per group, packed in lanes, at true time scale.
    let lastMarks = [];
    function drawActivity(box) {
      const s = st.summary;
      const W = box.clientWidth, H = box.clientHeight;
      if (!W || !H) return;
      if (!s?.groups) {
        return box.replaceChildren(el("p", { class: "muted", text: s?.failed ? "Activity isn’t available right now." : "Loading…" }));
      }
      const now = Date.now();
      const T1 = Math.max(s.to_ms || now, now);
      let T0 = s.from_ms || 0;
      if (!T0) {
        const starts = GROUPS.flatMap((g) => [...(s.groups[g.id]?.spans || []).map((x) => x.start_ms), ...(s.groups[g.id]?.events || []).map((x) => x.at_ms)]).filter(Number.isFinite);
        T0 = starts.length ? Math.min(...starts) - 3600e3 : T1 - 7 * 864e5;
      }
      const narrow = W < 560, ML = narrow ? 4 : 84, MR = 8, MT = 22;
      const rows = GROUPS.filter((g) => !st.off[g.id]);
      const rh = (H - MT - 4) / Math.max(rows.length, 1);
      const x = (t) => ML + ((Math.min(Math.max(t, T0), T1) - T0) / (T1 - T0)) * (W - ML - MR);
      const root = svg("g");
      const span = (T1 - T0) / 864e5;
      if (span <= 2) {
        for (let h = Math.ceil(T0 / 108e5) * 108e5; h < T1; h += 108e5) {
          if (h % 864e5 === 0) continue;
          root.append(svg("line", { class: "grid dash", x1: x(h), x2: x(h), y1: MT, y2: H }));
          if ((!narrow || (h / 108e5) % 2 === 0) && x(now) - x(h) > 40) root.append(svg("text", { x: x(h) + 3, y: 12, text: hm(h) }));
        }
      }
      const day0 = Math.ceil(T0 / 864e5) * 864e5;
      const every = span > 62 ? (narrow ? 28 : 14) : span > 10 ? (narrow ? 14 : 7) : span > 4 && narrow ? 2 : 1;
      for (let d = day0, i = 0; d <= T1; d += 864e5, i++) {
        const weekly = span > 10 && Math.round((d - day0) / 864e5) % 7 !== 0;
        root.append(svg("line", { class: weekly ? "grid" : "grid strong", x1: x(d), x2: x(d), y1: MT - 6, y2: H }));
        const label = span > 10 ? short(d) : new Date(d).toLocaleDateString("en-GB", { weekday: "short", day: "numeric", timeZone: "UTC" });
        if (i % every === 0 && x(now) - x(d) > 58) root.append(svg("text", { x: x(d) + 4, y: 12, text: label }));
        if (!narrow && span <= 8 && span > 2) {
          for (const h of [6, 12, 18]) if (d + h * 36e5 < T1) root.append(svg("line", { class: "grid dash", x1: x(d + h * 36e5), x2: x(d + h * 36e5), y1: MT, y2: H }));
        }
      }
      const titles = new Map();
      for (const r of [...st.pinned, ...st.rows]) {
        titles.set(r.id, r.title);
        for (const k of r.children || []) titles.set(k.id, `${k.title} (${r.title})`);
      }
      lastMarks = [];
      rows.forEach((grp, i) => {
        const y0 = MT + i * rh;
        const gg = svg("g", { class: `g-${grp.id}` });
        gg.append(svg("line", { class: "grid", x1: ML, x2: W - MR, y1: y0 + rh, y2: y0 + rh }),
          narrow ? svg("text", { class: "rl", x: ML + 2, y: y0 + 11, text: grp.label }) : svg("text", { class: "rl", x: 0, y: y0 + rh / 2 + 4, text: grp.label }));
        const data = s.groups[grp.id] || {};
        const items = [
          ...(data.spans || []).map((m) => ({ id: m.id, s: m.start_ms, e: m.end_ms ?? now, open: m.end_ms == null, tone: m.tone })),
          ...(data.events || []).map((m) => ({ id: m.id, s: m.at_ms, e: m.at_ms, event: true, tone: m.tone })),
        ].filter((m) => Number.isFinite(m.s) && m.e >= T0).sort((a, b) => a.s - b.s);
        const lanes = [];
        for (const m of items) {
          const sx = x(m.s), ex = Math.max(x(m.e), sx + 3);
          let li = lanes.findIndex((end) => end < sx - 1);
          if (li < 0) { li = lanes.length; lanes.push(0); }
          lanes[li] = ex;
          m.lane = li;
        }
        const n = Math.min(Math.max(lanes.length, 1), 4);
        const top = y0 + (narrow ? 16 : 5), avail = rh - (narrow ? 20 : 10), bh = Math.max(Math.min(avail / n - 2, 14), 3);
        for (const m of items) {
          const sx = x(m.s), ex = Math.max(x(m.e), sx + (m.event ? 3 : 2.5));
          const when = m.event ? `${hm(m.s)} UTC` : `${hm(m.s)}–${m.open ? "now" : hm(m.e)} UTC`;
          gg.append(svg("rect", { class: `m tone-${m.tone}`, "data-id": m.id, x: sx, y: top + (m.lane % n) * (bh + 2), width: ex - sx, height: bh, rx: 1.5 },
            svg("title", { text: `${titles.get(m.id) || m.id} · ${when}` })));
          lastMarks.push(m.id);
        }
        root.append(gg);
      });
      const nx = x(now);
      root.append(svg("line", { class: "nowl", x1: nx, x2: nx, y1: MT - 6, y2: H }), svg("text", { class: "now", x: nx - 4, y: 12, "text-anchor": "end", text: "now" }));
      box.replaceChildren(svg("svg", { role: "img", viewBox: `0 0 ${W} ${H}`, "aria-label": "Site releases, ingest runs, landings, agent runs and approvals over the range, at true time scale" }, root));
    }

    // ---- A chart's mark opens its card: the thread that holds it, paging older if need be.
    function holder(id) {
      for (const r of [...st.pinned, ...st.rows]) {
        if (r.id === id || r.children?.some((k) => k.id === id) || r.approved_by?.id === id) return r.id;
      }
      return null;
    }
    async function reveal(id) {
      let at = holder(id);
      for (let i = 0; !at && st.cursor && i < 5 && !ctx.signal.aborted; i++) {
        await loadList(true);
        at = holder(id);
      }
      const node = at && page.querySelector(`:is(.card, .ask)[data-id="${CSS.escape(at)}"]`);
      if (!node) return toast("That one isn’t in the timeline as it’s filtered now.", "info");
      node.openCard?.();
      node.scrollIntoView({ block: "center", behavior: reduced() ? "auto" : "smooth" });
      node.classList.add("flash");
      setTimeout(() => node.classList.remove("flash"), 1400);
      node.querySelector("button")?.focus({ preventScroll: true });
    }

    drawNeeds();
    drawKeys();
    drawRange();
    loadSummary();
    loadList().then(loadInbox);
    return page;
  }

  shell.page("timeline", timeline);
})();
