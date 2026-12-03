/* The instance record's two views (docs/plans/console-redesign.md, M1, M2, C2):
 * - Overview: the record's facts, the Cloudflare link (Link, or Unlink through linked-unlink),
 *   and an editor for the fields that are not capabilities (title, zones, repository, Worker,
 *   sites), as a form or as JSON, which shows its diff and applies it through instance-put.
 * - Capabilities: the one place capabilities change. Enable, Configure, Upgrade and Disable each
 *   make one diff of the record, applied through instance-put with the passkey; Upgrade moves a
 *   pin (Q2), as capabilities_upgrade_plan suggests.
 * Both read the record fresh from instances_list, so the version they edit from is current.
 * Neither writes (docs/plans/console-approvals-home.md, A8): each record diff, and the link's
 * changes, is proposed as a card on Home and approved there with a passkey. */
(() => {
  "use strict";
  const shell = window.pigeonShell;
  if (!shell) return;
  const { register, el, pill, tag, code, button, facts, panel, segmented, input, field, diffBlock, dataTable, dialog, strip, toast } = shell;
  const compose = shell.cards.compose;

  const when = (ms) => (ms ? new Date(ms).toISOString().replace("T", " ").slice(0, 16) + " UTC" : "—");
  const show = (v) => (v === undefined || v === null ? "none" : JSON.stringify(v));
  const clone = (v) => JSON.parse(JSON.stringify(v));
  // The record's layout (docs/plans/record-reshape.md): each setting at a dotted path, such as
  // `site.publishing` or `data.email`. `setAt` makes the objects on the way; `delAt` removes
  // the value and every namespace it leaves empty (`site`, `network`, `cloud`, `instance`,
  // `repo` when only its `source` was left), as the platform never writes an empty one.
  const getAt = (r, path) => path.split(".").reduce((o, k) => (o == null ? undefined : o[k]), r);
  function setAt(r, path, value) {
    const keys = path.split(".");
    const last = keys.pop();
    let o = r;
    for (const k of keys) {
      if (!o[k] || typeof o[k] !== "object" || Array.isArray(o[k])) o[k] = {};
      o = o[k];
    }
    o[last] = value;
  }
  const NAMESPACES = new Set(["site", "network", "cloud", "instance", "capabilities"]);
  function delAt(r, path) {
    const keys = path.split(".");
    const chain = [r];
    for (const k of keys.slice(0, -1)) {
      const o = chain[chain.length - 1]?.[k];
      if (!o || typeof o !== "object") return;
      chain.push(o);
    }
    delete chain[chain.length - 1][keys[keys.length - 1]];
    for (let i = keys.length - 2; i >= 0; i--) {
      const parent = chain[i];
      const k = keys[i];
      const o = parent[k];
      if (!o || Object.keys(o).length) break;
      if (NAMESPACES.has(k) && i === 0) delete parent[k];
      else if (i > 0) delete parent[k];
    }
    if (r.repo && typeof r.repo === "object" && !Object.keys(r.repo).length) r.repo = null;
  }
  const go = (ctx, to, text) => el("a", { href: shell.href(to), text, on: { click: (e) => {
    if (e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    ctx.nav(to);
  } } });
  async function recordOf(ctx) {
    const list = await ctx.op("instances_list");
    return (Array.isArray(list) ? list : []).find((r) => r.id === ctx.instance.id) || null;
  }

  // ---- The record diff: what the person approves, path by path, as the platform diffs it.
  const plain = (v) => v && typeof v === "object" && !Array.isArray(v);
  function changes(from, to, path = "") {
    if (plain(from) && plain(to)) {
      const keys = [...new Set([...Object.keys(from), ...Object.keys(to)])].filter((k) => path || k !== "version").sort();
      return keys.flatMap((k) => changes(from[k], to[k], path ? `${path}.${k}` : k));
    }
    // Absent, null, false and empty are the same to the record (serde's defaults), except a
    // capability's own entry: `data = {}` turns it on with every setting at its default, as
    // record::diff counts it.
    const entry = /^capabilities\.[^.]+$/.test(path) || ENTRY_PATHS.has(path);
    const none = (v) => v == null || v === false || (Array.isArray(v) && !v.length) || (plain(v) && !Object.keys(v).length && !entry);
    const a = none(from) ? null : from;
    const b = none(to) ? null : to;
    return JSON.stringify(a) === JSON.stringify(b) ? [] : [{ path, from: a, to: b }];
  }
  function diffLines(record, list) {
    return [{ op: "note", text: `record version ${record.version ?? 0} → ${(record.version ?? 0) + 1}` },
      ...list.flatMap((c) => [c.from !== null && { op: "del", text: `${c.path}: ${show(c.from)}` },
        c.to !== null && { op: "add", text: `${c.path}: ${show(c.to)}` }].filter(Boolean))];
  }
  // One record change: the exact diff, proposed as a card on Home with the instance-put the
  // passkey dialog made before. `write` is a drawer's resolved `save` ({action, target}), and
  // `extra` what its chosen options add to the change (views/options.js).
  function putRecord(ctx, { record, next, title, effect, jobsAudit, write, extra }) {
    const list = changes(record, next);
    if (!list.length) return toast("Nothing changes.", "info");
    compose({
      space: record.id, kind: "record", title, effect,
      action: write?.action || "instance-put", id: write ? write.target : record.id,
      change: { record: JSON.stringify(next), ...(jobsAudit ? { jobs_audit: jobsAudit } : {}), ...(extra || {}) },
    });
  }
  // The record change a list of offers' writes ({record_path, json}) makes, or null when it
  // changes nothing: a key card's first write (A5).
  function offerPut(record, writes) {
    const next = clone(record);
    for (const w of writes) {
      if (w.json == null) delAt(next, w.record_path);
      else setAt(next, w.record_path, w.json);
    }
    return changes(record, next).length ? { action: "instance-put", target: record.id, change: { record: JSON.stringify(next) } } : null;
  }

  // ---- Instance capabilities: the record field each one is enabled by, and what it adds.
  const list = (s) => String(s || "").split(",").map((x) => x.trim()).filter(Boolean);
  // The catalogue capabilities' own entries (`data`, `data.email`, …), filled from the catalogue.
  const ENTRY_PATHS = new Set();
  // Where catalogue capability `name` sits: its entry's `field`, or `capabilities.<name>`.
  let FIELDS = {};
  const fieldOf = (name) => FIELDS[name] || `capabilities.${name}`;
  // The sites gated by passkeys: each one `site.passkeys` names, with its `allow`.
  const passkeySites = (r) => Object.entries(r.site?.passkeys || {}).map(([name, p]) => ({ name, allow: p?.allow || [] }));
  const on = (r, c) => (c.on ? c.on(r) : getAt(r, c.field)?.state === "enabled");
  const capNamed = (name) => CAPS.find((c) => c.cap === name);
  // The record's own capabilities, each a self-contained entry: its field, what it adds, its
  // settings (`fields`, and `current`/`apply`/`remove` where the field is not `{state, ...}`),
  // the capabilities Disable also removes (`dependents`) and Disable's sentence (`disableEffect`).
  // A declared one (console/options.rs) keeps only its field, how it is on and its row text:
  // its drawer draws its settings, and capabilities_options says what it needs and removes.
  const CAPS = [
    { cap: "publishing", field: "site.publishing", component: "sites", adds: ["Site › Sites"],
      what: "Publish one of the instance’s sites from its repository" },
    { cap: "site_passkeys", field: "site.passkeys", component: "site_passkeys", adds: ["Site › Visitors"],
      what: "Require visitor passkeys for a platform subdomain or path mount",
      on: (r) => passkeySites(r).length > 0 && on(r, capNamed("publishing")),
      remove: (r) => delAt(r, "site.passkeys") },
    { cap: "data-read", field: "data.read", component: "data", adds: ["Storage › Buckets"],
      what: "Read the objects of one approved bucket, beside the data store",
      needs: (r) => (r.data ? null : "data"),
      fields: () => [
        { key: "store", label: "Storage account", mono: true, hint: "A declared account, such as scaleway:archive." },
        { key: "bucket", label: "Bucket", mono: true },
        { key: "prefix", label: "Prefix", mono: true, optional: true, hint: "Ends with /. Empty for the whole bucket." },
      ] },
    { cap: "source", field: "repo.source", component: "source", adds: ["Source › Repository"],
      what: "Read the record’s repository", needs: (r) => (r.repo?.kind ? null : "a repository in the record"), fields: () => [] },
    { cap: "ci", field: "ci", component: "ci", adds: ["CI jobs on the timeline"],
      what: "See CI jobs of the record’s repository, with their landings on the timeline" },
    { cap: "observability", field: "observability", component: "observability", adds: ["Metrics › Workers"],
      what: "Read metrics of the instance’s Worker", needs: (r) => (r.worker ? null : "a Worker in the record"), fields: () => [] },
    { cap: "redirects", field: "network.redirects", component: "instances", adds: [],
      what: "Answer a hostname in the instance’s zones with a redirect to another URL",
      on: (r) => (r.network?.redirects || []).length > 0,
      remove: (r) => delAt(r, "network.redirects") },
  ];
  // ---- Per-capability pieces (docs/plans/capability-options.md, phase 2). Each catalogue
  // capability's own text, settings, row buttons and dialogs sit in its one entry here (and in
  // the functions it names), so the phase that moves a capability onto its declaration, drawn by
  // views/options.js, deletes that entry and those functions and never edits the shared
  // rendering. Every key is optional:
  // - adds, what, effect: the row's console areas and text, and Enable's effect.
  // - needs(r, home): what it needs before Enable, or undefined for the catalogue's `requires`.
  // - fields(), current(settings), apply(settings, values, home): its own settings in Configure.
  // - configure(ctx, {record, inst, c, editing}): its own dialog instead of Configure's (Enable
  //   opens it too); configureLabel: a Configure button with this text even with no fields.
  // - status(record): the row's pill while it is on, over the generic one; null for that.
  // - acts(ctx, record): the row's own buttons while it is on.
  // - disableEffect: Disable's sentence.
  const PER_CAPABILITY = {
    architecture: { adds: ["Platform › Architecture"], what: "Show this instance’s own setup: its Worker, bucket, hostnames and tools" },
    "data-ingest": {
      adds: ["Ingest › Runs"], what: "Import approved source data into the instance's data store",
      effect: "Review the Spaces scope and estimated cost, then approve the ingest run with a passkey.",
    },
    "data-ingest-email": {
      what: "Enable read-only IMAP backfill",
      effect: "The next Data plan authorizes signed historical imports with a dedicated key.",
    },
    secrets: { adds: ["Access › Secrets"], what: "List the secrets in this instance’s own Cloudflare account (its Secrets Store)" },
  };

  // Catalogue capabilities, each at its entry's `field` (`data.email`, `cloud.gateway`, …; else
  // `capabilities.<name>`): linked entries on linked instances and opt-in entries on home.
  // Placement is stored in the capability settings. Disabling removes the entry and its
  // dependents. What one capability adds to this is its PER_CAPABILITY entry.
  function catalogueCaps(versions, home) {
    FIELDS = Object.fromEntries((versions?.catalogue || []).filter((e) => e.field).map((e) => [e.name, e.field]));
    for (const f of Object.values(FIELDS)) ENTRY_PATHS.add(f);
    // A capability's own settings, without the capabilities that sit inside it (`data.email`
    // inside `data`).
    const children = (name) => Object.values(FIELDS).filter((f) => f.startsWith(`${fieldOf(name)}.`)).map((f) => f.slice(fieldOf(name).length + 1));
    const own = (r, name) => {
      const s = { ...getAt(r, fieldOf(name)) };
      for (const k of children(name)) delete s[k];
      if (name === "data") delete s.read;
      return s;
    };
    return (versions?.catalogue || []).filter((e) => (home ? e.opt_in : e.linked) && !e.always && e.name !== "redirects").map((e) => {
      const per = PER_CAPABILITY[e.name] || {};
      return {
        ...per,
        cap: e.name, field: fieldOf(e.name), component: e.name,
        adds: per.adds || [], what: per.what || "", effect: per.effect,
        on: (r) => Boolean(getAt(r, fieldOf(e.name))),
        needs: (r) => {
          const own = per.needs?.(r, home);
          if (own !== undefined) return own;
          const lack = (e.requires || []).filter((q) => !getAt(r, fieldOf(q)));
          return lack.length ? lack.join(", ") : null;
        },
        current: (r) => {
          const settings = own(r, e.name);
          return { ...settings, ...(per.current?.(settings) || {}) };
        },
        // Placement is a declared setting (console/options.rs), drawn by the drawer.
        fields: () => per.fields?.() || [],
        apply: (r, v) => {
          // The whole entry, its children (`data.email` inside `data`) kept as they are.
          const settings = { ...getAt(r, fieldOf(e.name)) };
          per.apply?.(settings, v, home);
          setAt(r, fieldOf(e.name), settings);
        },
        remove: (r) => {
          for (const other of versions.catalogue) if ((other.requires || []).includes(e.name)) delAt(r, fieldOf(other.name));
          delAt(r, fieldOf(e.name));
        },
      };
    });
  }
  const profileOf = (r, c) => (c.current ? c.current(r) : getAt(r, c.field) || {});
  // The record with capability `c` set to `values`, or without it (and what needs it).
  function withCap(r, c, values) {
    const next = clone(r);
    if (c.apply) c.apply(next, values);
    else setAt(next, c.field, { state: "enabled", ...Object.fromEntries(Object.entries(values).filter(([, v]) => v !== "" && !(Array.isArray(v) && !v.length))) });
    return next;
  }
  function withoutCap(r, c, also = dependents(r, c)) {
    const next = clone(r);
    for (const d of [c, ...also]) {
      if (d.remove) d.remove(next);
      else delAt(next, d.field);
    }
    return next;
  }
  const dependents = (r, c) => (c.dependents || []).map(capNamed).filter((d) => d && on(r, d));


  // ---- Capabilities (M2).
  function capabilities(ctx) {
    const inst = ctx.instance;
    const gated = new Map();
    for (const a of ctx.manifest.areas || []) {
      for (const v of a.views || []) if (v.upgrade && !gated.has(v.capability)) gated.set(v.capability, v);
    }
    let state = null;
    // Internal plumbing (catalogue::PLUMBING: dispatch, the console itself, OAuth…) stays folded
    // under its heading until Show; `redraw` re-renders from `state` without reading again.
    let internal = false;
    let redraw = false;
    const table = dataTable({
      label: "Capabilities", noun: "capabilities", signal: ctx.signal,
      empty: "This instance has no record to change.",
      columns: [
        { label: "Capability", cell: (row) => [el("strong", { class: "mono", text: row.cap }), el("span", { class: "sub", text: row.what || row.listed?.about || "" })] },
        { label: "Options", cell: (row) => (row.listed && options ? options.optionsRow(row.listed) : el("span", { class: "muted", text: "—" })) },
        { label: "Adds to the console", cell: (row) => {
          const adds = row.adds?.length ? row.adds : row.listed?.adds || [];
          return adds.length ? adds.map((t) => tag(t)) : el("span", { class: "muted", text: "—" });
        } },
        { label: "Runs", cell: (row) => row.runs || el("span", { class: "muted", text: "—" }) },
        { label: "Record field", cls: "mono", cell: (row) => row.field || "—" },
        { label: "Pin → selected", cell: (row) => row.pinText },
        { label: "Latest", cls: "mono", cell: (row) => row.latest || "—" },
        { label: "Status", cell: (row) => row.status },
        { label: "", cls: "acts", cell: (row) => row.acts },
      ],
      load: async () => {
        if (redraw && state) {
          redraw = false;
          return rows(state);
        }
        const [record, versions, plan, list] = await Promise.all([
          recordOf(ctx),
          ctx.op("capabilities_versions", { instance: inst.id }).catch(() => null),
          ctx.op("capabilities_upgrade_plan", { instance: inst.id }).catch(() => null),
          ctx.op("capabilities_options", { instance: inst.id }).catch(() => null),
        ]);
        if (!record) return [];
        // Each capability's row as capabilities_options answers it, by name.
        const listed = new Map((list?.capabilities || []).map((r) => [r.name, r]));
        // When the list could not be read (it timed out), every capability still opens its
        // drawer, which reads its own options, and the page says so and offers to retry.
        state = { record, versions, plan, listed, unlisted: !list };
        options?.reload();
        return rows(state);
      },
    });

    // The drawer (views/options.js): every capability capabilities_options lists has one Manage
    // button that opens it; Enable opens it too. Its Disable and Enable are this view's own, on
    // the record as it is now.
    const options = window.pigeonOptions;
    const edits = {
      load: async () => {
        const list = await shell.op("instances_list");
        return (Array.isArray(list) ? list : []).find((r) => r.id === inst.id) || null;
      },
      getAt, setAt, delAt, changes, diffLines,
      put: (o) => putRecord(ctx, o), offerPut,
    };
    function manage(c) {
      options.drawer({
        instance: inst.id, capability: c.cap, edits,
        onChanged: () => ctx.refresh(),
        onDisable: async (answer) => { state.record = (await edits.load()) || state.record; disable(c, answer); },
        onEnable: async () => { state.record = (await edits.load()) || state.record; configure(c, false); },
      });
    }

    function rows({ record, versions, plan, listed, unlisted }) {
      const comps = new Map((versions?.components || []).map((c) => [c.name, c]));
      // Where each catalogue capability runs here (catalogue::placements, M3): on home what is
      // deployed, read-only; on a linked instance inline, in the instance's own Worker.
      const placed = (versions?.instances || []).find((i) => i.id === record.id)?.placements || {};
      const runs = (name) => {
        const p = placed[name];
        if (!p) return null;
        const where = p.placement === "own_worker" ? "Own Worker" : "Inline";
        return [pill(where, p.placement === "own_worker" ? "info" : "plain"), p.worker ? el("span", { class: "sub mono", text: p.worker }) : null,
          p.read_only ? el("span", { class: "sub muted", text: "read-only: moves land through code" }) : null];
      };
      const pins = new Map(((versions?.instances || []).find((i) => i.id === record.id)?.pins || []).map((p) => [p.component, p]));
      const steps = new Map(((plan?.instances || []).find((i) => i.id === record.id)?.steps || []).map((s) => [s.component, s]));
      const row = (c) => {
        const enabled = on(record, c);
        const latest = comps.get(c.component)?.version || null;
        const pin = pins.get(c.component);
        const step = steps.get(c.component);
        const view = gated.get(c.cap);
        const sm = { size: "sm" };
        const listedRow = options ? listed?.get(c.cap) : null;
        const manageButton = options && (listedRow || unlisted) ? button("Change…", () => manage(c), sm) : null;
        let status;
        let acts;
        if (enabled) {
          const major = (v) => Number(String(v || "0").split(".")[0]);
          status = view ? pill(`Upgrade to see ${view.title}`, "warn")
            : pin?.state === "held" ? pill("Held by its pin", "bad")
              : step ? pill(major(step.to) > major(step.from) ? "Major upgrade" : "Update available", "info") : pill("Current", "ok");
          status = c.status?.(record) || status;
          // A declared capability is managed in its drawer alone; the others keep their own
          // buttons beside Manage until their phase declares them.
          acts = [
            step ? button("Upgrade…", () => upgrade(c, step), { ...sm, variant: view ? "primary" : undefined }) : null,
            ...(listedRow?.declared ? [] : [
              c.fields?.(record)?.length || c.configureLabel
                ? button(`${c.configureLabel || "Change"}…`, () => configure(c, true), { ...sm, variant: "ghost" }) : null,
              ...(c.acts?.(ctx, record, { configure: (editing) => configure(c, editing) }) || []),
              button("Disable…", () => disable(c), sm),
            ]),
            manageButton,
          ];
        } else {
          const need = c.needs?.(record);
          status = pill(record[c.field]?.state === "disabled" ? "Disabled" : "Off", "plain");
          acts = need ? el("span", { class: "muted", text: `Needs ${need}` }) : button("Enable…", () => (listedRow || (options && unlisted) ? manage(c) : configure(c, false)), sm);
        }
        const pinText = !enabled ? el("span", { class: "muted", text: "—" })
          : pin ? [code(pin.requirement), " → ", code(pin.selected || "none")]
            : [el("span", { class: "muted", text: "unpinned → " }), code(latest || "newest")];
        return { ...c, enabled, latest, status, acts, pinText, listed: listedRow, runs: enabled ? runs(c.cap) : null };
      };
      const offered = [...CAPS, ...catalogueCaps(versions, inst.home)];
      const all = offered.map(row);
      const yes = all.filter((r) => r.enabled);
      const no = all.filter((r) => !r.enabled);
      const out = [{ group: `Enabled on ${inst.title} (${yes.length})` }, ...yes, { group: `Available (${no.length})` }, ...no];
      if (unlisted && options) {
        out.unshift({ group: [el("span", { class: "muted", text: "Couldn't load each capability's options just now; Manage still opens each one. " }),
          button("Retry", () => { redraw = false; table.reload(); }, { size: "sm", variant: "ghost" })] });
      }
      // The catalogue's built-in capabilities (docs/plans/platform-capabilities.md): those not
      // offered above, each with its `default`. On home they are on and read-only: `always` ones
      // (home-only platform capabilities and `instances`) are never listed in a record, `on`
      // ones need no listing there. On a linked instance the home-only ones are named, so where
      // each capability may run is plain.
      const shown = new Set(offered.flatMap((c) => [c.cap, c.component]));
      const builtIn = (versions?.catalogue || []).filter((e) => !shown.has(e.name));
      const builtInRow = (e, status, note) => ({
        cap: e.name, what: e.about || "", adds: [], field: e.field || (e.default === "always" ? "— (never listed)" : null),
        latest: comps.get(e.name)?.version || null, runs: runs(e.name),
        pinText: comps.get(e.name) ? code(comps.get(e.name).version) : el("span", { class: "muted", text: "—" }),
        // A built-in one whose drawer has settings of its own (the platform's, saved through
        // their own writes) is managed there.
        status, acts: listed?.get(e.name)?.declared && options
          ? [button("Change…", () => manage({ cap: e.name }), { size: "sm" }), " ", el("span", { class: "muted", text: note })]
          : el("span", { class: "muted", text: note }),
      });
      if (inst.home) {
        const always = builtIn.filter((e) => e.default === "always" && placed[e.name]);
        const byDefault = builtIn.filter((e) => e.default === "on" && placed[e.name]);
        if (always.length) {
          out.push({ group: `Always on · the platform’s own (${always.length})` },
            ...always.map((e) => builtInRow(e, pill("Always on", "ok"), e.availability === "home_only" ? "Home only · changes land through code" : "Every instance · changes land through code")));
        }
        if (byDefault.length) {
          out.push({ group: `On by default (${byDefault.length})` },
            ...byDefault.map((e) => builtInRow(e, pill("On by default", "ok"), "Changes land through code")));
        }
      } else {
        const homeOnly = builtIn.filter((e) => e.availability === "home_only");
        if (homeOnly.length) {
          out.push({ group: `Home only (${homeOnly.length})` },
            ...homeOnly.map((e) => ({ ...builtInRow(e, pill("Home only", "plain"), "Only the home instance has it"), runs: null, pinText: el("span", { class: "muted", text: "—" }) })));
        }
      }
      if (inst.home) {
        const ours = new Set([...shown, ...builtIn.map((e) => e.name)]);
        const deployed = (versions?.components || []).filter((c) => c.kind === "capability" && !ours.has(c.name));
        const platformRow = (c) => ({
          cap: c.name, what: c.worker ? `Served by ${c.worker}` : "", adds: [], field: null, latest: c.version, runs: runs(c.name),
          pinText: code(c.version), status: pill("Deployed", "ok"), acts: el("span", { class: "muted", text: "Changes land through code" }),
        });
        const platform = deployed.filter((c) => !c.plumbing);
        const plumbing = deployed.filter((c) => c.plumbing);
        if (platform.length) out.push({ group: "Platform capabilities · deployed with the platform" }, ...platform.map(platformRow));
        if (plumbing.length) {
          const flip = () => { internal = !internal; redraw = true; table.reload(); };
          out.push({ group: [`Internal · platform plumbing (${plumbing.length}) `,
            button(internal ? "Hide" : "Show", flip, { size: "sm", variant: "ghost", "aria-expanded": String(internal) })] });
          if (internal) out.push(...plumbing.map(platformRow));
        }
      }
      return out;
    }

    // Enable or Configure: the capability's settings, its diff as they are typed, then the passkey.
    function configure(c, editing) {
      if (c.configure) return c.configure(ctx, { record: state.record, inst, c, editing });
      const r = state.record;
      const now = profileOf(r, c);
      const fields = c.fields?.(r) || [];
      const controls = fields.map((f) => {
        const value = now[f.key] ?? (f.key === "site" ? r.site?.publishing?.site : "");
        const control = f.options
          ? el("select", { class: "input", name: f.key }, f.options.map((o) => el("option", { value: o, text: f.labels?.[o] || o, selected: o === value, disabled: f.disabled?.(o) || false })))
          : input({ name: f.key, mono: f.mono, autocomplete: "off", spellcheck: "false", value: Array.isArray(value) ? value.join(", ") : String(value ?? "") });
        return { f, control };
      });
      const read = () => Object.fromEntries(controls.map(({ f, control }) => [f.key, f.list ? list(control.value) : control.value.trim()]));
      const verb = editing ? "Configure" : "Enable";
      const preview = el("div", {});
      const update = () => preview.replaceChildren(diffBlock(diffLines(r, changes(r, withCap(r, c, read())))));
      const review = () => {
        const values = read();
        const missing = controls.find(({ f }) => !f.optional && (f.list ? !values[f.key].length : !values[f.key]));
        if (missing) { missing.control.focus(); return d.say(`Fill in ${missing.f.label.toLowerCase()}.`, true); }
        const invalid = controls.find(({ f }) => f.validate && !f.validate(values[f.key], values));
        if (invalid) { invalid.control.focus(); return d.say(`Enter a valid ${invalid.f.label}.`, true); }
        putRecord(ctx, {
          record: r, next: withCap(r, c, values), title: `${verb} ${c.cap} on ${inst.title}`,
          target: [["Capability", code(c.cap)]],
          effect: c.effect ? c.effect : editing ? `Changes how ${c.cap} is scoped. The console sections stay the same.`
            : `Adds ${c.adds.join(", ")} to this instance’s console, and ${c.cap}’s tools to its MCP endpoint.`,
        });
      };
      if (!fields.length) return review();
      update();
      const d = dialog({
        title: `${verb} ${c.cap} on ${inst.title}`,
        body: [...controls.map(({ f, control }) => field({ label: f.label, hint: f.hint, control })),
          el("div", { class: "section" }, el("div", { class: "label", text: "Record diff" }), preview),
          el("p", { class: "muted", text: "An agent proposing this with instance_propose would wait on the timeline, under Needs you, with the same diff." })],
        actions: [button("Cancel", () => d.close()), button("Propose on Home", review, { variant: "primary" })],
      });
      d.content.addEventListener("input", update);
      d.content.addEventListener("change", update);
    }

    function upgrade(c, step) {
      const r = state.record;
      const next = clone(r);
      next.pins = { ...(next.pins || {}), [c.component]: step.suggested };
      const work = (step.work || []).map((w) => `${w.version}: ${w.summary}${w.migration ? ` Migration: ${w.migration}` : ""}`);
      const view = gated.get(c.cap);
      putRecord(ctx, {
        record: r, next, title: `Upgrade ${c.cap} on ${inst.title}`,
        target: [["Capability", code(c.cap)], ["Version", `${step.from || "held"} → ${step.to}`],
          work.length && ["Breaking on the way", el("ol", { class: "steps" }, work.map((w) => el("li", { text: w })))]].filter(Boolean),
        effect: `Moves the pin on ${c.component} to ${step.suggested}, which selects ${step.to}.${view ? ` It unlocks ${view.title}.` : ""}`,
      });
    }

    // `answer`: the drawer's, whose Danger zone says what Disable also removes and what it does.
    function disable(c, answer) {
      const r = state.record;
      const also = answer
        ? answer.danger.also_removes.map((cap, i) => capNamed(cap) || { cap, field: answer.danger.also_remove_fields[i], adds: [] })
        : dependents(r, c);
      putRecord(ctx, {
        record: r, next: withoutCap(r, c, also), title: `Disable ${c.cap} on ${inst.title}`, danger: true,
        target: [["Capability", code(c.cap)], also.length && ["Also disables", also.map((d) => d.cap).join(", ")]].filter(Boolean),
        effect: answer?.danger.effect || c.disableEffect || `Removes ${[c, ...also].flatMap((d) => d.adds).join(", ")} from this instance’s console and ${[c, ...also].map((d) => d.cap).join(" and ")} from its MCP tools. Nothing in the account is deleted.`,
      });
    }

    return el("div", { class: "view" },
      strip("neutral", el("span", { class: "grow" }, "This is the only place capabilities change. Enable, Configure, Upgrade and Disable each make one diff of the instance record, which you approve with your passkey. Agents propose the same diff with ",
        code("instance_propose"), ", and it waits on the ", go(ctx, { instance: inst.id }, "timeline"), ", under Needs you.")),
      table);
  }

  // ---- Overview (C2): facts, the link, and the record's other fields as a form or JSON.
  // The record's capability fields (docs/plans/record-reshape.md), and `repo.source` beside the
  // repository: changed in Capabilities, never here.
  const CAP_FIELDS = new Set(["site", "ci", "observability", "network", "instance", "data", "cloud", "jobs", "pins", "capabilities"]);
  const FIXED = new Set(["id", "account", "version"]);
  const bareRepo = (repo) => { if (!repo || typeof repo !== "object") return repo ?? null; const { source, ...rest } = repo; return Object.keys(rest).length ? rest : null; };
  const editable = (r) => Object.fromEntries(Object.entries(r).filter(([k]) => !CAP_FIELDS.has(k) && !FIXED.has(k)).map(([k, v]) => [k, k === "repo" ? bareRepo(v) : v]));
  // `repo` as edited, with the record's `repo.source` put back beside it.
  const withSource = (repo, was) => (was?.source ? { ...(repo || {}), source: was.source } : repo);
  const repoText = (repo) => (!repo?.kind ? "" : repo.kind === "github" ? `github:${repo.full_name}` : repo.kind === "artifacts" ? `artifacts:${repo.namespace}/${repo.repo}` : JSON.stringify(repo));
  function repoFrom(text, was) {
    const t = text.trim();
    if (!t) return null;
    const [kind, rest = ""] = t.split(/:(.*)/s);
    if (kind === "github" && /^[\w.-]+\/[\w.-]+$/.test(rest)) {
      return { kind: "github", full_name: rest, installation: was?.kind === "github" && was.full_name === rest ? was.installation ?? null : null };
    }
    const parts = rest.split("/");
    if (kind === "artifacts" && parts.length === 2 && parts.every(Boolean)) return { kind: "artifacts", namespace: parts[0], repo: parts[1] };
    throw new Error("A repository is github:owner/name or artifacts:namespace/repo, or empty for none.");
  }

  function recordEditor(ctx, r) {
    let mode = "form";
    const title = input({ name: "title", value: r.title || "" });
    const zones = input({ name: "zones", mono: true, value: (r.zones || []).join(", "), spellcheck: "false" });
    const repo = input({ name: "repo", mono: true, value: repoText(r.repo), spellcheck: "false", placeholder: "github:owner/name" });
    const worker = input({ name: "worker", mono: true, value: r.worker || "", spellcheck: "false" });
    const override = el("input", { type: "checkbox", name: "worker_override", checked: Boolean(r.worker_override) });
    const form = el("div", { class: "panel" },
      field({ label: "Title", control: title }),
      field({ label: "Zones", hint: "Comma-separated DNS zones this instance may serve hostnames in.", control: zones }),
      field({ label: "Repository", hint: "github:owner/name or artifacts:namespace/repo; empty for none.", control: repo }),
      field({ label: "Worker", hint: "The one Worker that serves the instance’s sites; empty for the default.", control: worker }),
      el("label", { class: "toolbar" }, override, el("span", { class: "ink2", text: "The Worker’s name may differ from the default" })),
      el("p", { class: "muted", text: `Sites (${(r.sites || []).length}) are edited as JSON. A path mount uses a path_mount target with hostname and segment.` }));
    const json = el("textarea", { class: "input", rows: "14", spellcheck: "false", "aria-label": "Instance record JSON, without its capabilities" });
    json.value = JSON.stringify(editable(r), null, 2);
    json.hidden = true;
    const preview = el("div", {});
    const problem = el("p", { class: "bad-text", role: "status" });
    function next() {
      if (mode === "json") {
        let edited;
        try { edited = JSON.parse(json.value); } catch (err) { throw new Error(`The JSON doesn’t parse: ${err.message}`); }
        if (!plain(edited)) throw new Error("The JSON is an object of the record’s fields.");
        const bad = Object.keys(edited).find((k) => CAP_FIELDS.has(k) || FIXED.has(k)) || (edited.repo?.source && "repo.source");
        if (bad) throw new Error(`${bad} is not edited here: ${FIXED.has(bad) ? "it can’t change" : "change it in Capabilities"}.`);
        const out = clone(r);
        for (const k of Object.keys(editable(r))) delete out[k];
        return { ...out, ...edited, repo: withSource(edited.repo, r.repo) };
      }
      return { ...clone(r), title: title.value.trim(), zones: list(zones.value), repo: withSource(repoFrom(repo.value, r.repo), r.repo),
        worker: worker.value.trim() || null, worker_override: override.checked };
    }
    function update() {
      try {
        const found = changes(r, next());
        problem.textContent = "";
        preview.replaceChildren(found.length ? diffBlock(diffLines(r, found)) : el("p", { class: "muted", text: "No changes yet." }));
      } catch (err) {
        problem.textContent = err.message;
        preview.replaceChildren();
      }
    }
    const review = button("Propose on Home", () => {
      let to;
      try { to = next(); } catch (err) { problem.textContent = err.message; return; }
      putRecord(ctx, {
        record: r, next: to, title: `Save ${r.title || r.id}`,
        effect: "Saves the record a version on. Capabilities and pins stay as they are.",
      });
    }, { variant: "primary" });
    const switcher = segmented({ label: "Editor", value: mode, options: [{ id: "form", title: "Form" }, { id: "json", title: "JSON" }],
      onChange: (m) => {
        // Carry what was typed across: the form's edits into the JSON, and back.
        try {
          const now = next();
          if (m === "json") json.value = JSON.stringify(editable(now), null, 2);
          else {
            title.value = now.title || "";
            zones.value = (now.zones || []).join(", ");
            repo.value = repoText(now.repo);
            worker.value = now.worker || "";
            override.checked = Boolean(now.worker_override);
          }
        } catch { /* Kept as typed; the problem shows below. */ }
        mode = m;
        form.hidden = m !== "form";
        json.hidden = m !== "json";
        update();
      } });
    const node = el("section", { class: "section" },
      el("div", { class: "section-head" }, el("h2", { text: "Record" }),
        el("span", { class: "muted" }, "Everything but capabilities, which change in ", go(ctx, { instance: r.id, area: "capabilities" }, "Capabilities"), "."),
        el("span", { class: "grow" }), switcher),
      form, json,
      el("div", { class: "label", text: "Diff" }), preview, problem,
      el("div", { class: "toolbar" }, review));
    node.addEventListener("input", update);
    node.addEventListener("change", update);
    update();
    return node;
  }

  // Both Cloudflare panels use the same reviews and pass the exact server target to Home.
  function sharedSitesReviews(ctx, record, link) {
    if (!record?.shared_sites || link.status !== "linked" || link.error) return null;
    const instance = record.id;
    const status = el("p", { class: "muted", role: "status" });
    const admit = button("Review shared Sites admission", async () => {
      admit.disabled = true;
      status.textContent = "Checking shared Sites admission…";
      try {
        const review = await ctx.op("shared_sites_status", { instance });
        if (ctx.signal?.aborted) return;
        if (review.admitted) {
          status.textContent = "This tenant is admitted to its shared Sites account.";
          return;
        }
        if (!review.target) throw new Error("Link this instance to its exact account first.");
        status.textContent = "";
        compose({
          space: instance,
          title: "Admit a shared Sites tenant",
          effect: "Confirms administrator membership and admits this instance to the account’s Sites inventory.",
          action: "shared-sites-admit", id: review.target,
        });
      } catch (err) {
        status.textContent = err.message || String(err);
      } finally {
        admit.disabled = false;
      }
    });
    const zones = record.zones || [];
    return el("div", {}, el("div", { class: "toolbar" }, admit,
      zones.length ? button("Review zone ownership", () => reviewZoneOwnership(ctx, instance, zones)) : null),
    status);
  }

  function reviewZoneOwnership(ctx, instance, zones) {
    let ready = null;
    const result = el("div", {});
    const zone = el("select", { class: "input", on: { change: clear } },
      zones.map((name) => el("option", { value: name, text: name })));
    const propose = button("Propose on Home", () => {
      if (!ready) return;
      review.close();
      compose({
        space: instance,
        title: "Reserve the reviewed zone",
        effect: "Reserves the whole zone in Pigeon and allows the tenant to plan whole-zone Email Routing. An instance plan applies any Cloudflare changes separately.",
        action: "shared-sites-zone-own", id: ready.target,
      });
    }, { variant: "primary", disabled: true });
    function clear() {
      ready = null;
      propose.disabled = true;
      result.replaceChildren();
      review.say("");
    }
    const check = button("Check zone", async () => {
      clear();
      check.disabled = true;
      zone.disabled = true;
      review.busy = true;
      review.say("Checking zone ownership…");
      try {
        const proof = await ctx.op("shared_sites_zone_review", { instance, zone: zone.value });
        if (ctx.signal?.aborted) {
          review.close();
          return;
        }
        const checks = proof.checks || [];
        result.replaceChildren(facts([
          ["Zone", code(proof.zone)],
          ["Cloudflare account", code(proof.account)],
          ...checks.map(({ label, ok }) => [label, pill(ok ? "Passed" : "Failed", ok ? "ok" : "bad")]),
        ]));
        if (proof.owned) {
          review.say("This tenant already owns the zone.");
          return;
        }
        ready = proof.target && checks.every(({ ok }) => ok) ? proof : null;
        propose.disabled = !ready;
        review.say(ready ? "Checks passed. The reservation needs a passkey approval on Home."
          : "This zone is unavailable for approval.", !ready);
      } catch (err) {
        review.say(err.message || String(err), true);
      } finally {
        check.disabled = false;
        zone.disabled = false;
        review.busy = false;
      }
    });
    const review = dialog({
      title: "Review zone ownership",
      body: [field({ label: "Zone", control: zone }), result],
      actions: [check, propose],
    });
  }

  function linkPanel(ctx, inst, d, record) {
    if (inst.home) return panel("Cloudflare link", el("p", { class: "muted", text: "The home account runs the platform itself. It needs no link." }));
    const l = d?.link || {};
    const tone = l.status === "linked" ? "ok" : l.status === "not linked" ? "warn" : "bad";
    const linked = l.status && l.status !== "not linked" && !l.error;
    const status = el("p", { class: "muted", role: "status" });
    // Relink is a card: Continue at Cloudflare on it, and back on Home it checks the token.
    const link = shell.cards.control({
      space: inst.id, kind: "link", title: `Relink Cloudflare for ${inst.title || inst.id}`, from: "Overview",
      why: "A new token from Cloudflare for this space's account, checked before it replaces the current link.",
      writes: [{ action: "linked-relink", target: inst.id, change: null }], label: linked ? "Relink…" : "Link…",
      size: null,
    });
    const unlink = linked ? button("Unlink…", () => compose({
      title: `Unlink ${inst.title}`,
      target: [["Instance", code(inst.id)], l.account_name && ["Account", l.account_name], l.account_id && ["Account id", code(l.account_id)]].filter(Boolean),
      diff: [{ op: "del", text: `link: ${l.account_name || "account"} ${l.account_id || ""}`.trim() }],
      effect: "This instance loses access until you link it again. The platform keeps grants on shared accounts or when exclusive use is uncertain. Cloudflare resources and sites stay available.",
      action: "linked-unlink", id: inst.id, danger: true,
      onDone: () => setTimeout(ctx.refresh, 0),
    }), { variant: "danger" }) : null;
    const convert = !record.shared_sites && linked && !d?.incumbent ? button("Review shared Sites conversion", async () => {
      convert.disabled = true;
      status.textContent = "Verifying the live Cloudflare resources…";
      try {
        const review = await ctx.op("shared_sites_conversion_status", { instance: inst.id });
        if (review.converted) { status.textContent = "The incumbent’s shared Sites ownership is already recorded."; return; }
        if (!review.target) throw new Error("The conversion review did not return an exact account.");
        status.textContent = "";
        const proof = review.evidence || {};
        const workers = (proof.workers || []).map((worker) => worker.name);
        const buckets = (proof.buckets || []).map((bucket) =>
          bucket.jurisdiction ? `${bucket.name} (${bucket.jurisdiction})` : bucket.name);
        const hosts = (proof.domains || []).map((domain) => domain.hostname);
        const mail = (proof.zones || []).map((zone) =>
          `${zone.name} (${zone.email_routing_enabled ? "enabled" : "disabled"})`);
        const verified = [
          ["Workers", workers], ["R2 buckets", buckets], ["Custom domains", hosts], ["Zone Email Routing", mail],
        ].filter(([, values]) => values.length).map(([label, values]) => [label, values.join(", ")]);
        compose({
          title: "Convert this account to shared Sites",
          target: [["Incumbent", code(inst.id)], ["Cloudflare account", code(review.target.account)], ...verified],
          diff: [{ op: "add", text: "Reserve the verified Worker, buckets, hostnames, and zones for the incumbent" }],
          effect: "Records existing ownership in Pigeon. The site, storage, DNS and Email Routing stay live on this account.",
          action: "shared-sites-convert", id: review.target,
          onDone: () => setTimeout(ctx.refresh, 0),
        });
      } catch (err) {
        status.textContent = err.message || String(err);
      } finally {
        convert.disabled = false;
      }
    }) : null;
    const rereview = d?.incumbent?.pending && linked ? button("Review incumbent changes", async () => {
      rereview.disabled = true;
      status.textContent = "Verifying the live Cloudflare resources…";
      try {
        const review = await ctx.op("shared_sites_incumbent_review", { instance: inst.id });
        if (review.reviewed) { status.textContent = "This record has already been reviewed."; return; }
        if (!review.target) throw new Error("The re-review did not return an exact account.");
        const ownership = review.target.ownership;
        const zones = (review.evidence?.zones || []).map((zone) => zone.name);
        status.textContent = "";
        compose({
          title: "Review incumbent changes",
          target: [
            ["Incumbent", code(inst.id)], ["Cloudflare account", code(ownership.account)],
            ["Record version", String(ownership.version)], ...(zones.length ? [["Reserved zones", zones.join(", ")]] : []),
          ],
          effect: "Confirms the incumbent’s ownership and allows planning for this record version.",
          action: "shared-sites-incumbent-review", id: review.target,
          onDone: () => setTimeout(ctx.refresh, 0),
        });
      } catch (err) {
        status.textContent = err.message || String(err);
      } finally {
        rereview.disabled = false;
      }
    }) : null;
    return el("section", { class: "panel" },
      el("div", { class: "section-head" }, el("h2", { text: "Cloudflare link" }), el("span", { class: "grow" }), pill(l.status || "unknown", tone)),
      facts([
        l.account_name && ["Account", l.account_name],
        l.account_id && ["Account id", code(l.account_id)],
        l.linked_ms && ["Linked", when(l.linked_ms)],
        l.access_expires_ms && ["Access expires", when(l.access_expires_ms)],
        l.scope && ["Scopes", code(l.scope)],
        d?.worker && ["Worker", code(d.worker)],
      ]),
      l.status === "refresh failed" ? el("p", { class: "bad-text", text: "The platform couldn’t refresh this account’s access. Link again to restore it." }) : null,
      l.error ? el("p", { class: "bad-text", text: l.error }) : null,
      el("div", { class: "toolbar" }, link, unlink, convert, rereview), status,
      sharedSitesReviews(ctx, record, l));
  }

  function overview(ctx) {
    const inst = ctx.instance;
    const out = el("div", { class: "view" }, el("p", { class: "muted", role: "status", text: "Loading the record…" }));
    const sections = (ctx.manifest.areas || []).filter((a) => a.group === "instance" && !["overview", "capabilities"].includes(a.id)).map((a) => a.title);
    const caps = { instance: inst.id, area: "capabilities" };
    const load = async () => {
      try {
        const [r, d] = await Promise.all([
          recordOf(ctx),
          inst.home ? null : ctx.op("app_linked_details", { instance: inst.id }).catch((err) => ({ link: { status: "unknown", error: `Couldn’t read the link: ${err.message}` } })),
        ]);
        if (ctx.signal.aborted) return;
        if (!r) {
          out.replaceChildren(el("div", { class: "notice" }, el("strong", { text: `No record for ${inst.title}.` }),
            el("p", { class: "ink2", text: "The instance list doesn’t include it. It may have been retired." })));
          return;
        }
        const enabled = CAPS.filter((c) => on(r, c));
        const facts1 = panel("Instance", facts([
          ["Id", code(r.id)],
          ["Account", inst.home ? "Home account" : "Linked account"],
          ["Host", code(inst.host || "—")],
          ["Zones", (r.zones || []).length ? (r.zones || []).map((z) => code(z)).flatMap((z, i) => (i ? [", ", z] : [z])) : "none"],
          ["Repository", r.repo?.kind ? code(repoText(r.repo)) : "none"],
          ["Worker", r.worker ? code(r.worker) : "none (no sites yet)"],
          ["Record", `v${r.version ?? 0}`],
          ["Capabilities", [enabled.length ? enabled.flatMap((c, i) => (i ? [", ", code(c.cap)] : [code(c.cap)])) : "none", " · ", go(ctx, caps, enabled.length ? "Manage" : "Enable one")]],
          ["Console sections", sections.length ? sections.join(", ") : "Only Overview and Capabilities"],
        ]));
        out.replaceChildren(el("div", { class: "cols" }, facts1, linkPanel(ctx, inst, d, r)), recordEditor(ctx, r));
      } catch (err) {
        if (ctx.signal.aborted) return;
        out.replaceChildren(strip("bad", el("span", { class: "grow", text: `Couldn’t load the record: ${err.message || err}` }),
          button("Retry", () => { out.replaceChildren(el("p", { class: "muted", role: "status", text: "Loading the record…" })); load(); }, { size: "sm" })));
      }
    };
    load();
    return out;
  }

  register("overview", null, overview);
  register("capabilities", null, capabilities);

  // The record diff and its one write, for the settings sheet (views/settings.js): the same
  // `edits` the Capabilities view hands a capability drawer, for space `id`, and `entry(field)`,
  // which marks a catalogue capability's field (`data`, `data.email`) as its own entry, so
  // turning it on with `{}` is a change, as record::diff counts it.
  window.pigeonRecord = Object.freeze({
    edits: (ctx, id) => ({
      load: async () => {
        const list = await shell.op("instances_list");
        return (Array.isArray(list) ? list : []).find((r) => r.id === id) || null;
      },
      getAt, setAt, delAt, changes, diffLines, clone,
      put: (o) => putRecord(ctx, o), offerPut,
    }),
    entry: (field) => { if (field) ENTRY_PATHS.add(field); },
    sharedSitesReviews,
  });
})();
