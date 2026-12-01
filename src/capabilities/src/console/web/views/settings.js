/* The settings sheet (docs/plans/console-timeline.md, phase 4): one per space at
 * /app/<instance>/settings/<tab>, with Access, Overview and one page per capability area that
 * is on, from console_manifest's capability_areas. It registers the shell's settings page hook.
 * Phase 0: loaded, renders nothing yet. */
(() => {
  "use strict";
  const shell = window.pigeonShell;
  if (!shell) return;
})();
