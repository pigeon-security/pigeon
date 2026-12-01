/* Sessions › Compare: ended runs by model, role and kind, on the home space only, built on the
 * shell's components: one DataTable, inline bars and meters in its cells (P6), no per-view
 * stylesheet (P13). Read (P11): ai_agents_compare. Planner model by kind is read here, in the
 * Kind column (C3); it is set in Platform › Models. Sessions › Live and Cost were retired: the
 * timeline shows live runs, landings and cost (docs/plans/console-timeline.md, phase 8). */
(() => {
  "use strict";
  const shell = window.pigeonShell;
  if (!shell) return;
  const { register, el, bar, meter, segmented, dataTable, href } = shell;

  // Dollars, as $1,234.56, or to four places under a cent.
  const digits = (max) => new Intl.NumberFormat("en-US", { minimumFractionDigits: 2, maximumFractionDigits: max });
  const [cents, fine] = [digits(2), digits(4)];
  const dollars = (v, f = cents) => `${v < 0 ? "-" : ""}$${f.format(Math.abs(v))}`;
  const num = (v) => (typeof v === "number" && Number.isFinite(v) ? v : null);
  const money = (v) => (num(v) === null ? "—" : dollars(v, v !== 0 && Math.abs(v) < 0.01 ? fine : cents));
  const word = (s) => (typeof s === "string" && s ? s[0].toUpperCase() + s.slice(1).replaceAll("_", " ") : "—");
  const pays = (route) => ({ byok: "Own key", credits: "Cloudflare credits", unified: "Cloudflare credits" })[route] || "—";

  // A same-page link to another area, as the shell's own links behave.
  function areaLink(ctx, to, text, cls) {
    const target = { instance: ctx.instance.id, ...to };
    return el("a", { class: cls || null, href: href(target), text, on: { click: (e) => {
      if (e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
      e.preventDefault();
      ctx.nav(target);
    } } });
  }

  // ---- Sessions › Compare: ended runs by model, role and kind, as one table whose outcome and
  // cost columns carry inline bars (P6). Planner rows are by kind (C3).
  const ROLES = ["planner", "executor", "mechanical"];
  const OUTCOMES = [["done", "Done", "ok"], ["failed", "Failed", "bad"], ["over_budget", "Over budget", "warn"], ["stopped", "Stopped", "muted"]];
  function compare(ctx) {
    let role = "all";
    let days = "7";
    let top = 0;
    const roleSelect = el("select", { class: "input", id: "compare-role" },
      ["all", ...ROLES].map((r) => el("option", { value: r, selected: r === role, text: r === "all" ? "All roles" : word(r) })));
    const table = dataTable({
      label: "Model comparison", noun: "the comparison", filter: "Filter models", signal: ctx.signal, empty: "No ended runs match these filters.",
      columns: [
        { label: "Model", cell: (g) => [el("span", { class: "mono", text: g.model || "—" }), el("span", { class: "sub", text: pays(g.route) })] },
        { label: "Role", cell: (g) => word(g.role) },
        { label: "Kind", cell: (g) => (g.kind ? word(g.kind) : el("span", { class: "muted", text: "—" })) },
        { label: "Runs", cls: "num", cell: (g) => String(num(g.runs) ?? "—") },
        { label: "Outcome", cell: (g) => {
          const runs = num(g.runs) || 0;
          const said = OUTCOMES.map(([k, t]) => `${t} ${num(g[k]) ?? 0}`).join(", ");
          return [bar(OUTCOMES.map(([k, , tone]) => ({ value: runs ? (num(g[k]) ?? 0) / runs : 0, tone })), { label: said }),
            el("span", { class: "sub", text: OUTCOMES.map(([k]) => num(g[k]) ?? 0).join(" · ") })];
        } },
        { label: "Median cost", cell: (g) => meter(num(g.cost_usd?.median), top, money(g.cost_usd?.median), { tone: "accent" }) },
        { label: "P90", cls: "num", cell: (g) => money(g.cost_usd?.high) },
        { label: "Total", cls: "num", cell: (g) => money(g.cost_usd?.total) },
        { label: "Med. turns", cls: "num", cell: (g) => String(num(g.turns?.median) ?? "—") },
        { label: "Med. min", cls: "num", cell: (g) => String(num(g.minutes?.median) ?? "—") },
      ],
      load: async () => {
        const data = await ctx.op("ai_agents_compare", { days: Number(days), ...(role === "all" ? {} : { role }) });
        const groups = (Array.isArray(data?.groups) ? data.groups : []).filter((g) => g && typeof g.model === "string");
        top = Math.max(0, ...groups.map((g) => num(g.cost_usd?.median) ?? 0));
        const order = (r) => (ROLES.includes(r) ? ROLES.indexOf(r) : ROLES.length);
        groups.sort((a, b) => order(a.role) - order(b.role) || String(a.kind || "").localeCompare(String(b.kind || "")) || (b.runs ?? 0) - (a.runs ?? 0));
        if (role !== "all") return groups;
        return [...new Set(groups.map((g) => g.role))].flatMap((r) => [
          { group: { planner: "Planners, by kind", executor: "Executors", mechanical: "Mechanical runs" }[r] || word(r) }, ...groups.filter((g) => g.role === r)]);
      },
    });
    roleSelect.addEventListener("change", () => { role = roleSelect.value; table.reload(); });
    const windowSeg = segmented({ label: "Window", value: days, onChange: (id) => { days = id; table.reload(); },
      options: [{ id: "1", title: "1 day" }, { id: "7", title: "7 days" }, { id: "30", title: "30 days" }] });
    return el("div", { class: "view" },
      el("div", { class: "toolbar" }, el("label", { class: "muted", for: "compare-role", text: "Role" }), roleSelect,
        el("span", { class: "muted", text: "Window" }), windowSeg, el("span", { class: "grow" }),
        el("span", { class: "muted", text: "Ended runs only · outcome: done · failed · over budget · stopped" })),
      table,
      el("p", { class: "muted" }, "Model defaults, planner by kind among them, are set in ",
        areaLink(ctx, { area: "platform", view: "models" }, "Platform › Models"), "."));
  }

  register("sessions", "compare", compare);
})();
