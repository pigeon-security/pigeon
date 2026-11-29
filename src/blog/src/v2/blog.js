// pigeon blog@2 (src/blog). The pages read without this script: the headline shows its last
// words, the bio and the switch row have CSS widths. This only types the headline's words one
// after another (not with reduced motion), wraps the bio just short of the headline's first line,
// and lines the "Show on the timeline" row up with the timeline's spine.
(() => {
  const ed = document.querySelector(".ed");
  const l1 = document.querySelector(".ed-head .l1");
  const layers = document.querySelector(".layers");
  const grid = document.querySelector(".tl-grid");
  // The bio ends just short of where the headline's first line ends.
  const fitBio = () => {
    if (ed && l1) ed.style.setProperty("--l1w", Math.round(l1.getBoundingClientRect().right - ed.getBoundingClientRect().left) + "px");
  };
  // The row's stretch of spine sits over the timeline's: the spine column starts where a year does.
  const fitRow = () => {
    if (!layers || !grid) return;
    const y = grid.querySelector(".tl-year");
    if (!y) return;
    layers.style.setProperty("--lside", Math.max(0, Math.round(y.getBoundingClientRect().left - grid.getBoundingClientRect().left)) + "px");
  };
  const fit = () => { fitBio(); fitRow(); };
  fit();
  addEventListener("resize", fit);
  if (document.fonts && document.fonts.ready) document.fonts.ready.then(fit);
  // The timeline's script sets its columns' widths on the grid: follow them.
  if (grid && window.MutationObserver) new MutationObserver(fitRow).observe(grid, { attributes: true, attributeFilter: ["style"] });

  // The typed words: the first at once, then each deleted and the next typed; the last stays.
  const el = document.querySelector(".ed-head .typed");
  if (!el) return;
  let words = [];
  try { words = JSON.parse(el.dataset.typed || "[]"); } catch (e) { words = []; }
  if (words.length < 2 || matchMedia("(prefers-reduced-motion: reduce)").matches) return;
  const wait = ms => new Promise(r => setTimeout(r, ms));
  el.textContent = words[0];
  (async () => {
    await wait(1400);
    for (let w = 0; w < words.length; w++) {
      if (w > 0) for (let i = 0; i <= words[w].length; i++) { el.textContent = words[w].slice(0, i); await wait(85 + Math.random() * 60); }
      if (w === words.length - 1) break;
      await wait(1100);
      for (let i = words[w].length; i >= 0; i--) { el.textContent = words[w].slice(0, i); await wait(45); }
      await wait(300);
    }
  })();
})();
