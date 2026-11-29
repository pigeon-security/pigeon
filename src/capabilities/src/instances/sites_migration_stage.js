// Staging reserves a Worker and its private SITE bucket binding before cutover.
// Only the approved Core preview may read staged contents during this phase.
export default {
  fetch() {
    return new Response(null, { status: 404, headers: { "cache-control": "no-store" } });
  },
};
