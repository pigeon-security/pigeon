/* The timeline (docs/plans/console-timeline.md, phase 2): the console's home at /app (All
 * spaces) and /app/<instance> (one space), drawn through the shell's page("timeline") hook.
 * - Needs you (T4): timeline_list's `pinned` rows. Cards come first
 *   (docs/plans/console-approvals-home.md): a row carrying `card` is one change, drawn by the one
 *   card renderer below, which proposes nothing itself and approves only through card-approve.
 *   Another pending approval shows its change (the
 *   lines pigeonShell.lib.inboxItems draws from app_inbox) with Deny and Approve with passkey;
 *   live work is a card that opens in place with its actions. A landing that waits for the
 *   person (app_inbox's landings) also offers Approve landing, the land-approve write: the
 *   Inbox that did so was retired in phase 8. Below them, the delegations in force
 *   (docs/plans/approval-delegation.md): what each lets an agent approve without the person,
 *   its uses left and expiry, and Revoke, the grant-revoke write.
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
    const st = { ...remembered(), q: "", rows: [], pinned: [], cursor: null, summary: null, list: null, inbox: new Map(), delegations: [], loading: false, err: null };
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
    const cardBox = el("div", { class: "needs" });
    const asks = el("div", { class: "needs" });
    const delegBox = el("div", { class: "needs", "aria-label": "Active delegations" });
    const live = el("div", { class: "needs" });
    const ended = el("div", { class: "needs" });
    const needs = el("section", { class: "section", "aria-labelledby": "h-needs" },
      el("h2", { id: "h-needs" }, "Needs you ", needsCount), cardBox, asks, delegBox, live, ended);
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
            // The card Settings proposed, or the one Cloudflare's page came back to.
            const want = cards?.take();
            if (want) setTimeout(() => jump(want.id, { check: want.check }), 0);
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
    // A pending approval's change, whether a pinned landing waits for the person, and the
    // delegations in force, which pin nothing and so are always read.
    async function loadInbox() {
      const items = shell.lib.inboxItems;
      if (!items) return;
      try {
        const data = await ctx.op("app_inbox", scope ? { instance: scope } : {});
        if (ctx.signal.aborted) return;
        st.inbox = new Map(items(data || {}, scope || ctx.home).map((i) => [i.id, i]));
        const now = Date.now();
        st.delegations = (Array.isArray(data?.delegations) ? data.delegations : [])
          .filter((d) => d && d.id && !d.revoked_ms && (d.expires_ms || 0) > now && (d.uses_left ?? 1) > 0
            && (!scope || d.instance === scope));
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
    // Cards first (open ones), then other approvals, then what runs, then cards that ended.
    function drawNeeds() {
      const cardRows = st.pinned.filter((r) => r.card);
      const openCards = cardRows.filter((r) => cards?.open(r.card.state));
      const endedCards = cardRows.filter((r) => !cards?.open(r.card.state));
      const waiting = st.pinned.filter((r) => !r.card && r.kind === "approval");
      const running = st.pinned.filter((r) => !r.card && r.kind !== "approval");
      drawNeedsCount();
      cardBox.replaceChildren(...openCards.map(cardNode));
      asks.replaceChildren(...waiting.map(ask));
      live.replaceChildren(...running.map((r) => card(r, { live: true })));
      ended.replaceChildren(...endedCards.map(cardNode));
      drawDelegations();
      cardBox.hidden = !openCards.length;
      asks.hidden = !waiting.length;
      live.hidden = !running.length;
      ended.hidden = !endedCards.length;
    }
    // The heading's line: what waits for this person's passkey, failed checks, drafts, what runs.
    function drawNeedsCount() {
      const list = st.pinned.filter((r) => r.card).map((r) => r.card);
      const approvals = st.pinned.filter((r) => !r.card && r.kind === "approval").length;
      const running = st.pinned.filter((r) => !r.card && r.kind !== "approval").length;
      const mine = list.filter((c) => c.state === "ready" && c.may_approve).length + approvals;
      const failed = list.filter((c) => c.state === "failed").length;
      const drafts = list.filter((c) => c.state === "draft").length;
      needsCount.textContent = [mine ? `${mine} waiting for your passkey` : "nothing waits for your passkey",
        failed ? `${failed} check${failed === 1 ? "" : "s"} failed` : null,
        drafts ? `${drafts} draft${drafts === 1 ? "" : "s"}` : null,
        st.delegations.length ? `${plural(st.delegations.length, ["delegation", "delegations"])} in force` : null,
        running ? `${running} running` : null].filter(Boolean).join(" · ");
    }

    function ask(r) {
      const item = st.inbox.get(approvalId(r));
      const approve = r.actions?.find((a) => a.action === "approval-approve");
      const deny = r.actions?.find((a) => a.action === "approval-deny");
      const lines = item?.diff?.length ? item.diff : fallbackLines(r);
      const sub = [r.subtitle, scope ? null : `space ${spaceTitle(r.instance)}`, r.by && `asked by ${r.by}`,
        r.started_ms && `asked ${hm(r.started_ms)} UTC`].filter(Boolean).join(" · ");
      return el("div", { class: "ask", "data-id": r.id },
        el("div", {}, el("div", { class: "ask-t", text: item?.headline || r.title }), el("div", { class: "ask-s", text: sub })),
        el("div", { class: "ask-acts" },
          deny ? button(deny.label || "Deny", () => act(r, deny, item)) : null,
          approve ? button(approve.label || "Approve with passkey", () => act(r, approve, item), { variant: "primary", icon: "key" }) : null),
        lines.length ? el("details", {}, el("summary", { text: "What changes" }), diffBlock(lines)) : null);
    }

    // ---- Active delegations (docs/plans/approval-delegation.md): each lets one agent approve,
    // without the person, a few requests that match its grant exactly, until it expires. The
    // person can revoke one any time, with their passkey; a use already taken stays taken.
    const ahead = (ms) => shell.lib.clockAhead?.(ms) || (ms ? `${hm(ms)} UTC` : "—");
    function drawDelegations() {
      delegBox.replaceChildren(...(st.delegations.length
        ? [el("div", { class: "label", text: "Active delegations" }), ...st.delegations.map(delegation)] : []));
      delegBox.hidden = !st.delegations.length;
    }
    function delegation(d) {
      const left = Number.isInteger(d.uses_left) ? `${plural(d.uses_left, ["use", "uses"])} left` : "uses left unknown";
      const sub = [scope ? null : `space ${spaceTitle(d.instance)}`, left, `expires ${ahead(d.expires_ms)}`, `grant ${d.id}`]
        .filter(Boolean).join(" · ");
      return el("div", { class: "ask", "data-id": `grant:${d.id}` },
        el("div", {}, el("div", { class: "ask-t" }, `${d.grantee || "An agent"} may approve `, code(d.tool || "data_ingest_plan"), ` on ${d.instance}`),
          el("div", { class: "ask-s", text: sub })),
        el("div", { class: "ask-acts" }, button("Revoke…", () => revoke(d), { variant: "danger" })));
    }
    function revoke(d) {
      confirm({
        title: `Revoke: ${d.grantee || "an agent"} approving data_ingest_plan on ${d.instance}`,
        target: [["Delegation", code(d.id)], ["Space", code(d.instance)], ["Agent", d.grantee || "—"],
          ["Left", Number.isInteger(d.uses_left) ? plural(d.uses_left, ["use", "uses"]) : "—"], ["Expires", ahead(d.expires_ms)]],
        effect: EFFECT["grant-revoke"],
        action: "grant-revoke", id: d.id, change: null, danger: true, confirmLabel: "Revoke with passkey",
        onDone: () => setTimeout(() => { if (!ctx.signal.aborted) loadInbox(); }, 0),
      });
    }

    // ---- Cards (docs/plans/console-approvals-home.md): a pinned row that carries `card` is one
    // change to approve. It opens in place: why, what it waits for, its inputs (drawn by kind),
    // its checks, its steps, its facts, and a footer by state. Every call answers the card, which
    // is drawn again from that answer. Secrets stay in the shell's page memory (cards.remember).
    const cards = shell.cards;
    const CARD_STATE = {
      draft: ["plain", "Draft"], checking: ["info", "Checking"], failed: ["bad", "Check failed"], waiting: ["plain", "Waiting"],
      ready: ["accent", "Ready for your passkey"], applying: ["warn", "Applying"], done: ["ok", "Done"], broken: ["bad", "Broken"],
      denied: ["plain", "Denied"], expired: ["plain", "Expired"],
    };
    const WHO = { owner: "owner’s passkey", operator: "owner or operator" };
    const LOCKED = new Set(["applying", "done", "broken", "denied", "expired", "checking"]);
    const MARK = { ok: ["✓", "ok"], fail: ["✕", "bad"], warn: ["!", "warn"], pending: ["–", "no"], running: ["…", "run"] };
    // What the person changed on each card and has not sent yet: { edits: Map(input index →
    // value), busy, err }. Secrets are not here.
    const cardUi = new Map();
    const uiOf = (id) => {
      if (!cardUi.has(id)) cardUi.set(id, { edits: new Map(), busy: null, err: null });
      return cardUi.get(id);
    };
    const isRelink = (c) => (c.writes || []).some((w) => w.action === "linked-relink");
    const cardGroup = (r) => (GROUPS.some((g) => g.id === r.group) && r.group !== "appr" ? r.group
      : ["credential", "ingest"].includes(r.card.kind) ? "data" : "platform");
    const inputs = (c) => (Array.isArray(c.inputs) ? c.inputs : []);
    const sameValue = (a, b) => JSON.stringify(a ?? null) === JSON.stringify(b ?? null);
    const dirty = (c, ui) => [...ui.edits].some(([i, v]) => !sameValue(v, inputs(c)[i]?.value));
    const valueOf = (c, ui, i) => (ui.edits.has(i) ? ui.edits.get(i) : inputs(c)[i]?.value);
    const isMailBackfill = (write) => write?.action === "data-mail-backfill-start";
    const providerName = (id) => ({ gmail: "Gmail", icloud: "iCloud Mail", fastmail: "Fastmail", proton: "Proton Mail" })[id] || id;
    function showInput(c, ui, field) {
      if (!isMailBackfill(c.writes?.[field.write])) return true;
      const i = inputs(c).findIndex((input) => input.write === field.write && input.path === "target.provider");
      const provider = valueOf(c, ui, i);
      if (field.kind === "secret") return provider != null && provider !== "proton";
      if (field.path === "target.export_prefix") return provider === "proton";
      return true;
    }
    const missingSecret = (c, ui) => inputs(c).some((i) =>
      i.kind === "secret" && i.required && showInput(c, ui, i) && !cards.has(c.id, i.write));
    // The state a card shows: as answered, or Checking while it is, or Draft once an input
    // changed since its checks.
    function shownState(c, ui) {
      if (ui.busy === "checking") return "checking";
      if (dirty(c, ui) && ["ready", "failed", "waiting"].includes(c.state)) return "draft";
      return c.state;
    }
    function matches(pattern, value) {
      if (!pattern) return true;
      try { return new RegExp(pattern, "u").test(value); } catch { return true; }
    }
    // Why an input is not ready, or null. A secret is read from the field the person typed in.
    function problemOf(c, ui, input, i, typed) {
      if (input.kind === "secret") {
        const v = typed ?? "";
        if (!v) return input.required && !cards.has(c.id, input.write) ? "" : null;
        return matches(input.pattern, v.trim()) ? null : `Doesn’t look right: ${input.hint || `expected ${input.pattern}`}`;
      }
      const v = valueOf(c, ui, i);
      if (input.kind === "multi") return input.required && !(Array.isArray(v) && v.length) ? (/tool/i.test(`${input.label} ${input.path}`) ? "Pick at least one tool." : "Pick at least one.") : null;
      if (input.kind === "toggle") return null;
      const s = v == null ? "" : String(v);
      if (!s) return input.required ? `${input.label} is required.` : null;
      if (input.kind === "number" && !Number.isFinite(Number(s))) return "A number.";
      return matches(input.pattern, s) ? null : `Doesn’t look right: ${input.hint || `expected ${input.pattern}`}`;
    }
    // The writes with what the person changed: an instance record's change is the record with
    // each value at its path (as the drawers build it); any other change has it at its path.
    function setPath(o, path, v) {
      const keys = path.split(".");
      const last = keys.pop();
      let at = o;
      for (const k of keys) at = at[k] && typeof at[k] === "object" && !Array.isArray(at[k]) ? at[k] : (at[k] = {});
      at[last] = v;
    }
    async function editedWrites(c, ui) {
      const writes = (c.writes || []).map((w) => ({ action: w.action, target: JSON.parse(JSON.stringify(w.target)), change: w.change == null ? null : JSON.parse(JSON.stringify(w.change)) }));
      const byWrite = new Map();
      for (const [i, v] of ui.edits) {
        const input = inputs(c)[i];
        if (!input || input.kind === "secret" || sameValue(v, input.value)) continue;
        if (!byWrite.has(input.write)) byWrite.set(input.write, []);
        byWrite.get(input.write).push([input.path, input.kind === "number" ? Number(v) : v]);
      }
      for (const [w, sets] of byWrite) {
        const write = writes[w];
        if (write.action === "instance-put") {
          const list = await ctx.op("instances_list");
          let record = JSON.parse(JSON.stringify((Array.isArray(list) ? list : []).find((x) => x.id === write.target) || null));
          // The recorded spaces don't hold every card's space.
          if (!record && shell.fixtures) record = { id: write.target };
          if (!record) throw new Error(`The record of ${write.target} couldn’t be read.`);
          for (const [path, v] of sets) setPath(record, path, v);
          write.change = { record: JSON.stringify(record) };
        } else if (isMailBackfill(write)) {
          for (const [path, v] of sets) setPath(write.target, path.slice("target.".length), v === "" ? null : v);
          if (write.target.provider !== "proton") delete write.target.export_prefix;
        } else {
          write.change = write.change && typeof write.change === "object" && !("digest" in write.change) ? write.change : {};
          for (const [path, v] of sets) setPath(write.change, path, v);
        }
      }
      return writes;
    }
    // A card answered by the platform: drawn again where it is.
    function setCard(card) {
      if (!card?.id) return;
      const r = st.pinned.find((x) => x.card?.id === card.id);
      if (card.state === "discarded") {
        if (r) st.pinned = st.pinned.filter((x) => x !== r);
        cardUi.delete(card.id);
        return drawNeeds();
      }
      if (!r) return;
      r.card = card;
      redrawCard(r);
    }
    function redrawCard(r) {
      const node = page.querySelector(`.card[data-card="${CSS.escape(r.card.id)}"]`);
      if (!node) return drawNeeds();
      const focused = document.activeElement?.id && node.contains(document.activeElement) ? document.activeElement.id : null;
      node.replaceWith(cardNode(r));
      drawNeedsCount();
      if (focused) document.getElementById(focused)?.focus({ preventScroll: true });
    }
    async function runCheck(r) {
      const c = r.card;
      const ui = uiOf(c.id);
      ui.busy = "checking";
      ui.err = null;
      open.add(r.id);
      redrawCard(r);
      try {
        if (dirty(c, ui)) await cards.update(c.id, await editedWrites(c, ui));
        const card = await cards.check(c.id);
        ui.edits.clear();
        ui.busy = null;
        setCard(card);
      } catch (err) {
        ui.busy = null;
        ui.err = err.message || String(err);
        redrawCard(r);
      }
    }
    async function discard(r) {
      const ui = uiOf(r.card.id);
      try {
        await cards.discard(r.card.id);
        toast("Card discarded.");
      } catch (err) {
        ui.err = err.message || String(err);
        redrawCard(r);
      }
    }
    async function relink(r) {
      const ui = uiOf(r.card.id);
      ui.err = null;
      try {
        await cards.relink(r.card);
        if (shell.fixtures) {
          // Fixture mode: as if the person came back from Cloudflare's page.
          toast("Cloudflare’s consent page would open here (fixture; nothing was sent). Back on Home, the card checks the token.", "info");
          setTimeout(() => runCheck(r), 600);
        }
      } catch (err) {
        ui.err = err.message || String(err);
        redrawCard(r);
      }
    }
    function deny(r) {
      const c = r.card;
      confirm({
        title: `Deny: ${c.title}`,
        target: [[c.label || "Card", c.title], ["Space", code(c.space)], ["Asked by", c.asked?.by || "—"]],
        effect: "Whoever asked is told it was denied. Nothing runs.",
        action: "approval-deny", id: c.id, change: null, danger: true, confirmLabel: "Deny with passkey",
        onDone: () => setTimeout(() => loadList(), 0),
      });
    }
    function approve(r) {
      cards.approve(r.card, {
        onDone: (done) => {
          if (done?.card) setCard(done.card);
          if (!shell.fixtures) setTimeout(() => { if (!ctx.signal.aborted) loadList(); }, 1500);
        },
      });
    }
    // A card from another card's waits, or from Settings: open and in view.
    function jump(id, { check = false } = {}) {
      const r = st.pinned.find((x) => x.card?.id === id);
      const node = r && page.querySelector(`.card[data-card="${CSS.escape(id)}"]`);
      if (!node) return toast("That card isn’t on this page: it may be another space’s, or done.", "info");
      node.openCard?.();
      node.scrollIntoView({ block: "center", behavior: reduced() ? "auto" : "smooth" });
      node.classList.add("flash");
      setTimeout(() => node.classList.remove("flash"), 1400);
      node.querySelector(".card-hd")?.focus({ preventScroll: true });
      if (check) runCheck(r);
    }

    function inputNode(c, ui, input, i, locked, onProblem) {
      const id = `in-${c.id}-${i}`.replace(/[^\w-]/g, "_");
      const err = el("span", { class: "err", role: "status" });
      const hint = input.hint ? el("small", { text: input.hint }) : null;
      const say = (text) => {
        err.textContent = text || "";
        err.hidden = !text;
      };
      if (input.kind === "secret") {
        const box = el("input", { type: "password", class: "input mono", id, autocomplete: "off", spellcheck: "false", disabled: locked,
          "aria-label": input.label, placeholder: cards.has(c.id, input.write) ? "Typed · kept in this page only" : null });
        const check = () => {
          const v = box.value.trim();
          const p = problemOf(c, ui, input, i, box.value);
          box.classList.toggle("bad", Boolean(v) && Boolean(p));
          say(v ? p : null);
          onProblem();
        };
        box.addEventListener("input", () => {
          const v = box.value.trim();
          cards.remember(c.id, input.write, v && matches(input.pattern, v) ? v : null);
          check();
        });
        box.problem = () => problemOf(c, ui, input, i, box.value);
        say(null);
        return Object.assign(el("label", { class: "field", for: id }, el("span", { text: input.label }), box, hint, err), { problem: box.problem });
      }
      const now = valueOf(c, ui, i);
      const set = (v, redraw) => {
        ui.edits.set(i, v);
        if (redraw) redrawCard(st.pinned.find((x) => x.card?.id === c.id));
        else { say(problemOf(c, ui, input, i)); onProblem(); }
      };
      let node;
      if (input.kind === "toggle") {
        const box = el("input", { type: "checkbox", id, checked: Boolean(now), disabled: locked });
        box.addEventListener("change", () => set(box.checked, true));
        node = el("div", { class: "field" }, el("label", { class: "ap-tick", for: id }, box, el("span", { text: input.label })), hint);
      } else if (input.kind === "multi") {
        const picked = new Set(Array.isArray(now) ? now : []);
        const boxes = (input.choices || []).map((ch, k) => {
          const bid = `${id}-${k}`;
          const box = el("input", { type: "checkbox", id: bid, checked: picked.has(ch), disabled: locked });
          box.addEventListener("change", () => {
            if (box.checked) picked.add(ch); else picked.delete(ch);
            set((input.choices || []).filter((x) => picked.has(x)), true);
          });
          return el("label", { class: "ap-tick", for: bid }, box, el("code", { text: ch }));
        });
        node = el("div", { class: "field", role: "group", "aria-label": input.label }, el("span", { text: input.label }), boxes, hint, err);
      } else if (input.kind === "choice") {
        const select = el("select", { class: "input", id, disabled: locked },
          now == null ? el("option", { value: "", text: "Choose…", selected: true }) : null,
          (input.choices || []).map((ch) => el("option", { value: ch, text: input.path === "target.provider" ? providerName(ch) : ch, selected: String(now) === ch })));
        select.addEventListener("change", () => {
          if (input.path === "target.provider") cards.remember(c.id, input.write, null);
          set(select.value || null, true);
        });
        node = el("label", { class: "field", for: id }, el("span", { text: input.label }), select, hint, err);
      } else {
        const box = el("input", { type: input.kind === "number" ? "number" : "text", class: input.kind === "number" ? "input num" : "input mono", id,
          value: now == null ? "" : String(now), autocomplete: "off", spellcheck: "false", disabled: locked });
        box.addEventListener("input", () => { set(input.kind === "number" ? box.value : box.value.trim(), false); box.classList.toggle("bad", Boolean(problemOf(c, ui, input, i))); });
        box.addEventListener("change", () => redrawCard(st.pinned.find((x) => x.card?.id === c.id)));
        node = el("label", { class: "field", for: id }, el("span", { text: input.label }), box, hint, err);
      }
      node.problem = () => problemOf(c, ui, input, i);
      say(locked ? null : node.problem());
      return node;
    }
    const targetText = (t) => (t == null ? "—" : typeof t === "string" ? t : Object.entries(t).filter(([, v]) => v != null).map(([k, v]) => `${k} ${v}`).join(" · "));
    // A card with nothing to fill in shows its writes as they stand.
    function writesNode(c) {
      if (isRelink(c)) {
        return el("div", { class: "section" },
          el("p", { class: "ap-empty", text: "Continue at Cloudflare opens its consent page for this space’s account. When you come back here, this card checks the token Cloudflare gave: its account, its scopes and when it expires." }),
          diffBlock((c.writes || []).map((w) => ({ op: "note", text: `${w.title || w.action} · ${targetText(w.target)}` }))));
      }
      const lines = (c.writes || []).flatMap((w) => [
        { op: "note", text: `${w.title || w.action} · ${targetText(w.target)}` },
        ...(w.change == null ? [{ op: "note", text: "  filled in on this card" }]
          : typeof w.change === "object" && !Array.isArray(w.change)
            ? Object.entries(w.change).map(([k, v]) => ({ op: "add", text: k === "digest" ? "a value, by its digest" : `${k}: ${typeof v === "string" ? v : JSON.stringify(v)}` }))
            : [{ op: "add", text: JSON.stringify(w.change) }]),
      ]);
      return diffBlock(lines);
    }
    function checksNode(c, state) {
      if (state === "checking") {
        return el("ul", { class: "ck" }, el("li", {}, el("span", { class: "i run", "aria-hidden": "true", text: "…" }),
          el("div", {}, el("b", { text: isRelink(c) ? "Cloudflare" : "Checking" }), el("small", { text: isRelink(c) ? "Reading the token Cloudflare gave…" : "Asking the provider with what you entered…" }))));
      }
      if (!Array.isArray(c.checks)) return el("p", { class: "ap-empty", text: "Not checked yet. Checks run on the server with what you entered, and nothing is stored until you approve." });
      if (!c.checks.length) return el("p", { class: "ap-empty", text: "Nothing to check." });
      return el("ul", { class: "ck" }, c.checks.map((k) => {
        const [mark, tone] = MARK[k.status] || MARK.pending;
        return el("li", {}, el("span", { class: `i ${tone}`, "aria-label": k.status, text: mark }),
          el("div", {}, el("b", { text: k.label }), el("small", { text: k.text }), k.code ? el("code", { class: "rc", text: k.code }) : null));
      }));
    }
    function stepsNode(c, state) {
      const at = state === "applying" ? Number(c.outcome?.step ?? 0) : -1;
      return el("ol", { class: "ap-steps" }, (c.steps || []).map((s, j) =>
        el("li", { class: state === "done" || (at >= 0 && j < at) ? "d" : j === at ? "n" : null, text: s })));
    }
    function footNode(r, c, ui, state, blocked) {
      const note = (text, cls = "note") => el("span", { class: cls, text });
      const relinking = isRelink(c);
      switch (state) {
        case "checking":
          return [el("span", { class: "ap-pk", text: relinking ? "Checking the token from Cloudflare…" : "Checking with the provider…" })];
        case "draft":
        case "failed": {
          const again = state === "failed" || Array.isArray(c.checks);
          if (relinking) {
            return [note(state === "failed" ? "Go back to Cloudflare and choose this space’s account." : "Opens Cloudflare’s consent page. When you come back, this card checks the token it got."),
              button("Discard", () => discard(r), { size: "sm" }),
              Array.isArray(c.checks) ? button("Check again", () => runCheck(r), { size: "sm" }) : null,
              button(state === "failed" ? "Try Cloudflare again" : "Continue at Cloudflare", () => relink(r), { variant: "primary", size: "sm", icon: "ext" })];
          }
          const check = button(again ? "Check again" : "Run checks", () => runCheck(r), { variant: "primary", size: "sm", disabled: blocked(), "data-act": "check" });
          return [note(state === "failed" ? "Fix the field and check again. The provider’s answer stays on the card until then." : "Checks run before anyone can approve."),
            button("Discard", () => discard(r), { size: "sm" }), check];
        }
        case "waiting":
          return [note("Approve unlocks once the cards it waits for are done. Its checks run again then."),
            button("Approve with passkey", null, { variant: "primary", size: "sm", icon: "key", disabled: true })];
        case "ready": {
          if (!c.may_approve) {
            return [note(c.who === "operator" ? "Only an owner’s or an operator’s passkey approves this kind of card." : "Only the owner’s passkey approves this kind of card."),
              button("Approve with passkey", null, { variant: "primary", size: "sm", icon: "key", disabled: true })];
          }
          const missing = missingSecret(c, ui);
          const ok = button("Approve with passkey", () => approve(r), { variant: "primary", size: "sm", icon: "key", disabled: blocked() || missing, "data-act": "approve" });
          return [note(missing ? "Type the secret again above: pigeon never stored it, and your passkey sends it once." : "Your passkey signs this card: the fields, the check results and the steps."),
            button("Deny", () => deny(r), { variant: "danger", size: "sm" }), ok];
        }
        case "applying":
          return [note("Applying. The result comes back to this card and to the timeline.")];
        case "done":
          return [note(c.outcome?.summary || "Done.")];
        case "broken":
          return [note(c.outcome?.error || c.outcome?.summary || "The apply failed.", "note bad-text")];
        case "denied":
          return [note("Denied. Nothing ran.")];
        case "expired":
          return [note("Expired before anyone approved it. Nothing ran.")];
        default:
          return [];
      }
    }
    function cardNode(r) {
      const c = r.card;
      const ui = uiOf(c.id);
      const state = shownState(c, ui);
      const [tone, word] = CARD_STATE[state] || ["plain", stateWord(state)];
      const waits = (c.waits || []).filter((w) => w.state !== "done");
      const pillText = state === "waiting" && waits.length ? `Waits for ${waits.length}` : state === "ready" && !c.may_approve ? (c.who === "owner" ? "Needs the owner" : "Needs an operator") : word;
      const key = r.id;
      const detId = `det-${String(c.id).replace(/[^\w-]/g, "_")}`;
      const asked = c.asked || {};
      const meta = [
        !scope && c.space ? el("span", { text: spaceTitle(c.space) }) : null,
        asked.by ? el("span", { text: `asked by ${asked.via === "agent" ? `agent ${asked.by}` : asked.by}` }) : null,
        c.created_ms ? el("span", { text: `${hm(c.created_ms)} UTC` }) : null,
        el("span", { text: WHO[c.who] || c.who }),
      ];
      const hd = el("button", { type: "button", class: "card-hd", "aria-expanded": String(open.has(key)), "aria-controls": detId },
        el("span", { class: "card-t" }, el("span", { class: "k", text: c.label || cards?.KINDS[c.kind] || c.kind }), c.title),
        pill(pillText, tone), el("span", { class: "card-meta" }, meta));
      const node = el("div", { class: `card g-${cardGroup(r)}${state === "applying" ? " live" : ""}`, "data-id": r.id, "data-card": c.id, id: `card-${c.id}` }, hd);
      const detail = () => {
        const locked = LOCKED.has(state);
        let foot;
        const fields = [];
        const blocked = () => fields.some((f) => f.problem() !== null);
        const onProblem = () => {
          const b = foot?.querySelector("[data-act]");
          if (!b) return;
          const missing = b.dataset.act === "approve" && missingSecret(c, ui);
          b.disabled = blocked() || missing;
        };
        const list = inputs(c).map((input, i) => {
          if (!showInput(c, ui, input)) return null;
          // A secret is asked for while it can still be sent: before checks, and at approve.
          if (input.kind === "secret" && locked) return null;
          const f = inputNode(c, ui, input, i, locked, onProblem);
          fields.push(f);
          return f;
        });
        foot = el("div", { class: "ap-foot" }, footNode(r, c, ui, state, blocked));
        const factsList = [
          ["Space", spaceTitle(c.space)],
          ["Approves", WHO[c.who] || c.who],
          ["Write", (c.writes || []).map((w) => w.action).join(", ")],
          ["Asked", [c.created_ms ? `${hm(c.created_ms)} UTC, ${short(c.created_ms)}` : null, asked.from].filter(Boolean).join(" · ") || "—"],
          c.expires_ms && CARD_STATE[c.state] && cards?.open(c.state) ? ["Expires", `${short(c.expires_ms)}`] : null,
        ].filter(Boolean);
        return el("div", { class: "det ap", id: detId },
          c.why ? el("p", { class: "ap-why", text: c.why }) : null,
          waits.length ? el("div", { class: "ap-waits" }, "Waits for ", waits.map((w, k) => [k ? " and " : "",
            el("a", { href: `#card-${w.id}`, text: w.title, on: { click: (e) => { e.preventDefault(); jump(w.id); } } }),
            ` (${(CARD_STATE[w.state]?.[1] || stateWord(w.state)).toLowerCase()})`])) : null,
          el("div", { class: "ap-cols" },
            el("div", {}, el("div", { class: "ap-h", text: list.some(Boolean) ? "Fields" : "Writes" }), list.some(Boolean) ? list : writesNode(c)),
            el("div", {}, el("div", { class: "ap-h", text: "Checks" }), checksNode(c, state),
              el("div", { class: "ap-h", text: state === "done" ? "What ran" : "On approval, pigeon runs" }), stepsNode(c, state))),
          el("dl", { class: "tl-facts" }, factsList.map(([k, v]) => el("div", { class: String(v).length > 40 ? "wide" : null }, el("dt", { text: k }), el("dd", { text: String(v) })))),
          ui.err ? el("p", { class: "bad-text", role: "alert", text: ui.err }) : null,
          foot);
      };
      const set = (o) => {
        if (o) open.add(key); else open.delete(key);
        node.classList.toggle("open", o);
        hd.setAttribute("aria-expanded", String(o));
        node.querySelector(":scope > .det")?.remove();
        if (o) node.append(detail());
      };
      node.openCard = () => set(true);
      hd.addEventListener("click", () => set(!open.has(key)));
      if (open.has(key)) set(true);
      return node;
    }

    // ---- Actions: the one confirm dialog, then the one write path.
    const DANGER = new Set(["approval-deny", "run-stop", "land-cancel", "site-rollback", "grant-revoke"]);
    const EFFECT = {
      "approval-approve": "Approving runs exactly this once, now, as the caller that asked, if it still holds.",
      "approval-deny": "The caller is told it was denied. Nothing runs.",
      "land-approve": "The landing goes on: it lands on main if its checks pass.",
      "run-stop": "The run stops at its next turn. What it already did stays.",
      "land-cancel": "The landing stops here. Nothing from it lands on main.",
      "site-rollback": "The site serves this release again, now. The newer release is kept.",
      "data-ingest-plan": "Plans the next run. It waits for your approval before anything runs.",
      "grant-revoke": "The agent can no longer approve anything under this delegation. What it already approved stays approved; anything new waits for you.",
    };
    // The one-click actions (A7); any other row action is proposed as a card.
    const ONE_CLICK = new Set(["approval-approve", "approval-deny", "land-approve", "run-stop", "land-cancel", "site-rollback", "site-deploy"]);
    async function act(r, a, item) {
      if (!ONE_CLICK.has(a.action) && cards) {
        try {
          const c = await cards.propose({ space: r.instance, title: `${a.label || stateWord(a.action)}: ${r.title}`, why: EFFECT[a.action] || null,
            writes: [{ action: a.action, target: a.target, change: a.change ?? null }], from: "Home" });
          return cards.show(c);
        } catch (err) {
          return toast(err.message || String(err), "bad");
        }
      }
      const target = typeof a.target === "string" ? a.target : JSON.stringify(a.target ?? null);
      const approving = a.action === "approval-approve" || a.action === "land-approve";
      const label = a.label || stateWord(a.action);
      confirm({
        title: approving ? `Approve: ${item?.headline || r.title}` : `${label}: ${r.title}`,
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
      // An approval an agent made under a delegation, not the person (approval-delegation.md).
      // The timeline marks it with `links.grant` and the deciding agent in `by`, on the row or on
      // the approval that started it.
      const grant = r.links?.grant || by?.links?.grant;
      const agent = r.links?.grant ? r.by : by?.by;
      return el("div", { class: "det", id },
        grant ? el("p", { class: "note", text: `approved by ${agent || "an agent"} under grant ${grant}, not by you` }) : null,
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

    if (cards) {
      const stop = cards.watch((card) => {
        if (ctx.signal.aborted || !card) return;
        if (st.pinned.some((r) => r.card?.id === card.id)) setCard(card);
        // A card done may let another go on: read them again.
        if (["done", "broken"].includes(card.state)) setTimeout(() => { if (!ctx.signal.aborted) loadList(); }, 300);
      });
      ctx.signal.addEventListener("abort", stop);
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
