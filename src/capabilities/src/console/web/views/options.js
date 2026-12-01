/* Capability options (docs/plans/capability-options.md): the eight primitives that draw what a
 * capability declares, as `capability_options {instance, capability}` (a Drawer) and
 * `capabilities_options {instance}` (a List) answer it, exactly as console/options.rs serializes
 * them. Nothing here names a capability, gives a record path a meaning or builds a write's
 * target: every value, choice, credential state and write arrives resolved, and is sent back
 * unchanged.
 *
 * - optionsRow(row): a List row's Options cell, its summary and attention pill.
 * - drawer({...}): the standard drawer, its four sections in fixed order: Settings, Connections
 *   and credentials, Checks, Danger zone; a diff bar under them. With `into` (a container), the
 *   same drawer drawn in place, in a page (the settings sheet's area pages), not over it: one
 *   at a time, as the shell allows one drawer's declared names at a time.
 * - settingField(setting, ...): one setting (text, choice, toggle, list, placement, multi: several
 *   of a set of choices, modes: one choice whose options each write several fields, which the
 *   drawer writes all of from the chosen option's `writes`).
 * - rowsField(setting, ...): a `rows` setting, a list of rows or a map keyed by its key column.
 * - diffBar(...): the pending record diff, with Discard and Review and approve, which sends the
 *   drawer's `save` (instance-put) with {record} and any chosen ChoiceAnswer.change.
 * - credentialRow(credential, ...): a credential's state, never its value; Set or Replace sends
 *   its declared `set` write through confirm({prepare}) (the digest at begin, the value at
 *   finish), or, when its change arrives filled in, approves it as it is; Verify runs its
 *   `verify` read. Where it is kept outside pigeon (`held`), the row says so in place of Set.
 *   Each of its `offers` is a button that stages the offer's `writes` into the drawer's record
 *   diff, as a chosen mode's are, saved with the drawer's `save`.
 * - collection(connection, ...): items in the record (bucket connections), each with its own
 *   settings and credentials.
 * - checkRow(check, ...): a read check's answer, or a planned check's facts with Start/Cancel.
 * - savedGroup(group, ...): settings that are not in the record (`saves`: model defaults, AI
 *   agent limits, landing approval), their values from the group's read, saved by the group's
 *   own write: its "Save with passkey" sends `save` with the change built from the settings the
 *   person changed (`into`: `change` text at each dotted path, `numbers` whole numbers there,
 *   `target` the one toggle as the write's target, `on` or `off`), never the record diff bar.
 *
 * The record diff itself is the Capabilities view's (`setAt`, `delAt`, `changes`, `putRecord`),
 * passed in as `edits`, so a settings change is the same diff and ConfirmDialog as every other
 * record change. While a drawer is open the shell also allows the reads and writes its answer
 * lists (shell.allowDeclared); the platform still checks every call. */
(() => {
  "use strict";
  const shell = window.pigeonShell;
  if (!shell) return;
  const { el, pill, code, button, facts, segmented, input, field, diffBlock, dialog, confirm, toast, sha256 } = shell;

  // A node's children replaced by `kids`, flattened, without null or false.
  const fill = (node, ...kids) => node.replaceChildren(...kids.flat(Infinity).filter((k) => k != null && k !== false));
  const clone = (v) => (v === undefined ? undefined : JSON.parse(JSON.stringify(v)));
  // Unset, as the record has it: absent, null, false, empty.
  const blank = (v) => v == null || v === "" || v === false || (Array.isArray(v) && !v.length);
  const TONE = { warn: "warn", danger: "bad" };
  const attentionPill = (a) => (a ? pill(a.text, TONE[a.tone] || "warn") : null);
  const when = (ms) => new Date(ms).toISOString().slice(0, 10);
  const plural = (n, noun) => `${n} ${noun}${n === 1 ? "" : "s"}`;
  function matches(pattern, value) {
    if (!pattern) return true;
    try { return new RegExp(pattern, "u").test(value); } catch { return true; }
  }

  // ---- 1. optionsRow: the list row's Options cell.
  function optionsRow(row) {
    return el("span", { class: "opt" },
      row.summary ? el("span", { text: row.summary }) : el("span", { class: "muted", text: row.declared && row.on ? "Nothing set" : "—" }),
      row.attention ? [" ", attentionPill(row.attention)] : null);
  }

  // ---- 3. settingField: one setting's control. Answers { node, value(), error(), reset() }.
  // `onChange(value)` runs on each edit; `value` is a string, bool, array or null.
  function settingField(s, { value = s.value, onChange, disabled = false, problem = null, start } = {}) {
    // `start`: a value staged before this draw (a mode chosen before its key was saved).
    let now = start !== undefined ? start : value;
    const changed = () => JSON.stringify(blank(now) ? null : now) !== JSON.stringify(blank(value) ? null : value);
    const mark = (node) => node.classList.toggle("changed", changed());
    const say = el("small", { class: "bad-text", role: "status", hidden: !problem, text: problem || "" });
    let control;
    let reset;
    const set = (v, node) => {
      now = v;
      if (node) mark(node);
      check();
      onChange?.(now);
    };
    if (s.kind === "text" || s.kind === "list") {
      const text = (v) => (Array.isArray(v) ? v.join(", ") : v == null ? "" : String(v));
      control = input({ name: s.path || s.record_path, mono: s.mono, autocomplete: "off", spellcheck: "false", value: text(value),
        maxlength: s.kind === "text" && s.max ? String(s.max) : null, disabled, "aria-invalid": problem ? "true" : null,
        placeholder: s.optional ? "Not set" : null });
      control.addEventListener("input", () => {
        const raw = control.value.trim();
        set(s.kind === "list" ? raw.split(",").map((x) => x.trim()).filter(Boolean) : raw, control);
      });
      reset = () => { control.value = text(value); now = value; mark(control); check(); };
    } else if (s.kind === "toggle") {
      const seg = () => segmented({ label: s.label, value: now ? "on" : "off",
        options: [{ id: "off", title: "Off" }, { id: "on", title: "On" }], onChange: (id) => set(id === "on", control) });
      control = seg();
      reset = () => { now = value; const fresh = seg(); control.replaceWith(fresh); control = fresh; check(); };
    } else if (s.kind === "multi") {
      // Several choices: one checkbox each, in the choices' order.
      const choices = s.choices || [];
      const build = () => {
        const group = el("div", { class: "opt-multi", role: "group", "aria-label": s.label });
        for (const c of choices) {
          const box = el("input", { type: "checkbox", value: c.value, checked: (now || []).includes(c.value), disabled });
          box.addEventListener("change", () => set(choices.filter((x, i) => group.querySelectorAll("input")[i].checked).map((x) => x.value), group));
          group.append(el("label", { class: "opt-check" }, box, el("span", { class: "mono", text: c.label })));
        }
        return group;
      };
      control = choices.length ? build() : el("small", { class: "muted", text: s.unavailable || "Nothing to choose." });
      reset = () => { now = value; if (choices.length) { const fresh = build(); control.replaceWith(fresh); control = fresh; } check(); };
    } else if (!(s.choices || []).length && s.unavailable) {
      // Nothing to choose here, and why: no option, not even "Not set".
      control = el("small", { class: "muted", role: "note", text: s.unavailable });
      reset = () => { now = value; check(); };
    } else {
      // choice, placement and modes: a segmented control for up to four, else a select. A
      // mode's own line shows under it while chosen.
      const choices = s.choices || [];
      const build = () => {
        if (choices.length <= 4 && (!s.optional || s.kind === "modes")) {
          return segmented({ label: s.label, value: now == null ? null : String(now),
            options: choices.map((c) => ({ id: c.value, title: c.label })), onChange: (id) => set(id, control) });
        }
        const select = el("select", { class: "input", name: s.path || s.record_path, disabled },
          s.optional || now == null ? el("option", { value: "", text: "Not set", selected: now == null }) : null,
          choices.map((c) => el("option", { value: c.value, text: c.label, selected: String(now) === c.value })));
        select.addEventListener("change", () => set(select.value || null, select));
        return select;
      };
      control = build();
      reset = () => { now = value; const fresh = build(); control.replaceWith(fresh); control = fresh; check(); };
    }
    if (disabled) for (const b of control.querySelectorAll?.("button") || []) b.disabled = true;
    const chosen = () => (s.kind === "modes" ? (s.choices || []).find((c) => c.value === now) : null);
    const modeHint = el("small", { class: "muted" });
    const showMode = () => { const c = chosen(); modeHint.textContent = c?.hint || ""; modeHint.hidden = !c?.hint; };
    function error() {
      if (s.kind === "modes") return chosen()?.why || (now == null ? `Choose ${s.label.toLowerCase()}.` : null);
      if (s.kind === "text" && now && !matches(s.pattern, now)) return s.hint || `Doesn’t match ${s.pattern}.`;
      if (s.kind === "list" && Array.isArray(now)) {
        const bad = now.find((x) => !matches(s.pattern, x) || (s.max && x.length > s.max));
        if (bad) return `${bad}: ${s.hint || "not a valid entry"}`;
      }
      if (s.kind === "text" && s.max && now && now.length > s.max) return `At most ${s.max} characters.`;
      if (!s.optional && blank(now) && s.kind !== "toggle") return `${s.label} is required.`;
      return null;
    }
    function check() {
      if (s.kind === "modes") showMode();
      const e = changed() ? error() : problem;
      say.textContent = e || "";
      say.hidden = !e;
      if (control.tagName === "INPUT") control.setAttribute("aria-invalid", String(Boolean(e)));
    }
    const node = el("div", { class: "field" }, el("span", { text: s.label }), control,
      s.kind === "modes" ? modeHint : null, s.hint ? el("small", { text: s.hint }) : null, say);
    check();
    if (changed()) control.classList.add("changed");
    return { node, value: () => now, chosen, error, changed, reset: () => reset() };
  }

  // ---- 4. rowsField: a `rows` setting. Each row keeps `from`, the index of the record row it
  // came from, and which columns the person edited, so the drawer rewrites only those cells.
  function rowsField(s, { onChange, disabled = false } = {}) {
    const start = () => (Array.isArray(s.value) ? s.value : []).map((v, i) => ({ from: i, values: { ...v }, edited: new Set(), removed: false }));
    let rows = start();
    const list = el("div", { class: "opt-stack" });
    const add = button(`Add ${s.label.toLowerCase().replace(/s$/, "")}`, () => {
      rows.push({ from: null, values: {}, edited: new Set(s.columns.map((c) => c.path)), removed: false });
      draw();
      changed();
    }, { size: "sm", disabled });
    const live = () => rows.filter((r) => !r.removed);
    function changed() {
      add.disabled = disabled || (s.max > 0 && live().length >= s.max);
      onChange?.(rows);
    }
    let fields = [];
    function draw() {
      fields = [];
      fill(list, ...live().map((r) => {
        const cols = s.columns.map((c) => {
          const f = settingField(c, { value: r.values[c.path] ?? null, disabled, onChange: (v) => { r.values[c.path] = v; r.edited.add(c.path); changed(); } });
          fields.push(f);
          return f.node;
        });
        const remove = button("Remove", () => { r.removed = true; draw(); changed(); }, { size: "sm", variant: "ghost", disabled });
        return el("div", { class: "item rows-item" }, el("div", { class: "grid2" }, cols),
          el("div", { class: "toolbar" }, el("span", { class: "grow" }), remove));
      }), live().length ? null : el("p", { class: "sect-empty", text: `No ${s.label.toLowerCase()}.` }));
      add.disabled = disabled || (s.max > 0 && live().length >= s.max);
    }
    draw();
    const node = el("div", { class: "field" }, el("span", { text: s.label }), list,
      el("div", { class: "toolbar" }, add, s.max ? el("small", { class: "muted", text: `At most ${s.max}.` }) : null),
      s.hint ? el("small", { text: s.hint }) : null);
    return {
      node,
      rows: () => rows,
      error: () => fields.map((f) => (f.changed() ? f.error() : null)).find(Boolean) || null,
      changed: () => rows.some((r) => r.removed || r.from === null || r.edited.size),
      reset: () => { rows = start(); draw(); },
    };
  }

  // The record value of a cell or setting the person set: a choice writes its `json`, the value
  // as the record stores it (null: absent); otherwise blank is absent (false, like the record,
  // is absent too), and a value keeps the JSON type the record already uses there.
  function recordValue(s, v, like) {
    if (s?.kind === "multi") {
      if (!Array.isArray(v) || !v.length) return undefined;
      return v.map((x) => { const c = (s.choices || []).find((o) => o.value === String(x)); return c && Object.hasOwn(c, "json") && c.json != null ? c.json : x; });
    }
    const choice = v == null ? null : (s?.choices || []).find((c) => c.value === String(v));
    if (choice && Object.hasOwn(choice, "json")) return choice.json == null ? undefined : choice.json;
    if (blank(v)) return undefined;
    if (typeof like === "number" && typeof v === "string" && /^-?\d+(\.\d+)?$/.test(v)) return Number(v);
    if (typeof like === "boolean" && (v === "true" || v === "false")) return v === "true";
    return v;
  }
  // The rows a `rows` setting writes, from the record's own rows and the edited ones.
  function rowsValue(s, rows, was) {
    const original = s.map ? Object.entries(was || {}).map(([k, v]) => ({ ...v, [s.key]: k })) : (Array.isArray(was) ? was : []);
    const like = (col) => original.map((o) => o?.[col]).find((x) => x !== undefined);
    const out = rows.filter((r) => !r.removed).map((r) => {
      const row = r.from !== null && original[r.from] ? clone(original[r.from]) : {};
      for (const c of s.columns) {
        if (!r.edited.has(c.path)) continue;
        const v = recordValue(c, r.values[c.path], like(c.path));
        if (v === undefined) delete row[c.path];
        else row[c.path] = v;
      }
      return row;
    });
    if (!s.map) return out.length ? out : undefined;
    const map = Object.fromEntries(out.map((o) => { const { [s.key]: k, ...rest } = o; return [k, rest]; }));
    return Object.keys(map).length ? map : undefined;
  }

  // ---- 5. diffBar: the pending record diff.
  function diffBar({ onDiscard, onReview, readOnly }) {
    const count = el("span", { class: "muted", text: "No changes to the record." });
    const note = el("span", { class: "kbdnote" });
    const lines = el("div", { hidden: true });
    const problem = el("small", { class: "bad-text", role: "status", hidden: true });
    const discard = button("Discard", () => onDiscard(), { disabled: true });
    const review = button("Review and approve", () => onReview(), { variant: "primary", icon: "key", disabled: true });
    const node = el("div", { class: "diffbar", hidden: readOnly },
      el("div", { class: "diffbar-row" }, el("span", { class: "label", text: "Record diff" }), count, el("span", { class: "grow" }), note),
      lines, problem,
      el("div", { class: "diffbar-row" }, el("span", { class: "muted grow hint", text: "An agent proposing this with instance_propose would wait on the timeline, under Needs you, with the same diff." }), discard, review));
    return {
      node,
      update(diff, { error = null, version } = {}) {
        const n = diff.filter((l) => l.op !== "note").length;
        const changes = new Set(diff.filter((l) => l.op !== "note").map((l) => l.text.split(":")[0])).size;
        fill(count, n ? pill(plural(changes, "change"), "accent") : document.createTextNode("No changes to the record."));
        count.className = n ? "" : "muted";
        note.textContent = n && version != null ? `record version ${version} → ${version + 1}` : "";
        fill(lines, n ? diffBlock(diff.filter((l) => l.op !== "note")) : "");
        lines.hidden = !n;
        problem.textContent = error || "";
        problem.hidden = !error;
        discard.disabled = !n;
        review.disabled = !n || Boolean(error);
      },
    };
  }

  // ---- 6. credentialRow: how a credential stands, never its value.
  const STATES = {
    missing: ["Not set", "plain"],
    // The server could not read its state in time: never shown as "Not set".
    unknown: ["Couldn't check", "warn"],
    saved: ["Saved · not verified", "warn"],
    verified: ["Saved · verified", "ok"],
  };
  // `offer`: { staged(o), toggle(o) } for the row's offers, from the drawer's record diff.
  function credentialRow(c, { instance, onDone, offer = null, disabled = false }) {
    const [text, tone] = c.state === "needs_action" ? [c.action || "Needs action", "warn"] : STATES[c.state] || STATES.missing;
    const status = el("small", { class: "muted", role: "status" });
    const verify = c.verify && c.state !== "missing" ? button("Verify", async () => {
      verify.disabled = true;
      status.textContent = "Verifying…";
      try {
        const answer = await shell.op(c.verify.op, c.verify.args);
        status.className = "muted";
        status.textContent = answer?.verified === true ? "Verified." : answer?.verified === false ? "Not verified." : "Checked.";
      } catch (err) {
        status.className = "bad-text";
        status.textContent = err.message || String(err);
      } finally {
        verify.disabled = false;
      }
    }, { size: "sm" }) : null;
    const set = c.set ? button(c.state === "missing" ? "Set" : "Replace", () => setCredential(c, instance, onDone), { size: "sm" }) : null;
    // An offer stages its record writes; staged, the row says what it does and offers Undo.
    const offers = (c.offers || []).map((o) => {
      const staged = Boolean(offer?.staged(o));
      return {
        note: staged ? el("small", { class: "muted", text: `${o.hint || o.label} Staged in the record diff below.` }) : null,
        act: offer ? button(staged ? "Undo" : o.label, () => offer.toggle(o), { size: "sm", variant: staged ? "ghost" : null, disabled }) : null,
      };
    });
    return el("div", { class: "item", hidden: !c.shown },
      el("div", { class: "item-main" }, el("strong", { text: c.label }),
        el("small", { text: [c.scope && `Scope ${c.scope}`, c.expires_ms && `expires ${when(c.expires_ms)}`].filter(Boolean).join(" · ") }),
        c.held ? el("small", { text: c.held }) : null,
        c.why ? el("small", { text: c.why }) : null, offers.map((o) => o.note), status),
      pill(text, tone),
      el("div", { class: "item-acts" }, verify, set, offers.map((o) => o.act)));
  }
  // A write's answer may say what comes next (a fingerprint to bind): shown once it is done.
  const doneWith = (onDone) => (done) => {
    const next = done?.data?.next;
    if (typeof next === "string" && next) toast(next);
    setTimeout(onDone, 0);
  };
  function setCredential(c, instance, onDone) {
    const target = [["Instance", code(instance)], ["Credential", c.label], c.scope && ["Scope", c.scope]].filter(Boolean);
    // A `set` whose change arrives filled in (a key registered from where it already is) has
    // no value to type: it is approved as it is.
    if (c.set.change != null) {
      confirm({ title: c.set.title, target, action: c.set.action, id: c.set.target, change: c.set.change,
        danger: c.set.destructive, confirmLabel: "Approve with passkey", onDone: doneWith(onDone) });
      return;
    }
    const secret = (name, label) => input({ name, type: "password", mono: true, autocomplete: "off", spellcheck: "false", "aria-label": label });
    const pair = c.input?.kind === "pair";
    const first = secret("first", pair ? c.input.first : c.label);
    const second = pair ? secret("second", c.input.second) : null;
    confirm({
      title: c.set.title,
      target,
      form: el("div", { class: "opt-stack" },
        field({ label: pair ? c.input.first : c.label, control: first }),
        pair ? field({ label: c.input.second, control: second }) : null,
        el("small", { class: "muted", text: "The value goes to the platform once and is never shown again." })),
      action: c.set.action, id: c.set.target, change: c.set.change, danger: c.set.destructive,
      confirmLabel: "Verify and save with passkey",
      prepare: async () => {
        const a = first.value.trim();
        const b = pair ? second.value.trim() : "";
        if (!a || (pair && (!b || a.includes(c.input.sep)))) throw new Error(`Enter the ${pair ? `${c.input.first} and ${c.input.second}` : c.label.toLowerCase()}.`);
        const value = pair ? `${a}${c.input.sep}${b}` : a;
        return { change: { value }, begin: { digest: await sha256(value) } };
      },
      onDone: doneWith(onDone),
    });
  }

  // ---- 7. collection: items in the record, each with its own settings and credentials. Add,
  // Edit source and Remove change the drawer's record diff; credentials are their own writes.
  function collection(conn, { instance, onDone, edit, offerFor = () => null, disabled = false }) {
    function itemDialog(item) {
      const values = item ? item.values || {} : {};
      const key = input({ name: "key", mono: true, autocomplete: "off", spellcheck: "false", value: item?.key || "", disabled: Boolean(item) });
      const fields = conn.item.map((s) => settingField(s, { value: values[s.path] ?? null }));
      const apply = button(item ? "Apply" : `Add ${conn.noun}`, () => {
        const name = key.value.trim();
        if (!name || /[\s.]/.test(name)) return d.say("Enter a name with no spaces or dots.", true);
        if (!item && conn.items.some((i) => i.key === name)) return d.say(`There is already a ${conn.noun} named ${name}.`, true);
        const bad = fields.map((f) => f.error()).find(Boolean);
        if (bad) return d.say(bad, true);
        edit({ key: name, values: Object.fromEntries(conn.item.map((s, i) => [s.record_path, fields[i].value()])), was: values, add: !item });
        d.close();
      }, { variant: "primary" });
      const d = dialog({
        title: item ? `Edit ${item.key}` : `Add ${conn.noun}`,
        body: [field({ label: "Name", control: key }), ...fields.map((f) => f.node),
          el("p", { class: "muted", text: "This changes the record diff in the drawer; you review and approve it there." })],
        actions: [button("Cancel", () => d.close()), apply],
      });
    }
    const items = conn.items.map((item) => el("div", { class: "coll-item" },
      el("div", { class: "item" },
        el("div", { class: "item-main" }, el("strong", { class: "mono", text: item.key }),
          el("small", { text: item.facts.map(([, v]) => v).join(" · ") })),
        el("div", { class: "item-acts" },
          button("Edit source", () => itemDialog(item), { size: "sm", disabled }),
          button("Remove", () => edit({ key: item.key, remove: true }), { size: "sm", variant: "ghost", disabled }))),
      el("div", { class: "coll-creds" }, item.credentials.map((c) => credentialRow(c, { instance, onDone, offer: offerFor(c, item), disabled })))));
    return el("div", { class: "opt-stack" },
      el("div", { class: "toolbar" }, el("strong", { class: "grow", text: `${conn.items.length ? plural(conn.items.length, conn.noun) : `No ${conn.noun}s`}` }),
        button(`Add ${conn.noun}`, () => itemDialog(null), { size: "sm", disabled })),
      items);
  }

  // ---- 8. checkRow: a read check, or a planned one.
  function answerNode(v) {
    if (v == null) return el("small", { class: "muted", text: "No answer." });
    if (Array.isArray(v)) return el("small", { text: plural(v.length, "item") });
    if (typeof v !== "object") return code(String(v));
    // A list whose items are named (visitors) shows the names.
    const named = (x) => Array.isArray(x) && x.length && x.every((i) => i && typeof i === "object" && typeof i.name === "string");
    const show = (x) => (named(x) ? x.map((i) => i.name).join(", ")
      : Array.isArray(x) ? (x.length ? plural(x.length, "item") : "none")
        : x && typeof x === "object" ? plural(Object.keys(x).length, "field") : String(x));
    return facts(Object.entries(v).filter(([k]) => !k.startsWith("_")).slice(0, 8).map(([k, x]) => [k.replaceAll("_", " "), show(x)]));
  }
  const CHECK_STATES = { unavailable: "plain", ready: "info", running: "warn", done: "ok", failed: "bad" };
  function checkRow(check, { instance, onDone }) {
    const out = el("div", { class: "check-answer", role: "status" });
    const run = (read, btn) => async () => {
      btn.disabled = true;
      fill(out, el("small", { class: "muted", text: "Checking…" }));
      try {
        fill(out, answerNode(await shell.op(read.op, read.args)));
      } catch (err) {
        fill(out, el("small", { class: "bad-text", text: err.message || String(err) }));
      } finally {
        btn.disabled = false;
      }
    };
    if (check.kind === "read") {
      const now = button(check.auto ? "Refresh" : "Check now", null, { size: "sm" });
      now.addEventListener("click", run(check.read, now));
      // Loaded as the drawer opens (each gated site's visitors).
      if (check.auto) setTimeout(() => run(check.read, now)(), 0);
      return el("div", { class: "item" },
        el("div", { class: "item-main" }, el("strong", { text: check.label }), el("small", { text: "Read-only · no passkey" }), out),
        el("div", { class: "item-acts" }, now));
    }
    const refresh = button("Refresh", null, { size: "sm" });
    refresh.addEventListener("click", run(check.status, refresh));
    const write = (w, label) => () => confirm({
      title: w.title, target: [["Instance", code(instance)], ["Check", check.label], ...check.facts],
      action: w.action, id: w.target, change: w.change, danger: w.destructive, confirmLabel: `${label} with passkey`,
      onDone: () => setTimeout(onDone, 0),
    });
    return el("div", { class: "item item-top" },
      el("div", { class: "item-main" }, el("strong", { text: check.label }),
        check.note ? el("small", { text: check.note }) : null,
        check.facts.length ? facts(check.facts) : null, out),
      pill(check.state.replace(/^./, (c) => c.toUpperCase()), CHECK_STATES[check.state] || "plain"),
      el("div", { class: "item-acts" }, refresh,
        check.cancel ? button("Cancel run", write(check.cancel, "Cancel"), { size: "sm" }) : null,
        check.start ? button("Start", write(check.start, "Start"), { size: "sm", variant: "primary" }) : null));
  }

  // ---- 9. savedGroup: settings saved by their own write, not the record.
  function putPath(o, path, v) {
    const keys = path.split(".").filter(Boolean);
    const last = keys.pop();
    let at = o;
    for (const k of keys) at = at[k] && typeof at[k] === "object" ? at[k] : (at[k] = {});
    at[last] = v;
  }
  function savedGroup(g, { instance, onDone }) {
    const head = [el("strong", { text: g.label }), g.hint ? el("small", { class: "muted", text: g.hint }) : null];
    if (!g.save) {
      return el("div", { class: "opt-stack opt-saved" }, head,
        shell.strip("neutral", el("span", { class: "grow", text: g.unavailable || "These settings can’t be changed here." })));
    }
    const say = el("small", { class: "bad-text", role: "status", hidden: true });
    const fields = g.settings.map((s) => settingField(s, { onChange: () => update() }));
    const pairs = () => g.settings.map((s, i) => [s, fields[i]]);
    // What is sent: each changed setting with a value (the write has no unset), or for a
    // target, the toggle.
    const sent = () => pairs().filter(([, f]) => f.changed() && (g.into === "target" || !blank(f.value())));
    const error = () => pairs().map(([, f]) => (f.changed() ? f.error() : null)).find(Boolean)
      || (pairs().some(([, f]) => f.changed()) && !sent().length ? "A setting can’t be unset here: choose a value." : null);
    const discard = button("Discard", () => { for (const f of fields) f.reset(); update(); }, { size: "sm", disabled: true });
    const save = button("Save with passkey", () => submit(), { variant: "primary", icon: "key", size: "sm", disabled: true });
    function update() {
      const e = error();
      say.textContent = e || "";
      say.hidden = !e;
      discard.disabled = !pairs().some(([, f]) => f.changed());
      save.disabled = !sent().length || Boolean(e);
    }
    function submit() {
      const picked = sent();
      if (!picked.length || error()) return;
      let id = g.save.target;
      let change = g.save.change;
      if (g.into === "target") {
        id = picked[0][1].value() ? "on" : "off";
      } else {
        change = {};
        for (const [s, f] of picked) putPath(change, s.path, g.into === "numbers" ? Number(f.value()) : f.value());
      }
      const shown = (s, v) => (typeof v === "boolean" ? (v ? "On" : "Off") : (s.choices || []).find((c) => c.value === String(v))?.label || String(v));
      confirm({
        title: g.save.title,
        target: [["Instance", code(instance)], ...picked.map(([s, f]) => [s.label, [code(shown(s, s.value ?? "—")), " → ", code(shown(s, f.value()))]])],
        action: g.save.action, id, change, danger: g.save.destructive, confirmLabel: "Save with passkey",
        onDone: () => setTimeout(onDone, 0),
      });
    }
    update();
    return el("div", { class: "opt-stack opt-saved" }, head, fields.map((f) => f.node), say,
      el("div", { class: "toolbar" }, el("span", { class: "grow" }), discard, save));
  }

  // ---- 2. drawer: one capability's options for one instance.
  // `edits`: { load() → the record, getAt, setAt, delAt, changes(from, to), diffLines(record,
  // list), put({record, next, title, target, effect, write, extra, confirmLabel, onDone}) }.
  // `onDisable(answer)` and `onEnable(answer)` run the Capabilities view's own Disable (with its
  // dependents) and Enable; `onChanged()` runs after any write.
  let open = null;
  function drawer({ instance, capability, edits, onDisable, onEnable, onChanged, into = null }) {
    open?.close();
    const last = into ? null : document.activeElement;
    const closeBtn = button("Close", () => close(), { variant: "ghost", size: "sm" });
    const heading = el("h2", { class: "mono", tabindex: "-1", text: capability });
    const pills = el("span", { class: "toolbar" });
    const about = el("p", { class: "ink2" });
    const meta = el("div", { class: "drawer-meta" });
    const SECTIONS = [["settings", "Settings"], ["connections", "Connections and credentials"], ["checks", "Checks"], ["danger", "Danger zone"]];
    const sects = Object.fromEntries(SECTIONS.map(([id, title]) => [id, {
      head: el("div", { class: "sect-head" }, el("h3", { text: title })),
      body: el("div", { class: "opt-stack" }),
    }]));
    const sectNodes = SECTIONS.map(([id]) => el("div", { class: "sect", "data-sect": id }, sects[id].head, sects[id].body));
    const tabs = el("nav", { class: "subtabs drawer-tabs", "aria-label": "Sections" }, SECTIONS.map(([id, title], i) =>
      el("button", { type: "button", text: title.split(" ")[0], on: { click: () => sectNodes[i].scrollIntoView({ block: "start", behavior: "smooth" }) } })));
    const notice = el("div", { class: "opt-stack" });
    const body = el("div", { class: "drawer-body" }, notice, sectNodes);
    const status = el("p", { class: "muted", role: "status", text: "Loading…" });
    body.prepend(status);
    let bar = null;
    const barSlot = el("div", {});
    const panel = el("section", into
      ? { class: "drawer inline", "aria-label": `Options of ${capability}` }
      : { class: "drawer", role: "dialog", "aria-modal": "true", "aria-label": `Manage ${capability}` },
      el("div", { class: "drawer-head" },
        el("div", { class: "drawer-title" }, heading, pills, el("span", { class: "grow" }), closeBtn),
        about, meta, tabs),
      body, barSlot);
    const scrim = el("div", { class: "drawer-scrim" });
    scrim.addEventListener("mousedown", () => close());
    const keys = (e) => {
      if (e.key !== "Escape" || document.querySelector(".scrim")) return;
      e.preventDefault();
      close();
    };
    window.addEventListener("popstate", close);
    if (into) {
      into.replaceChildren(panel);
    } else {
      document.addEventListener("keydown", keys);
      document.body.append(scrim, panel);
      heading.focus();
    }

    function close() {
      if (!panel.isConnected) return;
      panel.remove();
      scrim.replaceWith();
      document.removeEventListener("keydown", keys);
      window.removeEventListener("popstate", close);
      onClose?.();
      shell.allowDeclared(null);
      if (open === handle) open = null;
      if (last?.isConnected) last.focus();
    }

    // Modes chosen in this drawer, by setting path, kept across a reload: a mode whose key is
    // saved first ("I provide a key") stays chosen when the drawer reloads with its fingerprint.
    const staged = new Map();
    let seq = 0;
    async function load() {
      const mine = ++seq;
      status.hidden = false;
      status.className = "muted";
      status.textContent = "Loading…";
      try {
        const [answer, record] = await Promise.all([shell.op("capability_options", { instance, capability }), edits.load()]);
        if (mine !== seq || !panel.isConnected) return;
        shell.allowDeclared(answer);
        draw(answer, record);
        status.hidden = true;
      } catch (err) {
        if (mine !== seq) return;
        status.className = "bad-text";
        status.textContent = `Couldn’t load the options: ${err.message || err}`;
      }
    }
    const after = () => { onChanged?.(); load(); };

    function draw(answer, record) {
      heading.textContent = answer.title || answer.capability;
      panel.setAttribute("aria-label", `Manage ${answer.title || answer.capability}`);
      fill(pills, pill(answer.on ? "On" : "Off", answer.on ? "ok" : "plain"), attentionPill(answer.attention));
      about.textContent = answer.about || "";
      const metaPairs = [["Record field", answer.field], ...answer.facts];
      fill(meta, ...metaPairs.map(([k, v], i) => el("span", {}, `${k} `, el("b", { class: i === 0 ? "mono" : null, text: v }))));
      const ro = answer.read_only || !answer.save;
      const saves = answer.saves || [];
      fill(notice,
        ro ? shell.strip("neutral", el("span", { class: "grow", text: saves.length
          ? "The record can’t be changed here; the settings below save with their own passkey write."
          : "Read-only here: changes to this capability land through code." })) : null,
        !ro && record && record.version !== answer.version ? shell.strip("bad", el("span", { class: "grow", text: `The record is at version ${record.version}; these options were read at ${answer.version}.` }),
          button("Reload", () => load(), { size: "sm" })) : null);

      // Settings. A modes setting answers for every path its modes write.
      const fieldProblems = new Map(answer.problems.map((p) => [p.path, p.message]));
      const problemOf = (s) => [s.path, ...(s.fields || [])].map((p) => fieldProblems.get(p)).find(Boolean) || null;
      const controls = answer.settings.map((s) => {
        const props = { disabled: ro, problem: problemOf(s), start: staged.get(s.path),
          onChange: (v) => { if (s.kind === "modes") staged.set(s.path, v); update(); } };
        const f = s.kind === "rows" ? rowsField(s, props) : settingField(s, props);
        return { s, f, wrap: el("div", { hidden: !s.shown }, f.node) };
      });
      const modes = controls.filter(({ s }) => s.kind === "modes");
      // Whether a control's value goes into the record: changed, or a mode chosen here.
      const pending = ({ s, f }) => f.changed() || (s.kind === "modes" && staged.has(s.path));
      // Collection edits, by collection and item key: { conn, key, values, was, add } or
      // { conn, key, remove }.
      const itemEdits = new Map();
      // Offers chosen on a credential row (`offers`), by connection, item, credential and
      // offer id: each its resolved `writes`.
      const offerEdits = new Map();
      const offerFor = (conn, item) => (c) => ({
        staged: (o) => offerEdits.has(`${conn}/${item ?? ""}/${c.id}/${o.id}`),
        toggle: (o) => {
          const k = `${conn}/${item ?? ""}/${c.id}/${o.id}`;
          if (offerEdits.has(k)) offerEdits.delete(k);
          else offerEdits.set(k, o.writes || []);
          drawConnections();
          update();
        },
      });
      const extras = () => Object.assign({}, ...controls.filter(({ s, f }) => s.shown_if == null || shownNow(s)).map(({ s, f }) =>
        (s.kind === "choice" || s.kind === "placement") && f.changed() ? (s.choices.find((c) => c.value === f.value())?.change || {}) : {}));
      const valueOf = (path) => {
        const c = controls.find(({ s }) => s.path === path);
        return c ? (c.f.value ? c.f.value() : c.s.value) : edits.getAt(record, `${answer.field}.${path}`);
      };
      const shownNow = (s) => (s.shown_if == null ? true : !blank(valueOf(s.shown_if)));
      function next() {
        const out = clone(record);
        for (const c of controls) {
          const { s, f } = c;
          if (!pending(c) || !shownNow(s)) continue;
          if (s.kind === "modes") {
            // A mode writes every path it names, absent where its value is null.
            for (const w of f.chosen()?.writes || []) {
              if (w.json == null) edits.delAt(out, w.record_path);
              else edits.setAt(out, w.record_path, w.json);
            }
            continue;
          }
          const was = edits.getAt(record, s.record_path);
          const v = s.kind === "rows" ? rowsValue(s, f.rows(), was) : recordValue(s, f.value(), was);
          if (v === undefined) edits.delAt(out, s.record_path);
          else edits.setAt(out, s.record_path, v);
        }
        for (const conn of answer.connections.filter((c) => c.kind === "collection")) {
          for (const e of itemEdits.values()) {
            if (e.conn !== conn.id) continue;
            const at = `${conn.record_path}.${e.key}`;
            if (e.remove) { edits.delAt(out, at); continue; }
            const item = clone(edits.getAt(record, at)) || {};
            for (const [path, value] of Object.entries(e.values)) {
              if (JSON.stringify(blank(value) ? null : value) === JSON.stringify(blank(e.was[path]) ? null : e.was[path]) && !e.add) continue;
              const v = recordValue(conn.item.find((s) => s.record_path === path), value, edits.getAt(item, path));
              if (v === undefined) edits.delAt(item, path);
              else edits.setAt(item, path, v);
            }
            edits.setAt(out, at, item);
          }
        }
        // An offer writes every path it names, absent where its value is null, as a mode does.
        for (const writes of offerEdits.values()) {
          for (const w of writes) {
            if (w.json == null) edits.delAt(out, w.record_path);
            else edits.setAt(out, w.record_path, w.json);
          }
        }
        // Off, with settings set: the field also gets what turns it on (`{state: "enabled"}`),
        // so setting a site, say, and approving enables the capability with it.
        const now = edits.getAt(out, answer.field);
        if (!answer.on && answer.enable && JSON.stringify(now) !== JSON.stringify(edits.getAt(record, answer.field))) {
          edits.setAt(out, answer.field, { ...(now || {}), ...answer.enable });
        }
        return out;
      }
      function update() {
        for (const c of controls) c.wrap.hidden = !shownNow(c.s);
        showModeCredentials();
        const list = edits.changes(record, next());
        const error = controls.filter((c) => shownNow(c.s) && pending(c)).map(({ f }) => f.error()).find(Boolean) || null;
        bar.update(edits.diffLines(record, list), { error, version: record.version });
      }
      bar = diffBar({
        readOnly: ro,
        onDiscard: () => { staged.clear(); for (const { f } of controls) f.reset(); itemEdits.clear(); offerEdits.clear(); drawConnections(); update(); },
        onReview: () => {
          const target = next();
          edits.put({
            record, next: target, title: `Configure ${answer.title || answer.capability} on ${answer.instance}`,
            target: [["Capability", code(answer.capability)]], write: answer.save, extra: extras(),
            confirmLabel: "Approve with passkey", onDone: () => { staged.clear(); after(); },
            effect: answer.on ? "Changes how this capability is set up for the instance." : "Turns this capability on for the instance with these settings.",
          });
        },
      });
      fill(barSlot, bar.node);
      const unmatched = answer.problems.filter((p) => !answer.settings.some((s) => s.path === p.path || (s.fields || []).includes(p.path)));
      fill(sects.settings.head, el("h3", { text: "Settings" }),
        answer.settings.length ? el("span", { class: "hint", text: `Writes ${answer.field} · one record diff` })
          : saves.length ? el("span", { class: "hint", text: "Not in the record · each group is its own passkey write" }) : null);
      fill(sects.settings.body,
        unmatched.length ? shell.strip("bad", el("span", { class: "grow", text: unmatched.map((p) => p.message).join(" ") })) : null,
        controls.length || saves.length ? controls.map((c) => c.wrap)
          : el("p", { class: "sect-empty", text: answer.declared ? "Nothing to set." : "This capability declares no settings yet." }),
        saves.map((g) => savedGroup(g, { instance: answer.instance, onDone: after })));

      // Connections and credentials. A credential a mode needs shows while that mode is chosen;
      // once it is saved, that mode stays chosen through the reload, so approving the drawer's
      // diff writes the fingerprint saving it answered.
      const credRows = new Map();
      const modeCreds = new Set(modes.flatMap(({ s }) => s.choices.flatMap((c) => c.credentials || [])));
      function showModeCredentials() {
        for (const [c, node] of credRows) {
          if (!modeCreds.has(c.id)) continue;
          const moved = modes.filter(({ s, f }) => f.value() !== s.value);
          node.hidden = moved.length ? !moved.some(({ f }) => (f.chosen()?.credentials || []).includes(c.id)) : !c.shown;
        }
      }
      const savedKey = (id) => () => {
        for (const { s, f } of modes) if ((f.chosen()?.credentials || []).includes(id)) staged.set(s.path, f.value());
        after();
      };
      function drawConnections() {
        credRows.clear();
        const conns = answer.connections.map((c) => {
          if (c.kind === "collection") {
            return collection(c, { instance: answer.instance, onDone: after, disabled: ro,
              offerFor: (cred, item) => offerFor(c.id, item.key)(cred),
              edit: (e) => { itemEdits.set(`${c.id}/${e.key}`, { ...e, conn: c.id }); update(); } });
          }
          const node = credentialRow(c, { instance: answer.instance, onDone: modeCreds.has(c.id) ? savedKey(c.id) : after,
            offer: offerFor(c.id, null)(c), disabled: ro });
          credRows.set(c, node);
          return node;
        });
        fill(sects.connections.head, el("h3", { text: "Connections and credentials" }),
          conns.length ? el("span", { class: "hint", text: "Each is its own passkey write · values are never shown" }) : null);
        fill(sects.connections.body, ...(conns.length ? conns : [el("p", { class: "sect-empty", text: "None." })]));
      }
      drawConnections();

      // Checks.
      fill(sects.checks.body, ...(answer.checks.length
        ? answer.checks.map((c) => checkRow(c, { instance: answer.instance, onDone: after }))
        : [el("p", { class: "sect-empty", text: "None." })]));

      // Danger zone.
      const d = answer.danger;
      fill(sects.danger.body, answer.on
        ? el("div", { class: "danger" },
          el("div", { class: "grow" }, el("strong", { text: `Disable ${answer.title || answer.capability}` }),
            el("p", { class: "muted hint", text: d.effect }),
            d.also_removes.length ? el("p", { class: "muted hint" }, "Also removes ", d.also_removes.flatMap((n, i) => (i ? [", ", code(n)] : [code(n)])), ".") : null),
          d.can_disable && onDisable && !ro ? button("Disable…", () => onDisable(answer), { variant: "danger" })
            : el("span", { class: "muted hint", text: ro ? "Read-only" : "Can’t be disabled here" }))
        : el("div", { class: "item" },
          el("div", { class: "item-main" }, el("strong", { text: "Off on this instance" }),
            el("small", { text: answer.settings.length ? "Set its settings above and approve, or enable it with its defaults." : "Enable it to add it to this instance." })),
          onEnable && !ro ? button("Enable", () => onEnable(answer), { variant: "primary", size: "sm" }) : null));
      update();
    }

    let onClose = null;
    const handle = { close, reload: load, set onClose(fn) { onClose = fn; } };
    open = handle;
    load();
    return handle;
  }

  window.pigeonOptions = Object.freeze({
    optionsRow, drawer, settingField, rowsField, diffBar, credentialRow, collection, checkRow, savedGroup,
    // Reload the open drawer, after a write made outside it.
    reload: () => open?.reload(),
  });
})();
