/* The console shell at /app (docs/plans/console-redesign.md, docs/plans/console-timeline.md): the
 * frame every view lives in, and the one component set views build from (P13). "Space" is the
 * display word for an instance (T1); ids, ops and URLs keep "instance".
 *
 * What the shell owns:
 * - The top bar: the pigeon mark on the left; Settings, the space switcher (All spaces first,
 *   with a badge for what waits; the only way to pick a space, `o` opens it) and the account
 *   menu on the right (T8). There is no sidebar: the timeline is home.
 * - Routing (P12, T8, T10): <base> is the All spaces timeline, <base>/<instance> that space's
 *   timeline, <base>/<instance>/settings/<tab> the settings sheet over it; pages registered
 *   with page(name, render) draw them ("timeline": views/timeline.js; "settings":
 *   views/settings.js, inside the sheet the shell opens). The areas' own pages stay at
 *   <base>/<instance>/<area>/<view>, from the manifest's stable ids. The views the timeline
 *   replaced (RETIRED: Inbox, Jobs and Ingest, CI, Sessions › Live, Cost, Site › Deployments)
 *   open that space's timeline instead, as the Worker redirects them (console-timeline.md,
 *   phase 8). The Worker redirects the first console's bookmarks here in one hop (C7). Switching to an instance
 *   without the current area opens its Overview and says why in a toast (M5). A view newer
 *   than the instance's selected capability version opens on an upgrade notice (M4).
 * - The footer: the space's site footer, from app_site_footer (T15); nothing when it answers
 *   none.
 * - The read path (op → POST /app/op) and the write path (write → /console/write/<action>/
 *   {begin,finish}, only through ConfirmDialog). Both refuse names outside READS and WRITES,
 *   but for those the open capability drawer's answer lists (docs/plans/capability-options.md):
 *   allowDeclared(answer) takes only an answer this shell's op("capability_options") returned,
 *   and allows exactly its `reads` and `writes` until the next call (null: none). The platform
 *   still checks every read and write.
 * - The keyboard map: o space switcher, g then a letter for an area (on an area's page), / filter
 *   or search, ? help.
 * - Fixture mode (P14): only on a page that carries data-fixtures (the harness, fixtures.html,
 *   which the Worker never serves) and only with ?fixtures=1. Every read then comes from the
 *   recorded JSON in fixtures/, writes and passkeys are simulated, and no request reaches the
 *   platform. ?state=loading|empty|error sets what views' reads answer.
 *
 * Views register a renderer with pigeonShell.register(area, view|null, render); null covers
 * every view of the area. render(ctx) returns a Node or a Promise of one; ctx is
 * { instance, record, area, view, manifest, signal, op, nav, refresh }. Return detached nodes
 * built with el(); never parse HTML or set inline styles. tests/smoke/console.rs (P15) reads
 * READS, WRITES and every register call.
 *
 * Pages register with pigeonShell.page(name, render): "timeline" gets { instance (an id, or null
 * for All spaces), record, spaces, home, signal, op, nav, refresh, waiting(pinned), settings() };
 * "settings" gets { instance, record, tab, spaces, signal, op, manifest(), nav, go(tab, opts),
 * close(), refresh() } and returns the sheet's content; the shell owns the sheet itself (scrim,
 * Escape, focus kept inside, full screen on a phone). Helpers views share across files sit in
 * pigeonShell.lib (views.js puts inboxItems and planLines there). */
(() => {
  "use strict";
  const root = document.getElementById("pigeon-shell");
  if (!root) return;

  // ---- Contract (P15): every op the shell and its views read, and every write they make.
  const READS = Object.freeze(["shared_sites_conversion_status", "shared_sites_incumbent_review", "shared_sites_status", "shared_sites_zone_review", "console_manifest", "instances_list", "app_inbox", "app_linked_details", "app_jobs_audit_plan", "app_federation_people",
    "data_read_list_objects", "source_resolve_revision", "source_read_file", "ci_jobs",
    "observability_worker_metrics", "jobs_list", "digitalocean_status", "digitalocean_verify",
    "data_email_mailboxes", "data_email_list", "data_email_get", "data_email_status", "data_read_list_buckets", "data_read_get_object",
    "data_ingest_connections", "data_ingest_connection_verify", "app_mail_backfill_accounts",
    "digitalocean_spaces_status", "digitalocean_spaces_verify", "digitalocean_droplet_status",
    "ai_agents_compare",
    "site_releases", "app_site_hosts", "app_site_visitors", "capabilities_versions", "capabilities_upgrade_plan",
    // Capability options: the drawer and the list (views/options.js).
    "capability_options", "capabilities_options",
    // Access and Platform.
    "secrets_list", "credentials_expiry", "app_proxy_tokens", "app_people", "architecture_describe", "architecture_draw",
    "ai_agents_models", "ai_agents_config",
    // The timeline and the settings sheet (docs/plans/console-timeline.md).
    "timeline_list", "timeline_summary", "app_area_plan", "app_email_forward_plan", "app_site_footer",
    // Cards on Home (docs/plans/console-approvals-home.md).
    "app_cards"]);
  // The write path sends only the one-click actions (A7 of docs/plans/console-approvals-home.md)
  // and the approval of a card.
  const WRITES = Object.freeze(["approval-approve", "approval-deny", "land-approve", "card-approve", "run-stop",
    "land-cancel", "site-deploy", "site-rollback", "digitalocean-droplet-start", "digitalocean-droplet-cancel",
    // Revoking a delegation (docs/plans/approval-delegation.md), from the timeline's Needs you.
    "grant-revoke"]);
  // Every other change is a card's write (A1): proposed with cards.propose, checked on the server
  // and approved once, on Home. The write path never sends one of these alone.
  const CARD_WRITES = Object.freeze(["instance-put", "linked-relink", "shared-sites-admit", "shared-sites-convert", "shared-sites-incumbent-review", "shared-sites-zone-own", "linked-unlink",
    "visitor-invite", "visitor-revoke",
    // Access and Platform.
    "secret-set", "apple-adopt", "apple-identity", "token-issue", "token-revoke", "invite", "passkey-remove", "person-admin", "member-set", "user-remove",
    "app-disconnect", "app-group-disconnect", "model-defaults", "agents-config", "digitalocean-token-set", "digitalocean-spaces-key-set", "data-ingest-connection-key-set", "data-multipart-key-set", "data-backup-key-set", "data-export-key-set", "data-ingest-scaleway-compute-register", "data-ingest-digitalocean-compute-register", "digitalocean-droplet-token-set",
    "data-ingest-plan", "data-mail-backfill-start"]);

  // The open drawer's declared names: only from an answer op("capability_options") returned.
  const served = new WeakSet();
  let declared = { reads: new Set(), writes: new Set() };
  function allowDeclared(answer) {
    if (answer == null) { declared = { reads: new Set(), writes: new Set() }; return; }
    if (!served.has(answer)) throw new Error("Only a capability_options answer declares reads and writes.");
    const names = (list) => new Set((Array.isArray(list) ? list : []).filter((n) => typeof n === "string"));
    declared = { reads: names(answer.reads), writes: names(answer.writes) };
  }
  const reads = (name) => READS.includes(name) || declared.reads.has(name);
  const writes = (name) => WRITES.includes(name) || declared.writes.has(name);

  // ---- Fixture mode (P14) and routing base.
  const query = new URLSearchParams(location.search);
  const FIXTURES = root.dataset.fixtures && query.get("fixtures") === "1" ? root.dataset.fixtures : null;
  const fixtureState = FIXTURES ? query.get("state") || "loaded" : null;
  const base = (root.dataset.base ?? "/app").replace(/\/+$/, "");
  const site = root.dataset.site || "pigeon";
  let person = FIXTURES ? "Fixture Person" : root.dataset.person;

  // ---- Elements: text only, never HTML.
  const TAGS = new Set("a aside b button code dd details div dl dt em footer form h1 h2 h3 header hr img input kbd label li main nav ol option p picture pre section select small source span strong summary table tbody td textarea th thead time tr ul".split(" "));
  const ATTRS = /^(?:aria-[\w-]+|data-[\w-]+|id|class|role|tabindex|title|href|src|alt|type|name|value|placeholder|disabled|hidden|spellcheck|selected|checked|for|autocomplete|rows|colspan|scope|datetime|min|max|maxlength|step|media|srcset|rel|target)$/;
  function el(tag, attrs = {}, ...children) {
    if (!TAGS.has(tag)) throw new TypeError(`Unsupported tag: ${tag}`);
    const node = document.createElement(tag);
    for (const [key, value] of Object.entries(attrs || {})) {
      if (value == null || value === false) continue;
      if (key === "text") node.textContent = value;
      else if (key === "on") for (const [type, fn] of Object.entries(value)) node.addEventListener(type, fn);
      else if (!ATTRS.test(key)) throw new TypeError(`Unsupported attribute: ${key}`);
      else if (key === "src" || key === "srcset") {
        // Only an image the platform drew, as a data URL: an SVG in an img runs no script.
        if (tag !== (key === "src" ? "img" : "source") || !/^data:image\/svg\+xml;base64,[A-Za-z0-9+/=]+$/.test(value)) throw new TypeError("Unsupported image");
        node.setAttribute(key, value);
      } else if (key === "href") {
        const target = new URL(value, location.href);
        if (target.origin !== location.origin && target.protocol !== "https:") throw new TypeError("Unsupported URL");
        node.setAttribute(key, value);
      } else node.setAttribute(key, value === true ? "" : String(value));
    }
    for (const child of children.flat(Infinity)) if (child != null && child !== false) node.append(child);
    return node;
  }
  const ICONS = {
    overview: "M2 2h5v5H2zM9 2h5v5H9zM2 9h5v5H2zM9 9h5v5H9z",
    site: "M2 8h12M8 2c2.2 2 2.2 10 0 12M8 2c-2.2 2-2.2 10 0 12M14 8A6 6 0 1 1 2 8a6 6 0 0 1 12 0z",
    storage: "M2 9.5L3.8 4h8.4L14 9.5V13H2zM2 9.5h12M11.5 11.25h.01",
    source: "M5.5 14V2.5M3.5 4.5l2-2 2 2M5.5 10c0-3 2-4.5 5-4.5H13M11 3.5l2 2-2 2",
    metrics: "M2 2v12h12M4.5 10.5l3-3.5 2 2L13 4.5",
    email: "M2 3.5h12v9H2zM2 3.5l6 5 6-5",
    clip: "M10.5 5.5l-4 4a1.4 1.4 0 0 0 2 2l4.5-4.5a2.8 2.8 0 0 0-4-4L4.5 7.5a4.2 4.2 0 0 0 6 6l3-3",
    capabilities: "M3 5h2.5a1.5 1.5 0 1 1 3 0H11v2.5a1.5 1.5 0 1 1 0 3V13H3z",
    sessions: "M1.5 8h3L6 4l2.5 8L10 8h4.5",
    instances: "M3 6h10v8H3zM4.5 4h7M6 2h4",
    access: "M8.5 8H14M12 8v2.5M8.5 8a3 3 0 1 1-6 0 3 3 0 0 1 6 0z",
    platform: "M8 2l6 3-6 3-6-3zM2 8l6 3 6-3M2 11l6 3 6-3",
    key: "M7.5 8H14M11.5 8v2M13.5 8v1.5M7.5 8a2.5 2.5 0 1 1-5 0 2.5 2.5 0 0 1 5 0z",
    chev: "M6 3l5 5-5 5",
    copy: "M5 5h9v9H5zM11 5V2H2v9h3",
    dot: "M8 6a2 2 0 1 0 0 4 2 2 0 0 0 0-4z",
    updown: "M5 6l3-3 3 3M5 10l3 3 3-3",
    system: "M2 3h12v8H2zM6 14h4M8 11v3",
    sun: "M8 5.5a2.5 2.5 0 1 1 0 5 2.5 2.5 0 0 1 0-5zM8 1.5v1.5M8 13v1.5M1.5 8H3M13 8h1.5M3.4 3.4l1 1M11.6 11.6l1 1M3.4 12.6l1-1M11.6 4.4l1-1",
    moon: "M13 9.5A5.5 5.5 0 0 1 6.5 3a5.5 5.5 0 1 0 6.5 6.5z",
    keyboard: "M1.5 4h13v8h-13zM4 7h1M7 7h2M11 7h1M5 9.5h6",
    signout: "M6 2.5H3v11h3M10.5 5L13.5 8l-3 3M13.5 8H6",
    gear: "M8 5.8a2.2 2.2 0 1 1 0 4.4 2.2 2.2 0 0 1 0-4.4zM8 1.5v2M8 12.5v2M1.5 8h2M12.5 8h2M3.4 3.4l1.4 1.4M11.2 11.2l1.4 1.4M3.4 12.6l1.4-1.4M11.2 4.8l1.4-1.4",
    ext: "M6.5 3.5h6v6M12.5 3.5 4 12",
    search: "M7 2.5a4.5 4.5 0 1 1 0 9 4.5 4.5 0 0 1 0-9zM10.3 10.3 13.5 13.5",
  };
  const SVG = "http://www.w3.org/2000/svg";
  function icon(name) {
    const svg = document.createElementNS(SVG, "svg");
    for (const [k, v] of Object.entries({ viewBox: "0 0 16 16", fill: "none", stroke: "currentColor", "stroke-width": "1.5",
      "stroke-linecap": "round", "stroke-linejoin": "round", "aria-hidden": "true", class: "icon" })) svg.setAttribute(k, v);
    const path = document.createElementNS(SVG, "path");
    path.setAttribute("d", ICONS[name] || ICONS.dot);
    svg.append(path);
    return svg;
  }

  // ---- Components (P13).
  const TONES = new Set(["ok", "warn", "bad", "info", "accent", "plain"]);
  const pill = (text, tone) => el("span", { class: TONES.has(tone) ? `pill ${tone}` : "pill", text });
  const tag = (text) => el("span", { class: "tag", text });
  const code = (text) => el("code", { text: String(text ?? "") });
  const VARIANTS = { primary: "btn-primary", danger: "btn-danger", ghost: "btn-ghost", "danger-primary": "btn-danger btn-primary" };
  function button(label, onClick, { variant, size, icon: name, ...attrs } = {}) {
    const cls = ["btn", VARIANTS[variant], size === "sm" && "btn-sm"].filter(Boolean).join(" ");
    const node = el("button", { type: "button", class: cls, ...attrs }, name && icon(name), label);
    if (onClick) node.addEventListener("click", onClick);
    return node;
  }
  function facts(pairs) {
    return el("dl", { class: "facts" }, pairs.filter(Boolean).flatMap(([k, v]) =>
      [el("dt", { text: k }), el("dd", {}, v instanceof Node || Array.isArray(v) ? v : String(v ?? "—"))]));
  }
  function segmented({ label, options, value, onChange }) {
    const group = el("span", { class: "seg", role: "group", "aria-label": label });
    const set = (id) => { for (const b of group.children) b.setAttribute("aria-pressed", String(b.dataset.id === id)); };
    for (const o of options) {
      group.append(el("button", { type: "button", "data-id": o.id, "aria-pressed": String(o.id === value), text: o.title,
        on: { click: () => { set(o.id); onChange?.(o.id); } } }));
    }
    return group;
  }
  const input = (attrs = {}) => el("input", { class: attrs.mono ? "input mono" : "input", ...attrs, mono: null });
  function field({ label, hint, control }) {
    return el("label", { class: "field" }, el("span", { text: label }), control, hint && el("small", { text: hint }));
  }
  const panel = (title, ...children) => el("section", { class: "panel" }, title && el("h2", { text: title }), ...children);
  const strip = (tone, ...children) => el("div", { class: tone ? `strip ${tone}` : "strip" }, ...children);
  // Bar: an inline bar of stacked parts, each { value: a fraction of the track, tone }, drawn as
  // SVG rects sized by attribute (no inline style). Meter: a bar and its figure, such as spend
  // against a budget; at 80% or more it turns hot.
  const BAR_TONES = new Set(["ok", "warn", "bad", "info", "muted", "hot"]);
  function bar(parts, { label } = {}) {
    const svg = document.createElementNS(SVG, "svg");
    svg.setAttribute("class", "bar");
    svg.setAttribute("preserveAspectRatio", "none");
    if (label) { svg.setAttribute("role", "img"); svg.setAttribute("aria-label", label); } else svg.setAttribute("aria-hidden", "true");
    let at = 0;
    for (const { value, tone } of parts) {
      const w = Math.min(Math.max(Number(value) || 0, 0), 1 - at);
      if (w <= 0) continue;
      const rect = document.createElementNS(SVG, "rect");
      for (const [k, v] of Object.entries({ x: `${at * 100}%`, y: "0", width: `${w * 100}%`, height: "100%",
        class: BAR_TONES.has(tone) ? `fill ${tone}` : "fill" })) rect.setAttribute(k, v);
      svg.append(rect);
      at += w;
    }
    return svg;
  }
  // Svg: one element of a chart, its look set by class (shell.css), never by a style attribute.
  const SVG_TAGS = new Set(["svg", "g", "rect", "line", "text", "title", "circle", "path"]);
  function svg(tag, attrs = {}, ...children) {
    if (!SVG_TAGS.has(tag)) throw new TypeError(`Unsupported SVG tag: ${tag}`);
    const node = document.createElementNS(SVG, tag);
    for (const [k, v] of Object.entries(attrs || {})) {
      if (v == null || v === false) continue;
      if (k === "text") node.textContent = v;
      else if (/^(?:on|style$)/i.test(k)) throw new TypeError(`Unsupported attribute: ${k}`);
      else node.setAttribute(k, String(v));
    }
    for (const child of children.flat(Infinity)) if (child != null && child !== false) node.append(child);
    return node;
  }
  function meter(value, max, text, { tone } = {}) {
    const f = max > 0 && Number.isFinite(value) ? value / max : null;
    return el("span", { class: "meter" }, f === null ? el("span", { class: "bar-none" }) : bar([{ value: f, tone: tone || (f >= 0.8 ? "hot" : null) }]),
      el("span", { class: "num" }, text));
  }
  // One line per change: `add`, `del`, `stop` (in the way), `note`; and `fold`, a group of
  // lines shown under one line that opens (a plan's unchanged steps).
  function diffBlock(lines) {
    const MARK = { add: "+ ", del: "- ", stop: "! " };
    const line = (l) => l.op === "fold"
      ? el("details", { class: "fold" }, el("summary", { text: l.text }), el("div", { class: "diff" }, l.lines.map(line)))
      : el("span", { class: MARK[l.op] ? l.op : "note", text: `${MARK[l.op] || ""}${l.text}` });
    return el("div", { class: "diff changes" }, lines.map(line));
  }

  // Toast: one at a time, polite.
  let toastNode, toastTimer;
  function toast(message, tone = "ok") {
    clearTimeout(toastTimer);
    if (!toastNode) {
      toastNode = el("div", { class: "toast", role: "status", "aria-live": "polite" });
      document.body.append(toastNode);
    }
    toastNode.className = tone === "ok" ? "toast" : `toast ${tone}`;
    toastNode.textContent = message;
    toastNode.hidden = false;
    toastTimer = setTimeout(() => { toastNode.hidden = true; }, 4500);
  }

  // Dialog: the one modal. Focus moves in and comes back; Tab stays inside; Esc closes.
  let openDialog = null;
  function dialog({ title, body, actions = [], onClose }) {
    openDialog?.close();
    const last = document.activeElement;
    const status = el("span", { class: "status", role: "status" });
    const closeBtn = button("Close", () => close(), { variant: "ghost", size: "sm" });
    const content = el("div", { class: "modal-body" }, body);
    const footer = el("footer", {}, status, ...actions);
    const titleId = `dlg-${Math.random().toString(36).slice(2, 8)}`;
    const modal = el("div", { class: "modal", role: "dialog", "aria-modal": "true", "aria-labelledby": titleId },
      el("header", {}, el("h2", { id: titleId, text: title }), closeBtn), content, footer);
    const scrim = el("div", { class: "scrim" }, modal);
    let busy = false;
    scrim.addEventListener("mousedown", (e) => { if (e.target === scrim && !busy) close(); });
    modal.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && !busy) { e.stopPropagation(); close(); }
      if (e.key !== "Tab") return;
      const items = [...modal.querySelectorAll("button:not(:disabled), input, textarea, select, a[href], [tabindex='0']")];
      if (!items.length) return;
      const [first, end] = [items[0], items[items.length - 1]];
      if (e.shiftKey && document.activeElement === first) { e.preventDefault(); end.focus(); }
      else if (!e.shiftKey && document.activeElement === end) { e.preventDefault(); first.focus(); }
    });
    function close() {
      if (!scrim.isConnected) return;
      scrim.remove();
      openDialog = null;
      onClose?.();
      if (last?.isConnected) last.focus();
    }
    const handle = {
      close, modal, content, footer,
      say(text, bad = false) { status.textContent = text; status.className = bad ? "status error" : "status"; },
      set busy(v) { busy = v; closeBtn.disabled = v; },
      get busy() { return busy; },
    };
    openDialog = handle;
    document.body.append(scrim);
    (content.querySelector("input, textarea, select") || actions[actions.length - 1] || closeBtn).focus();
    return handle;
  }

  // ShowOnce (P3): one component for proxy tokens, person invites and visitor invites.
  function copyField(value) {
    const shown = el("code", { text: value });
    const copy = button("Copy", async () => {
      try {
        await navigator.clipboard.writeText(value);
        copy.lastChild.textContent = "Copied";
        setTimeout(() => { copy.lastChild.textContent = "Copy"; }, 1500);
      } catch {
        const range = document.createRange();
        range.selectNodeContents(shown);
        getSelection().removeAllRanges();
        getSelection().addRange(range);
        toast("Selected. Press Ctrl+C or ⌘C to copy.", "info");
      }
    }, { icon: "copy" });
    return el("div", { class: "copyfield" }, shown, copy);
  }
  const SHOW_ONCE = {
    token: "Shown once. After Done it can’t be shown again; issue a new token if it’s lost.",
    invite: "Shown once. The link works once; make a new invite if it’s lost.",
  };
  function showOnceBody({ note, value, kind = "token" }) {
    return el("div", { class: "section" }, note && el("p", { text: note }), copyField(value),
      el("p", { class: "muted", text: SHOW_ONCE[kind] || SHOW_ONCE.token }));
  }
  function showOnce({ title, note, value, kind }) {
    const done = button("Done", () => d.close(), { variant: "primary" });
    const d = dialog({ title, body: showOnceBody({ note, value, kind }), actions: [done] });
    return d;
  }

  // ConfirmDialog (P2, P4): names the target and the exact change, then asks for the passkey in
  // place through the one write path. `danger` makes the confirm button the danger variant.
  // A write that answers { reveal: {value, note, kind} } turns the dialog into ShowOnce.
  // `form` adds fields to the dialog; `prepare()` reads them when the person confirms and
  // answers { id, change, begin } for this write (`begin`: the change sent to begin, such as a
  // secret's digest, when it differs), or throws an Error whose message the dialog shows.
  function confirm({ title, target = [], diff, effect, form, prepare, action, id, change, danger = false, confirmLabel, onDone }) {
    // A write this console does not declare says so, never a click that silently does nothing.
    if (!writes(action)) { toast(`This console cannot make the write ${action}. Reload and try again.`, "bad"); return null; }
    const summary = el("div", { class: "section", hidden: true });
    const body = [
      target.length ? el("div", { class: "changes" }, facts(target)) : null,
      diff?.length ? el("div", { class: "section" }, el("div", { class: "label", text: "Change" }), diffBlock(diff)) : null,
      form || null,
      effect ? el("p", { class: "ink2", text: effect }) : null,
      summary,
    ];
    const cancel = button("Cancel", () => d.close());
    const ok = button(confirmLabel || "Confirm with passkey", run, { variant: danger ? "danger-primary" : "primary", icon: "key" });
    const d = dialog({ title, body, actions: [cancel, ok] });
    async function run() {
      let ready = { id, change };
      if (prepare) {
        try {
          ready = { id, change, ...(await prepare()) };
        } catch (err) {
          return d.say(err.message || String(err), true);
        }
      }
      ok.disabled = cancel.disabled = true;
      d.busy = true;
      d.say("Preparing…");
      try {
        const done = await write(action, { target: ready.id, change: ready.change, begin: ready.begin }, {
          onSummary(s) {
            const node = summaryNode(s);
            if (node) summary.replaceChildren(el("div", { class: "label", text: "The platform will make this change" }), node);
            summary.hidden = !node;
            d.say("Waiting for your passkey…");
          },
        });
        d.busy = false;
        onDone?.(done);
        if (done?.reveal?.value) {
          d.content.replaceChildren(showOnceBody(done.reveal));
          cancel.remove();
          ok.replaceWith(button("Done", () => d.close(), { variant: "primary" }));
          d.footer.lastChild.focus();
          d.say(done.message || "Done.");
        } else {
          d.close();
          toast(done?.message || "Done.");
        }
      } catch (err) {
        d.busy = false;
        ok.disabled = cancel.disabled = false;
        d.say(err.message || String(err), true);
      }
    }
    return d;
  }
  // The begin step's change summary, however the write states it.
  function summaryNode(s) {
    if (s == null) return null;
    if (typeof s === "string") return el("p", { text: s });
    // The write path answers { action, title, target, change: [lines], destructive }.
    const changes = Array.isArray(s) ? s : Array.isArray(s.change) ? s.change : Array.isArray(s.changes) ? s.changes : null;
    if (changes) {
      const show = (v) => (v === undefined || v === null ? "none" : JSON.stringify(v));
      return diffBlock(changes.flatMap((c) => typeof c === "string" ? [{ op: "note", text: c }] : [
        c.from !== undefined && c.from !== null && { op: "del", text: `${c.path}: ${show(c.from)}` },
        c.to !== undefined && c.to !== null && { op: "add", text: `${c.path}: ${show(c.to)}` },
      ].filter(Boolean)));
    }
    return el("pre", { class: "code", text: JSON.stringify(s, null, 2) });
  }

  // DataTable: every list. Loading skeleton, empty, error with Retry, group rows ({group}),
  // child rows (row.children), expandable rows (expand), and an optional filter.
  function dataTable({ columns, load, label, noun = "this list", empty = "Nothing here.", expand, filter, signal }) {
    const cols = expand ? [{ label: "", cls: "chev", cell: () => icon("chev") }, ...columns] : columns;
    const tbody = el("tbody");
    const table = el("table", { class: "tbl" },
      el("thead", {}, el("tr", {}, cols.map((c) => el("th", { scope: "col", class: c.cls || null }, c.label || "")))), tbody);
    const wrap = el("div", { class: "tbl-wrap", role: label ? "region" : null, tabindex: label ? "0" : null, "aria-label": label || null }, table);
    const count = el("span", { class: "muted" });
    const search = filter ? el("input", { class: "input", type: "search", "data-filter": "", placeholder: filter, "aria-label": filter }) : null;
    const node = el("div", { class: "section" }, filter ? el("div", { class: "toolbar" }, search, el("span", { class: "grow" }), count) : null, wrap);
    const n = cols.length;
    const full = (cls, ...kids) => el("tr", { class: cls }, el("td", { colspan: n }, ...kids));
    const cell = (c, row) => {
      const v = c.cell ? c.cell(row) : row[c.key];
      return el("td", { class: c.cls || null }, v instanceof Node || Array.isArray(v) ? v : String(v ?? "—"));
    };
    function rowsFor(row, child) {
      if (row.group) return [full("group", row.group)];
      const tr = el("tr", { class: [child && "child", expand && "expandable"].filter(Boolean).join(" ") || null }, cols.map((c) => cell(c, row)));
      const out = [tr];
      if (expand) {
        tr.setAttribute("tabindex", "0");
        tr.setAttribute("aria-expanded", "false");
        const detail = el("tr", { class: "detail", hidden: true }, el("td", { colspan: n }));
        const toggle = () => {
          const open = tr.getAttribute("aria-expanded") !== "true";
          tr.setAttribute("aria-expanded", String(open));
          if (open && !detail.firstChild.firstChild) detail.firstChild.append(expand(row));
          detail.hidden = !open;
        };
        tr.addEventListener("click", (e) => { if (!e.target.closest("button, a, input")) toggle(); });
        tr.addEventListener("keydown", (e) => {
          if ((e.key === "Enter" || e.key === " ") && e.target === tr) { e.preventDefault(); toggle(); }
        });
        out.push(detail);
      }
      for (const kid of row.children || []) out.push(...rowsFor(kid, true));
      return out;
    }
    function show(rows) {
      const data = rows.filter((r) => !r.group);
      count.textContent = `${data.length} ${data.length === 1 ? "item" : "items"}`;
      tbody.replaceChildren(...(data.length ? rows.flatMap((r) => rowsFor(r, false)) : [full("empty", empty)]));
      applyFilter();
    }
    function applyFilter() {
      const q = search?.value.trim().toLowerCase();
      for (const tr of tbody.children) {
        if (tr.classList.contains("detail") || tr.classList.contains("group") || tr.classList.contains("empty")) continue;
        tr.hidden = Boolean(q) && !tr.textContent.toLowerCase().includes(q);
        const next = tr.nextElementSibling;
        if (next?.classList.contains("detail") && tr.hidden) next.hidden = true;
      }
    }
    search?.addEventListener("input", applyFilter);
    async function reload() {
      count.textContent = "";
      tbody.replaceChildren(...[1, 2, 3].map((k) => el("tr", {}, cols.map((_, i) =>
        el("td", {}, el("span", { class: `skel w${1 + ((k + i) % 4)}` }))))));
      tbody.setAttribute("aria-busy", "true");
      try {
        const rows = await (typeof load === "function" ? load() : load);
        if (signal?.aborted) return;
        show(Array.isArray(rows) ? rows : []);
      } catch (err) {
        if (signal?.aborted) return;
        tbody.replaceChildren(full("err", `Couldn’t load ${noun}: ${err.message || err}`,
          button("Retry", reload, { size: "sm" })));
      } finally {
        tbody.removeAttribute("aria-busy");
      }
    }
    node.reload = reload;
    reload();
    return node;
  }

  // base64url SHA-256, as the write path binds a secret's value at begin.
  async function sha256(text) {
    const bytes = new Uint8Array(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text)));
    let bin = "";
    for (const b of bytes) bin += String.fromCharCode(b);
    return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  }

  // ---- The read path (P11): POST /app/op, or the recorded fixtures.
  async function op(name, args = {}, signal, forView = false) {
    if (!reads(name)) throw new Error(`The console does not read ${name}.`);
    const data = await (FIXTURES ? fixture(name, args, signal, forView) : servedOp(name, args, signal));
    if (name === "capability_options" && data && typeof data === "object") served.add(data);
    return data;
  }
  async function servedOp(name, args, signal) {
    const res = await fetch("/app/op", {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ name, args }), signal,
    });
    if (res.status === 401 && !signal?.aborted && person !== undefined) signIn();
    const body = await res.json().catch(() => null);
    if (!res.ok || !body || !Object.hasOwn(body, "data")) {
      const err = new Error(body?.error || `The platform answered ${res.status}.`);
      err.status = res.status;
      throw err;
    }
    return body.data;
  }
  // A recorded answer: fixtures/<name>.<arg>.json for a string argument (an instance, a range),
  // else fixtures/<name>.json. Times in a recording that names _recorded_ms move with the
  // clock, so "waiting 6 min" stays true.
  async function fixture(name, args, signal, forView) {
    const wait = (ms) => new Promise((resolve, reject) => {
      const t = setTimeout(resolve, ms);
      signal?.addEventListener("abort", () => { clearTimeout(t); reject(new DOMException("Aborted", "AbortError")); });
    });
    if (forView && fixtureState === "loading") { await wait(1e9); }
    await wait(60);
    if (forView && fixtureState === "error") throw new Error("the platform didn’t answer within 10 seconds (recorded error)");
    const read = async (file) => {
      const res = await fetch(new URL(`${FIXTURES}${file}.json`, location.href), { signal });
      if (!res.ok) throw new Error(`No fixture ${file}.`);
      return res.json();
    };
    // The most specific recording first: one named by the instance, then by another string
    // argument (a range).
    let data = null;
    const named = [args?.instance, ...Object.entries(args || {}).filter(([k]) => k !== "instance").map(([, v]) => v)];
    for (const v of named) {
      if (data == null && typeof v === "string" && /^[\w-]+$/.test(v)) data = await read(`${name}.${v}`).catch(() => null);
    }
    // Cards come from the simulated store, which starts as fixtures/app_cards.json.
    if (name === "app_cards") return [...(await fxStore()).values()].filter((c) => !args?.space || c.space === args.space).map(fxClone);
    data ??= await read(name);
    if (data && typeof data === "object" && typeof data._recorded_ms === "number") data = shiftTimes(data, Date.now() - data._recorded_ms);
    if (name === "timeline_list") data = await fixturePinned(data);
    if (forView && fixtureState === "empty") data = emptied(data);
    return data;
  }
  function shiftTimes(v, by) {
    if (Array.isArray(v)) return v.map((x) => shiftTimes(x, by));
    if (!v || typeof v !== "object") return v;
    return Object.fromEntries(Object.entries(v).map(([k, x]) =>
      [k, typeof x === "number" && x > 1e12 && /(_ms|_at|_since)$/.test(k) && k !== "_recorded_ms" ? x + by : shiftTimes(x, by)]));
  }
  const emptied = (v) => Array.isArray(v) ? [] : v && typeof v === "object"
    ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k, Array.isArray(x) ? [] : x])) : v;

  // ---- The write path (P10): /console/write/<action>/{begin,finish} with {target, change}.
  // begin answers the change summary and the WebAuthn challenge; finish carries the assertion
  // and makes the change once. Called only by ConfirmDialog.
  const REVEALS = new Set(["token-issue", "invite", "visitor-invite"]);
  // `begin`, when given, is the change sent to begin instead (a secret's digest for its value).
  async function write(action, { target, change, begin: beginChange }, { onSummary } = {}) {
    if (!writes(action)) throw new Error(`Unknown write: ${action}`);
    const body = { target, change: change ?? null };
    if (FIXTURES) {
      const on = typeof target === "string" ? target : Object.values(target || {}).join(" / ");
      if (action === "card-approve") {
        await new Promise((r) => setTimeout(r, 250));
        onSummary?.(`Recorded: approve the card ${on}.`);
        await new Promise((r) => setTimeout(r, 450));
        const card = await fixtureApprove(target);
        const shows = card.writes.map((w) => w.action).find((a) => REVEALS.has(a));
        const res = shows ? await fetch(new URL(`${FIXTURES}write.${shows}.json`, location.href)).catch(() => null) : null;
        const recorded = res?.ok ? await res.json().catch(() => ({})) : {};
        return { message: `Approved: ${card.title} (fixture; nothing was sent).`, ...recorded, card };
      }
      await new Promise((r) => setTimeout(r, 250));
      onSummary?.(`Recorded: ${action} on ${on}.`);
      await new Promise((r) => setTimeout(r, 450));
      // A write that reveals something once (P3: a token, a person or visitor invite) answers
      // its made-up recording, fixtures/write.<action>.json.
      const res = REVEALS.has(action) ? await fetch(new URL(`${FIXTURES}write.${action}.json`, location.href)).catch(() => null) : null;
      const recorded = res?.ok ? await res.json().catch(() => ({})) : {};
      return { message: `${action} on ${on}: done (fixture; nothing was sent).`, ...recorded };
    }
    const post = async (step, payload) => {
      const res = await fetch(`/console/write/${action}/${step}`, {
        method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(payload),
      });
      const json = await res.json().catch(() => ({}));
      if (res.status === 401) signIn();
      if (!res.ok || json.error) throw new Error(json.error || `The platform answered ${res.status}.`);
      return json;
    };
    const begin = await post("begin", beginChange === undefined ? body : { target, change: beginChange });
    if (begin.errors) throw new Error([].concat(begin.errors).map((e) => e.message || e).join(" "));
    onSummary?.(begin.summary ?? null);
    const passkey = window.pigeonPasskey;
    if (!passkey) throw new Error("Passkeys are not available on this page.");
    const assertion = await passkey.approve(begin.options);
    return post("finish", { ...body, challenge_id: begin.challenge_id, ...assertion });
  }

  // ---- Cards (docs/plans/console-approvals-home.md): every change that is not one click is a
  // card on Home. propose, update, check and discard are same-origin JSON POSTs to
  // the card routes (CARD_ROUTES), each answering the card as it now stands; approving is the write
  // card-approve, through ConfirmDialog and the passkey. A secret the person types is kept only
  // in this page's memory, by card and write index, sent to check and again at approve, and
  // forgotten once approved or discarded: never in storage, the URL or a log.
  const CARD_ROUTES = Object.freeze(["propose", "update", "check", "discard"]);
  const CARD_OPEN = new Set(["draft", "failed", "waiting", "ready", "applying"]);
  const CARD_KINDS = { credential: "Credential", link: "Cloudflare link", record: "Record change", plan: "Plan",
    ingest: "Ingest run", access: "Access", setting: "Platform setting" };
  const STATE_WORDS = { draft: "draft", failed: "check failed", waiting: "waiting", ready: "ready for a passkey", applying: "applying" };
  const secretsBy = new Map();
  const cardWatchers = new Set();
  let cardLists = new Map();
  // The card Home opens to next: { id, check } (after a proposal, or back from Cloudflare at
  // /app/<instance>#card-<id>).
  let cardFocus = null;
  {
    const at = location.hash.match(/#card-([\w-]+)$/);
    if (at) {
      cardFocus = { id: at[1], check: true };
      history.replaceState(null, "", location.pathname + location.search + (FIXTURES ? location.hash.slice(0, at.index) : ""));
    }
  }
  function cardsChanged(card) {
    cardLists = new Map();
    for (const fn of cardWatchers) { try { fn(card || null); } catch { /* A watcher's own problem. */ } }
  }
  async function cardPost(route, body) {
    if (!CARD_ROUTES.includes(route)) throw new Error(`Unknown card route: ${route}`);
    if (FIXTURES) return fixtureCard(route, body);
    const res = await fetch(`/console/card/${route}`, {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
    });
    const json = await res.json().catch(() => ({}));
    if (res.status === 401) signIn();
    if (!res.ok || json.error) throw new Error(json.error || `The platform answered ${res.status}.`);
    return json;
  }
  const answered = (json) => {
    if (!json?.card?.id) throw new Error("The platform answered no card.");
    cardsChanged(json.card);
    return json.card;
  };
  const secretValues = (id) => {
    const mem = secretsBy.get(id);
    return mem?.size ? Object.fromEntries([...mem].map(([i, value]) => [String(i), { value }])) : null;
  };
  // A write a card may hold, as the console names it: { action, target, change|null }.
  function cardWrite(w) {
    if (!CARD_WRITES.some((name) => name === w?.action)) throw new Error(`The console cannot propose the write ${w?.action}.`);
    return { action: w.action, target: w.target, change: w.change ?? null };
  }
  const sameTarget = (a, b) => JSON.stringify(a ?? null) === JSON.stringify(b ?? null);
  // The open card already proposed for these writes, as Change… twice opens one card. A record
  // change also matches by title, as one space has many.
  function findCard(list, { space, writes, title }) {
    return (list || []).find((c) => c && CARD_OPEN.has(c.state) && c.space === space && c.writes?.length === writes.length
      && c.writes.every((w, i) => w.action === writes[i].action && sameTarget(w.target, writes[i].target))
      && (writes[0]?.action !== "instance-put" || !title || c.title === title)) || null;
  }
  function cardsFor(space) {
    const key = space || "";
    if (!cardLists.has(key)) {
      const load = op("app_cards", space ? { space } : {}).then((v) => (Array.isArray(v) ? v : []));
      cardLists.set(key, load);
      load.catch(() => cardLists.delete(key));
    }
    return cardLists.get(key);
  }
  // Home, scrolled to the card and open; `check` runs its checks there.
  function showCard(card, { check = false } = {}) {
    cardFocus = { id: card.id, check };
    if (current) current.key = null;
    sheetBack = null;
    nav({ instance: card.space || null });
  }
  const cards = Object.freeze({
    KINDS: CARD_KINDS,
    open: (state) => CARD_OPEN.has(state),
    list: (space) => cardsFor(space),
    find: findCard,
    async propose({ space, kind, title, why, writes, waits, from }) {
      const body = { space, writes: writes.map(cardWrite) };
      if (kind) body.kind = kind;
      if (title) body.title = title;
      if (why) body.why = why;
      if (waits?.length) body.waits = waits;
      if (from) body.from = from;
      return answered(await cardPost("propose", body));
    },
    async update(id, writes) {
      return answered(await cardPost("update", { id, writes: writes.map(cardWrite) }));
    },
    async check(id) {
      const values = secretValues(id);
      return answered(await cardPost("check", values ? { id, values } : { id }));
    },
    async discard(id) {
      await cardPost("discard", { id });
      secretsBy.delete(id);
      cardsChanged({ id, state: "discarded" });
    },
    // A secret typed into a card: in this page's memory only.
    remember(id, index, value) {
      if (!secretsBy.has(id)) secretsBy.set(id, new Map());
      if (value) secretsBy.get(id).set(index, value);
      else secretsBy.get(id).delete(index);
    },
    has: (id, index) => Boolean(secretsBy.get(id)?.has(index)),
    // Approve: the card's digest under the passkey, the secrets again (their digest at begin).
    approve(card, { onDone } = {}) {
      const values = secretValues(card.id);
      const targetText = (t) => (typeof t === "string" ? t : Object.values(t || {}).filter((v) => v != null).join(" / "));
      const writeText = (w) => {
        if (w.action !== "data-mail-backfill-start") return `${w.action} on ${targetText(w.target)}`;
        const { account, provider, dry_run, export_prefix } = w.target;
        return [dry_run ? "Dry run" : "Import", account, provider, "All folders", export_prefix].filter(Boolean).join(" · ");
      };
      return confirm({
        title: `Approve: ${card.title}`,
        target: [[card.label || "Card", card.title], ["Space", code(card.space)], ["Card", code(card.id)]],
        diff: (card.writes || []).map((w) => ({ op: "add", text: writeText(w) })),
        effect: "Your passkey signs this card: its writes, the check results and the steps. pigeon makes the writes in order, now, as you.",
        action: "card-approve", id: card.id, change: values ? { values } : {},
        // Fixture mode sends nothing, so it hashes nothing (a plain-http harness has no
        // crypto.subtle).
        prepare: values && !FIXTURES ? async () => {
          const begin = {};
          for (const [i, v] of Object.entries(values)) begin[i] = { digest: await sha256(v.value) };
          return { begin: { values: begin } };
        } : null,
        confirmLabel: "Approve with passkey",
        onDone: (done) => {
          secretsBy.delete(card.id);
          if (done?.card?.id) cardsChanged(done.card);
          onDone?.(done);
        },
      });
    },
    // Continue at Cloudflare: the relink's consent page, which comes back to
    // /app/<instance>#card-<id>.
    async relink(card) {
      const instance = card.writes?.find((w) => w.action === "linked-relink")?.target || card.space;
      if (FIXTURES) return null;
      const passkey = window.pigeonPasskey;
      if (!passkey) throw new Error("Linking is not available on this page.");
      const begin = await passkey.post("/linked/begin", { instance, card: card.id });
      if (!begin?.url) throw new Error("Cloudflare’s page didn’t answer.");
      location.assign(begin.url);
      return begin;
    },
    show: showCard,
    // What Settings and the capability pages make instead of a write (A8): the writes the old
    // passkey dialog sent, proposed as one card, which then opens on Home. Takes ConfirmDialog's
    // arguments: with a `form`, a dialog asks for its fields first and `prepare()` answers
    // { id, change }; a secret's value (`begin` in its answer) is never proposed, the card asks
    // for it. `writes` (a list) replaces the one write `action`, `id`, `change` name.
    compose({ title, target = [], diff, effect, form, prepare, action, id, change, writes, space, kind, from, why }) {
      const at = space || sheet?.id || current?.to?.instance || (instances || []).find(isHome)?.id || null;
      const go = async (ready = {}) => {
        const secret = ready.begin !== undefined;
        const list = writes || [{ action, target: ready.id ?? id, change: secret ? null : (ready.change ?? change ?? null) }];
        const card = await cards.propose({ space: at, kind, title, why: why || effect, writes: list, from: from || (sheet ? "Settings" : "Console") });
        toast(card.state === "draft" ? "A draft card is on Home." : "The card is on Home.");
        showCard(card);
        return card;
      };
      if (!form) {
        go().catch((err) => toast(err.message || String(err), "bad"));
        return null;
      }
      const cancel = button("Cancel", () => d.close());
      const ok = button("Propose on Home", async () => {
        let ready = {};
        try {
          if (prepare) ready = await prepare();
        } catch (err) {
          return d.say(err.message || String(err), true);
        }
        ok.disabled = true;
        try {
          d.close();
          await go(ready);
        } catch (err) {
          toast(err.message || String(err), "bad");
        }
      }, { variant: "primary" });
      const d = dialog({ title, actions: [cancel, ok], body: [
        target.length ? el("div", { class: "changes" }, facts(target)) : null,
        diff?.length ? el("div", { class: "section" }, el("div", { class: "label", text: "Change" }), diffBlock(diff)) : null,
        form,
        el("p", { class: "muted", text: "This proposes a card on Home. Its checks run there, and it changes nothing until someone approves it with a passkey. A secret is typed on the card, never here." }),
      ] });
      return d;
    },
    // The card Home should open now, once.
    take() { const f = cardFocus; cardFocus = null; return f; },
    watch(fn) { cardWatchers.add(fn); return () => cardWatchers.delete(fn); },
    // Change… (or Relink…, Enable…, Add…): proposes the writes (a list, or a function that
    // answers one when clicked), or opens the card already open for them, which the note beside
    // it names ("On Home: draft"). `match` names the writes when they are only known on click.
    control({ space, writes, title, kind, why, from, label = "Change…", match, variant, size = "sm", disabled = false }) {
      const known = match || (Array.isArray(writes) ? writes : null);
      let existing = null;
      const note = el("span", { class: "oncard", hidden: true });
      const btn = button(label, async () => {
        if (existing) return showCard(existing);
        btn.disabled = true;
        try {
          const list = typeof writes === "function" ? await writes() : writes;
          if (!list) return;
          const card = await cards.propose({ space, kind, title, why, writes: list, from });
          toast(card.state === "draft" ? "A draft card is on Home." : "The card is on Home.");
          showCard(card);
        } catch (err) {
          toast(err.message || String(err), "bad");
        } finally {
          btn.disabled = disabled;
        }
      }, { size, variant, disabled });
      if (known && space) {
        cardsFor(space).then((list) => {
          existing = findCard(list, { space, writes: known, title });
          if (!existing) return;
          const link = el("a", { href: href({ instance: space }), text: STATE_WORDS[existing.state] || existing.state });
          link.addEventListener("click", (e) => {
            if (e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
            e.preventDefault();
            showCard(existing);
          });
          note.replaceChildren("On Home: ", link);
          note.hidden = false;
          btn.lastChild.textContent = "Open card";
        }, () => {});
      }
      return el("span", { class: "change" }, btn, note);
    },
  });

  // ---- Cards in fixture mode: fixtures/app_cards.json stands for the platform's store.
  // Propose, update, check, discard and approve are simulated; a check answers
  // fixtures/card_check.<id>.json (a list of checks per attempt, the last repeating), else passes.
  let fxCards = null;
  const fxTries = new Map();
  async function fxStore() {
    if (!fxCards) {
      const res = await fetch(new URL(`${FIXTURES}app_cards.json`, location.href));
      const list = res.ok ? await res.json().catch(() => []) : [];
      fxCards = new Map((Array.isArray(list) ? list : []).map((c) => [c.id, c]));
    }
    return fxCards;
  }
  const fxClone = (v) => JSON.parse(JSON.stringify(v));
  const fxGet = (o, path) => path.split(".").reduce((x, k) => (x == null ? undefined : x[k]), o);
  function fxKind(writes) {
    const a = writes.map((w) => w.action);
    if (a.includes("linked-relink") || a.includes("linked-unlink")) return "link";
    if (a.some((x) => /key-set|token-set|secret-set|compute|register/.test(x))) return "credential";
    if (a.includes("data-ingest-plan")) return "ingest";
    if (a.some((x) => /^(token|invite|passkey|person|member|user|app-|visitor)/.test(x))) return "access";
    if (a.some((x) => /^(model|agents|apple)/.test(x))) return "setting";
    return "record";
  }
  const fxSecret = (w) => /key-set|token-set|secret-set/.test(w.action) && w.change == null;
  function fxView(store, c) {
    c.waits = (c.waits || []).map((w) => ({ ...w, state: store.get(w.id)?.state || "done" }));
    return fxClone(c);
  }
  async function fixtureCard(route, body) {
    const store = await fxStore();
    await new Promise((r) => setTimeout(r, route === "check" ? 700 : 250));
    if (route === "propose") {
      const writes = body.writes;
      const open = findCard([...store.values()], { space: body.space, writes, title: body.title });
      if (open) return { card: fxView(store, open) };
      const kind = body.kind || fxKind(writes);
      const id = `crd_fx${Date.now().toString(36)}${store.size}`;
      const card = {
        id, space: body.space, kind, label: CARD_KINDS[kind] || kind,
        title: body.title || writes.map((w) => w.action).join(", "),
        why: body.why || "Proposed from the console. Run its checks; nobody can approve it before then.",
        asked: { by: person, via: "settings", ...(body.from ? { from: body.from } : {}) },
        state: "draft", who: kind === "ingest" || kind === "plan" ? "operator" : "owner", may_approve: false,
        writes: writes.map((w) => ({ ...w, title: w.action })),
        inputs: writes.flatMap((w, i) => (fxSecret(w) ? [{ write: i, kind: "secret", path: "value", label: "Value", hint: "Typed here, checked, then sent again with your passkey. Never stored before then.", required: true, value: null }] : [])),
        checks: null, steps: writes.map((w) => `Make ${w.action} on ${typeof w.target === "string" ? w.target : Object.values(w.target || {}).join(" / ")}`),
        waits: (body.waits || []).map((w) => ({ id: w, title: store.get(w)?.title || w, state: store.get(w)?.state || "done" })),
        outcome: null, created_ms: Date.now(), expires_ms: Date.now() + 7 * 864e5,
      };
      store.set(id, card);
      return { card: fxView(store, card) };
    }
    const card = store.get(body.id);
    if (!card) throw new Error("No such card (fixture).");
    if (route === "discard") { store.delete(body.id); return { ok: true }; }
    if (route === "update") {
      card.writes = body.writes.map((w, i) => ({ ...w, title: card.writes[i]?.title || w.action }));
      for (const input of card.inputs) {
        if (input.kind === "secret") continue;
        const change = card.writes[input.write]?.change;
        let v = change == null ? undefined : fxGet(change, input.path);
        if (v === undefined && typeof change?.record === "string") { try { v = fxGet(JSON.parse(change.record), input.path); } catch { v = undefined; } }
        if (v !== undefined) input.value = v;
      }
      Object.assign(card, { checks: null, state: "draft", may_approve: false });
      return { card: fxView(store, card) };
    }
    if (route === "check") {
      const n = fxTries.get(card.id) || 0;
      fxTries.set(card.id, n + 1);
      let checks = null;
      try {
        const res = await fetch(new URL(`${FIXTURES}card_check.${card.id}.json`, location.href));
        const tries = res.ok ? await res.json() : null;
        if (Array.isArray(tries) && tries.length) checks = tries[Math.min(n, tries.length - 1)];
      } catch { checks = null; }
      const missing = card.inputs.filter((i) => i.kind === "secret" && i.required && !body.values?.[String(i.write)]?.value);
      if (missing.length) checks = missing.map((i) => ({ id: "value", label: i.label, status: "fail", text: "Nothing was typed." }));
      checks ??= [{ id: "check", label: "Check", status: "ok", text: "The write’s own check passed (fixture; nothing was sent)." }];
      card.checks = checks;
      const waiting = (card.waits || []).some((w) => (store.get(w.id)?.state || "done") !== "done");
      card.state = checks.some((c) => c.status === "fail") ? "failed" : waiting ? "waiting" : "ready";
      card.may_approve = card.state === "ready";
      return { card: fxView(store, card) };
    }
    throw new Error(`No card route ${route}.`);
  }
  // Approve in fixture mode: applying, a step at a time, then done; a card that waited on it
  // moves on.
  async function fixtureApprove(id) {
    const store = await fxStore();
    const card = store.get(id);
    if (!card) throw new Error("No such card (fixture).");
    Object.assign(card, { state: "applying", may_approve: false, outcome: { status: "applying", step: 0, summary: null, error: null, finished_ms: null } });
    const tick = () => {
      if (!store.has(id)) return;
      card.outcome.step += 1;
      if (card.outcome.step < card.steps.length) {
        cardsChanged(fxView(store, card));
        setTimeout(tick, 700);
        return;
      }
      Object.assign(card, { state: "done", outcome: { status: "done", summary: "Applied (fixture; nothing was sent).", error: null, finished_ms: Date.now() } });
      for (const other of store.values()) {
        if (!other.waits?.some((w) => w.id === id)) continue;
        fxView(store, other);
        if (other.state === "waiting" && other.waits.every((w) => w.state === "done")) {
          other.checks = (other.checks || []).map((c) => (c.status === "pending" ? { ...c, status: "ok", text: `Checked again once “${card.title}” was done.` } : c));
          Object.assign(other, { state: "ready", may_approve: true });
        }
      }
      cardsChanged(fxView(store, card));
    };
    setTimeout(tick, 700);
    return fxView(store, card);
  }
  // timeline_list's pinned cards, as the simulated store has them now; a card proposed here
  // joins them.
  async function fixturePinned(data) {
    if (!data || !Array.isArray(data.pinned)) return data;
    const store = await fxStore();
    const pinned = data.pinned.filter((r) => !r.card || store.has(r.card.id))
      .map((r) => (r.card ? { ...r, card: fxView(store, store.get(r.card.id)) } : r));
    const shown = new Set(pinned.filter((r) => r.card).map((r) => r.card.id));
    for (const c of store.values()) {
      if (shown.has(c.id) || !CARD_OPEN.has(c.state)) continue;
      pinned.unshift({ id: `approval:${c.id}`, group: c.kind === "credential" || c.kind === "ingest" ? "data" : "platform", kind: "approval",
        instance: c.space, title: c.title, subtitle: c.label, state: "pending", tone: "warn", started_ms: c.created_ms, ended_ms: null,
        at_ms: c.created_ms, usd: null, by: c.asked?.by || null, facts: [], children: [], approved_by: null, actions: [],
        links: { approval: c.id }, card: fxView(store, c) });
    }
    return { ...data, pinned };
  }

  // ---- Routes. In fixture mode the route lives in the hash, so a static server can serve it.
  // <base>: All spaces. <base>/<instance>: one space's timeline. <base>/<instance>/settings/<tab>:
  // the settings sheet over it. <base>/<instance>/<area>/<view>: an area's page, as before.
  const STABLE = ["overview", "site", "storage", "source", "metrics", "email", "capabilities",
    "sessions", "access", "instances", "platform"];
  // The views the timeline replaced (phase 8): a whole area (view null), or one view of one. Their
  // URLs open the space's timeline, as the Worker's redirect does (page.rs RETIRED).
  const RETIRED = [["inbox", null], ["jobs", null], ["ingest", null], ["ci", null], ["cost", null],
    ["sessions", "live"], ["site", "deployments"]];
  const retired = (area, view) => RETIRED.some(([a, v]) => a === area && (v === null || v === view));
  const SETTINGS = "settings";
  function parseRoute() {
    const raw = FIXTURES ? location.hash.replace(/^#\/?/, "").replace(/#.*$/, "") : location.pathname.slice(base.length);
    const [instance, area, view] = raw.split("/").filter(Boolean).map((s) => { try { return decodeURIComponent(s); } catch { return ""; } });
    if (!area || retired(area, view)) return { page: "timeline", instance: instance || null, area: null, view: null, retired: Boolean(area) };
    if (area === SETTINGS) return { page: SETTINGS, instance, tab: view || null, area: null, view: null };
    return { page: "area", instance: instance || null, area: area || null, view: view || null };
  }
  function cleanSearch() {
    const q = new URLSearchParams(location.search);
    q.delete("instance");
    return q.size ? `?${q}` : "";
  }
  // Where the browser is, as href() spells it: the hash is part of a route only in fixture mode.
  const here = () => location.pathname + location.search + (FIXTURES ? location.hash : "");
  // A space's own timeline is one segment, so a dot in its id is spelled %2E: the Worker serves a
  // dotted last segment as a file (page.rs is_page), never as a page.
  function href({ instance, area, view, page, tab }) {
    const parts = page === SETTINGS ? [instance, SETTINGS, tab] : [instance, area, view];
    const segs = parts.filter(Boolean).map(encodeURIComponent);
    if (segs.length === 1) segs[0] = segs[0].replace(/\./g, "%2E");
    const path = segs.join("/");
    return FIXTURES ? `${location.pathname}${cleanSearch()}#/${path}` : `${base}${path ? `/${path}` : ""}`;
  }

  // ---- Renderers: an area's views (register), and the shell's own pages (page).
  const renderers = new Map();
  function register(area, view, render) {
    const key = `${area}/${view ?? "*"}`;
    if (renderers.has(key)) throw new Error(`Duplicate renderer: ${key}`);
    renderers.set(key, render);
  }
  const PAGES = new Set(["timeline", SETTINGS]);
  const pages = new Map();
  function page(name, render) {
    if (!PAGES.has(name)) throw new Error(`Unknown page: ${name}`);
    if (pages.has(name)) throw new Error(`Duplicate page: ${name}`);
    pages.set(name, render);
  }
  // Helpers one view file lends another (views.js: inboxItems, planLines).
  const lib = {};

  // ---- State.
  let instances = null;
  let instancesLoad = null;
  const manifests = new Map();
  let current = null;
  let viewLoad = null;
  let switcherOpen = false;
  let accountOpen = false;
  let app, top, main, foot;
  // What waits for the person's passkey, per space, as the timeline last read it.
  const waitingBy = new Map();

  const isHome = (record) => record?.account?.kind === "home";
  async function loadInstances() {
    if (instances) return instances;
    instancesLoad ??= op("instances_list", {}).then((list) => {
      instances = Array.isArray(list) ? list : [];
      return instances;
    }).catch((err) => { instancesLoad = null; throw err; });
    return instancesLoad;
  }
  async function manifestFor(id) {
    const key = id || "";
    if (!manifests.has(key)) {
      const load = op("console_manifest", id ? { instance: id } : {});
      manifests.set(key, load);
      load.catch(() => manifests.delete(key));
    }
    return manifests.get(key);
  }
  const ordered = (views) => [...(views || [])].sort((a, b) => (a.order ?? 0) - (b.order ?? 0));
  const titleOf = (id) => instances?.find((r) => r.id === id)?.title || id;

  // ---- Navigation.
  function nav(to, { replace = false } = {}) {
    const url = href(to);
    if (url !== here()) history[replace ? "replaceState" : "pushState"](null, "", url);
    render({ focus: true });
  }

  async function render({ focus = false } = {}) {
    if (person === undefined) return signIn();
    const asked = parseRoute();
    frame();
    // The sheet opening, closing or changing tab over the timeline it opened from leaves that
    // timeline be.
    const key = asked.page === "area" ? null : asked.instance || "*";
    if (key && current?.page === "timeline" && (current.key === key || (asked.page === SETTINGS && sheetBack))) {
      return route(asked, null, focus);
    }
    viewLoad?.abort();
    const { signal } = (viewLoad = new AbortController());
    if (!current) main.replaceChildren(el("p", { class: "muted", role: "status", text: "Loading the console…" }));
    let list = [];
    try { list = await loadInstances(); } catch { /* The switcher shows only the current space. */ }
    if (signal.aborted) return;
    return route(asked, signal, focus, list);
  }

  async function route(asked, signal, focus, list = instances || []) {
    if (asked.page !== "area") {
      const home = list.find(isHome)?.id || null;
      const id = asked.instance || null;
      // A retired view's URL: the space's timeline, in place of it.
      if (asked.retired) history.replaceState(null, "", href({ instance: id }));
      if (signal) {
        // A new timeline: All spaces, or one space's.
        current = { page: "timeline", key: id || "*", to: { instance: id }, record: list.find((r) => r.id === id) || null, manifest: null, sheet: null };
        document.title = `${id ? titleOf(id) : "All spaces"} · ${site}`;
        topbar();
        renderTimeline(signal, focus, home);
        footer(id || home);
      } else topbar();
      if (asked.page === SETTINGS && id) openSheet(id, asked.tab, list);
      else closeSheetNode();
      return;
    }
    closeSheetNode();
    const instanceId = asked.instance || list.find(isHome)?.id || null;
    let manifest;
    try {
      manifest = await manifestFor(instanceId);
    } catch (err) {
      if (signal.aborted) return;
      current = null;
      topbar();
      return main.replaceChildren(el("div", { class: "page-head" }, el("h1", { text: site })),
        strip("bad", el("span", { class: "grow", text: `Couldn’t load the console for ${instanceId || "this platform"}: ${err.message}` }),
          button("Retry", () => { manifests.delete(instanceId || ""); render(); }, { size: "sm" })));
    }
    if (signal.aborted) return;
    const areas = manifest.areas || [];
    const fallback = areas.find((a) => a.id === "overview") || areas[0];
    let area = areas.find((a) => a.id === asked.area);
    if (!area) {
      // M5: the space has no such area, so its Overview opens and the toast says why.
      const overview = areas.find((a) => a.id === "overview") || fallback;
      const was = current?.manifest?.areas.find((a) => a.id === asked.area)?.title || asked.area;
      toast(`${manifest.instance?.title || "This space"} has no ${was} section, so its ${overview.title} opened instead.`, "info");
      area = overview;
    }
    const views = ordered(area.views);
    const view = views.find((v) => v.id === asked.view) || views[0] || null;
    const to = { instance: manifest.instance?.id || instanceId, area: area.id, view: view?.id || null };
    const canonical = href(to);
    if (canonical !== here()) history.replaceState(null, "", canonical + (FIXTURES ? "" : location.hash));
    const record = list.find((r) => r.id === to.instance) || null;
    current = { page: "area", key: null, manifest, area, view, record, to };
    document.title = `${area.title} · ${manifest.instance?.title || site}`;
    topbar();
    footer(to.instance);
    renderMain(signal, focus);
  }

  function frame() {
    if (app?.isConnected) return;
    top = el("header", { class: "top" });
    main = el("main", { class: "main", id: "main", tabindex: "-1" });
    foot = el("footer", { class: "foot", hidden: true });
    app = el("div", { class: "app" }, top, main, foot);
    root.replaceChildren(el("a", { class: "skip", href: "#main", text: "Skip to content" }), app);
  }

  // ---- The top bar: the mark, then Settings, the space switcher and the account on the right.
  const initial = (title) => ([...String(title || "?")][0] || "?").toUpperCase();
  const ini = (title, home) => el("span", { class: home ? "ini home" : "ini", "aria-hidden": "true", text: initial(title) });
  function instanceText(title, host, strongTitle) {
    return el("span", { class: "sw-text" }, el(strongTitle ? "strong" : "span", { text: title }), el("small", { text: host || "—" }));
  }
  const waitingIn = (id) => (id ? waitingBy.get(id) || 0 : [...waitingBy.values()].reduce((a, n) => a + n, 0));
  const badge = (n, label) => (n ? el("span", { class: "badge", "aria-label": label || `${n} waiting`, text: String(n) }) : null);
  // Where picking a space goes from here: the same page of that space (an area's page, the
  // settings tab), else its timeline; All spaces is always the timeline.
  function routeFor(id) {
    if (!id) return { instance: null };
    if (current?.page === "area") return { instance: id, area: current.area.id, view: current.view?.id };
    const asked = parseRoute();
    if (asked.page === SETTINGS) return { instance: id, page: SETTINGS, tab: asked.tab };
    return { instance: id };
  }
  function topbar() {
    if (!top) return;
    const list = instances || [];
    const at = current?.to?.instance || null;
    const scoped = current?.page === "area" || Boolean(at);
    const record = list.find((r) => r.id === at);
    const title = scoped ? record?.title || current?.manifest?.instance?.title || at : "All spaces";
    const n = waitingIn(scoped ? at : null);
    const homeLink = routeLink({ instance: null }, [el("span", { class: "mark", "aria-hidden": "true" }), el("span", { class: "brand-name", text: site })],
      { class: "brand", "aria-label": `${site}: All spaces` });
    const settingsTo = at || list.find(isHome)?.id || list[0]?.id || null;
    const gear = settingsTo
      ? el("a", { href: href({ instance: settingsTo, page: SETTINGS }), class: "btn top-btn", "aria-haspopup": "dialog",
        "aria-label": `Settings for ${titleOf(settingsTo)}`, "data-settings": "" }, icon("gear"), el("span", { text: "Settings" }))
      : null;
    gear?.addEventListener("click", (e) => {
      if (e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
      e.preventDefault();
      switcherOpen = false;
      accountOpen = false;
      // Closing goes back to the timeline it opened over.
      if (current?.page === "timeline") sheetBack = { instance: current.to.instance };
      nav({ instance: settingsTo, page: SETTINGS });
    });
    const swButton = el("button", {
      type: "button", class: "sw-btn", "aria-haspopup": "menu", "aria-expanded": String(switcherOpen),
      "aria-label": `Space: ${title}${n ? `, ${n} waiting` : ""}. Switch space (o)`,
    }, scoped ? ini(title, isHome(record) || current?.manifest?.instance?.home) : el("span", { class: "ini all", "aria-hidden": "true", text: "∗" }),
    el("span", { class: "sw-title", text: title }), badge(n), el("span", { class: "car", "aria-hidden": "true" }), el("kbd", { text: "o" }));
    swButton.addEventListener("click", () => toggleSwitcher());
    const switcher = el("div", { class: "switcher" }, swButton);
    if (switcherOpen) {
      const item = (id, label, sub, home) => {
        const count = waitingIn(id);
        const a = el("a", { role: "menuitemradio", href: href(routeFor(id)), "aria-checked": String((scoped ? at : null) === id) },
          id ? ini(label, home) : el("span", { class: "ini all", "aria-hidden": "true", text: "∗" }), instanceText(label, sub),
          count ? badge(count) : home ? pill("Home", "accent") : null);
        a.addEventListener("click", (e) => {
          if (e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
          e.preventDefault();
          switcherOpen = false;
          nav(routeFor(id));
        });
        return a;
      };
      const choices = list.length ? list : record ? [record] : [];
      const pop = el("div", { class: "sw-pop", role: "menu", "aria-label": "Spaces" },
        item(null, "All spaces", `${choices.length} ${choices.length === 1 ? "space" : "spaces"}, one timeline`),
        el("hr"), el("div", { class: "label", text: "Spaces" }),
        choices.map((x) => item(x.id, x.title || x.id, [x.zones?.[0], isHome(x) ? "home" : x.account?.kind].filter(Boolean).join(" · "), isHome(x))));
      switcher.append(pop);
    }
    top.replaceChildren(el("div", { class: "top-in" }, homeLink, el("span", { class: "grow" }), gear, switcher, accountFoot()));
  }
  // The timeline reports what it pinned: pending approvals per space.
  function setWaiting(scope, pinned) {
    const counts = new Map();
    // A card counts when it is ready for this person's passkey; another approval, always.
    for (const r of pinned || []) {
      if (r?.card ? r.card.state === "ready" && r.card.may_approve : r?.kind === "approval") counts.set(r.instance, (counts.get(r.instance) || 0) + 1);
    }
    if (!scope) waitingBy.clear();
    else waitingBy.delete(scope);
    for (const [id, n] of counts) waitingBy.set(id, n);
    if (!switcherOpen) topbar();
  }
  const initials = (name) => String(name || "?").split(/\s+/).filter(Boolean).slice(0, 2).map((w) => initial(w)).join("");
  function routeLink(to, children, attrs = {}) {
    const a = el("a", { href: href(to), ...attrs }, children);
    a.addEventListener("click", (e) => {
      if (e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
      e.preventDefault();
      switcherOpen = false;
      accountOpen = false;
      nav(to);
    });
    return a;
  }
  function toggleSwitcher(open = !switcherOpen) {
    switcherOpen = open;
    if (open) accountOpen = false;
    topbar();
    const target = open ? top.querySelector(".sw-pop a[aria-checked='true']") || top.querySelector(".sw-pop a") : top.querySelector(".sw-btn");
    target?.focus();
  }

  // Theme: system, light or dark; a per-viewer convenience kept in this browser only.
  const THEMES = ["system", "light", "dark"];
  function theme() { try { return localStorage.getItem("pigeon.theme") || "system"; } catch { return "system"; } }
  function applyTheme(t) {
    if (t === "system") delete document.documentElement.dataset.theme;
    else document.documentElement.dataset.theme = t;
  }

  // The account menu, at the top bar's right: the theme, the shortcuts and sign out. It follows
  // the switcher's menu pattern: ↑ ↓ move between the theme, "Keyboard shortcuts" and
  // "Sign out"; ← → move within the theme's radios; Escape or a click outside closes it.
  const THEME_LABELS = { system: ["System", "system"], light: ["Light", "sun"], dark: ["Dark", "moon"] };
  function accountFoot() {
    const status = el("span", { class: "sr-only", role: "status" });
    const picked = theme();
    const radios = THEMES.map((t) => {
      const [label, glyph] = THEME_LABELS[t];
      const r = el("button", { type: "button", role: "radio", "aria-checked": String(t === picked), "aria-label": label, title: label,
        tabindex: t === picked ? "0" : "-1" }, icon(glyph));
      r.addEventListener("click", () => {
        try { localStorage.setItem("pigeon.theme", t); } catch { /* Kept for this page only. */ }
        applyTheme(t);
        for (const x of radios) {
          x.setAttribute("aria-checked", String(x === r));
          x.tabIndex = x === r ? 0 : -1;
        }
        r.focus();
      });
      return r;
    });
    const keys = el("button", { type: "button", class: "mi", role: "menuitem", tabindex: "-1", "aria-keyshortcuts": "?" },
      icon("keyboard"), "Keyboard shortcuts", el("kbd", { text: "?" }));
    keys.addEventListener("click", () => { toggleAccount(false); help(); });
    const out = el("button", { type: "button", class: "mi", role: "menuitem", tabindex: "-1" }, icon("signout"), "Sign out");
    out.addEventListener("click", () => signOut(out, status));
    const pop = el("div", { class: "acct-pop", role: "menu", "aria-label": "Account", id: "acct-menu", hidden: !accountOpen },
      el("div", { class: "who-head" }, el("strong", { text: person || "" })),
      el("hr", { class: "who-sep" }),
      el("div", { class: "theme", role: "none" }, el("span", { text: "Theme" }),
        el("div", { class: "seg", role: "radiogroup", "aria-label": "Theme" }, radios)),
      keys, el("hr"), out);
    pop.addEventListener("keydown", (e) => {
      const at = document.activeElement;
      const onRadio = radios.includes(at);
      if (e.key === "ArrowDown" || e.key === "ArrowUp") {
        const stops = [radios.find((r) => r.tabIndex === 0) || radios[0], keys, out];
        const i = onRadio ? 0 : stops.indexOf(at);
        stops[(i + (e.key === "ArrowDown" ? 1 : -1) + stops.length) % stops.length].focus();
      } else if (onRadio && (e.key === "ArrowLeft" || e.key === "ArrowRight")) {
        const next = radios[(radios.indexOf(at) + (e.key === "ArrowRight" ? 1 : -1) + radios.length) % radios.length];
        for (const x of radios) x.tabIndex = x === next ? 0 : -1;
        next.focus();
      } else if (e.key === "Escape" || e.key === "Tab") {
        toggleAccount(false);
      } else return;
      e.preventDefault();
      e.stopPropagation();
    });
    const btn = el("button", { type: "button", class: "acct-btn", "aria-haspopup": "menu", "aria-expanded": String(accountOpen),
      "aria-controls": "acct-menu", "aria-label": `Account: ${person || ""}` },
      el("span", { class: "avatar", "aria-hidden": "true", text: initials(person) }));
    btn.addEventListener("click", () => toggleAccount());
    return el("div", { class: "acct" }, btn, pop, status);
  }
  // Opens or closes the account menu; opening it closes the switcher. Focus moves to the
  // checked theme when it opens, and back to the account button when it closes, unless `focus`
  // is false.
  function toggleAccount(open = !accountOpen, { focus = true } = {}) {
    accountOpen = open;
    if (open && switcherOpen) {
      switcherOpen = false;
      topbar();
    }
    const pop = top?.querySelector(".acct-pop");
    const btn = top?.querySelector(".acct-btn");
    if (!pop || !btn) return;
    pop.hidden = !open;
    btn.setAttribute("aria-expanded", String(open));
    if (!focus) return;
    (open ? pop.querySelector("[role='radio'][tabindex='0']") : btn)?.focus();
  }

  // ---- The footer (T15): the space's site footer; its alternate wording shows while the
  // checkbox on its label is ticked, as on the site. Nothing when it answers none.
  let footFor;
  async function footer(id) {
    if (!foot || footFor === id) return;
    footFor = id;
    foot.hidden = true;
    foot.replaceChildren();
    if (!id) return;
    let f = null;
    try { f = await op("app_site_footer", { instance: id }); } catch { f = null; }
    if (footFor !== id || !f || typeof f !== "object" || !f.text) return;
    const line = el("p", { class: "cline" });
    if (f.alternate) {
      const box = el("input", { type: "checkbox", id: "foot-alt", class: "who" });
      line.append(box, el("label", { for: "foot-alt", class: "copy" }, el("span", { class: "t1", text: f.text }), el("span", { class: "t2", text: f.alternate })));
    } else line.append(el("span", { text: f.text }));
    let link = null;
    try { link = f.link?.url && new URL(f.link.url).protocol === "https:" ? f.link : null; } catch { link = null; }
    if (link) line.append(" ", el("a", { class: "ext", href: link.url, target: "_blank", rel: "noopener noreferrer" }, link.title || link.url, icon("ext")));
    foot.replaceChildren(el("div", { class: "wrap" }, line));
    foot.hidden = false;
  }

  // ---- The timeline page (views/timeline.js), All spaces or one space.
  async function renderTimeline(signal, focus, home) {
    const id = current.to.instance;
    const renderer = pages.get("timeline");
    const outlet = el("div", { class: "view home", "aria-busy": "true" });
    main.replaceChildren(outlet);
    if (focus) main.focus({ preventScroll: true });
    if (!renderer) {
      outlet.removeAttribute("aria-busy");
      return outlet.append(strip("neutral", el("span", { text: "This console has no timeline yet." })));
    }
    const ctx = {
      instance: id, record: current.record, spaces: instances || [], home, signal,
      op: (name, args) => op(name, args, signal, true),
      nav, href, refresh: () => refresh(),
      waiting: (pinned) => { if (!signal.aborted) setWaiting(id, pinned); },
      settings: () => (id || home ? href({ instance: id || home, page: SETTINGS }) : null),
    };
    try {
      const node = await renderer(ctx);
      if (!signal.aborted) outlet.replaceChildren(node);
    } catch (err) {
      if (!signal.aborted) {
        outlet.replaceChildren(strip("bad", el("span", { class: "grow", text: err.message || String(err) }),
          button("Retry", () => render({ focus: true }), { size: "sm" })));
      }
    } finally {
      outlet.removeAttribute("aria-busy");
    }
  }

  // ---- The settings sheet (T10): over the timeline; views/settings.js draws what is in it.
  // Escape, the scrim or the page's own close() goes back to where it opened from; focus stays
  // inside while it is open and comes back to Settings when it closes.
  let sheet = null;
  let sheetLoad = null;
  let sheetBack = null;
  function sheetTrap(e) {
    if (openDialog) return;
    if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); closeSheet(); return; }
    if (e.key !== "Tab") return;
    const items = [...sheet.box.querySelectorAll("button:not(:disabled), input:not(:disabled), textarea, select, a[href], [tabindex='0']")]
      .filter((n) => !n.closest("[hidden]"));
    if (!items.length) { e.preventDefault(); return; }
    const [first, end] = [items[0], items[items.length - 1]];
    if (e.shiftKey && (document.activeElement === first || document.activeElement === sheet.box)) { e.preventDefault(); end.focus(); }
    else if (!e.shiftKey && document.activeElement === end) { e.preventDefault(); first.focus(); }
  }
  async function openSheet(id, tab, list) {
    const fresh = !sheet;
    if (fresh) {
      const box = el("div", { class: "sheet", role: "dialog", "aria-modal": "true", "aria-label": `Settings for ${titleOf(id)}`, tabindex: "-1" });
      const scrim = el("div", { class: "sheet-scrim" });
      scrim.addEventListener("mousedown", (e) => { if (e.target === scrim) closeSheet(); });
      box.addEventListener("keydown", sheetTrap);
      sheet = { box, scrim, last: document.activeElement, id: null, tab: null };
      document.documentElement.classList.add("sheet-open");
      document.body.append(scrim, box);
      if (!sheetBack) sheetBack = { instance: current?.to?.instance || null };
    }
    if (!fresh && sheet.id === id && sheet.tab === tab) return;
    sheet.id = id;
    sheet.tab = tab;
    sheet.box.setAttribute("aria-label", `Settings for ${titleOf(id)}`);
    current.sheet = { id, tab };
    sheetLoad?.abort();
    const { signal } = (sheetLoad = new AbortController());
    const renderer = pages.get(SETTINGS);
    const record = (list || []).find((r) => r.id === id) || null;
    const close = button("Close", () => closeSheet(), { variant: "ghost", size: "sm" });
    if (!renderer) {
      sheet.box.replaceChildren(el("div", { class: "sh-hd" }, el("h2", { text: `Settings · ${titleOf(id)}` }), close),
        el("div", { class: "sh-body" }, strip("neutral", el("span", { text: "This console has no settings page yet." }))));
    } else {
      if (fresh) sheet.box.replaceChildren(el("div", { class: "sh-hd" }, el("h2", { text: `Settings · ${titleOf(id)}` }), close),
        el("p", { class: "sh-body muted", role: "status", text: "Loading…" }));
      const ctx = {
        instance: id, record, tab, spaces: list || [], signal,
        op: (name, args) => op(name, args, signal, true),
        manifest: () => manifestFor(id),
        nav, href,
        go: (to, { replace = false } = {}) => nav({ instance: id, page: SETTINGS, tab: to }, { replace }),
        close: () => closeSheet(),
        refresh: () => { manifests.delete(id); refresh(); },
      };
      try {
        const node = await renderer(ctx);
        if (signal.aborted || !sheet) return;
        sheet.box.replaceChildren(node);
      } catch (err) {
        if (signal.aborted || !sheet) return;
        sheet.box.replaceChildren(el("div", { class: "sh-hd" }, el("h2", { text: `Settings · ${titleOf(id)}` }), close),
          el("div", { class: "sh-body" }, strip("bad", el("span", { class: "grow", text: err.message || String(err) }),
            button("Retry", () => { sheet.tab = null; openSheet(id, tab, list); }, { size: "sm" }))));
      }
    }
    if (!sheet || signal.aborted) return;
    const into = sheet.box.querySelector("[aria-current='page']") || sheet.box.querySelector("[autofocus], h2[tabindex], button, a[href], input") || sheet.box;
    if (fresh || !sheet.box.contains(document.activeElement)) into.focus({ preventScroll: true });
  }
  function closeSheet() {
    const back = sheetBack || { instance: current?.to?.instance || null };
    sheetBack = null;
    nav(back);
  }
  function closeSheetNode() {
    if (!sheet) return;
    sheetLoad?.abort();
    const { box, scrim, last } = sheet;
    sheet = null;
    sheetBack = null;
    if (current) current.sheet = null;
    box.remove();
    scrim.remove();
    document.documentElement.classList.remove("sheet-open");
    (last?.isConnected && last !== document.body ? last : top?.querySelector("[data-settings]"))?.focus({ preventScroll: true });
  }

  // ---- An area's page.
  async function renderMain(signal, focus) {
    const { manifest, area, view } = current;
    const inst = manifest.instance || {};
    const views = ordered(area.views);
    const heading = el("h1", { tabindex: "-1", text: area.title });
    const head = el("div", { class: "page-head" },
      el("div", { class: "grow" }, el("div", { class: "crumbs" }, routeLink({ instance: inst.id }, inst.title || inst.id), " /"), heading));
    const outlet = el("div", { class: "view", "aria-busy": "true" });
    main.replaceChildren(head);
    if (views.length > 1) {
      main.append(el("nav", { class: "subtabs", "aria-label": `${area.title} views` }, views.map((v) =>
        routeLink({ instance: inst.id, area: area.id, view: v.id }, v.title, { "aria-current": v.id === view?.id ? "page" : null }))));
    }
    main.append(outlet);
    if (focus) heading.focus({ preventScroll: true });
    if (view?.upgrade) {
      outlet.removeAttribute("aria-busy");
      return outlet.append(upgradeNotice(inst, area, view));
    }
    const renderer = renderers.get(`${area.id}/${view?.id ?? "*"}`) || renderers.get(`${area.id}/*`);
    if (!renderer) {
      outlet.removeAttribute("aria-busy");
      return outlet.append(strip("neutral", el("span", { text: `This console has no page for ${area.title}${view ? ` › ${view.title}` : ""} yet.` })));
    }
    const ctx = {
      instance: inst, record: current.record, area: area.id, areaTitle: area.title, view, viewCount: views.length, manifest, signal,
      op: (name, args) => op(name, args, signal, true),
      nav, refresh: () => refresh(),
    };
    try {
      const node = await renderer(ctx);
      if (!signal.aborted) outlet.replaceChildren(node);
    } catch (err) {
      if (!signal.aborted) {
        outlet.replaceChildren(strip("bad", el("span", { class: "grow", text: err.message || String(err) }),
          button("Retry", () => render({ focus: true }), { size: "sm" })));
      }
    } finally {
      outlet.removeAttribute("aria-busy");
    }
  }
  // After a write: the manifest (the Inbox count, the areas), the spaces and the page read
  // again; an open sheet is drawn again too.
  function refresh() {
    manifests.delete(current?.to?.instance || "");
    manifests.delete("");
    instances = null;
    instancesLoad = null;
    if (current) current.key = null;
    if (sheet) { sheet.tab = Symbol("again"); }
    render();
  }

  // UpgradeNotice (M4): the view stays in the nav; its page asks for the capability upgrade,
  // which is made in Capabilities like every capability change.
  function upgradeNotice(inst, area, view) {
    const { selected, since } = view.upgrade || {};
    const capsArea = current.manifest.areas.find((a) => a.id === "capabilities");
    return el("div", { class: "notice" },
      el("strong", { text: `${view.title} needs ${view.capability} ${since} or later.` }),
      el("p", { class: "ink2", text: `${inst.title} runs ${view.capability} ${selected}. Upgrading changes the pin on the space’s record, like every capability change, and you approve it with your passkey.` }),
      capsArea ? el("div", { class: "toolbar" }, routeLink({ instance: inst.id, area: "capabilities", view: ordered(capsArea.views)[0]?.id || null },
        `Upgrade ${view.capability} in Capabilities`, { class: "btn btn-primary" })) : null);
  }

  // ---- Help overlay and keyboard map.
  function help() {
    const areas = current?.page === "area" ? current.manifest.areas : [];
    const row = (keys, text) => [el("span", {}, keys.map((k, i) => [i ? " " : "", el("kbd", { text: k })])), el("span", { text })];
    const got = button("Got it", () => d.close(), { variant: "primary" });
    const d = dialog({
      title: "Keyboard shortcuts", actions: [got],
      body: [el("p", { class: "muted", text: areas.length ? "Area shortcuts follow the current space’s sections." : "On the timeline, Enter opens or closes the focused card." }),
        el("div", { class: "help-grid" },
          row(["o"], "Switch space (↑ ↓ to move, Enter to open)"),
          areas.filter((a) => a.key).map((a) => row(["g", a.key], `Go to ${a.title}`)),
          row(["/"], "Search the timeline, or filter the list on this page"),
          row(["Enter"], "Open the focused card or row"),
          row(["Esc"], "Close a dialog, menu or the settings"),
          row(["?"], "Show these shortcuts"))],
    });
  }
  let pendingG = 0;
  document.addEventListener("keydown", (e) => {
    if (openDialog) return;
    if (accountOpen && e.key === "Escape") { e.preventDefault(); toggleAccount(false); return; }
    if (!current) return;
    if (switcherOpen) {
      if (e.key === "Escape") { e.preventDefault(); toggleSwitcher(false); return; }
      if (e.key === "ArrowDown" || e.key === "ArrowUp") {
        const items = [...top.querySelectorAll(".sw-pop a")];
        const at = items.indexOf(document.activeElement);
        items[(at + (e.key === "ArrowDown" ? 1 : -1) + items.length) % items.length]?.focus();
        e.preventDefault();
        return;
      }
    }
    if (sheet) return;
    if (e.target.closest?.("input, textarea, select, [contenteditable]") || e.metaKey || e.ctrlKey || e.altKey) return;
    if (Date.now() - pendingG < 1200) {
      pendingG = 0;
      const a = current.manifest?.areas.find((x) => x.key === e.key);
      if (a) { e.preventDefault(); nav({ instance: current.to.instance, area: a.id, view: ordered(a.views)[0]?.id || null }); }
      return;
    }
    if (e.key === "g" && current.page === "area") { pendingG = Date.now(); return; }
    if (e.key === "?") { e.preventDefault(); help(); return; }
    if (e.key === "o") { e.preventDefault(); toggleSwitcher(); return; }
    if (e.key === "/") {
      const f = main.querySelector("[data-filter]");
      if (f) { e.preventDefault(); f.focus(); }
    }
  });
  document.addEventListener("click", (e) => {
    if (switcherOpen && !e.target.closest(".switcher")) toggleSwitcher(false);
    if (accountOpen && !e.target.closest(".acct")) {
      // Focus goes back to the account button, unless the click put it somewhere else.
      const at = document.activeElement;
      toggleAccount(false, { focus: at === document.body || Boolean(at?.closest(".acct")) });
    }
  });

  // ---- Sign in and out.
  function signIn() {
    person = undefined;
    accountOpen = false;
    current = null;
    viewLoad?.abort();
    closeSheetNode();
    const status = el("p", { class: "muted", role: "status" });
    const passkey = window.pigeonPasskey;
    const go = button("Sign in with passkey", async () => {
      go.disabled = true;
      status.textContent = "Waiting for your passkey…";
      try {
        const begin = await passkey.post("/console/sign-in/begin", {});
        const assertion = await passkey.approve(begin.options);
        await passkey.post("/console/sign-in/finish", { challenge_id: begin.challenge_id, ...assertion });
        location.reload();
      } catch (err) {
        status.textContent = err.message;
        go.disabled = false;
      }
    }, { variant: "primary", icon: "key" });
    app = null;
    root.replaceChildren(el("main", { class: "signin" }, el("div", { class: "box" },
      el("div", { class: "lockup" }, el("span", { class: "mark", "aria-hidden": "true" }), el("span", { text: site })),
      el("h1", { text: "Sign in" }), el("p", { class: "muted", text: "Use your passkey to open the console." }), go, status)));
  }
  async function signOut(btn, status) {
    if (FIXTURES) return toast("Signed out (fixture; nothing was sent).", "info");
    btn.disabled = true;
    try {
      await window.pigeonPasskey.post("/console/sign-out", {});
      signIn();
    } catch (err) {
      status.textContent = err.message;
      toast(err.message, "bad");
      btn.disabled = false;
    }
  }

  // ---- Mail (Email › Mailboxes). A message's HTML is the sender's: it is shown only in an
  // iframe sandboxed with no permissions at all (no scripts, an opaque origin, no forms, no
  // popups), carrying its own policy that loads nothing remote, so remote images and trackers
  // are blocked. It never enters the console's own DOM.
  const MAIL_POLICY = "default-src 'none'; img-src data:; style-src 'unsafe-inline'; font-src data:";
  function mailFrame(html, title) {
    const frame = document.createElement("iframe");
    frame.setAttribute("sandbox", "");
    frame.setAttribute("referrerpolicy", "no-referrer");
    frame.setAttribute("title", title || "Message");
    frame.setAttribute("class", "mail-frame");
    frame.srcdoc = `<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="${MAIL_POLICY}">${String(html ?? "")}`;
    return frame;
  }
  // Hands the person a file read through /app/op (`data_read_get_object`'s answer): never opened
  // in the console, only saved.
  function saveFile(name, type, encoding, body) {
    const bytes = encoding === "base64" ? Uint8Array.from(atob(body || ""), (c) => c.charCodeAt(0)) : new TextEncoder().encode(body || "");
    const url = URL.createObjectURL(new Blob([bytes], { type: type || "application/octet-stream" }));
    const a = document.createElement("a");
    a.setAttribute("href", url);
    a.setAttribute("download", String(name || "file").replace(/[\/\\]/g, "_"));
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 10000);
  }

  window.pigeonShell = Object.freeze({
    register, op: (name, args) => op(name, args), el, icon, pill, tag, code, button, facts, segmented, input, field,
    panel, strip, bar, meter, diffBlock, dataTable, toast, dialog, confirm, sha256, showOnce, copyField, href,
    mailFrame, saveFile, allowDeclared, page, lib, svg,
    cards,
    get fixtures() { return Boolean(FIXTURES); },
  });

  applyTheme(theme());
  window.addEventListener("popstate", () => render({ focus: true }));
  document.addEventListener("DOMContentLoaded", () => render(), { once: true });
})();
