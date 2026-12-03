/* The settings sheet (docs/plans/console-timeline.md, T10–T15): one per space at
 * /app/<instance>/settings/<tab>, inside the sheet the shell opens (pigeonShell.page("settings",
 * render)). render(ctx) answers the sheet's whole content: its header (.sh-hd, with Close), the
 * sidebar (.sh-nav) and the page (.sh-body). ctx is the shell's { instance (an id), record, tab
 * (null: Overview), signal, op, manifest() (async), go(tab, {replace}), close(), refresh() }:
 * - The sidebar: the space's name, Access, then a Capabilities heading with Overview and one tab
 *   per area that is on (console_manifest's capability_areas).
 * - Access: people, passkeys and apps (views/access.js's renderers).
 * - Overview: a facts line (the account, the Worker, zones, the record's version, Metrics, where
 *   mail forwards), then every area with its parts as tags and one Enable or Disable; Platform
 *   is the home space's, with no switch.
 * - An area page: one section per part. A part that is on shows what it holds (sites and
 *   releases, buckets, sources, mailboxes, the repository and CI, keys and tokens, spaces) and
 *   its options, the capability drawer drawn in place (views/options.js); a part that is off
 *   shows its name, Off and Enable. An area that is off opens as a preview with one Enable.
 * - Data › Mail: the forwarding panel. Its edits wait in a bar, "N changes not saved", and are
 *   saved together under one passkey.
 * The sheet only reads (docs/plans/console-approvals-home.md, A8). Each changeable value has
 * Change… (Enable…, Disable…, Relink…, Set…): it proposes a card on Home with the writes the
 * old control made, an area's Enable or Disable and the forwarding each the record change the
 * platform plans (app_area_plan, app_email_forward_plan) through instance-put, and Home opens
 * on that card. Where a card is already open for it, the control says so and opens that card.
 * Overview has the space's Cloudflare account, with Relink… and shared Sites reviews. */
(() => {
  "use strict";
  const shell = window.pigeonShell;
  if (!shell) return;
  const { el, pill, tag, code, button, facts, panel, segmented, input, field, strip, dataTable, toast } = shell;
  const cards = shell.cards;

  const ABOUT = {
    site: "Publish a site, choose who can visit it, and the hosts it answers on.",
    data: "Your records: buckets, the sources copied into them, and mail.",
    code: "A repository pigeon reads and lands to, with test and deploy jobs.",
    platform: "Keys and tokens, agents and spaces for the whole platform.",
  };
  // What a part that is off would hold, in a line.
  const OFF = {
    publishing: "Build a site from the repository and serve it from its own bucket, with releases you can roll back.",
    site_passkeys: "Let only the visitors you invite sign in to the site, each with their own passkey.",
    redirects: "Send a host you own somewhere else.",
    data: "The space’s data store: a bucket and a database in its account, where records land.",
    "data-read": "Read the objects of one approved bucket in another storage account.",
    "data-ingest": "Copy whole buckets from Backblaze B2, DigitalOcean Spaces or Scaleway into the store, with dry runs and resumable runs. Every run keeps an audit, always.",
    "data-email": "Receive mail at addresses on the space’s domain, kept as records and forwarded to you.",
    "data-ingest-email": "Import historical mail from a read-only IMAP client.",
    digitalocean: "Run long or large copies on a DigitalOcean Droplet, and read from Spaces buckets.",
    source: "Read the space’s repository, so agents can push branches and land changes.",
    ci: "Run test and deploy jobs on every landing.",
  };
  const AREA_STATE = { on: ["On", "ok"], partial: ["Partly on", "info"], off: ["Off", "plain"] };
  const when = (t) => {
    const ms = typeof t === "number" ? t : Date.parse(t || "");
    return Number.isFinite(ms) ? new Date(ms).toISOString().replace("T", " ").slice(0, 16) : "—";
  };
  const short = (s, n = 9) => (s ? String(s).slice(0, n) : "—");
  const getAt = (r, path) => path.split(".").reduce((o, k) => (o == null ? undefined : o[k]), r);
  const fail = (err) => el("p", { class: "bad-text", role: "status", text: `Couldn’t read this just now: ${err?.message || err}` });
  const loading = () => el("p", { class: "muted", role: "status", text: "Loading…" });
  // A node filled once `load` answers, with `show(answer)`.
  function later(load, show) {
    const node = el("div", { class: "section" }, loading());
    Promise.resolve().then(load).then((v) => node.replaceChildren(show(v)), (err) => node.replaceChildren(fail(err)));
    return node;
  }

  async function render(ctx) {
    const inst = typeof ctx.instance === "object" && ctx.instance ? ctx.instance : { id: ctx.instance };
    const id = inst.id;
    const op = (name, args) => (ctx.op ? ctx.op(name, args) : shell.op(name, args));
    const signal = ctx.signal || new AbortController().signal;
    let manifest = null;
    try {
      manifest = typeof ctx.manifest === "function" ? await ctx.manifest() : ctx.manifest || null;
    } catch { manifest = null; }
    if (!Array.isArray(manifest?.capability_areas)) manifest = null;
    let record = ctx.record || null;
    let tab = ctx.tab || "overview";
    if (!ctx.tab) ctx.go?.("overview", { replace: true });
    const heading = el("h2", { tabindex: "-1" });
    const nav = el("nav", { class: "sh-nav", "aria-label": "Settings pages" });
    const body = el("div", { class: "sh-body" });
    const root = document.createDocumentFragment();
    root.append(el("div", { class: "sh-hd" }, heading,
      ctx.close ? button("Close", () => ctx.close(), { variant: "ghost", size: "sm" }) : null), nav, body);
    // The view ctx the reused renderers (views/access.js) take.
    const viewCtx = { instance: { ...inst, title: manifest?.instance?.title || id, home: Boolean(manifest?.instance?.home ?? inst.home) }, op, signal, refresh: () => reload() };
    const records = window.pigeonRecord;
    const options = window.pigeonOptions;
    const edits = records?.edits(viewCtx, id);
    let inlineOpen = null;

    const areas = () => (Array.isArray(manifest?.capability_areas) ? manifest.capability_areas : []);
    const areaOf = (aid) => areas().find((a) => a.id === aid) || null;
    const partsOf = (a) => (a.sections || []).flatMap((s) => s.parts || []);
    const title = () => manifest?.instance?.title || inst.title || id;
    const isHome = () => Boolean(manifest?.instance?.home ?? inst.home);

    // A tab is a URL (/app/<id>/settings/<tab>): the shell draws the sheet again for it.
    function go(next) {
      inlineOpen?.close();
      if (ctx.go) return ctx.go(next);
      tab = next;
      draw();
    }
    // After a write: the shell forgets its manifest, and the sheet reads its own again.
    async function reload(written = true) {
      if (written) ctx.refresh?.();
      try {
        const [m, list] = await Promise.all([op("console_manifest", { instance: id }), op("instances_list")]);
        manifest = m;
        record = (Array.isArray(list) ? list : []).find((r) => r.id === id) || null;
        draw();
      } catch (err) {
        if (!signal.aborted) body.replaceChildren(fail(err), button("Retry", () => reload(), { size: "sm" }));
      }
    }

    function draw() {
      heading.textContent = `Settings · ${title()}`;
      const on = areas().filter((a) => a.state !== "off" || (a.home_only && isHome()));
      const link = (to, text) => el("button", { type: "button", "aria-current": tab === to ? "page" : "false", text, on: { click: () => go(to) } });
      nav.replaceChildren(
        el("div", { class: "label", text: title() }),
        link("access", "Access"),
        el("div", { class: "label", text: "Capabilities" }),
        link("overview", "Overview"),
        ...(on.length ? on.map((a) => link(a.id, a.title)) : [el("span", { class: "muted", text: "None on" })]));
      const area = areaOf(tab);
      // Not `heading`: that name is the sheet's title, set at the top of this same function.
      const pageHead = (text) => el("div", { class: "page-head" }, el("h2", {}, text, el("span", { class: "muted", text: ` · ${title()}` })));
      if (tab === "access") body.replaceChildren(pageHead("Access"), accessPage());
      else if (area) body.replaceChildren(pageHead(area.title), areaPage(area));
      else body.replaceChildren(pageHead("Overview"), overview());
    }

    // ---- Access: people, passkeys and apps.
    function accessPage() {
      const access = window.pigeonAccess;
      if (!access) return el("p", { class: "muted", text: "Access isn’t available in this console." });
      return el("div", {},
        el("p", { class: "muted", text: "People and apps are the platform’s, shared by every space; each person’s role on this space is under their row." }),
        access.people(viewCtx));
    }

    // ---- An area's Enable or Disable: one record change, planned by the platform, proposed as
    // a card.
    function areaChange(a, on, label) {
      const verb = on ? "Enable" : "Disable";
      return cards.control({
        space: id, kind: "record", title: `${verb} ${a.title} on ${title()}`, from: `Settings › ${a.title}`,
        why: `${on ? "Turns the area’s parts on" : "Turns the area’s parts off"} in one record change: ${partsOf(a).map((p) => p.title).join(", ")}. ${on ? "Each part keeps its own component and version pin." : "Nothing in the account is deleted."}`,
        match: [{ action: "instance-put", target: id }], label: label || `${verb}…`,
        writes: async () => {
          const plan = await op("app_area_plan", { instance: id, area: a.id, on });
          return [{ action: "instance-put", target: plan.instance,
            change: { record: plan.record, digest: plan.digest, ...(plan.jobs_audit ? { jobs_audit: plan.jobs_audit } : {}) } }];
        },
      });
    }

    // ---- The Cloudflare account, with link and shared Sites reviews that propose cards on Home.
    function accountPanel() {
      const head = el("div", { class: "section-head" }, el("h3", { text: "Cloudflare account" }));
      const body = el("div", {}, loading());
      const relink = cards.control({
        space: id, kind: "link", title: `Relink Cloudflare for ${title()}`, from: "Settings › Overview",
        why: "A new token from Cloudflare for this space’s account, checked before it replaces the current link.",
        writes: [{ action: "linked-relink", target: id, change: null }], label: "Relink…",
      });
      op("app_linked_details", { instance: id }).then((d) => {
        if (signal.aborted) return;
        const l = d?.link || {};
        const ok = l.status === "linked" && !l.error;
        const reviews = records?.sharedSitesReviews(viewCtx, record, l);
        head.replaceChildren(el("h3", { text: "Cloudflare account" }), pill(l.status ? l.status.replace(/^./, (c) => c.toUpperCase()) : "Unknown", ok ? "ok" : l.status === "not linked" ? "warn" : "bad"),
          el("span", { class: "grow" }), relink);
        body.replaceChildren(facts([
          ["Account", l.account_name ? [l.account_name, " ", code(l.account_id || "")] : code(l.account_id || "—")],
          ["Scopes", l.scope ? el("span", { class: "toolbar" }, String(l.scope).split(/[\s,]+/).filter(Boolean).map((x) => tag(x))) : "—"],
          ["Linked", [l.linked_ms ? when(l.linked_ms) + " UTC" : "—", l.linked_by ? `, by ${l.linked_by}` : ""].join("")],
          l.access_expires_ms ? ["Access expires", `${when(l.access_expires_ms)} UTC`] : null,
        ].filter(Boolean)), ...[l.error && el("p", { class: "bad-text", text: l.error }), reviews].filter(Boolean));
      }, (err) => { head.append(el("span", { class: "grow" }), relink); body.replaceChildren(fail(err)); });
      head.append(el("span", { class: "grow" }), relink);
      return el("section", { class: "panel" }, head, body);
    }

    // ---- Overview: the facts line and every area.
    function overview() {
      const r = record;
      const mail = r && getAt(r, "data.email");
      const forwardTo = mail?.forward?.to;
      const metrics = r?.worker && r?.observability?.state === "enabled";
      const factsLine = el("p", { class: "toolbar sheet-facts" },
        el("span", { text: isHome() ? "Home account" : "Linked account" }),
        r?.worker ? el("span", {}, "Worker ", code(r.worker)) : el("span", { class: "muted", text: "No Worker yet" }),
        el("span", { text: (r?.zones || []).length ? r.zones.join(", ") : "No zones" }),
        r ? el("span", { text: `Record v${r.version ?? 0}` }) : null,
        r?.worker ? el("span", { text: metrics ? "Metrics on" : "Metrics follow the Worker" }) : null,
        mail ? button(forwardTo ? `Mail forwards to ${forwardTo}` : "Mail is kept, not forwarded", () => go("data"), { variant: "ghost", size: "sm" }) : null);
      const own = areas().filter((a) => !a.home_only);
      const rows = areas().map((a) => {
        const parts = partsOf(a);
        const [stateText, tone] = AREA_STATE[a.state] || AREA_STATE.off;
        const acts = a.home_only
          ? [pill("Home space", "plain")]
          : [pill(stateText, tone),
            a.state !== "on" ? areaChange(a, true, a.state === "off" ? "Enable…" : "Enable all…") : null,
            a.state !== "off" ? areaChange(a, false) : null];
        return el("div", { class: "item" },
          el("div", { class: "item-main" },
            el("button", { type: "button", class: "btn btn-ghost btn-sm", text: a.title, on: { click: () => go(a.id) } }),
            el("small", { text: ABOUT[a.id] || "" }),
            el("span", { class: "toolbar" }, parts.map((p) => el("span", { class: p.on ? "tag" : "tag off", title: p.on ? "On" : "Off", text: p.title })))),
          el("div", { class: "item-acts" }, acts));
      });
      return el("div", { class: "view" },
        factsLine,
        isHome() ? null : accountPanel(),
        el("div", { class: "section-head" }, el("h3", { text: "Capabilities" }),
          el("span", { class: "muted", text: `${own.filter((a) => a.state !== "off").length} of ${own.length} on` })),
        panel(null, rows),
        el("p", { class: "ro-note", text: "Read-only. Enable…, Disable…, Change… and Relink… each propose a card on Home, where it is checked and approved with a passkey. Nothing on this sheet saves anything." }));
    }

    // ---- An area page.
    function areaPage(a) {
      const off = a.state === "off" && !a.home_only;
      const sections = (a.sections || []).map((s) => el("div", { class: "section" },
        s.title ? el("h3", { text: s.title }) : null,
        (s.parts || []).map((p) => partSection(a, p, off))));
      return el("div", { class: "view" },
        el("p", { class: "ink2", text: ABOUT[a.id] || "" }),
        sections,
        a.home_only ? null
          : off ? strip("neutral",
            el("span", { class: "grow" }, el("strong", { text: `${a.title} is off for ${title()}. ` }),
              "A preview of what it holds. Enabling turns its parts on in one record change."),
            areaChange(a, true, `Enable ${a.title}…`))
            : el("div", { class: "toolbar" }, areaChange(a, false, `Disable ${a.title}…`)));
    }

    // One part: on, what it holds and its options in place; off, its name, Off and Enable.
    function partSection(a, p, preview) {
      const slot = el("div", {});
      const head = el("div", { class: "section-head" },
        el("h3", { text: p.title }),
        pill(p.on ? "On" : "Off", p.on ? "ok" : "plain"),
        el("span", { class: "grow" }));
      if (!p.on) {
        if (!preview) head.append(p.can_enable ? button("Enable…", () => manage(p.name, null), { size: "sm" }) : el("span", { class: "muted", text: "Not offered here" }));
        return el("section", { class: "panel" }, head, OFF[p.name] ? el("p", { class: "muted", text: OFF[p.name] }) : null);
      }
      const toggle = button("Change…", () => {
        if (slot.firstChild) { inlineOpen?.close(); return; }
        manage(p.name, slot, toggle);
      }, { size: "sm", "aria-expanded": "false" });
      head.append(toggle);
      return el("section", { class: "panel" }, head, holds(a, p), slot);
    }

    // The capability drawer: in place (`into`) or over the page, with this sheet's Enable and
    // Disable as the Capabilities view makes them: one record diff, through instance-put.
    function manage(capability, into, toggle) {
      if (!options || !edits) return toast("The capability options aren’t available in this console.", "bad");
      const handle = options.drawer({
        instance: id, capability, edits, into,
        onChanged: () => setTimeout(reload, 0),
        onEnable: (answer) => enablePart(answer),
        onDisable: (answer) => disablePart(answer),
      });
      if (into) {
        inlineOpen = handle;
        toggle?.setAttribute("aria-expanded", "true");
        handle.onClose = () => { toggle?.setAttribute("aria-expanded", "false"); if (inlineOpen === handle) inlineOpen = null; };
      }
    }
    async function enablePart(answer) {
      const r = await edits.load();
      if (!r) return toast("The record couldn’t be read.", "bad");
      if (answer.on_kind === "entry") records.entry(answer.field);
      const next = edits.clone(r);
      edits.setAt(next, answer.field, { ...(edits.getAt(r, answer.field) || {}), ...(answer.enable || {}) });
      edits.put({
        record: r, next, title: `Enable ${answer.title || answer.capability} on ${title()}`,
        target: [["Capability", code(answer.capability)]],
        effect: "Turns this part on with its defaults.", onDone: () => setTimeout(reload, 0),
      });
    }
    async function disablePart(answer) {
      const r = await edits.load();
      if (!r) return toast("The record couldn’t be read.", "bad");
      const next = edits.clone(r);
      for (const f of [answer.field, ...(answer.danger?.also_remove_fields || [])]) edits.delAt(next, f);
      edits.put({
        record: r, next, title: `Disable ${answer.title || answer.capability} on ${title()}`, danger: true,
        target: [["Capability", code(answer.capability)], answer.danger?.also_removes?.length && ["Also disables", answer.danger.also_removes.join(", ")]].filter(Boolean),
        effect: answer.danger?.effect, onDone: () => setTimeout(reload, 0),
      });
    }

    // ---- What a part that is on holds.
    function holds(a, p) {
      const r = record || {};
      switch (p.name) {
        case "publishing": return el("div", {},
          dataTable({ label: "Sites", noun: "sites", empty: "No sites in the record.", signal, load: r.sites || [],
            columns: [
              { label: "Site", cls: "mono", cell: (s) => s.name },
              { label: "Built from", cell: (s) => s.template || s.build || "the repository" },
              { label: "Bucket", cls: "mono", cell: (s) => s.bucket || "—" },
            ] }),
          later(() => op("site_releases", { instance: id, limit: 5 }), (d) => dataTable({
            label: "Releases", noun: "releases", empty: "Nothing published yet.", signal, load: d?.releases || [],
            columns: [
              { label: "Release", cls: "mono", cell: (x) => short(String(x.release || "").replace(/^release-/, ""), 12) },
              { label: "Commit", cls: "mono", cell: (x) => short(x.commit) },
              { label: "Template", cell: (x) => (x.template ? `${x.template}@${x.template_version || "?"}` : "—") },
              { label: "", cell: (x) => (x.live ? pill("Live", "ok") : "") },
            ] })));
        case "site_passkeys": return dataTable({ label: "Gated sites", noun: "sites", signal,
          load: Object.entries(getAt(r, "site.passkeys") || {}).map(([name, s]) => ({ name, allow: s?.allow || [] })),
          columns: [{ label: "Site", cls: "mono", cell: (s) => s.name }, { label: "Visitors may", cell: (s) => s.allow.join(", ") || "—" }] });
        case "redirects": return dataTable({ label: "Redirects", noun: "redirects", signal,
          load: getAt(r, "network.redirects") || [],
          columns: [
            { label: "Host", cls: "mono", cell: (x) => x.host || x.from || "—" },
            { label: "Goes to", cls: "mono", cell: (x) => x.to || x.url || "—" },
          ] });
        case "data": return el("div", {},
          dataTable({ label: "Buckets", noun: "buckets", empty: "No buckets in the record.", signal,
            load: [
              ...(r.sites || []).map((s) => ({ name: s.bucket, use: `Site releases for ${s.name}` })),
              getAt(r, "jobs.audit_bucket") && { name: getAt(r, "jobs.audit_bucket"), use: "Job audit" },
              getAt(r, "data.backup.bucket") && { name: getAt(r, "data.backup.bucket"), use: "Backup (B2)" },
            ].filter(Boolean),
            columns: [{ label: "Bucket", cls: "mono", cell: (b) => b.name }, { label: "Used for", cell: (b) => b.use }] }),
          later(() => op("app_mail_backfill_accounts", { instance: id }), (d) => dataTable({
            label: "Connected email accounts", noun: "mailboxes", empty: "No historical mailbox imports yet.", signal,
            filter: "Filter by mailbox or account",
            load: (d?.accounts || []).flatMap((a) => a.folders?.length
              ? a.folders.map((f) => ({ ...a, folder: f }))
              : [a]),
            columns: [
              { label: "Account", cls: "mono", cell: (a) => a.account },
              { label: "Mailbox", cell: (a) => a.folder?.mailbox || "—" },
              { label: "Examined", cell: (a) => a.folder?.counts?.examined ?? "—" },
              { label: "Provider", cell: (a) => ({ gmail: "Gmail", icloud: "iCloud Mail", fastmail: "Fastmail", proton: "Proton Mail" })[a.provider] || a.provider || "—" },
              { label: "Last import", cell: (a) => [a.dry_run && "Dry run", String(a.state || a.status || "—").replaceAll("_", " ")].filter(Boolean).join(" · ") },
              { label: "Credential", cell: (a) => a.provider === "proton" ? "Staged export" : ({ available: "Set for run", released: "Released" })[a.credential_state] || "—" },
              { label: "Updated (UTC)", cell: (a) => when(a.updated_ms) },
            ],
          })));
        case "data-read": {
          const store = getAt(r, "data.read.store");
          return el("div", {},
            facts([["Account", store ? code(store) : "—"], ["Bucket", code(getAt(r, "data.read.bucket") || "—")], ["Prefix", code(getAt(r, "data.read.prefix") || "/")]]),
            store ? later(() => op("data_read_list_buckets", { account: store }), (d) => {
              const list = Array.isArray(d) ? d : d?.buckets || [];
              return dataTable({ label: `Buckets in ${store}`, noun: "buckets", signal, load: list.map((b) => (typeof b === "string" ? { name: b } : b)),
                columns: [{ label: "Bucket", cls: "mono", cell: (b) => b.name || "—" }] });
            }) : null);
        }
        case "data-ingest": return el("div", {},
          later(() => op("data_ingest_connections", { instance: id }), (d) => dataTable({
            label: "Sources", noun: "sources", empty: "No sources yet: add one in the options.", signal, load: d?.connections || [],
            columns: [
              { label: "Source", cls: "mono", cell: (c) => c.name },
              { label: "Where", cell: (c) => [c.binding?.provider || c.binding?.kind, c.binding?.bucket].filter(Boolean).join(" · ") || "—" },
              { label: "Key", cell: (c) => (c.state === "configured" || c.state === "owning_account" ? pill("Set", "ok") : pill("Needs a key", "warn")) },
            ] })),
          el("div", { class: "item" }, el("div", { class: "item-main" },
            el("strong", {}, "Audit ", pill("Always on", "ok")),
            el("small", { text: getAt(r, "jobs.audit_bucket")
              ? `Every run writes what it read, wrote and skipped to ${getAt(r, "jobs.audit_bucket")}.`
              : "Every run keeps an audit; turning Data on sets up its bucket." }))),
          el("p", { class: "muted", text: "Runs show on the timeline." }));
        case "data-email": return mailSection(r);
        case "source": return later(() => op("source_resolve_revision", { instance: id }), (d) => facts([
          ["Repository", code(repoText(r.repo))], ["Default branch at", code(short(d?.commit, 12))]]));
        case "ci": return later(() => op("ci_jobs", { instance: id, limit: 5 }), (d) => dataTable({
          label: "Recent CI jobs", noun: "jobs", empty: "No jobs yet.", signal, load: d?.jobs || [],
          columns: [
            { label: "Job", cls: "mono", cell: (j) => j.job },
            { label: "State", cell: (j) => pill(j.state, j.state === "passed" ? "ok" : j.state === "failed" ? "bad" : "info") },
            { label: "Commit", cls: "mono", cell: (j) => short(j.commit) },
            { label: "Task", cell: (j) => j.task || "—" },
          ] }));
        case "secrets": return window.pigeonAccess ? window.pigeonAccess.secrets(viewCtx) : el("span");
        case "proxy": return window.pigeonAccess ? window.pigeonAccess.tokens(viewCtx) : el("span");
        case "instances": return later(() => op("instances_list"), (list) => dataTable({
          label: "All spaces", noun: "spaces", signal, load: Array.isArray(list) ? list : [],
          columns: [
            { label: "Space", cell: (s) => [el("strong", { text: s.title || s.id }), el("span", { class: "sub mono", text: s.id })] },
            { label: "Account", cell: (s) => (s.account?.kind === "home" ? "Home account" : "Linked account") },
            { label: "Worker", cls: "mono", cell: (s) => s.worker || "—" },
            { label: "Version", cls: "num", cell: (s) => String(s.version ?? 0) },
          ] }));
        default: return el("p", { class: "muted", text: "Its settings are under Options." });
      }
    }
    const repoText = (repo) => (!repo?.kind ? "none" : repo.kind === "github" ? `github:${repo.full_name}` : `${repo.kind}:${repo.namespace}/${repo.repo}`);

    // ---- Data › Mail: forwarding, edited in place and saved together under one passkey.
    function mailSection(r) {
      const mail = getAt(r, "data.email") || {};
      const recipientMailboxes = mail.recipient_mailboxes === true;
      const base = {
        to: mail.forward?.to || null,
        skip: [...(mail.forward?.skip || [])].sort(),
        scope: mail.forward?.scope || "listed",
        per: Object.fromEntries((mail.addresses || []).map((x) => [x.local, x.forward || null])),
      };
      const draft = JSON.parse(JSON.stringify(base));
      let editing = null;
      let verified = new Map();
      const node = el("div", { class: "opt-stack" });
      const counts = new Map();
      // The changes, in the order app_email_forward_plan applies them.
      function changes() {
        if (recipientMailboxes) {
          const change = {};
          if (base.to !== draft.to) change.to = draft.to;
          if (base.skip.join(",") !== draft.skip.join(",")) change.skip = draft.skip;
          return Object.keys(change).length ? [change] : [];
        }
        const out = [];
        for (const local of Object.keys(base.per)) if (!(local in draft.per)) out.push({ local, remove: true });
        for (const [local, to] of Object.entries(draft.per)) {
          if (!(local in base.per)) out.push(to ? { local, add: true, to } : { local, add: true });
          else if ((base.per[local] || null) !== (to || null)) out.push({ local, to: to || null });
        }
        if (base.to !== draft.to) out.push({ to: draft.to });
        if (base.scope !== draft.scope) out.push({ scope: draft.scope });
        return out;
      }
      const words = (c) => (recipientMailboxes ? [
        "to" in c ? (c.to ? `Forward to ${c.to}` : "Forwarding off") : null,
        "skip" in c ? (c.skip.length ? `Skip ${c.skip.join(", ")}` : "No mailboxes skipped") : null,
      ].filter(Boolean).join(" · ") : c.remove ? `remove ${c.local}`
        : c.add ? `add ${c.local}${c.to ? ` → ${c.to}` : ""}`
          : c.local ? `${c.local}: ${c.to || "the default"}`
            : c.scope ? `scope: ${c.scope === "all" ? "all mail, with catch-all" : "listed addresses only"}`
              : `default: ${c.to || "no forwarding"}`);
      const state = (email) => (!email ? null : verified.has(email)
        ? (verified.get(email) ? pill("Verified", "ok") : pill("Not verified yet", "warn")) : null);
      function editor(key, label, value, placeholder) {
        const box = input({ type: "email", value: value || "", placeholder, "aria-label": label, autocomplete: "off", spellcheck: "false" });
        const done = () => {
          const v = box.value.trim().toLowerCase() || null;
          if (key === "*default") draft.to = v;
          else draft.per[key] = v;
          editing = null;
          draw();
        };
        box.addEventListener("keydown", (e) => { if (e.key === "Enter") { e.preventDefault(); done(); } });
        setTimeout(() => box.focus(), 0);
        return el("div", { class: "toolbar" }, field({ label, control: box, hint: "A new address gets a verification link from Cloudflare first." }),
          button("Done", done, { size: "sm", variant: "primary" }), button("Cancel", () => { editing = null; draw(); }, { size: "sm" }));
      }
      function saveBar() {
        const list = changes();
        return list.length ? el("div", { class: "diffbar sheet-savebar", role: "status" },
          el("div", { class: "grow" }, el("strong", { text: `${list.length} change${list.length === 1 ? "" : "s"} not saved` }),
            el("small", { class: "muted", text: ` · ${list.map(words).join(" · ")}` })),
          button("Discard", () => { Object.assign(draft, JSON.parse(JSON.stringify(base))); editing = null; draw(); }, { size: "sm" }),
          button("Propose on Home", () => save(list), { size: "sm", variant: "primary" })) : null;
      }
      function destinationPanel(description, scope = null) {
        const label = recipientMailboxes ? "Destination" : "Default destination";
        return panel(null,
          el("div", { class: "section-head" }, el("h3", { text: "Forwarding" }), draft.to ? pill("On", "ok") : pill("Off", "plain")),
          el("p", { class: "ink2", text: description }),
          el("div", { class: "toolbar" },
            el("span", { class: "label", text: label }),
            draft.to ? [code(draft.to), " ", state(draft.to)] : el("span", { class: "muted", text: "None" }),
            el("span", { class: "grow" }),
            button(draft.to ? "Change" : "Set", () => { editing = "*default"; draw(); }, { size: "sm" }),
            draft.to ? button("Stop forwarding", () => { draft.to = null; editing = null; draw(); }, { size: "sm", variant: "danger" }) : null),
          editing === "*default" ? editor("*default", label, draft.to, "you@example.com") : null,
          scope);
      }
      function drawRecipientMailboxes() {
        const box = input({ placeholder: "billing", "aria-label": "Mailbox to skip", autocomplete: "off", spellcheck: "false" });
        const add = () => {
          const local = box.value.trim().toLowerCase();
          if (!/^[a-z0-9._-]{1,64}$/.test(local) || local.startsWith(".") || local.endsWith(".") || local === "catch-all") {
            return toast("Use 1 to 64 letters, digits, dots, underscores or hyphens. Dots belong inside the name and catch-all is reserved.", "bad");
          }
          if (draft.skip.includes(local)) return toast(`${local} is already skipped.`, "bad");
          draft.skip = [...draft.skip, local].sort();
          editing = null;
          draw();
        };
        box.addEventListener("keydown", (event) => { if (event.key === "Enter") { event.preventDefault(); add(); } });
        if (editing === "*skip") setTimeout(() => box.focus(), 0);
        const forwarded = draft.to
          ? `Mail goes to ${draft.to}${draft.skip.length ? " except for the mailboxes below" : ""}.`
          : "Mail is kept here and not forwarded";
        node.replaceChildren(
          destinationPanel(forwarded),
          panel(null,
            el("div", { class: "section-head" },
              el("h3", { text: "Skip forwarding" }),
              el("span", { class: "grow" }),
              editing === "*skip" ? null : button("Add mailbox", () => { editing = "*skip"; draw(); }, { size: "sm" })),
            el("p", { class: "ink2", text: "Enter the local part before @. Tagged addresses such as billing+receipts use the same mailbox as billing." }),
            editing === "*skip" ? el("div", { class: "toolbar" }, field({ label: "Mailbox to skip", control: box }),
              button("Add", add, { size: "sm", variant: "primary" }),
              button("Cancel", () => { editing = null; draw(); }, { size: "sm" })) : null,
            draft.skip.length ? el("ul", {}, draft.skip.map((local) => el("li", {},
              el("div", { class: "toolbar" }, code(local), el("span", { class: "grow" }),
                button(`Remove ${local}`, () => { draft.skip = draft.skip.filter((item) => item !== local); draw(); }, { size: "sm", variant: "ghost" })))))
              : el("p", { class: "muted", text: "No mailboxes skipped." })),
          saveBar());
      }
      function draw() {
        if (recipientMailboxes) return drawRecipientMailboxes();
        const forwarded = draft.to ? `${draft.scope === "all" ? "All mail, including catch-all," : "Mail to listed addresses"} goes to ${draft.to}` : "Mail is kept here and not forwarded";
        const rows = [...new Set([...Object.keys(base.per), ...Object.keys(draft.per)])].filter((l) => l in draft.per);
        const dest = (local) => {
          const own = draft.per[local];
          if (own) return [code(own), " ", state(own)];
          return draft.to ? el("span", { class: "muted" }, "Default · ", code(draft.to)) : el("span", { class: "muted", text: "Kept, not forwarded" });
        };
        const addBox = input({ placeholder: "local part, such as billing", "aria-label": "New address", autocomplete: "off", spellcheck: "false" });
        const add = () => {
          const local = addBox.value.trim().toLowerCase();
          if (!/^[a-z0-9._-]{1,64}$/.test(local) || local === "catch-all") return toast("An address is 1 to 64 of a-z, 0-9, '.', '_' and '-'.", "bad");
          if (local in draft.per) return toast(`${local} is listed already.`, "bad");
          draft.per[local] = null;
          draw();
        };
        node.replaceChildren(
          destinationPanel(forwarded,
            el("div", { class: "toolbar" },
              el("span", { class: "label", text: "What is forwarded" }),
              segmented({ label: "What is forwarded", value: draft.scope,
                options: [{ id: "listed", title: "Listed addresses" }, { id: "all", title: "All mail, with catch-all" }],
                onChange: (v) => { draft.scope = v; draw(); } }))),
          panel(null,
            el("div", { class: "section-head" }, el("h3", { text: "Addresses" }), el("span", { class: "grow" }), addBox, button("Add address", add, { size: "sm" })),
            dataTable({ label: "Addresses", noun: "addresses", empty: "No listed addresses: mail lands in catch-all.", signal,
              load: [...rows.map((local) => ({ local })), { local: "catch-all", all: true }],
              columns: [
                { label: "Address", cls: "mono", cell: (x) => x.local },
                { label: "Messages", cls: "num", cell: (x) => (counts.has(x.local) ? String(counts.get(x.local).count ?? 0) : "—") },
                { label: "Newest", cls: "num", cell: (x) => (counts.get(x.local)?.newest ? when(counts.get(x.local).newest) : "—") },
                { label: "Forwards to", cell: (x) => (x.all
                  ? (draft.scope === "all" && draft.to ? el("span", { class: "muted" }, "Default · ", code(draft.to)) : el("span", { class: "muted", text: "Kept, not forwarded" }))
                  : dest(x.local)) },
                { label: "", cls: "acts", cell: (x) => (x.all ? null : [
                  button("Forward…", () => { editing = x.local; draw(); }, { size: "sm" }), " ",
                  button("Remove", () => { delete draft.per[x.local]; draw(); }, { size: "sm", variant: "ghost" })]) },
              ] }),
            editing && editing !== "*default" ? editor(editing, `Forward ${editing}@… to`, draft.per[editing], "Leave empty to use the default") : null),
          saveBar());
      }
      async function save(list) {
        let plan;
        try {
          plan = await op("app_email_forward_plan", { instance: id, changes: list });
        } catch (err) {
          return toast(err.message || String(err), "bad");
        }
        cards.compose({
          space: id, kind: "record", title: `Mail forwarding on ${title()}`, from: "Settings › Data › Mail",
          why: `${list.map(words).join(" · ")}. The next plan of the space carries the forwarding to its data Worker. A new destination gets a verification link from Cloudflare first.`,
          action: "instance-put", id: plan.instance, change: { record: plan.record, digest: plan.digest },
        });
      }
      // What each destination's verification and each mailbox's count are; the panel draws
      // without them first.
      op("data_email_status", { instance: id }).then((s) => {
        verified = new Map((s?.forward?.destinations || []).map((d) => [d.email, d.verified === true]));
        if (!editing) draw();
      }, () => {});
      if (!recipientMailboxes) op("data_email_mailboxes", { instance: id }).then((m) => {
        for (const b of m?.mailboxes || []) counts.set(b.mailbox, b);
        if (!editing) draw();
      }, () => {});
      draw();
      return node;
    }

    body.replaceChildren(loading());
    if (manifest && record) draw();
    else await reload(false);
    return root;
  }

  if (typeof shell.page === "function") shell.page("settings", render);
})();
