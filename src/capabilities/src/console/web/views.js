/* The views of the console shell at /app that live in no other file, and the helpers views share.
 * Each area/view id console_manifest can send has a renderer here or in views/*.js
 * (views/data.js: Storage, Source, Metrics, Email; views/sessions.js: Sessions › Compare;
 * views/site.js: Site; views/capabilities.js: Overview, Capabilities; views/access.js: Access;
 * views/platform.js: Platform). tests/smoke/console.rs (P15) reads every register call and
 * checks them against the manifest's ids. The Inbox view was retired: the timeline's Needs you
 * draws what waits, from inboxItems below (docs/plans/console-timeline.md, phase 8). */
(() => {
  "use strict";
  const shell = window.pigeonShell;
  if (!shell) return;
  const { register, el, tag, code, facts, diffBlock, dataTable } = shell;

  const when = (ms) => (ms ? new Date(ms).toISOString().replace("T", " ").slice(0, 16) + " UTC" : "—");
  const short = (s, n = 12) => String(s || "").slice(0, n);
  const branch = (b) => String(b || "").replace(/^refs\/heads\//, "");
  const show = (v) => (v === undefined || v === null ? "none" : JSON.stringify(v));
  // A time ahead, as the clock shows it and how far off: "14:05 UTC (in 3 h 20 min)".
  function clockAhead(ms) {
    if (!ms) return "—";
    const m = Math.round((ms - Date.now()) / 60000);
    const off = m < 1 ? "passed" : m < 60 ? `in ${m} min` : m < 2880 ? `in ${Math.floor(m / 60)} h ${String(m % 60).padStart(2, "0")} min`
      : `in ${Math.round(m / 1440)} d`;
    return `${when(ms).slice(11)} (${off})`;
  }

  // ---- What waits (P5, M6): every request that waits for this person's passkey, as items the
  // timeline's Needs you draws. app_inbox answers approvals_list's calls, drafts, plans, other,
  // grants and landings, filtered to an instance when it names one (landings only on home); a
  // landing has no deny.
  // A linked plan's lines (docs/plans/plan-changes-only.md): what is in the way, what changes,
  // what waits on the person, and the steps already in place folded under their count. The
  // digest covers every step; an approval asked before `steps` lists its `plan` in full.
  // A kind it does not know is shown as a change, never folded away.
  function planLines(summary) {
    const steps = Array.isArray(summary?.steps) ? summary.steps : null;
    if (!steps) return (summary?.plan || []).map((s) => ({ op: "add", text: String(s) }));
    const of = (keep, op) => steps.filter((s) => keep(s.kind)).map((s) => ({ op, text: String(s.text) }));
    const unchanged = of((k) => k === "unchanged", "note");
    return [...of((k) => k === "stop", "stop"), ...of((k) => !["stop", "notice", "unchanged"].includes(k), "add"),
      ...of((k) => k === "notice", "note"),
      ...(unchanged.length ? [{ op: "fold", text: `${unchanged.length} already in place, unchanged`, lines: unchanged }] : [])];
  }

  function inboxItems(data, home) {
    const by = (caller, actingFor) => (actingFor ? `${caller} for ${actingFor}` : caller || "—");
    // A request a run asked for says which approval's run it follows.
    const follows = (i) => (i.after ? [{ op: "note", text: `asked by the run of approval ${i.after}` }] : []);
    const items = [
      ...(data.calls || []).map((c) => ({
        id: c.id, kind: "Tool call", instance: c.args?.instance || c.instance || c.summary?.instance || home, title: [el("span", { text: "Run " }), code(c.tool)],
        plain: c.tool, by: by(c.caller, c.acting_for), since: c.created_ms, expires: c.expires_ms, action: "approval-approve", deny: true,
        diff: [...follows(c), { op: "note", text: `call digest ${c.digest || "—"}` }],
        effect: c.tool === "source_token"
          ? "Approving lets this exact call run once, if its caller calls again within 10 minutes."
          : "Approving runs this exact call once, now, as its caller. The result shows under Ran on approval.",
        detail: () => el("div", { class: "cols" }, facts([
          c.run && ["Run", code(c.run)],
          ["Asked", when(c.created_ms)],
          ["Call digest", code(c.digest)],
        ]), el("pre", { class: "code", text: JSON.stringify(c.args || {}, null, 2) })),
      })),
      ...(data.drafts || []).map((d) => {
        const changes = d.summary?.changes || [];
        const diff = [...follows(d), { op: "note", text: `record version ${d.summary?.version_from ?? 0} → ${(d.summary?.version_from ?? 0) + 1}` },
          ...changes.flatMap((c) => [c.from != null && { op: "del", text: `${c.path}: ${show(c.from)}` },
            c.to != null && { op: "add", text: `${c.path}: ${show(c.to)}` }].filter(Boolean))];
        return {
          id: d.id, kind: "Space change", instance: d.instance, title: [el("span", { text: "Change " }), el("strong", { text: d.instance })],
          plain: `change to ${d.instance}`, by: by(d.caller, d.acting_for), since: d.created_ms, expires: d.expires_ms,
          action: "approval-approve", deny: true, diff,
          effect: "Approving applies exactly these changes now, unless the space changed since this was proposed. Then the space is planned: a plan with something to do comes back here for your approval.",
          detail: () => diffBlock(diff),
        };
      }),
      ...(data.plans || []).map((p) => {
        const lines = planLines(p.summary);
        return {
          id: p.id, kind: "Linked plan", instance: p.instance, title: [el("span", { text: "Plan for " }), el("strong", { text: p.instance })],
          plain: `plan for ${p.instance}`, by: by(p.caller, p.acting_for), since: p.created_ms, expires: p.expires_ms,
          action: "approval-approve", deny: true, diff: [...follows(p), ...lines],
          // A retire plan deletes what its steps name: each tenant step says the claim and receipt that prove it is the tenant's.
          effect: p.summary?.retire
            ? "Approving runs exactly these retire steps once, now, and deletes what they name. If the account, the record or its inventory no longer gives the same plan, nothing runs."
            : "Approving runs exactly these steps once, now. If the account no longer gives the same plan, nothing runs. Nothing is deleted.",
          detail: () => el("div", { class: "section" }, facts([["Account", code(p.summary?.account_id)], ["Plan digest", code(p.digest)]]),
            diffBlock(lines)),
        };
      }),
      ...(data.other || []).map((o) => {
        const steps = (Array.isArray(o.summary?.plan) ? o.summary.plan : []).map(String);
        return {
          id: o.id, kind: o.kind || "Request", instance: o.instance || home, title: o.title || o.kind, plain: o.title || o.kind,
          by: by(o.caller, o.acting_for), since: o.created_ms, expires: o.expires_ms, action: "approval-approve", deny: true,
          diff: [...follows(o), ...steps.map((s) => ({ op: "add", text: s }))],
          effect: "Approving runs exactly this once, now, as the caller that asked, if it still holds.",
          detail: () => el("div", { class: "section" }, facts([["Digest", code(o.digest)]]),
            el("ol", { class: "steps" }, steps.map((s) => el("li", { text: s })))),
        };
      }),
      // A delegation to grant (docs/plans/approval-delegation.md): the person lets one agent
      // approve requests that match these lines exactly, a few times, until it expires. The
      // lines are the grant's own; the objects are folded under their count and SHA-256.
      ...(data.grants || []).map((g) => {
        const grantee = g.grantee || "the agent";
        const tool = String(g.summary?.tool || "data_ingest_plan");
        const uses = Number.isInteger(g.uses) ? g.uses : Number.isInteger(g.summary?.uses) ? g.summary.uses : null;
        const objects = Array.isArray(g.summary?.objects) ? g.summary.objects.map(String) : [];
        const sha = String(g.objects_sha256 || g.summary?.objects_sha256 || "");
        // The grant's own expiry (`until_ms`), not the request's (`expires_ms`, how long it waits).
        const until = g.until_ms ?? g.summary?.until_ms;
        const diff = [...follows(g), ...(Array.isArray(g.summary?.lines) ? g.summary.lines : []).map((t) => ({ op: "add", text: String(t) })),
          ...(objects.length ? [{ op: "fold", text: `${objects.length} object${objects.length === 1 ? "" : "s"}, SHA-256 ${short(sha)}…`,
            lines: objects.map((o) => ({ op: "note", text: o })) }] : []),
          { op: "note", text: `grant expires ${clockAhead(until)}` }];
        const plain = g.plain || `Let ${grantee} approve ${tool} on ${g.instance}`;
        return {
          id: g.id, kind: "Delegation", instance: g.instance || home, headline: plain,
          title: [el("span", { text: `Let ${grantee} approve ` }), code(tool), el("span", { text: " on " }), el("strong", { text: g.instance })],
          plain, by: by(grantee, g.summary?.acting_for), since: g.created_ms, expires: g.expires_ms,
          action: "approval-approve", deny: true, diff,
          effect: `Approving lets ${grantee} approve, without you, at most ${uses ?? "the number of"} request${uses === 1 ? "" : "s"}${uses == null ? " the lines above name" : ""} that match exactly, until ${clockAhead(until)}. Anything else still waits for you. Revoke any time.`,
          detail: () => el("div", { class: "section" }, facts([["Agent", grantee], ["Grant expires", clockAhead(until)],
            ["Request waits until", clockAhead(g.expires_ms)],
            ["Objects SHA-256", code(sha || "—")]]), diffBlock(diff)),
        };
      }),
      ...(data.landings || []).map((l) => ({
        id: l.id, kind: "Landing", instance: home, title: [el("span", { text: "Land " }), code(branch(l.branch))],
        plain: branch(l.branch), by: l.by || "—", since: l.awaiting_since || l.created_at, expires: null,
        action: "land-approve", deny: false,
        diff: [{ op: "note", text: `commit ${short(l.commit)}` }, { op: "add", text: `land ${branch(l.branch)} on main` }],
        effect: l.needs_approval ? `Why it waits: ${l.needs_approval}` : null,
        detail: () => facts([["Why", l.needs_approval], ["Commit", code(short(l.commit))], ["Started", when(l.created_at)], l.detail && ["Detail", l.detail]]),
      })),
    ];
    // Soonest to expire first; landings, which do not expire, after them, longest waiting first.
    const end = (i) => i.expires || Infinity;
    return items.sort((a, b) => end(a) - end(b) || (a.since || 0) - (b.since || 0));
  }

  // ---- Instances › All instances: every space, home first, as group rows.
  function instancesList(ctx) {
    const sections = (r) => {
      const caps = Object.keys(r).filter((k) => ["publishing", "site_passkeys", "storage", "source", "ci", "observability", "ingest"].includes(k) && r[k]);
      return caps.length ? caps.map((c) => tag(c)) : el("span", { class: "muted", text: "—" });
    };
    return dataTable({
      label: "Spaces", noun: "spaces", filter: "Filter spaces", empty: "No spaces yet.", signal: ctx.signal,
      columns: [
        { label: "Space", cell: (r) => [ctx.nav ? el("a", { href: shell.href({ instance: r.id, area: "overview" }), text: r.title || r.id,
          on: { click: (e) => { if (e.button === 0 && !e.metaKey && !e.ctrlKey) { e.preventDefault(); ctx.nav({ instance: r.id, area: "overview" }); } } } }) : r.title,
        el("span", { class: "sub mono", text: r.id })] },
        { label: "Host", cls: "mono", cell: (r) => r.zones?.[0] || "—" },
        { label: "Worker", cls: "mono", cell: (r) => r.worker || "—" },
        { label: "Capabilities", cell: sections },
        { label: "Record", cls: "num", cell: (r) => (r.version != null ? `v${r.version}` : "—") },
      ],
      load: async () => {
        const list = await ctx.op("instances_list");
        const home = list.filter((r) => r.account?.kind === "home");
        const linked = list.filter((r) => r.account?.kind !== "home");
        return [
          ...(home.length ? [{ group: "Home account" }, ...home] : []),
          ...(linked.length ? [{ group: `Linked accounts (${linked.length})` }, ...linked] : []),
        ];
      },
    });
  }

  // The timeline's Needs you draws a pending approval's change from the same lines.
  shell.lib.inboxItems = inboxItems;
  shell.lib.planLines = planLines;
  shell.lib.clockAhead = clockAhead;

  register("instances", "list", instancesList);
})();
