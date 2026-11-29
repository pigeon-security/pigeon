// pigeon-timeline v1 (src/timeline). The page reads without this script, which aligns bars,
// fits columns and runs the switches (remembered, storage guarded).
(() => {
  const phone = () => matchMedia("(max-width: 860px)").matches;
  const store = (k, v) => { try { return v === undefined ? localStorage.getItem(k) : localStorage.setItem(k, v); } catch (e) { return null; } };
  document.querySelectorAll(".tl").forEach(tl => {
    const grid = tl.querySelector(".tl-grid");
    if (!grid) return;
    const keys = [...tl.querySelectorAll(".tl-key[data-track]")];
    const key = id => keys.find(k => k.dataset.track === id);
    const on = id => { const k = key(id); return !k || k.getAttribute("aria-pressed") !== "false"; };
    const all = sel => [...grid.querySelectorAll(sel)];
    const seen = el => !el.hidden && el.getClientRects().length;
    const box = el => el.getBoundingClientRect();
    const ids = s => (s || "").split(" ").filter(Boolean);
    const dot = i => {
      const m = grid.querySelector(`[data-r="${i}"]`);
      if (!m) return null;
      // A month left out: its row's top.
      if (m.classList.contains("tl-off")) return { y: box(m).top, off: 1 };
      const r = box(m.querySelector(".tl-dot"));
      return { y: r.top + r.height / 2 };
    };
    const show = (id, v) => all(`[data-track="${id}"]`).forEach(el => { el.hidden = !v; });

    // Months: dot colour, left out when no shown track marks them, lines to what they hold.
    const paint = () => all(".tl-month[data-tracks]").forEach(m => {
      const k = ids(m.dataset.tracks).filter(on), c = m.classList;
      m.querySelector(".tl-dot").className = "tl-dot " + (k.length > 1 ? "tl-c-multi" : k.length ? "tl-c-" + key(k[0]).dataset.colour : "tl-hollow");
      c.toggle("tl-off", !k.length);
      c.toggle("tl-to-ev", ids(m.dataset.ev).some(on));
      c.toggle("tl-to-side", ids(m.dataset.side).some(on));
    });
    // Halves are shared while both partners show.
    const halves = () => all("[data-partner]").forEach(el => el.classList.toggle("tl-full", !on(el.dataset.partner)));
    // Each side column as wide as its widest shown label (twice, when halved).
    const fit = () => {
      if (phone()) return;
      for (let c = 0; c < +grid.dataset.cols; c++) {
        let w = 0;
        all(`[data-col="${c}"]`).forEach(el => {
          const lab = el.querySelector(".lab");
          if (!lab || !seen(el)) return;
          lab.style.width = "max-content";
          let need = box(lab).width + 26;
          lab.style.width = "";
          if (el.matches(".tl-l:not(.tl-full),.tl-r:not(.tl-full)")) need *= 2;
          w = Math.max(w, need);
        });
        grid.style.setProperty("--tl-w" + c, Math.ceil(Math.min(w, Math.max(240, grid.clientWidth * .45))) + "px");
      }
    };
    // Bars from the dot they hand over to (or their newest row) to their start's; labels move
    // below a footer that would cover them; too short for the label: one line.
    const align = () => {
      const bars = all(".tl-bar[data-a]");
      bars.forEach(b => { b.style.marginTop = b.style.marginBottom = b.firstChild.style.marginTop = ""; });
      if (phone()) return;
      const feet = all(".tl-gfoot").filter(seen);
      bars.filter(seen).map(b => {
        b.classList.remove("short");
        const need = box(b.firstChild).height + 2, r = box(b), cs = getComputedStyle(b);
        const a = dot(b.dataset.a), z = dot(b.dataset.b);
        if (!a || !z) return null;
        const top = a.y + (a.off ? 4 : b.dataset.hand ? 13 : -9);
        const bottom = Math.max(z.y + (z.off ? -4 : 9), top + 26);
        let from = top;
        feet.filter(f => f.dataset.col === b.dataset.col).map(box).filter(f => f.bottom > top && f.bottom < bottom)
          .sort((x, y) => x.top - y.top).forEach(f => { if (f.top < from + need + 4) from = f.bottom + 4; });
        return [b, bottom - from < need, from - top, top - r.top + parseFloat(cs.marginTop), r.bottom + parseFloat(cs.marginBottom) - bottom];
      }).filter(Boolean).forEach(([b, short, shift, mt, mb]) => {
        b.classList.toggle("short", short);
        b.firstChild.style.marginTop = shift > 0 ? shift + "px" : "";
        b.style.marginTop = mt + "px";
        b.style.marginBottom = mb + "px";
      });
    };
    const relay = () => { fit(); align(); };
    const redraw = () => { halves(); paint(); relay(); };

    keys.forEach(k => {
      if (k.tagName !== "BUTTON") return;
      const id = k.dataset.track, name = "tl:" + id;
      const set = v => { k.setAttribute("aria-pressed", String(v)); show(id, v); };
      const saved = store(name);
      if (saved === "on" || saved === "off") set(saved === "on");
      k.disabled = false;
      k.addEventListener("click", () => {
        const v = k.getAttribute("aria-pressed") !== "true";
        set(v);
        store(name, v ? "on" : "off");
        redraw();
      });
    });
    redraw();
    let t;
    addEventListener("resize", () => { clearTimeout(t); t = setTimeout(relay, 100); });
    if (document.fonts && document.fonts.ready) document.fonts.ready.then(relay);
  });
})();
